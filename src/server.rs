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

fn row_detail(item: &Item) -> String {
    let filesystem = matches!(item.kind, Kind::File | Kind::Find | Kind::Dir)
        && !item.get("path").is_empty()
        && !item.is_quicklink();
    if filesystem {
        let parent = Path::new(item.get("path"))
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
        if tags.is_empty() {
            parent
        } else {
            format!("{parent} · {}", tags.join(" "))
        }
    } else if item.kind == Kind::Setting {
        item.fields.get(1).cloned().unwrap_or_default()
    } else if item.fields.is_empty() {
        item.subtitle.clone()
    } else {
        item.fields
            .iter()
            .map(|f| crate::width::flatten(f))
            .filter(|f| !f.is_empty())
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

fn wire_row(item: Item) -> WireRow {
    let (ansi, label) = item.style();
    let filesystem = matches!(item.kind, Kind::File | Kind::Find | Kind::Dir)
        && !item.get("path").is_empty()
        && !item.is_quicklink();
    let title = if filesystem {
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
    let detail = row_detail(&item);
    let kind = format!("{:?}", item.kind).to_ascii_lowercase();

    WireRow {
        title,
        kind,
        badge: label.to_string(),
        color: color_name(ansi).to_string(),
        detail,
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

/// Answer a search query completely from RAM.
fn handle_query(state: &HotState, q: &str, limit: usize) -> Value {
    let started = Instant::now();
    let trimmed = q.trim();
    let scope_hit = crate::compute::scope_query(trimmed);
    let is_settings = scope_hit.is_some_and(|(s, _)| s == crate::compute::Scope::Settings);
    let is_clipboard = scope_hit.is_some_and(|(s, _)| s == crate::compute::Scope::Clipboard);
    let hint = if trimmed.is_empty() {
        crate::ui::hints()
    } else {
        ""
    };

    let mut rows: Vec<Item> = if trimmed.is_empty() {
        state.home.iter().take(limit).cloned().collect()
    } else if let Some((scope, term)) = scope_hit {
        match scope {
            crate::compute::Scope::Files => state
                .fileindex
                .search(term, None, limit, &state.frecency),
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

    let wire: Vec<WireRow> = rows.into_iter().map(wire_row).collect();
    let elapsed_us = started.elapsed().as_micros() as u64;
    json!({
        "ok": true,
        "q": q,
        "hint": hint,
        "is_settings": is_settings,
        "is_clipboard": is_clipboard,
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
        "fav-add" | "fav-remove" => {
            let res = crate::favorites::set(item, id == "fav-add");
            refresh_now(state, gen_counter);
            match res {
                Ok(_) => json!({"ok": true, "close": false, "reload": true}),
                Err(e) => json!({"ok": false, "error": e}),
            }
        }
        "skill-archive" | "skill-unarchive" => {
            let res = crate::archive::set(item, id == "skill-archive");
            refresh_now(state, gen_counter);
            match res {
                Ok(_) => json!({"ok": true, "close": false, "reload": true}),
                Err(e) => json!({"ok": false, "error": e}),
            }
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
                        Ok(guard) => handle_query(&guard, &req.q, limit),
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
    }
}
