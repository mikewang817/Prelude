//! The Prelude Server: a Rex-inspired persistent background daemon that keeps
//! Prelude's entire search universe hot in RAM and serves thin clients (native
//! macOS panel, terminal clients, CLI queries, scripts) over a Unix domain
//! socket in sub-millisecond time.
//!
//! Architecture (following Superlogical's Rex client–server separation):
//! - **Server (`prelude server run`)** owns state, indexing, background
//!   watchers, frecency, and execution. It holds the gathered catalogue AND
//!   the full file/folder index hot in memory so keystrokes pay zero process
//!   forks, zero JSON parses, and zero disk reads.
//! - **Clients** (`PreludePanel.app`, `prelude query`, terminal TUI) are thin
//!   views that connect over `~/.local/share/prelude/server.sock` using
//!   line-delimited JSON (NDJSON) over persistent connections.

use crate::item::{Item, Kind};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime};

const WATCH_INTERVAL: Duration = Duration::from_millis(500);
const FORCE_REFRESH_AFTER: Duration = Duration::from_secs(30);
const DEFAULT_LIMIT: usize = 60;

pub fn socket_path() -> PathBuf {
    crate::paths::data().join("server.sock")
}

fn lock_path() -> PathBuf {
    crate::paths::data().join("server.lock")
}

fn version_path() -> PathBuf {
    crate::paths::cache().join("server.version")
}

/// Compact RAM-resident file/folder index with a contiguous 64-bit ASCII
/// character bitmask array. Scanning 20k+ entries skips ~97% of non-matching
/// rows in L2 cache (~15µs) without touching path strings or disk.
struct HotFileEntry {
    kind: crate::compute::IndexedKind,
    path: String,
    name_start: usize,
    tags: Vec<String>,
}

struct HotFileIndex {
    /// Separate contiguous `u64` bitmask array for cache-line-friendly filtering.
    masks: Vec<u64>,
    /// Separate `u8` kind array (`0` = file, `1` = folder) so `dir:` skips files cheaply.
    kinds: Vec<u8>,
    entries: Vec<HotFileEntry>,
    has_any_tags: bool,
}

#[inline]
fn ascii_char_bit(b: u8) -> u64 {
    let c = b.to_ascii_lowercase();
    match c {
        b'a'..=b'z' => 1u64 << (c - b'a'),
        b'0'..=b'9' => 1u64 << (26 + (c - b'0')),
        b'-' => 1u64 << 36,
        b'_' => 1u64 << 37,
        b'.' => 1u64 << 38,
        b' ' => 1u64 << 39,
        _ => 0,
    }
}

#[inline]
fn ascii_mask(bytes: &[u8]) -> u64 {
    let mut m = 0u64;
    for &b in bytes {
        m |= ascii_char_bit(b);
    }
    m
}

impl HotFileIndex {
    fn from_bytes(bytes: &[u8]) -> Self {
        let approx = bytes.len() / 64;
        let mut masks = Vec::with_capacity(approx);
        let mut kinds = Vec::with_capacity(approx);
        let mut entries = Vec::with_capacity(approx);
        let mut has_any_tags = false;

        for raw in bytes.split(|&b| b == b'\n') {
            let line = raw.strip_suffix(b"\r").unwrap_or(raw);
            if line.is_empty() {
                continue;
            }
            let mut fields = line.split(|&b| b == b'\t');
            let first = fields.next().unwrap_or_default();
            let (kind, path_b, encoded_tags) = match first {
                b"F" => (crate::compute::IndexedKind::File, fields.next().unwrap_or_default(), fields.next()),
                b"D" => (crate::compute::IndexedKind::Folder, fields.next().unwrap_or_default(), fields.next()),
                _ => (crate::compute::IndexedKind::File, first, fields.next()),
            };
            if path_b.is_empty() {
                continue;
            }
            let Ok(path) = std::str::from_utf8(path_b) else { continue };
            let name_start = path.rfind('/').map(|i| i + 1).unwrap_or(0);
            let tags: Vec<String> = encoded_tags
                .and_then(|b| std::str::from_utf8(b).ok())
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_default();
            let mut mask = ascii_mask(&path.as_bytes()[name_start..]);
            if !tags.is_empty() {
                has_any_tags = true;
                // Fold tag chars into mask so tag-only hits are never skipped.
                for t in &tags {
                    mask |= ascii_mask(t.as_bytes());
                }
            }
            masks.push(mask);
            kinds.push(match kind {
                crate::compute::IndexedKind::File => 0,
                crate::compute::IndexedKind::Folder => 1,
            });
            entries.push(HotFileEntry {
                kind,
                path: path.to_string(),
                name_start,
                tags,
            });
        }
        Self { masks, kinds, entries, has_any_tags }
    }

    fn search(
        &self,
        term: &str,
        wanted: Option<crate::compute::IndexedKind>,
        limit: usize,
        frecency: &std::collections::HashMap<String, (u64, f64)>,
    ) -> Vec<Item> {
        let q = crate::compute::ParsedFileQuery::new(term);
        let want_kind_byte = wanted.map(|k| match k {
            crate::compute::IndexedKind::File => 0u8,
            crate::compute::IndexedKind::Folder => 1u8,
        });
        let has_tag_filters = !q.tag_filters.is_empty();
        if has_tag_filters && !self.has_any_tags {
            return Vec::new();
        }
        // Only apply the bitmask pre-filter when query is pure ASCII and has no
        // path `/` (since path queries match parent directories too).
        let use_mask = q.all_ascii && !q.compact.is_empty() && q.path_parts.is_empty();
        let q_mask = if use_mask { ascii_mask(q.compact.as_bytes()) } else { 0 };

        // Retain Top-K indices + scores with zero string allocations during scan!
        let mut best: Vec<(i64, usize)> = Vec::with_capacity(limit + 1);
        let mut min_score = i64::MIN;

        for idx in 0..self.entries.len() {
            if let Some(wk) = want_kind_byte {
                if self.kinds[idx] != wk {
                    continue;
                }
            }
            if use_mask && (self.masks[idx] & q_mask) != q_mask {
                continue;
            }
            let entry = &self.entries[idx];
            if has_tag_filters
                && (entry.tags.is_empty()
                    || !crate::compute::tags_match_filters(&entry.tags, &q.tag_filters))
            {
                continue;
            }
            let name = &entry.path[entry.name_start..];
            let base = if q.ordinary.is_empty() {
                Some(4_000)
            } else if q.all_ascii && name.is_ascii() {
                crate::compute::name_score_ascii(name.as_bytes(), &q)
            } else {
                crate::compute::name_score_parsed(name, &q)
            };
            let base = match base {
                Some(s) => s,
                None => {
                    if !q.path_parts.is_empty()
                        && crate::compute::path_matches_parts(&entry.path, &q.path_parts)
                    {
                        4_500
                    } else if !entry.tags.is_empty()
                        && crate::compute::tags_match_filters(&entry.tags, &q.ordinary)
                    {
                        4_000
                    } else {
                        continue;
                    }
                }
            };
            let score = base + if self.kinds[idx] == 1 && q.has_term { 250 } else { 0 };
            if best.len() == limit && score <= min_score {
                continue;
            }
            best.push((score, idx));
            if best.len() > limit * 2 {
                best.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                best.truncate(limit);
                min_score = best.last().map(|x| x.0).unwrap_or(i64::MIN);
            }
        }

        best.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        best.truncate(limit);

        let mut rows: Vec<Item> = best
            .into_iter()
            .map(|(score, idx)| {
                let entry = &self.entries[idx];
                let mut item = crate::compute::indexed_item(entry.kind, &entry.path, &entry.tags, score);
                if let Some((uses, last)) = frecency.get(&item.cmd) {
                    item.score += crate::frecency::bonus(*uses, *last);
                }
                item
            })
            .collect();
        rows.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
        });
        rows
    }
}

struct HotState {
    items: Vec<Item>,
    home: Vec<Item>,
    root: Vec<Item>,
    root_titles_low: Vec<String>,
    root_hays_low: Vec<String>,
    apps: Vec<Item>,
    frecency: std::collections::HashMap<String, (u64, f64)>,
    fileindex: Arc<HotFileIndex>,
    fileindex_bytes_len: usize,
    fileindex_stamp: u64,
    generation: u64,
}

impl HotState {
    fn build(prev_fileindex: Option<(u64, usize, Arc<HotFileIndex>)>, generation: u64) -> Self {
        let _ = std::env::set_current_dir(crate::global::launch_directory());
        let items = crate::cache::gather();
        let home = crate::compute::home_items(&items);
        let root = crate::compute::root_items(&items);
        let root_titles_low: Vec<String> = root.iter().map(|it| it.title.to_lowercase()).collect();
        let root_hays_low: Vec<String> = root
            .iter()
            .map(|it| {
                format!(
                    "{} {} {} {}",
                    it.title,
                    it.subtitle,
                    it.fields.join(" "),
                    it.cmd
                )
                .to_lowercase()
            })
            .collect();
        let apps: Vec<Item> = items
            .iter()
            .filter(|it| it.kind == Kind::App)
            .cloned()
            .collect();
        let frecency = crate::frecency::load();

        let idx_path = crate::compute::fileindex_path();
        let stamp = file_stamp(&idx_path);
        let (fileindex_bytes_len, fileindex) = match prev_fileindex {
            Some((old_stamp, old_len, old_idx)) if old_stamp == stamp && old_len > 0 => {
                (old_len, old_idx)
            }
            _ => {
                let bytes = std::fs::read(&idx_path).unwrap_or_default();
                let len = bytes.len();
                (len, Arc::new(HotFileIndex::from_bytes(&bytes)))
            }
        };

        // Keep the terminal fzf snapshots warm alongside the hot RAM state.
        let cols = 120usize;
        let tw = crate::render::title_width(&items, cols);
        let widths = crate::render::column_widths(&items, crate::render::middle_budget(cols, tw));
        let root_feed = crate::render::render_general(&root, cols);
        let home_feed = crate::render::render_with(&home, cols, Some(&widths), Some(tw));
        let cache = crate::paths::cache();
        let mut snapshot = vec![
            (cache.join("list.txt"), root_feed.into_bytes()),
            (cache.join("home.txt"), home_feed.into_bytes()),
        ];
        let mixins: Vec<&Item> = items
            .iter()
            .filter(|it| matches!(it.kind, Kind::App | Kind::File))
            .collect();
        if let Ok(json) = serde_json::to_vec(&mixins) {
            snapshot.push((cache.join("root-mixins.json"), json));
        }
        if let Ok(json) = serde_json::to_vec(&items) {
            snapshot.push((cache.join("search-items.json"), json));
        }
        crate::cache::write_group(&snapshot);

        Self {
            items,
            home,
            root,
            root_titles_low,
            root_hays_low,
            apps,
            frecency,
            fileindex,
            fileindex_bytes_len,
            fileindex_stamp: stamp,
            generation,
        }
    }
}

#[derive(Deserialize)]
struct Request {
    op: String,
    #[serde(default)]
    q: String,
    #[serde(default)]
    tab: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    item: Option<Item>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    action_id: Option<String>,
    #[serde(default)]
    plain: bool,
}

#[derive(Serialize)]
pub struct WireRow {
    pub title: String,
    pub kind: String,
    pub badge: String,
    pub color: String,
    pub detail: String,
    pub meta: String,
    pub is_path: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_dot: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub swatch: Option<String>,
    pub primary_label: String,
    pub can_reveal: bool,
    pub can_terminal: bool,
    pub terminal_label: String,
    pub can_copy_path: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub complete_query: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub setting_group: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub setting_value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub setting_left: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub setting_right: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_path: Option<String>,
    pub item: Item,
}

#[derive(Serialize)]
struct WireAction {
    id: String,
    label: String,
    sub: String,
    destructive: bool,
}

fn color_name(ansi: &str) -> &'static str {
    use crate::ansi::*;
    match ansi {
        MAGENTA => "magenta",
        CYAN => "cyan",
        YELLOW => "yellow",
        GREEN => "green",
        BLUE => "blue",
        RED => "red",
        _ => "gray",
    }
}

fn image_path_of(it: &Item) -> Option<String> {
    let path = match it.kind {
        Kind::File | Kind::Find => it.get("path"),
        Kind::Clip if matches!(it.get("clip_kind"), "image" | "files") => it.get("path"),
        _ => return None,
    };
    let ext = Path::new(path).extension()?.to_str()?.to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "tif" | "tiff" | "heic" | "heif" | "avif" | "svg"
    )
    .then(|| path.to_string())
}

/// Build clean, human-readable `(detail, meta, is_path, status_dot)` for the
/// native UI so prose is never buried under repetitive metadata soup and only
/// real filesystem paths use middle-truncation.
fn row_presentation(item: &Item) -> (String, String, bool, Option<String>) {
    let filesystem = matches!(item.kind, Kind::File | Kind::Find | Kind::Dir)
        && !item.get("path").is_empty()
        && !item.is_quicklink();
    if filesystem {
        let path = item.get("path");
        let content_hit = item.get("content_hit");
        if !content_hit.is_empty() {
            let parent = Path::new(path)
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            return (content_hit.to_string(), parent, false, None);
        }
        let parent = Path::new(path)
            .parent()
            .map(|p| crate::paths::tilde(&p.to_string_lossy()))
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| item.subtitle.clone());
        let tags: Vec<String> = item
            .get("tags")
            .split('\u{1e}')
            .filter(|t| !t.is_empty())
            .map(|t| format!("#{t}"))
            .collect();
        let detail = if tags.is_empty() {
            parent
        } else {
            format!("{parent} · {}", tags.join(" "))
        };
        let is_folder = item.kind == Kind::Dir || item.get("index_kind") == "folder";
        let meta = if is_folder {
            "folder".to_string()
        } else {
            Path::new(path)
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
                .unwrap_or_default()
        };
        return (detail, meta, true, None);
    }

    match item.kind {
        Kind::Skill => {
            let raw_desc = item.get("desc");
            let desc = if !raw_desc.is_empty() {
                crate::width::flatten(raw_desc)
            } else {
                item.fields
                    .get(2)
                    .map(|s| crate::width::flatten(s))
                    .unwrap_or_default()
            };
            let (detail, is_path) = if !desc.is_empty() {
                (desc, false)
            } else {
                let p = if !item.get("file").is_empty() {
                    crate::paths::tilde(item.get("file"))
                } else {
                    crate::paths::tilde(item.get("dir"))
                };
                (p, true)
            };
            let agent_str = if !item.get("agent").is_empty() {
                item.get("agent")
            } else {
                item.fields.first().map(String::as_str).unwrap_or("")
            };
            let owners: Vec<&str> = agent_str
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            let owner_tag = if owners.contains(&"shared") {
                "shared".to_string()
            } else if owners.len() > 1 {
                format!("{} +{}", owners[0], owners.len() - 1)
            } else {
                owners.first().copied().unwrap_or("").to_string()
            };
            let mut meta_parts = Vec::new();
            if item.get("favorite") == "true" {
                meta_parts.push("★".to_string());
            }
            if !owner_tag.is_empty() {
                meta_parts.push(owner_tag);
            }
            // Show usage count ONLY when actually used (eliminate "never used" noise).
            if let Some(used_field) = item.fields.get(1) {
                if let Some(rest) = used_field.strip_prefix("used ") {
                    if let Some(count) = rest.split_whitespace().next() {
                        meta_parts.push(count.to_string());
                    }
                }
            }
            let dot = if item.get("integrity") == "divergent" {
                meta_parts.push("drift".to_string());
                Some("amber".to_string())
            } else {
                None
            };
            (detail, meta_parts.join(" · "), is_path, dot)
        }
        Kind::Mcp => {
            let target = crate::width::flatten(item.get("target"));
            let (detail, is_path) = if !target.is_empty() {
                (target, false)
            } else {
                (crate::paths::tilde(item.get("path")), true)
            };
            let agents: Vec<&str> = item
                .get("agent")
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            let owner = if agents.len() > 1 {
                format!("{} +{}", agents[0], agents.len() - 1)
            } else {
                let first = agents.first().copied().unwrap_or("");
                let scope = item.get("scope");
                if !scope.is_empty() && scope != "global" {
                    format!("{first} ({scope})")
                } else {
                    first.to_string()
                }
            };
            let enabled = item.get("enabled") != "false";
            let transport = item.get("transport");
            let mut meta_parts = Vec::new();
            if item.get("favorite") == "true" {
                meta_parts.push("★".to_string());
            }
            if !owner.is_empty() {
                meta_parts.push(owner);
            }
            if !enabled {
                meta_parts.push("disabled".to_string());
            } else if !transport.is_empty() {
                meta_parts.push(transport.to_string());
            }
            let dot = Some(if enabled { "green" } else { "red" }.to_string());
            (detail, meta_parts.join(" · "), is_path, dot)
        }
        Kind::Agent => {
            let sk = item.get("skill_count").parse::<usize>().unwrap_or(0);
            let mc = item.get("mcp_count").parse::<usize>().unwrap_or(0);
            let se = item.get("session_count").parse::<usize>().unwrap_or(0);
            let runs = item.get("run_count").parse::<usize>().unwrap_or(0);
            let waiting = item.get("waiting_count").parse::<usize>().unwrap_or(0);

            let mut parts = Vec::new();
            if sk > 0 {
                parts.push(format!("{sk} {}", if sk == 1 { "skill" } else { "skills" }));
            }
            if mc > 0 {
                parts.push(format!("{mc} mcp"));
            }
            if se > 0 {
                parts.push(format!("{se} {}", if se == 1 { "session" } else { "sessions" }));
            }
            let detail = if !parts.is_empty() {
                parts.join(" · ")
            } else if !item.get("executable").is_empty() {
                crate::paths::tilde(item.get("executable"))
            } else {
                "installed".to_string()
            };
            let (meta, dot) = if waiting > 0 {
                (format!("{waiting} waiting"), Some("amber".to_string()))
            } else if runs > 0 {
                (format!("{runs} running"), Some("green".to_string()))
            } else if !item.get("latest_session_at").is_empty() {
                let ts = item.get("latest_session_at").parse::<f64>().unwrap_or(0.0);
                let ago = crate::sources::user::ago(ts);
                (if ago.is_empty() { "ready".to_string() } else { ago }, None)
            } else {
                ("ready".to_string(), None)
            };
            (detail, meta, false, dot)
        }
        Kind::Run => {
            let project = item.get("project");
            let subject = crate::width::flatten(item.get("subject"));
            let detail = match (project.is_empty(), subject.is_empty()) {
                (false, false) => format!("{project} · {subject}"),
                (false, true) => project.to_string(),
                (true, false) => subject,
                (true, true) => crate::paths::tilde(item.get("cwd")),
            };
            let state = item.get("state");
            let agent = item.get("agent");
            let meta = if !agent.is_empty() && !state.is_empty() {
                format!("{agent} · {state}")
            } else {
                state.to_string()
            };
            let dot = match state {
                "working" => Some("green".to_string()),
                "waiting" => Some("amber".to_string()),
                "dead" => Some("red".to_string()),
                _ => None,
            };
            (detail, meta, false, dot)
        }
        Kind::Session => {
            let cwd = item.get("cwd");
            let proj = Path::new(cwd)
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| crate::paths::tilde(cwd));
            let detail = if !proj.is_empty() {
                proj
            } else {
                crate::width::flatten(item.get("opening"))
            };
            let agent = item.get("agent");
            let age = item.fields.get(2).cloned().unwrap_or_default();
            let mut meta_parts = Vec::new();
            if item.get("pinned") == "true" {
                meta_parts.push("★".to_string());
            }
            if !agent.is_empty() {
                meta_parts.push(agent.to_string());
            }
            if !item.get("active_run").is_empty() {
                meta_parts.push("live".to_string());
            } else if !age.is_empty() {
                meta_parts.push(age);
            }
            let dot = (!item.get("active_run").is_empty()).then(|| "green".to_string());
            (detail, meta_parts.join(" · "), false, dot)
        }
        Kind::Msg => {
            let detail = crate::width::flatten(item.get("text"));
            let meta = item.get("agent").to_string();
            (detail, meta, false, Some("red".to_string()))
        }
        Kind::Config => {
            let path = crate::paths::tilde(item.get("path"));
            let meta = item.get("agent").to_string();
            (path, meta, true, None)
        }
        Kind::Setting => {
            let desc = item.fields.get(1).cloned().unwrap_or_default();
            let val = item.fields.first().cloned().unwrap_or_default();
            (desc, val, false, None)
        }
        Kind::Search => {
            let desc = if !item.get("desc").is_empty() {
                item.get("desc").to_string()
            } else {
                item.fields.get(1).cloned().unwrap_or_else(|| item.subtitle.clone())
            };
            let comp = item.get("completion").to_string();
            (desc, comp, false, None)
        }
        Kind::Clip => {
            let age = item.fields.last().cloned().unwrap_or_default();
            let kind_lbl = match item.get("clip_kind") {
                "image" => "image",
                "files" => "files",
                _ => "",
            };
            let detail = if item.fields.len() > 1 {
                crate::width::flatten(&item.fields[0])
            } else {
                crate::width::flatten(&item.subtitle)
            };
            let meta = match (kind_lbl.is_empty(), age.is_empty()) {
                (false, false) => format!("{kind_lbl} · {age}"),
                (false, true) => kind_lbl.to_string(),
                (true, false) => age,
                (true, true) => String::new(),
            };
            (detail, meta, false, None)
        }
        Kind::Calc => {
            let detail = if !item.subtitle.is_empty() {
                item.subtitle.clone()
            } else {
                item.fields.join(" · ")
            };
            let meta = if !item.get("swatch").is_empty() {
                "color".to_string()
            } else if item.get("stats") == "true" {
                "stats".to_string()
            } else {
                "calc".to_string()
            };
            (detail, meta, false, None)
        }
        _ => {
            let detail = if item.fields.is_empty() {
                crate::width::flatten(&item.subtitle)
            } else {
                item.fields
                    .iter()
                    .map(|f| crate::width::flatten(f))
                    .filter(|f| !f.is_empty())
                    .collect::<Vec<_>>()
                    .join(" · ")
            };
            let dot = (item.get("update") == "available").then(|| "amber".to_string());
            (detail, String::new(), false, dot)
        }
    }
}

fn wire_row(item: Item) -> WireRow {
    wire_row_in(item, None)
}

fn wire_row_in(item: Item, section: Option<&str>) -> WireRow {
    let (ansi, label) = item.style();
    let filesystem = matches!(item.kind, Kind::File | Kind::Find | Kind::Dir)
        && !item.get("path").is_empty()
        && !item.is_quicklink();
    let title = if filesystem && item.get("content_hit").is_empty() {
        Path::new(item.get("path"))
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .unwrap_or(&item.title)
            .to_string()
    } else {
        crate::width::flatten(&item.title)
    };
    let primary_label = crate::defaults::describe(&item, crate::defaults::surface()).to_string();
    let can_reveal = crate::ui::revealable_path(&item);
    let can_terminal = crate::ui::terminal_directory(&item).is_some();
    let terminal_label = if can_terminal {
        crate::ui::terminal_label(&item).to_string()
    } else {
        String::new()
    };
    let can_copy_path = crate::ui::path_to_copy(&item).is_some();
    let complete_query = (item.get("mode") == "complete-query" && !item.get("completion").is_empty())
        .then(|| item.get("completion").to_string());
    let (setting_group, setting_value, setting_left, setting_right) = if item.kind == Kind::Setting {
        (
            Some(item.get("group").to_string()),
            item.fields.first().cloned(),
            Some(crate::settings::direction_label(&item, "left").to_string()),
            Some(crate::settings::direction_label(&item, "right").to_string()),
        )
    } else {
        (None, None, None, None)
    };
    let image_path = image_path_of(&item);
    let (detail, meta, is_path, status_dot) = row_presentation(&item);
    let swatch = (!item.get("swatch").is_empty()).then(|| item.get("swatch").to_string());
    let kind = format!("{:?}", item.kind).to_ascii_lowercase();

    WireRow {
        title,
        kind,
        badge: label.to_string(),
        color: color_name(ansi).to_string(),
        detail,
        meta,
        is_path,
        section: section.map(str::to_string),
        status_dot,
        swatch,
        primary_label,
        can_reveal,
        can_terminal,
        terminal_label,
        can_copy_path,
        complete_query,
        setting_group,
        setting_value,
        setting_left,
        setting_right,
        image_path,
        item,
    }
}

/// Fast in-memory scoring for ordinary root search against the hot `root` slice.
fn match_root_in_memory(state: &HotState, q: &str, limit: usize) -> Vec<Item> {
    let words: Vec<String> = q
        .split_whitespace()
        .map(str::to_lowercase)
        .collect();
    if words.is_empty() {
        return state.home.iter().take(limit).cloned().collect();
    }
    let joined = words.join(" ");
    let compact: String = words.concat();

    let mut scored: Vec<(i64, usize)> = Vec::new();
    for (idx, title) in state.root_titles_low.iter().enumerate() {
        let hay = &state.root_hays_low[idx];
        let bonus = if *title == joined {
            10_000
        } else if title.starts_with(&joined) {
            8_000
        } else if title.contains(&joined) {
            6_000
        } else if words.iter().all(|w| title.contains(w)) {
            5_000
        } else if words.iter().all(|w| hay.contains(w)) {
            3_500
        } else if compact.len() >= 2 && is_subsequence(title, &compact) {
            2_500
        } else if words.len() == 1 && words[0].len() >= 4 && typo_matches_title(title, &words[0]) {
            // Typo-tolerant fallback (Raycast v2.8): edit distance <= 1 (`cluade` -> `claude`).
            1_800
        } else {
            continue;
        };
        scored.push((bonus, idx));
    }
    // Preserve Prelude's band + frecency ordering inside equal match tiers.
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored
        .into_iter()
        .take(limit)
        .map(|(_, idx)| state.root[idx].clone())
        .collect()
}

fn is_subsequence(hay: &str, needle: &str) -> bool {
    let mut chars = hay.chars();
    needle.chars().all(|w| chars.by_ref().any(|c| c == w))
}

/// Damerau–Levenshtein distance <= 1 against any whitespace/punctuation token in `title`.
/// Handles single-char typos, transpositions (`cluade` -> `claude`), insertions, or deletions.
fn typo_matches_title(title: &str, needle: &str) -> bool {
    if !needle.is_ascii() || !title.is_ascii() {
        return false;
    }
    let nb = needle.as_bytes();
    title
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .any(|tok| {
            let tb = tok.as_bytes();
            let prefix = if tb.len() > nb.len() + 1 {
                &tb[..nb.len().min(tb.len())]
            } else {
                tb
            };
            edit_distance_at_most_one(prefix, nb)
        })
}

fn edit_distance_at_most_one(a: &[u8], b: &[u8]) -> bool {
    let (la, lb) = (a.len(), b.len());
    if la.abs_diff(lb) > 1 {
        return false;
    }
    if la == lb {
        let mut diffs = [0usize; 2];
        let mut n = 0;
        for i in 0..la {
            if a[i] != b[i] {
                if n == 2 {
                    return false;
                }
                diffs[n] = i;
                n += 1;
            }
        }
        return match n {
            0 | 1 => true,
            2 => diffs[1] == diffs[0] + 1 && a[diffs[0]] == b[diffs[1]] && a[diffs[1]] == b[diffs[0]],
            _ => false,
        };
    }
    let (short, long) = if la < lb { (a, b) } else { (b, a) };
    let (mut i, mut j, mut skipped) = (0, 0, false);
    while i < short.len() && j < long.len() {
        if short[i] == long[j] {
            i += 1;
            j += 1;
        } else if !skipped {
            skipped = true;
            j += 1;
        } else {
            return false;
        }
    }
    true
}

/// Curated, uncluttered Home dashboard for the native panel: surfaces what
/// matters right now (Attention, Running, Recent Sessions, Agents, Top Skills,
/// MCP Servers) instead of dumping a wall of unused skills.
fn curated_home_rows(state: &HotState, limit: usize) -> Vec<WireRow> {
    let mut out: Vec<WireRow> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut push_group = |section: &str, items: Vec<Item>| {
        for it in items {
            if out.len() >= limit {
                break;
            }
            if seen.insert((it.kind, it.cmd.clone())) {
                out.push(wire_row_in(it, Some(section)));
            }
        }
    };

    // 1. Attention: blocked agent questions + available update
    let attention: Vec<Item> = state
        .items
        .iter()
        .filter(|it| it.kind == Kind::Msg || it.get("update") == "available")
        .cloned()
        .collect();
    push_group("Attention", attention);

    // 2. Running live agents
    let running: Vec<Item> = state
        .items
        .iter()
        .filter(|it| it.kind == Kind::Run)
        .take(4)
        .cloned()
        .collect();
    push_group("Running", running);

    // 3. Recent Sessions (top 4)
    let sessions: Vec<Item> = state
        .items
        .iter()
        .filter(|it| it.kind == Kind::Session && crate::archive::visible(it))
        .take(4)
        .cloned()
        .collect();
    push_group("Recent Sessions", sessions);

    // 4. Active Agents (top 4)
    let agents: Vec<Item> = state
        .items
        .iter()
        .filter(|it| it.kind == Kind::Agent)
        .take(4)
        .cloned()
        .collect();
    push_group("Agents", agents);

    // 5. Top Skills (top 4 — favorites & most-used first)
    let skills: Vec<Item> = state
        .items
        .iter()
        .filter(|it| it.kind == Kind::Skill && crate::archive::visible(it))
        .take(4)
        .cloned()
        .collect();
    push_group("Top Skills", skills);

    // 6. MCP Servers (top 3)
    let mcps: Vec<Item> = state
        .items
        .iter()
        .filter(|it| it.kind == Kind::Mcp)
        .take(3)
        .cloned()
        .collect();
    push_group("MCP Servers", mcps);

    if out.is_empty() {
        return state
            .home
            .iter()
            .take(limit)
            .cloned()
            .map(wire_row)
            .collect();
    }
    out
}

/// Curated grouped view for the dedicated `Agents` tab.
fn agents_tab_rows(state: &HotState, term: &str, limit: usize) -> Vec<WireRow> {
    let mut out: Vec<WireRow> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut push_group = |section: &str, items: Vec<Item>| {
        for it in items {
            if out.len() >= limit {
                break;
            }
            if seen.insert((it.kind, it.cmd.clone())) {
                out.push(wire_row_in(it, Some(section)));
            }
        }
    };
    let needle = term.trim().to_lowercase();
    let matches = |it: &Item| {
        if needle.is_empty() {
            return true;
        }
        format!("{} {} {} {}", it.title, it.subtitle, it.fields.join(" "), it.cmd)
            .to_lowercase()
            .contains(&needle)
    };

    push_group(
        "Attention",
        state
            .items
            .iter()
            .filter(|it| it.kind == Kind::Msg && matches(it))
            .cloned()
            .collect(),
    );
    push_group(
        "Running",
        state
            .items
            .iter()
            .filter(|it| it.kind == Kind::Run && matches(it))
            .cloned()
            .collect(),
    );
    push_group(
        "Installed Agents",
        state
            .items
            .iter()
            .filter(|it| it.kind == Kind::Agent && matches(it))
            .cloned()
            .collect(),
    );
    push_group(
        "Agent Configs",
        state
            .items
            .iter()
            .filter(|it| it.kind == Kind::Config && matches(it))
            .take(16)
            .cloned()
            .collect(),
    );
    out
}

/// Build the 4 glanceable Home Widgets (inspired by Raycast v2.16 Widgets)
/// directly from hot RAM state in microseconds.
fn home_widgets(state: &HotState) -> Value {
    let running: Vec<&Item> = state.items.iter().filter(|it| it.kind == Kind::Run).collect();
    let agents_count = state.items.iter().filter(|it| it.kind == Kind::Agent).count();
    let waiting = running.iter().filter(|it| it.get("state") == "waiting").count();
    let running_names: Vec<&str> = {
        let mut names = Vec::new();
        for r in &running {
            let a = r.get("agent");
            if !a.is_empty() && !names.contains(&a) {
                names.push(a);
            }
        }
        names
    };

    let (agent_val, agent_sub, agent_dot) = if waiting > 0 {
        (
            format!("{} Live · {} Waiting", running.len(), waiting),
            running_names.join(", "),
            "amber",
        )
    } else if !running.is_empty() {
        (
            format!("{} Running", running.len()),
            running_names.join(", "),
            "green",
        )
    } else {
        (
            format!("{agents_count} Agents"),
            "All quiet · ready".to_string(),
            "gray",
        )
    };

    let sessions: Vec<&Item> = state
        .items
        .iter()
        .filter(|it| it.kind == Kind::Session && crate::archive::visible(it))
        .collect();
    let session_sub = sessions
        .first()
        .map(|s| {
            let proj = Path::new(s.get("cwd"))
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(s.get("agent"));
            let age = s.fields.get(2).map(String::as_str).unwrap_or("");
            if age.is_empty() {
                proj.to_string()
            } else {
                format!("{proj} · {age}")
            }
        })
        .unwrap_or_else(|| "No recent sessions".to_string());

    let skills_count = state
        .items
        .iter()
        .filter(|it| it.kind == Kind::Skill && crate::archive::visible(it))
        .count();
    let mcp_count = state.items.iter().filter(|it| it.kind == Kind::Mcp).count();

    let clips: Vec<&Item> = state.items.iter().filter(|it| it.kind == Kind::Clip).collect();
    let (clip_val, clip_sub) = match clips.first() {
        Some(c) => {
            let preview = crate::width::dtrunc(&crate::width::flatten(&c.title), 26);
            let age = c.fields.last().cloned().unwrap_or_else(|| format!("{} saved", clips.len()));
            (preview, age)
        }
        None => ("Empty".to_string(), "Clipboard ready".to_string()),
    };

    json!([
        {
            "id": "agents",
            "tab": "agents",
            "title": "AGENTS",
            "value": agent_val,
            "sub": agent_sub,
            "dot": agent_dot,
            "icon": "cpu"
        },
        {
            "id": "sessions",
            "tab": "sessions",
            "title": "SESSIONS",
            "value": format!("{} Saved", sessions.len()),
            "sub": session_sub,
            "dot": "blue",
            "icon": "bubble.left.and.bubble.right"
        },
        {
            "id": "capabilities",
            "tab": "mcp",
            "title": "CAPABILITIES",
            "value": format!("{skills_count} Skills · {mcp_count} MCP"),
            "sub": "Cross-agent toolkit",
            "dot": "purple",
            "icon": "puzzlepiece.extension"
        },
        {
            "id": "clipboard",
            "tab": "clipboard",
            "title": "CLIPBOARD",
            "value": clip_val,
            "sub": clip_sub,
            "dot": "teal",
            "icon": "doc.on.clipboard"
        }
    ])
}

/// Answer a search query completely from RAM.
fn handle_query(state: &HotState, q: &str, tab: Option<&str>, limit: usize) -> Value {
    let started = Instant::now();
    let trimmed = q.trim();
    let scope_hit = crate::compute::scope_query(trimmed);
    let active_tab = tab.unwrap_or("home");
    let is_settings = scope_hit.is_some_and(|(s, _)| s == crate::compute::Scope::Settings);
    let is_clipboard = scope_hit.is_some_and(|(s, _)| s == crate::compute::Scope::Clipboard)
        || (scope_hit.is_none() && active_tab == "clipboard");

    let counts = json!({
        "running": state.items.iter().filter(|it| it.kind == Kind::Run).count(),
        "agents": state.items.iter().filter(|it| it.kind == Kind::Agent).count(),
        "skills": state.items.iter().filter(|it| it.kind == Kind::Skill && crate::archive::visible(it)).count(),
        "mcp": state.items.iter().filter(|it| it.kind == Kind::Mcp).count(),
        "sessions": state.items.iter().filter(|it| it.kind == Kind::Session && crate::archive::visible(it)).count(),
    });

    // Dedicated tab mode when no explicit scope prefix is typed:
    let wire: Vec<WireRow> = if scope_hit.is_none() && active_tab != "home" {
        match active_tab {
            "agents" => agents_tab_rows(state, trimmed, limit),
            "skills" => crate::compute::scoped_rows(crate::compute::Scope::Skills, trimmed, &state.items)
                .into_iter()
                .take(limit)
                .map(wire_row)
                .collect(),
            "mcp" => crate::compute::scoped_rows(crate::compute::Scope::Mcp, trimmed, &state.items)
                .into_iter()
                .take(limit)
                .map(wire_row)
                .collect(),
            "sessions" => crate::compute::scoped_rows(crate::compute::Scope::Sessions, trimmed, &state.items)
                .into_iter()
                .take(limit)
                .map(wire_row)
                .collect(),
            "files" => {
                if trimmed.is_empty() {
                    state
                        .items
                        .iter()
                        .filter(|it| matches!(it.kind, Kind::Dir | Kind::File))
                        .take(limit)
                        .cloned()
                        .map(wire_row)
                        .collect()
                } else if let Some(content_q) = trimmed.strip_prefix("in:") {
                    crate::compute::search_file_contents(content_q, limit)
                        .into_iter()
                        .map(wire_row)
                        .collect()
                } else {
                    state
                        .fileindex
                        .search(trimmed, None, limit, &state.frecency)
                        .into_iter()
                        .map(wire_row)
                        .collect()
                }
            }
            "clipboard" => crate::compute::scoped_rows(crate::compute::Scope::Clipboard, trimmed, &state.items)
                .into_iter()
                .take(limit)
                .map(wire_row)
                .collect(),
            _ => curated_home_rows(state, limit),
        }
    } else if trimmed.is_empty() {
        curated_home_rows(state, limit)
    } else {
        let mut rows: Vec<Item> = if let Some((scope, term)) = scope_hit {
            match scope {
                crate::compute::Scope::Files => {
                    if let Some(content_q) = term.strip_prefix("in:") {
                        crate::compute::search_file_contents(content_q, limit)
                    } else {
                        state
                            .fileindex
                            .search(term, None, limit, &state.frecency)
                    }
                }
                crate::compute::Scope::Content => {
                    crate::compute::search_file_contents(term, limit)
                }
                crate::compute::Scope::Directories => state.fileindex.search(
                    term,
                    Some(crate::compute::IndexedKind::Folder),
                    limit,
                    &state.frecency,
                ),
                _ => crate::compute::scoped_rows(scope, term, &state.items)
                    .into_iter()
                    .take(limit)
                    .collect(),
            }
        } else if crate::compute::is_special(trimmed) {
            let mut special_rows = crate::compute::dynamic_rows_with(trimmed, &state.items);
            if crate::compute::exact_scope_command(trimmed).is_some() {
                special_rows.extend(crate::compute::root_application_rows(trimmed, &state.apps));
                if trimmed.chars().count() >= 2 && !trimmed.starts_with("tag:") {
                    special_rows.extend(state.fileindex.search(
                        trimmed,
                        None,
                        crate::compute::ROOT_FILE_RESULT_LIMIT,
                        &state.frecency,
                    ));
                }
            }
            special_rows.extend(crate::compute::fallback_rows(trimmed));
            special_rows.into_iter().take(limit).collect()
        } else {
            let mut out = crate::compute::dynamic_rows_with(trimmed, &state.items);
            out.extend(match_root_in_memory(state, trimmed, limit));
            out.extend(crate::compute::root_application_rows(trimmed, &state.apps));
            if trimmed.chars().count() >= 2 && !trimmed.starts_with("tag:") {
                out.extend(state.fileindex.search(
                    trimmed,
                    None,
                    crate::compute::ROOT_FILE_RESULT_LIMIT,
                    &state.frecency,
                ));
            }
            out.extend(crate::compute::fallback_rows(trimmed));
            out.truncate(limit);
            out
        };

        // Deduplicate on (kind, cmd) while preserving order.
        let mut seen = std::collections::HashSet::with_capacity(rows.len());
        rows.retain(|it| seen.insert((it.kind, it.cmd.clone())));
        rows.into_iter().map(wire_row).collect()
    };

    let widgets = if trimmed.is_empty() && active_tab == "home" {
        home_widgets(state)
    } else {
        json!([])
    };
    let elapsed_us = started.elapsed().as_micros() as u64;
    json!({
        "ok": true,
        "q": q,
        "tab": active_tab,
        "hint": "",
        "is_settings": is_settings,
        "is_clipboard": is_clipboard,
        "counts": counts,
        "widgets": widgets,
        "elapsed_us": elapsed_us,
        "rows": wire,
    })
}

fn handle_actions(item: &Item) -> Value {
    let primary = crate::defaults::describe(item, crate::defaults::surface());
    let acts = crate::actions::actions_for(item, crate::defaults::surface());
    let wire: Vec<WireAction> = acts
        .into_iter()
        .map(|(id, label, sub)| {
            let destructive = id.starts_with("rm")
                || matches!(id, "killrun" | "session-trash" | "kill");
            WireAction {
                id: id.to_string(),
                label,
                sub,
                destructive,
            }
        })
        .collect();
    json!({
        "ok": true,
        "primary": primary,
        "actions": wire,
    })
}

/// Strip ANSI escape codes for native UI clients that render plain text.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for ch in chars.by_ref() {
                if ch.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

fn handle_preview(item: &Item, plain: bool) -> Value {
    let image = image_path_of(item);
    let raw = crate::preview::text(item);
    let text = if plain { strip_ansi(&raw) } else { raw };
    json!({
        "ok": true,
        "title": item.title,
        "image_path": image,
        "text": text,
    })
}

/// Execute an item's primary action, shortcut chord, or named action inside
/// the server process — returning a structured outcome for the thin client.
fn handle_exec(
    item: &Item,
    mode: &str,
    action_id: Option<&str>,
    state: &Arc<RwLock<HotState>>,
    gen_counter: &Arc<AtomicU64>,
) -> Value {
    match mode {
        "reveal" => {
            let Some((path, _)) = crate::ui::object_of(item) else {
                return json!({"ok": false, "error": "nothing to reveal"});
            };
            crate::frecency::bump(&item.cmd);
            return match crate::openwith::reveal_now(path) {
                Ok(()) => json!({"ok": true, "close": true}),
                Err(e) => json!({"ok": false, "error": e}),
            };
        }
        "terminal" => {
            let Some(dir) = crate::ui::terminal_directory(item) else {
                return json!({"ok": false, "error": "no directory for this row"});
            };
            crate::frecency::bump(&item.cmd);
            return match crate::global::open_directory(&dir) {
                Ok(()) => json!({"ok": true, "close": true}),
                Err(e) => json!({"ok": false, "error": e}),
            };
        }
        "copy_path" => {
            let Some(path) = crate::ui::path_to_copy(item) else {
                return json!({"ok": false, "error": "no path to copy"});
            };
            crate::frecency::bump(&item.cmd);
            crate::ui::copy(path);
            return json!({"ok": true, "close": true, "copied": path});
        }
        "setting_left" | "setting_right" => {
            if item.kind != Kind::Setting {
                return json!({"ok": false, "error": "not a setting"});
            }
            let dir = if mode == "setting_left" { "left" } else { "right" };
            let rc = crate::settings::adjust(item, dir);
            refresh_now(state, gen_counter);
            return json!({"ok": rc == 0, "close": false, "reload": true});
        }
        "action" => {
            let id = action_id.unwrap_or("");
            return exec_named_action(item, id, state, gen_counter);
        }
        _ => {}
    }

    // Primary Enter action
    if item.get("mode") == "complete-query" {
        let comp = item.get("completion");
        if !comp.is_empty() {
            return json!({"ok": true, "close": false, "complete_query": comp});
        }
    }

    use crate::defaults::{Default_, Verb};
    match crate::defaults::on_enter(item) {
        Default_::Insert => {
            crate::frecency::bump(&item.cmd);
            let text = handoff_text_of(item);
            crate::ui::copy(&text);
            json!({"ok": true, "close": true, "copied": text})
        }
        Default_::InsertText(what) => {
            crate::frecency::bump(&item.cmd);
            let text = crate::defaults::text_for(item, what);
            crate::ui::copy(&text);
            json!({"ok": true, "close": true, "copied": text})
        }
        Default_::Act(Verb::Open) => {
            let path = item.get("path");
            if path.is_empty() {
                return json!({"ok": false, "error": "missing path"});
            }
            crate::frecency::bump(&item.cmd);
            let is_dir = item.kind == Kind::Dir || item.get("index_kind") == "folder";
            let res = if is_dir {
                crate::openwith::open_finder_now(path)
            } else {
                crate::openwith::open_default_now(path)
            };
            match res {
                Ok(()) => json!({"ok": true, "close": true}),
                Err(e) => json!({"ok": false, "error": e}),
            }
        }
        Default_::Act(Verb::Launch) => {
            let path = item.get("path");
            crate::frecency::bump(&item.cmd);
            let target = if !path.is_empty() { path } else { &item.cmd };
            match crate::openwith::launch_now(target) {
                Ok(()) => json!({"ok": true, "close": true}),
                Err(e) => json!({"ok": false, "error": e}),
            }
        }
        Default_::Act(Verb::OpenUrl) => {
            let url = if !item.get("url").is_empty() {
                item.get("url")
            } else {
                &item.cmd
            };
            crate::frecency::bump(&item.cmd);
            match crate::openwith::open_now(url, None) {
                Ok(()) => json!({"ok": true, "close": true}),
                Err(e) => json!({"ok": false, "error": e}),
            }
        }
        Default_::Act(Verb::CopyResult) => {
            crate::frecency::bump(&item.cmd);
            if item.kind == Kind::Clip && matches!(item.get("clip_kind"), "image" | "files") {
                return match crate::clipd::restore(item) {
                    Ok(()) => json!({"ok": true, "close": true, "copied": item.get("clip_kind")}),
                    Err(e) => json!({"ok": false, "error": e}),
                };
            }
            let text = copy_payload_of(item);
            crate::ui::copy(&text);
            json!({"ok": true, "close": true, "copied": text})
        }
        Default_::Act(Verb::ResumeSession | Verb::RunInShell | Verb::CdThere) => {
            crate::frecency::bump(&item.cmd);
            let text = handoff_text_of(item);
            crate::ui::copy(&text);
            json!({"ok": true, "close": true, "copied": text})
        }
        Default_::Act(Verb::EditSetting) => {
            if item.kind == Kind::Setting {
                if !crate::settings::direction_is_interactive(item, "right") {
                    let rc = crate::settings::adjust(item, "right");
                    refresh_now(state, gen_counter);
                    return json!({"ok": rc == 0, "close": false, "reload": true});
                }
                let path = item.get("path");
                if !path.is_empty() && Path::new(path).exists() {
                    let _ = crate::openwith::open_default_now(path);
                    return json!({"ok": true, "close": true});
                }
            }
            json!({"ok": false, "error": "use ← / → or open in terminal (`prelude`) to edit interactively"})
        }
        Default_::Act(Verb::RunHere) => {
            if item.get("update") == "available" {
                crate::cache::spawn_self(&["update", "--apply"]);
                return json!({"ok": true, "close": true, "message": "updating Prelude in background…"});
            }
            let text = handoff_text_of(item);
            crate::ui::copy(&text);
            json!({"ok": true, "close": true, "copied": text})
        }
        Default_::Act(Verb::Answer) => {
            json!({"ok": true, "close": false, "message": "press ⌘K to answer “go ahead” or “no”"})
        }
        Default_::Act(Verb::Rewrite) => {
            let (source, cfg) = crate::rewrite::for_item(item);
            match crate::rewrite::rewrite(&source, &cfg) {
                Ok(out) => {
                    crate::ui::copy(&out.text);
                    if out.warnings.is_empty() {
                        json!({"ok": true, "close": true, "copied": out.text})
                    } else {
                        json!({
                            "ok": true,
                            "close": false,
                            "copied": out.text,
                            "message": format!("copied · check it: {}", out.warnings.join("; "))
                        })
                    }
                }
                Err(e) => json!({"ok": false, "error": e}),
            }
        }
        Default_::Act(Verb::Inspect) => {
            json!({"ok": true, "close": false, "message": "press ⌘P to inspect"})
        }
    }
}

fn copy_payload_of(it: &Item) -> String {
    match it.kind {
        Kind::Clip => {
            let full = it.get("full");
            if full.is_empty() { it.cmd.clone() } else { full.to_string() }
        }
        Kind::Skill => crate::defaults::text_for(it, crate::defaults::Text::SkillFile),
        Kind::Calc => it.title.clone(),
        _ => it.cmd.clone(),
    }
}

fn handoff_text_of(it: &Item) -> String {
    match it.kind {
        Kind::Skill => crate::defaults::text_for(it, crate::defaults::Text::SkillFile),
        Kind::Session => it.cmd.clone(),
        Kind::Clip => {
            let full = it.get("full");
            if full.is_empty() { it.cmd.clone() } else { full.to_string() }
        }
        _ => it.cmd.clone(),
    }
}

fn exec_named_action(
    item: &Item,
    id: &str,
    state: &Arc<RwLock<HotState>>,
    gen_counter: &Arc<AtomicU64>,
) -> Value {
    match id {
        "copy" | "insert" | "run" => {
            crate::frecency::bump(&item.cmd);
            let text = match id {
                "copy" => match item.kind {
                    Kind::Session => item.get("id").to_string(),
                    Kind::Port | Kind::Proc | Kind::Run => item.get("pid").to_string(),
                    Kind::Ssh => item.get("host").to_string(),
                    Kind::Container => item.get("name").to_string(),
                    Kind::Link => {
                        if !item.get("url").is_empty() { item.get("url").to_string() } else { item.cmd.clone() }
                    }
                    _ => copy_payload_of(item),
                },
                _ => handoff_text_of(item),
            };
            crate::ui::copy(&text);
            json!({"ok": true, "close": true, "copied": text})
        }
        "copyabs" => {
            let path = crate::ui::path_to_copy(item).unwrap_or(&item.cmd);
            crate::ui::copy(path);
            json!({"ok": true, "close": true, "copied": path})
        }
        "reveal-finder" => {
            if let Some((path, _)) = crate::ui::object_of(item) {
                match crate::openwith::reveal_now(path) {
                    Ok(()) => json!({"ok": true, "close": true}),
                    Err(e) => json!({"ok": false, "error": e}),
                }
            } else {
                json!({"ok": false, "error": "no file to reveal"})
            }
        }
        "open-terminal" => {
            if let Some(dir) = crate::ui::terminal_directory(item) {
                match crate::global::open_directory(&dir) {
                    Ok(()) => json!({"ok": true, "close": true}),
                    Err(e) => json!({"ok": false, "error": e}),
                }
            } else {
                json!({"ok": false, "error": "no directory"})
            }
        }
        "open" | "open-default" => {
            let path = if !item.get("path").is_empty() {
                item.get("path")
            } else if !item.get("file").is_empty() {
                item.get("file")
            } else {
                &item.cmd
            };
            match crate::openwith::open_default_now(path) {
                Ok(()) => json!({"ok": true, "close": true}),
                Err(e) => json!({"ok": false, "error": e}),
            }
        }
        "session-pin" | "session-unpin" => {
            let res = crate::sources::sessions::set_pinned(item.get("session_id"), id == "session-pin");
            refresh_now(state, gen_counter);
            match res {
                Ok(()) => json!({"ok": true, "close": false, "reload": true}),
                Err(e) => json!({"ok": false, "error": e}),
            }
        }
        "session-archive" | "session-unarchive" => {
            let res = crate::sources::sessions::set_archived(item.get("session_id"), id == "session-archive");
            refresh_now(state, gen_counter);
            match res {
                Ok(()) => json!({"ok": true, "close": false, "reload": true}),
                Err(e) => json!({"ok": false, "error": e}),
            }
        }
        "session-fork" => {
            if let Some(cmd) = crate::sources::sessions::fork_cmd(item.get("agent"), item.get("id")) {
                crate::ui::copy(&cmd);
                json!({"ok": true, "close": true, "copied": cmd})
            } else {
                json!({"ok": false, "error": "agent does not support fork"})
            }
        }
        "cdsession" => {
            let cwd = item.get("cwd");
            if cwd.is_empty() {
                return json!({"ok": false, "error": "no project directory"});
            }
            let cmd = format!("cd {}", crate::exec::shq(cwd));
            crate::ui::copy(&cmd);
            json!({"ok": true, "close": true, "copied": cmd})
        }
        "newsession" => {
            let cwd = item.get("cwd");
            let agent = item.get("agent");
            let cmd = if cwd.is_empty() {
                agent.to_string()
            } else {
                format!("cd {} && {agent}", crate::exec::shq(cwd))
            };
            crate::ui::copy(&cmd);
            json!({"ok": true, "close": true, "copied": cmd})
        }
        "msg:go" | "msg:no" => {
            let reply = if id == "msg:go" { "go ahead" } else { "no" };
            let rc = crate::bus::answer(item.get("id"), reply);
            refresh_now(state, gen_counter);
            json!({"ok": rc == 0, "close": false, "reload": true, "message": format!("answered “{reply}”")})
        }
        "fav-add" | "fav-remove" | "favorite" | "unfavorite" => {
            let add = matches!(id, "fav-add" | "favorite");
            let res = crate::favorites::set(item, add);
            refresh_now(state, gen_counter);
            match res {
                Ok(_) => json!({"ok": true, "close": false, "reload": true}),
                Err(e) => json!({"ok": false, "error": e}),
            }
        }
        "skill-archive" | "skill-unarchive" | "capability-archive" | "capability-unarchive" => {
            let arch = matches!(id, "skill-archive" | "capability-archive");
            let res = crate::archive::set(item, arch);
            refresh_now(state, gen_counter);
            match res {
                Ok(_) => json!({"ok": true, "close": false, "reload": true}),
                Err(e) => json!({"ok": false, "error": e}),
            }
        }
        "skillcmd" => {
            crate::frecency::bump(&item.cmd);
            crate::ui::copy(&item.cmd);
            json!({"ok": true, "close": true, "copied": item.cmd})
        }
        "skill-link-shared" => {
            match crate::sources::mcp::link_skill_to_shared(item.get("dir"), item.get("name")) {
                Ok(dest) => {
                    refresh_now(state, gen_counter);
                    json!({
                        "ok": true,
                        "close": false,
                        "reload": true,
                        "message": format!("shared at {}", crate::paths::tilde(&dest.to_string_lossy()))
                    })
                }
                Err(e) => json!({"ok": false, "error": e}),
            }
        }
        "open-copies" => {
            let copies = crate::sources::agents::copy_paths(item);
            for (_, dir) in &copies {
                let _ = crate::openwith::open_finder_now(dir);
            }
            json!({"ok": true, "close": true})
        }
        "mcp-copy-snippet" => {
            let snippet = crate::sources::mcp::portable_snippet(item);
            crate::ui::copy(&snippet);
            json!({"ok": true, "close": true, "copied": snippet})
        }
        "mcp-copy-name" => {
            let name = item.get("name");
            crate::ui::copy(name);
            json!({"ok": true, "close": true, "copied": name})
        }
        "color-hex" | "color-rgb" | "color-hsl" | "color-oklch" => {
            let key = match id {
                "color-hex" => "color_hex",
                "color-rgb" => "color_rgb",
                "color-hsl" => "color_hsl",
                _ => "color_oklch",
            };
            let val = item.get(key);
            crate::ui::copy(val);
            json!({"ok": true, "close": true, "copied": val})
        }
        "mcp-toggle" => {
            let enable = item.get("enabled") == "false";
            match crate::sources::mcp::toggle_codex_enabled(item.get("name"), enable) {
                Ok(msg) => {
                    refresh_now(state, gen_counter);
                    json!({"ok": true, "close": false, "reload": true, "message": msg})
                }
                Err(e) => json!({"ok": false, "error": e}),
            }
        }
        "agent-start-terminal" => {
            let agent = item.get("agent");
            if agent.is_empty() {
                return json!({"ok": false, "error": "missing agent name"});
            }
            crate::frecency::bump(&item.cmd);
            match crate::global::open_command_in_terminal(agent, None) {
                Ok(msg) => json!({"ok": true, "close": true, "message": msg}),
                Err(e) => json!({"ok": false, "error": e}),
            }
        }
        "agent-skills" => {
            let agent = item.get("agent");
            json!({"ok": true, "close": false, "complete_query": format!("skill:agent:{agent} ")})
        }
        "agent-mcps" => {
            let agent = item.get("agent");
            json!({"ok": true, "close": false, "complete_query": format!("mcp:agent:{agent} ")})
        }
        "agent-sessions" => {
            let agent = item.get("agent");
            json!({"ok": true, "close": false, "complete_query": format!("s:agent:{agent} ")})
        }
        "agent-runs" => {
            let agent = item.get("agent");
            json!({"ok": true, "close": false, "complete_query": format!("r:{agent} ")})
        }
        "set-panel-restart" => {
            match crate::global::restart_panel() {
                Ok(msg) => json!({"ok": true, "close": false, "message": msg}),
                Err(e) => json!({"ok": false, "error": e}),
            }
        }
        other if other.starts_with("resume:") => {
            let agent = &other["resume:".len()..];
            if let Some(s) = crate::sources::sessions::latest_for(agent) {
                crate::ui::copy(&s.cmd);
                json!({"ok": true, "close": true, "copied": s.cmd})
            } else {
                json!({"ok": false, "error": "no recent session"})
            }
        }
        other if other.starts_with("agentcfg:") => {
            let agent = &other["agentcfg:".len()..];
            if let Some(p) = crate::sources::agents::config_for(agent) {
                let _ = crate::openwith::open_default_now(&p);
                json!({"ok": true, "close": true})
            } else {
                json!({"ok": false, "error": "no settings file"})
            }
        }
        other if other.starts_with("run:") => {
            let agent = &other["run:".len()..];
            let cmd = format!("{agent} {}", item.cmd);
            crate::ui::copy(&cmd);
            json!({"ok": true, "close": true, "copied": cmd})
        }
        _ => {
            // Fallback: copy command text so no action ever dead-ends silently.
            let text = handoff_text_of(item);
            crate::ui::copy(&text);
            json!({"ok": true, "close": true, "copied": text})
        }
    }
}

fn refresh_now(state: &Arc<RwLock<HotState>>, gen_counter: &Arc<AtomicU64>) -> u64 {
    let prev = state
        .read()
        .ok()
        .map(|s| (s.fileindex_stamp, s.fileindex_bytes_len, Arc::clone(&s.fileindex)));
    let next_gen = gen_counter.fetch_add(1, Ordering::SeqCst) + 1;
    let fresh = HotState::build(prev, next_gen);
    if let Ok(mut guard) = state.write() {
        *guard = fresh;
    }
    next_gen
}

fn file_stamp(path: &Path) -> u64 {
    let Ok(meta) = path.metadata() else { return 0 };
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    modified.wrapping_mul(31).wrapping_add(meta.len())
}

fn watch_fingerprint() -> u64 {
    let data = crate::paths::data();
    let cache = crate::paths::cache();
    let config = crate::paths::config();
    let home = crate::paths::home();
    let watched = [
        data.join("clipboard.jsonl"),
        data.join("bus"),
        data.join("sessions.json"),
        data.join("capabilities.json"),
        data.join("favorites.txt"),
        data.join("aliases.txt"),
        data.join("frecency.tsv"),
        config.join("quicklinks.toml"),
        config.join("roots.txt"),
        config.join("settings.toml"),
        config.join("global.toml"),
        cache.join("fileindex.txt"),
        cache.join("sessions.json"),
        cache.join("fleet.json"),
        cache.join("ports.json"),
        cache.join("procs.json"),
        cache.join("dirs.json"),
        cache.join("update.json"),
        home.join(".claude.json"),
        home.join(".codex/config.toml"),
        home.join(".cursor/mcp.json"),
        home.join(".gemini/settings.json"),
        home.join(".gemini/antigravity/mcp_config.json"),
        home.join(".agents/skills"),
    ];
    let mut sum = 0u64;
    for (i, p) in watched.iter().enumerate() {
        sum = sum
            .wrapping_mul(31)
            .wrapping_add(file_stamp(p).wrapping_add(i as u64));
    }
    sum
}

fn handle_client(
    stream: UnixStream,
    state: Arc<RwLock<HotState>>,
    gen_counter: Arc<AtomicU64>,
    started: Instant,
    shutdown: Arc<AtomicBool>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(300)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let Ok(mut writer) = stream.try_clone() else { return };
    let reader = BufReader::new(stream);

    for line in reader.lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Request>(&line) {
            Err(e) => json!({"ok": false, "error": format!("bad request: {e}")}),
            Ok(req) => match req.op.as_str() {
                "ping" => {
                    let s = state.read().ok();
                    let (items, home, idx_bytes, generation) = s
                        .map(|g| (g.items.len(), g.home.len(), g.fileindex_bytes_len, g.generation))
                        .unwrap_or((0, 0, 0, 0));
                    json!({
                        "ok": true,
                        "version": env!("CARGO_PKG_VERSION"),
                        "pid": std::process::id(),
                        "uptime_ms": started.elapsed().as_millis() as u64,
                        "items": items,
                        "home": home,
                        "fileindex_bytes": idx_bytes,
                        "generation": generation,
                    })
                }
                "query" => {
                    let limit = req.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, 200);
                    match state.read() {
                        Ok(guard) => handle_query(&guard, &req.q, req.tab.as_deref(), limit),
                        Err(_) => json!({"ok": false, "error": "state unavailable"}),
                    }
                }
                "actions" => match req.item {
                    Some(ref item) => handle_actions(item),
                    None => json!({"ok": false, "error": "missing item"}),
                },
                "preview" => match req.item {
                    Some(ref item) => handle_preview(item, req.plain),
                    None => json!({"ok": false, "error": "missing item"}),
                },
                "exec" => match req.item {
                    Some(ref item) => handle_exec(
                        item,
                        req.mode.as_deref().unwrap_or("enter"),
                        req.action_id.as_deref(),
                        &state,
                        &gen_counter,
                    ),
                    None => json!({"ok": false, "error": "missing item"}),
                },
                "refresh" => {
                    let generation = refresh_now(&state, &gen_counter);
                    json!({"ok": true, "generation": generation})
                }
                "shutdown" => {
                    shutdown.store(true, Ordering::SeqCst);
                    let _ = writeln!(writer, "{}", json!({"ok": true, "stopping": true}));
                    let _ = writer.flush();
                    // Connect to self so accept() wakes immediately.
                    let _ = UnixStream::connect(socket_path());
                    break;
                }
                other => json!({"ok": false, "error": format!("unknown op: {other}")}),
            },
        };
        let Ok(encoded) = serde_json::to_string(&resp) else { break };
        if writer.write_all(encoded.as_bytes()).is_err()
            || writer.write_all(b"\n").is_err()
            || writer.flush().is_err()
        {
            break;
        }
    }
}

/// Run the foreground Prelude Server loop (`prelude server run`).
pub fn run() -> i32 {
    let Some(_lock) = crate::cache::try_lock(&lock_path(), Duration::ZERO) else {
        // Another server instance already holds the kernel lock.
        return 0;
    };
    crate::compute::ensure_fileindex();
    crate::clipd::ensure_running();

    let sock = socket_path();
    if let Some(dir) = sock.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::remove_file(&sock);

    let listener = match UnixListener::bind(&sock) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("prelude server: could not bind {}: {e}", sock.display());
            return 2;
        }
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600));
    }

    let _ = crate::cache::write_atomic(
        &version_path(),
        format!("{} {}\n", env!("CARGO_PKG_VERSION"), std::process::id()).as_bytes(),
    );

    let started = Instant::now();
    let gen_counter = Arc::new(AtomicU64::new(1));
    let initial = HotState::build(None, 1);
    let state = Arc::new(RwLock::new(initial));
    let shutdown = Arc::new(AtomicBool::new(false));

    // Background watcher keeps RAM state fresh whenever clipboard, sessions,
    // bus questions, roots, or slow caches change.
    {
        let state = Arc::clone(&state);
        let gen_counter = Arc::clone(&gen_counter);
        let shutdown = Arc::clone(&shutdown);
        std::thread::spawn(move || {
            let mut last_fp = watch_fingerprint();
            let mut last_refresh = Instant::now();
            while !shutdown.load(Ordering::Relaxed) {
                std::thread::sleep(WATCH_INTERVAL);
                if shutdown.load(Ordering::Relaxed) {
                    break;
                }
                let fp = watch_fingerprint();
                if fp != last_fp || last_refresh.elapsed() >= FORCE_REFRESH_AFTER {
                    crate::compute::ensure_fileindex();
                    refresh_now(&state, &gen_counter);
                    last_fp = watch_fingerprint();
                    last_refresh = Instant::now();
                }
            }
        });
    }

    for conn in listener.incoming() {
        if shutdown.load(Ordering::SeqCst) {
            break;
        }
        let Ok(stream) = conn else { continue };
        let state = Arc::clone(&state);
        let gen_counter = Arc::clone(&gen_counter);
        let shutdown = Arc::clone(&shutdown);
        std::thread::spawn(move || handle_client(stream, state, gen_counter, started, shutdown));
    }

    let _ = std::fs::remove_file(&sock);
    0
}

// ─── Thin Client Helpers ─────────────────────────────────────────────────

pub fn rpc(request: &Value) -> Option<Value> {
    let mut stream = UnixStream::connect(socket_path()).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(3))).ok()?;
    stream.set_write_timeout(Some(Duration::from_secs(2))).ok()?;
    let encoded = serde_json::to_string(request).ok()?;
    stream.write_all(encoded.as_bytes()).ok()?;
    stream.write_all(b"\n").ok()?;
    stream.flush().ok()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    serde_json::from_str(&line).ok()
}

pub fn ping() -> Option<Value> {
    let resp = rpc(&json!({"op": "ping"}))?;
    resp.get("ok").and_then(Value::as_bool).filter(|&ok| ok)?;
    Some(resp)
}

pub fn is_running() -> bool {
    ping().is_some()
}

/// Ensure the Prelude Server is up and running the current version.
pub fn ensure_running() -> Result<Value, String> {
    if let Some(info) = ping() {
        let running_ver = info.get("version").and_then(Value::as_str).unwrap_or("");
        if running_ver == env!("CARGO_PKG_VERSION") {
            return Ok(info);
        }
        let _ = rpc(&json!({"op": "shutdown"}));
        std::thread::sleep(Duration::from_millis(80));
    }
    crate::cache::spawn_self(&["server", "run"]);
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Some(info) = ping() {
            return Ok(info);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Err("prelude server did not start within 3 seconds".into())
}

pub fn stop() -> Result<(), String> {
    if !is_running() {
        return Ok(());
    }
    let _ = rpc(&json!({"op": "shutdown"}));
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if !is_running() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Err("prelude server did not stop cleanly".into())
}

/// CLI entrypoint for `prelude server [start|stop|restart|status|run]`.
pub fn dispatch(args: &[&str]) -> i32 {
    match args {
        ["run"] => run(),
        ["start"] => match ensure_running() {
            Ok(info) => {
                println!(
                    "prelude server running (pid {}, {} items, {} KB file index)",
                    info["pid"].as_u64().unwrap_or(0),
                    info["items"].as_u64().unwrap_or(0),
                    info["fileindex_bytes"].as_u64().unwrap_or(0) / 1024,
                );
                0
            }
            Err(e) => {
                eprintln!("prelude server: {e}");
                1
            }
        },
        ["stop"] => match stop() {
            Ok(()) => {
                println!("prelude server stopped");
                0
            }
            Err(e) => {
                eprintln!("prelude server: {e}");
                1
            }
        },
        ["restart"] => {
            let _ = stop();
            dispatch(&["start"])
        }
        [] | ["status"] | ["status", "--json"] => {
            let want_json = args.contains(&"--json");
            match ping() {
                Some(info) => {
                    if want_json {
                        println!("{}", serde_json::to_string_pretty(&info).unwrap_or_default());
                    } else {
                        println!(
                            "prelude server: running  pid={}  version={}  items={}  index={}KB  uptime={}ms",
                            info["pid"].as_u64().unwrap_or(0),
                            info["version"].as_str().unwrap_or(""),
                            info["items"].as_u64().unwrap_or(0),
                            info["fileindex_bytes"].as_u64().unwrap_or(0) / 1024,
                            info["uptime_ms"].as_u64().unwrap_or(0),
                        );
                    }
                    0
                }
                None => {
                    if want_json {
                        println!("{}", json!({"ok": false, "running": false}));
                    } else {
                        println!("prelude server: stopped (run `prelude server start`)");
                    }
                    1
                }
            }
        }
        _ => {
            eprintln!("usage: prelude server [start|stop|restart|status|run]");
            2
        }
    }
}

/// CLI entrypoint for `prelude query <text> [--json] [--limit=N]`.
pub fn cli_query(args: &[&str]) -> i32 {
    let mut json_out = false;
    let mut limit = 25usize;
    let mut parts = Vec::new();
    for &arg in args {
        if arg == "--json" {
            json_out = true;
        } else if let Some(v) = arg.strip_prefix("--limit=") {
            if let Ok(n) = v.parse() {
                limit = n;
            }
        } else {
            parts.push(arg);
        }
    }
    let q = parts.join(" ");
    if ensure_running().is_err() {
        eprintln!("prelude: could not connect to prelude server");
        return 1;
    }
    let Some(resp) = rpc(&json!({"op": "query", "q": q, "limit": limit})) else {
        eprintln!("prelude: query failed");
        return 1;
    };
    if json_out {
        println!("{}", serde_json::to_string_pretty(&resp).unwrap_or_default());
        return 0;
    }
    let us = resp["elapsed_us"].as_u64().unwrap_or(0);
    if let Some(rows) = resp["rows"].as_array() {
        for r in rows {
            println!(
                "{:<10}  {:<32}  {}",
                r["badge"].as_str().unwrap_or(""),
                crate::width::dtrunc(r["title"].as_str().unwrap_or(""), 32),
                crate::width::dtrunc(r["detail"].as_str().unwrap_or(""), 64),
            );
        }
    }
    eprintln!("({:.2}ms via prelude server)", us as f64 / 1000.0);
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_ansi_removes_csi_sequences_cleanly() {
        assert_eq!(strip_ansi("\x1b[36mhello\x1b[0m world"), "hello world");
        assert_eq!(strip_ansi("plain text"), "plain text");
    }

    #[test]
    fn wire_row_exposes_primary_action_and_shortcuts() {
        let item = Item::new("/deploy", Kind::Skill)
            .title("deploy")
            .fields(["claude", "used 2×", "ship safely"])
            .put("name", "deploy")
            .put("file", "/tmp/deploy/SKILL.md");
        let row = wire_row(item);
        assert_eq!(row.title, "deploy");
        assert_eq!(row.badge, "skill");
        assert!(row.can_reveal);
        assert!(row.can_terminal);
        assert!(row.can_copy_path);
        assert!(row.detail.contains("ship safely"));
        assert!(!row.is_path);
        assert_eq!(row.meta, "claude · 2×");

        let unused = Item::new("/rex", Kind::Skill)
            .title("rex")
            .fields(["shared, claude", "never used", "Manage Rex sessions cleanly"])
            .put("name", "rex")
            .put("agent", "shared, claude")
            .put("desc", "Manage Rex sessions cleanly");
        let unused_row = wire_row(unused);
        assert_eq!(unused_row.detail, "Manage Rex sessions cleanly");
        assert_eq!(unused_row.meta, "shared");
        assert!(!unused_row.detail.contains("never used"));
        assert!(!unused_row.meta.contains("never used"));
    }
}
