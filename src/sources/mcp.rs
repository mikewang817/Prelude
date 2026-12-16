//! First-class MCP server discovery and management across every Agent CLI.
//!
//! Reads local agent config files directly (~0.3ms, zero subprocesses, zero
//! network) and NEVER reads or retains credential values — only server names,
//! transport type (`stdio` / `http`), command/host summary, env var *names*,
//! enabled state, and owning config paths.

use crate::item::{Item, Kind};
use crate::paths;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
struct McpCopy {
    agent: String,
    config_path: String,
    scope: String,
    transport: String,
    target: String,
    enabled: bool,
    env_keys: Vec<String>,
}

/// Discover every configured MCP server across all installed Agent CLIs.
pub fn servers() -> Vec<Item> {
    let mut found: Vec<(String, McpCopy)> = Vec::new();
    let h = paths::home();

    // 1. Claude Code: ~/.claude.json (global + per-project) and ~/.claude/settings.json
    scan_claude_json(&h.join(".claude.json"), &mut found);
    scan_json_mcp_file(&h.join(".claude/settings.json"), "claude", "global", &mut found);

    // 2. Codex: ~/.codex/config.toml ([mcp_servers.<name>])
    scan_codex_toml(&h.join(".codex/config.toml"), &mut found);

    // 3. Cursor, Gemini, Antigravity, OpenCode, Kimi, Copilot
    scan_json_mcp_file(&h.join(".cursor/mcp.json"), "cursor", "global", &mut found);
    scan_json_mcp_file(&h.join(".gemini/settings.json"), "gemini", "global", &mut found);
    scan_json_mcp_file(
        &h.join(".gemini/antigravity/mcp_config.json"),
        "antigravity",
        "global",
        &mut found,
    );
    scan_json_mcp_file(&h.join(".kimi-code/mcp.json"), "kimi", "global", &mut found);
    scan_json_mcp_file(&h.join(".copilot/mcp-config.json"), "copilot", "global", &mut found);
    scan_opencode_json(&h.join(".config/opencode/opencode.json"), &mut found);
    scan_opencode_json(&h.join(".config/opencode/opencode.jsonc"), &mut found);

    // 4. Current project `.mcp.json`
    if let Some(root) = super::project::root() {
        let proj = root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("project")
            .to_string();
        scan_json_mcp_file(&root.join(".mcp.json"), "project", &proj, &mut found);
    }

    // Merge identical server names across agents so one clean row represents
    // the server while preserving all owning agents & config files in `data`.
    let mut merged: BTreeMap<String, Vec<McpCopy>> = BTreeMap::new();
    for (name, copy) in found {
        merged.entry(name).or_default().push(copy);
    }

    merged
        .into_iter()
        .map(|(name, copies)| {
            let mut agents: Vec<String> = Vec::new();
            for c in &copies {
                if !agents.contains(&c.agent) {
                    agents.push(c.agent.clone());
                }
            }
            let first = &copies[0];
            let any_enabled = copies.iter().any(|c| c.enabled);
            let status = if any_enabled {
                first.transport.clone()
            } else {
                format!("{} · disabled", first.transport)
            };
            let scope_note = if first.scope != "global" {
                format!("{} ({})", agents.join(", "), first.scope)
            } else {
                agents.join(", ")
            };
            let env_keys: Vec<String> = {
                let mut keys = Vec::new();
                for c in &copies {
                    for k in &c.env_keys {
                        if !keys.contains(k) {
                            keys.push(k.clone());
                        }
                    }
                }
                keys
            };
            let copies_json: Vec<serde_json::Value> = copies
                .iter()
                .map(|c| {
                    serde_json::json!({
                        "agent": c.agent,
                        "config": c.config_path,
                        "scope": c.scope,
                        "transport": c.transport,
                        "target": c.target,
                        "enabled": c.enabled,
                    })
                })
                .collect();

            Item::new(format!("mcp:{name}"), Kind::Mcp)
                .title(&name)
                .fields([scope_note, status, first.target.clone()])
                .put("name", &name)
                .put("agent", agents.join(", "))
                .put("transport", &first.transport)
                .put("target", &first.target)
                .put("scope", &first.scope)
                .put("enabled", any_enabled.to_string())
                .put("path", &first.config_path)
                .put("env_keys", env_keys.join(", "))
                .put(
                    "copies",
                    serde_json::to_string(&copies_json).unwrap_or_default(),
                )
        })
        .collect()
}

fn scan_claude_json(path: &Path, out: &mut Vec<(String, McpCopy)>) {
    let Some(bytes) = paths::read_bounded(path, 512 * 1024) else { return };
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) else { return };
    let cfg = path.to_string_lossy().into_owned();
    if let Some(servers) = val.get("mcpServers").and_then(|v| v.as_object()) {
        collect_json_servers(servers, "claude", "global", &cfg, out);
    }
    if let Some(projects) = val.get("projects").and_then(|v| v.as_object()) {
        for (proj_path, proj_val) in projects {
            if let Some(servers) = proj_val.get("mcpServers").and_then(|v| v.as_object()) {
                let proj_name = Path::new(proj_path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(proj_path);
                collect_json_servers(servers, "claude", proj_name, &cfg, out);
            }
        }
    }
}

fn scan_json_mcp_file(path: &Path, agent: &str, scope: &str, out: &mut Vec<(String, McpCopy)>) {
    let Some(bytes) = paths::read_bounded(path, 256 * 1024) else { return };
    if bytes.is_empty() {
        return;
    }
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) else { return };
    let cfg = path.to_string_lossy().into_owned();
    let servers = val
        .get("mcpServers")
        .or_else(|| val.get("mcp_servers"))
        .and_then(|v| v.as_object());
    if let Some(servers) = servers {
        collect_json_servers(servers, agent, scope, &cfg, out);
    }
}

fn scan_opencode_json(path: &Path, out: &mut Vec<(String, McpCopy)>) {
    let Some(bytes) = paths::read_bounded(path, 256 * 1024) else { return };
    if bytes.is_empty() {
        return;
    }
    let raw = String::from_utf8_lossy(&bytes);
    // Strip single-line `//` comments for `.jsonc`.
    let cleaned: String = raw
        .lines()
        .map(|line| {
            if line.trim_start().starts_with("//") {
                ""
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&cleaned) else { return };
    let cfg = path.to_string_lossy().into_owned();
    if let Some(servers) = val.get("mcp").and_then(|v| v.as_object()) {
        collect_json_servers(servers, "opencode", "global", &cfg, out);
    }
}

fn collect_json_servers(
    servers: &serde_json::Map<String, serde_json::Value>,
    agent: &str,
    scope: &str,
    cfg: &str,
    out: &mut Vec<(String, McpCopy)>,
) {
    for (name, def) in servers {
        let Some(obj) = def.as_object() else { continue };
        let disabled = obj.get("disabled").and_then(|v| v.as_bool()).unwrap_or(false)
            || obj.get("enabled").and_then(|v| v.as_bool()) == Some(false);
        let url = obj
            .get("url")
            .or_else(|| obj.get("serverUrl"))
            .or_else(|| obj.get("httpUrl"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let (transport, target) = if !url.is_empty() {
            ("http".to_string(), sanitize_url(url))
        } else {
            let cmd = obj.get("command").and_then(|v| v.as_str()).unwrap_or("");
            let args: Vec<String> = obj
                .get("args")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str())
                        .filter(|s| !crate::secrets::looks_secret(s))
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            ("stdio".to_string(), summarize_command(cmd, &args))
        };
        let env_keys: Vec<String> = obj
            .get("env")
            .and_then(|v| v.as_object())
            .map(|env| env.keys().cloned().collect())
            .unwrap_or_default();

        out.push((
            name.clone(),
            McpCopy {
                agent: agent.to_string(),
                config_path: cfg.to_string(),
                scope: scope.to_string(),
                transport,
                target,
                enabled: !disabled,
                env_keys,
            },
        ));
    }
}

/// Parse `[mcp_servers.<name>]` and `[mcp_servers.<name>.env]` sections from
/// `~/.codex/config.toml` without ever retaining env values.
fn scan_codex_toml(path: &Path, out: &mut Vec<(String, McpCopy)>) {
    let Some(bytes) = paths::read_bounded(path, 256 * 1024) else { return };
    let text = String::from_utf8_lossy(&bytes);
    let cfg = path.to_string_lossy().into_owned();

    #[derive(Default)]
    struct CodexEntry {
        command: String,
        args: Vec<String>,
        url: String,
        enabled: Option<bool>,
        env_keys: Vec<String>,
    }

    let mut entries: BTreeMap<String, CodexEntry> = BTreeMap::new();
    let mut current: Option<(String, bool)> = None; // (name, is_env_subtable)

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(header) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            let header = header.trim();
            if let Some(rest) = header.strip_prefix("mcp_servers.") {
                if let Some(name) = rest.strip_suffix(".env") {
                    let clean = name.trim_matches(['"', '\'']).to_string();
                    entries.entry(clean.clone()).or_default();
                    current = Some((clean, true));
                } else if !rest.contains('.') || rest.starts_with('"') {
                    let clean = rest.trim_matches(['"', '\'']).to_string();
                    entries.entry(clean.clone()).or_default();
                    current = Some((clean, false));
                } else {
                    current = None;
                }
            } else {
                current = None;
            }
            continue;
        }
        let Some((ref name, is_env)) = current else { continue };
        let Some((k, v)) = line.split_once('=') else { continue };
        let key = k.trim().trim_matches(['"', '\'']);
        let val = v.trim();
        let entry = entries.entry(name.clone()).or_default();
        if is_env {
            if !key.is_empty() {
                entry.env_keys.push(key.to_string());
            }
            continue;
        }
        match key {
            "command" => entry.command = val.trim_matches(['"', '\'']).to_string(),
            "url" => entry.url = val.trim_matches(['"', '\'']).to_string(),
            "enabled" => entry.enabled = Some(val != "false"),
            "args" => {
                if let Ok(parsed) = serde_json::from_str::<Vec<String>>(val) {
                    entry.args = parsed
                        .into_iter()
                        .filter(|s| !crate::secrets::looks_secret(s))
                        .collect();
                }
            }
            _ => {}
        }
    }

    for (name, entry) in entries {
        let (transport, target) = if !entry.url.is_empty() {
            ("http".to_string(), sanitize_url(&entry.url))
        } else {
            ("stdio".to_string(), summarize_command(&entry.command, &entry.args))
        };
        out.push((
            name,
            McpCopy {
                agent: "codex".to_string(),
                config_path: cfg.clone(),
                scope: "global".to_string(),
                transport,
                target,
                enabled: entry.enabled.unwrap_or(true),
                env_keys: entry.env_keys,
            },
        ));
    }
}

fn sanitize_url(raw: &str) -> String {
    // Drop query strings / credentials so tokens in URLs never surface.
    let without_query = raw.split('?').next().unwrap_or(raw);
    if let Some((scheme, rest)) = without_query.split_once("://") {
        let clean_rest = rest.rsplit('@').next().unwrap_or(rest);
        format!("{scheme}://{clean_rest}")
    } else {
        without_query.to_string()
    }
}

fn summarize_command(cmd: &str, args: &[String]) -> String {
    let base = Path::new(cmd)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(cmd);
    if base.is_empty() {
        return String::new();
    }
    if args.is_empty() {
        base.to_string()
    } else {
        let preview: Vec<&str> = args.iter().take(3).map(String::as_str).collect();
        format!("{base} {}", preview.join(" "))
    }
}

/// Produce a clean, redacted JSON snippet for copying or adding to another
/// agent's `mcpServers` config.
pub fn portable_snippet(item: &Item) -> String {
    let name = item.get("name");
    let transport = item.get("transport");
    let target = item.get("target");
    let env_keys: Vec<&str> = item
        .get("env_keys")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let mut def = serde_json::Map::new();
    if transport == "http" {
        def.insert("url".into(), serde_json::Value::String(target.to_string()));
    } else {
        let mut parts = target.split_whitespace();
        let cmd = parts.next().unwrap_or("");
        let args: Vec<serde_json::Value> = parts
            .map(|a| serde_json::Value::String(a.to_string()))
            .collect();
        def.insert("command".into(), serde_json::Value::String(cmd.to_string()));
        if !args.is_empty() {
            def.insert("args".into(), serde_json::Value::Array(args));
        }
    }
    if !env_keys.is_empty() {
        let mut env = serde_json::Map::new();
        for k in env_keys {
            env.insert(k.into(), serde_json::Value::String(format!("${{{k}}}")));
        }
        def.insert("env".into(), serde_json::Value::Object(env));
    }
    let mut wrapper = serde_json::Map::new();
    wrapper.insert(name.to_string(), serde_json::Value::Object(def));
    serde_json::to_string_pretty(&wrapper).unwrap_or_default()
}

/// Toggle `enabled = true/false` for a Codex MCP server inside `~/.codex/config.toml`.
pub fn toggle_codex_enabled(name: &str, enable: bool) -> Result<String, String> {
    let path = paths::home().join(".codex/config.toml");
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("could not read {}: {e}", path.display()))?;
    let header_plain = format!("[mcp_servers.{name}]");
    let header_quoted = format!("[mcp_servers.\"{name}\"]");

    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let Some(start) = lines.iter().position(|l| {
        let t = l.trim();
        t == header_plain || t == header_quoted
    }) else {
        return Err(format!("could not find {header_plain} in {}", path.display()));
    };
    let end = lines[start + 1..]
        .iter()
        .position(|l| l.trim().starts_with('['))
        .map(|i| start + 1 + i)
        .unwrap_or(lines.len());

    let new_line = format!("enabled = {}", if enable { "true" } else { "false" });
    if let Some(rel) = lines[start + 1..end]
        .iter()
        .position(|l| l.trim_start().starts_with("enabled"))
    {
        lines[start + 1 + rel] = new_line;
    } else {
        lines.insert(start + 1, new_line);
    }

    let mut out = lines.join("\n");
    out.push('\n');
    crate::cache::write_state(&path, out.as_bytes()).map_err(|e| e.to_string())?;
    Ok(format!(
        "{name} {} in ~/.codex/config.toml",
        if enable { "enabled" } else { "disabled" }
    ))
}

/// Link an agent-specific skill into `~/.agents/skills/<name>` so every Agent
/// CLI discovers it natively without duplicating files.
pub fn link_skill_to_shared(skill_dir: &str, skill_name: &str) -> Result<PathBuf, String> {
    let src = Path::new(skill_dir);
    if !crate::sources::agents::is_skill_dir(src) {
        return Err("source is not a valid skill directory".into());
    }
    let shared_root = paths::home().join(".agents/skills");
    std::fs::create_dir_all(&shared_root)
        .map_err(|e| format!("could not create {}: {e}", shared_root.display()))?;
    let dest = shared_root.join(skill_name);
    if dest.exists() || std::fs::symlink_metadata(&dest).is_ok() {
        return Err(format!("{} already exists in ~/.agents/skills", skill_name));
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(src, &dest)
        .map_err(|e| format!("could not link skill to shared hub: {e}"))?;
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_toml_parser_extracts_mcp_servers_without_secret_values() {
        let dir = std::env::temp_dir().join(format!("prelude-mcp-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("config.toml");
        std::fs::write(
            &file,
            r#"
[mcp_servers.node_repl]
command = "npx"
args = ["-y", "node-repl-mcp"]
enabled = true

[mcp_servers.node_repl.env]
API_KEY = "sk-super-secret-value-1234567890"
"#,
        )
        .unwrap();
        let mut out = Vec::new();
        scan_codex_toml(&file, &mut out);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, "node_repl");
        assert_eq!(out[0].1.transport, "stdio");
        assert_eq!(out[0].1.target, "npx -y node-repl-mcp");
        assert_eq!(out[0].1.env_keys, vec!["API_KEY"]);
    }
}
