//! Prelude MCP Server & MCP CLI (`prelude mcp serve|list|install|import`).
//!
//! Inspired by Raycast MCP (v2.13) and Import MCP Servers (v2.17): lets any
//! MCP-compatible agent (Claude Code, Codex, Cursor, Gemini, Antigravity,
//! OpenCode) query Prelude's hot local index, agents, skills, sessions,
//! clipboard history, and local stats over standard JSON-RPC 2.0 stdio —
//! completely local, zero cloud, zero secrets leaked.

use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::path::Path;

const PROTOCOL_VERSION: &str = "2024-11-05";

pub fn dispatch(args: &[&str]) -> i32 {
    match args {
        ["serve"] => serve_stdio(),
        [] | ["list"] | ["ls"] => cli_list(false),
        ["list", "--json"] | ["ls", "--json"] | ["--json"] => cli_list(true),
        ["install", target] => match install_into_agent(target) {
            Ok(msg) => {
                println!("{msg}");
                0
            }
            Err(e) => {
                eprintln!("prelude mcp: {e}");
                2
            }
        },
        ["import", src, "--to", target] | ["import", "--to", target, src] => {
            match import_mcp_json(Path::new(src), target) {
                Ok(msg) => {
                    println!("{msg}");
                    0
                }
                Err(e) => {
                    eprintln!("prelude mcp: {e}");
                    2
                }
            }
        }
        _ => {
            eprintln!("usage: prelude mcp [serve | list [--json] | install <claude|codex|cursor|gemini> | import <file.json> --to <claude|codex|cursor>]");
            2
        }
    }
}

fn cli_list(as_json: bool) -> i32 {
    let servers = crate::sources::mcp::servers();
    if as_json {
        println!("{}", serde_json::to_string_pretty(&servers).unwrap_or_default());
        return 0;
    }
    if servers.is_empty() {
        println!("no MCP servers found across Claude, Codex, Cursor, Gemini, Antigravity, Kimi, Copilot, or OpenCode");
        return 0;
    }
    for s in &servers {
        let status = if s.get("enabled") == "false" { "disabled" } else { s.get("transport") };
        println!(
            "  {:<24}  {:<18}  {:<10}  {}",
            crate::width::dtrunc(&s.title, 24),
            crate::width::dtrunc(s.get("agent"), 18),
            status,
            crate::width::dtrunc(s.get("target"), 56),
        );
    }
    0
}

/// Register `prelude mcp serve` into the target agent's native config file.
pub fn install_into_agent(target: &str) -> Result<String, String> {
    let bin = std::env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "prelude".to_string());
    let home = crate::paths::home();
    match target.to_ascii_lowercase().as_str() {
        "claude" => {
            let path = home.join(".claude.json");
            upsert_json_mcp_server(&path, "prelude", json!({"command": bin, "args": ["mcp", "serve"]}))?;
            Ok(format!("registered `prelude` MCP server in {}", crate::paths::tilde(&path.to_string_lossy())))
        }
        "cursor" => {
            let path = home.join(".cursor/mcp.json");
            upsert_json_mcp_server(&path, "prelude", json!({"command": bin, "args": ["mcp", "serve"]}))?;
            Ok(format!("registered `prelude` MCP server in {}", crate::paths::tilde(&path.to_string_lossy())))
        }
        "gemini" => {
            let path = home.join(".gemini/settings.json");
            upsert_json_mcp_server(&path, "prelude", json!({"command": bin, "args": ["mcp", "serve"]}))?;
            Ok(format!("registered `prelude` MCP server in {}", crate::paths::tilde(&path.to_string_lossy())))
        }
        "codex" => {
            let path = home.join(".codex/config.toml");
            upsert_codex_mcp_server(&path, "prelude", &bin, &["mcp", "serve"])?;
            Ok(format!("registered `prelude` MCP server in {}", crate::paths::tilde(&path.to_string_lossy())))
        }
        other => Err(format!("unknown agent `{other}` — supported: claude, codex, cursor, gemini")),
    }
}

/// Import MCP server entries from an existing JSON config (Claude Desktop, Cursor,
/// `.mcp.json`) into another agent's config file without overwriting existing entries.
pub fn import_mcp_json(src: &Path, target: &str) -> Result<String, String> {
    let raw = std::fs::read_to_string(src)
        .map_err(|e| format!("could not read {}: {e}", src.display()))?;
    let parsed: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("invalid JSON in {}: {e}", src.display()))?;
    let servers = parsed
        .get("mcpServers")
        .or_else(|| parsed.get("mcp_servers"))
        .or_else(|| parsed.as_object().map(|_| &parsed))
        .and_then(Value::as_object)
        .ok_or_else(|| "no `mcpServers` object found in source JSON".to_string())?;

    let home = crate::paths::home();
    let mut imported = Vec::new();
    match target.to_ascii_lowercase().as_str() {
        "claude" | "cursor" | "gemini" => {
            let dest = match target.to_ascii_lowercase().as_str() {
                "claude" => home.join(".claude.json"),
                "cursor" => home.join(".cursor/mcp.json"),
                _ => home.join(".gemini/settings.json"),
            };
            for (name, def) in servers {
                if !def.is_object() {
                    continue;
                }
                upsert_json_mcp_server(&dest, name, def.clone())?;
                imported.push(name.clone());
            }
            Ok(format!(
                "imported {} MCP server(s) into {}: {}",
                imported.len(),
                crate::paths::tilde(&dest.to_string_lossy()),
                imported.join(", ")
            ))
        }
        "codex" => {
            let dest = home.join(".codex/config.toml");
            for (name, def) in servers {
                let Some(obj) = def.as_object() else { continue };
                let Some(cmd) = obj.get("command").and_then(Value::as_str) else { continue };
                let args: Vec<String> = obj
                    .get("args")
                    .and_then(Value::as_array)
                    .map(|arr| arr.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                    .unwrap_or_default();
                let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
                upsert_codex_mcp_server(&dest, name, cmd, &arg_refs)?;
                imported.push(name.clone());
            }
            Ok(format!(
                "imported {} stdio MCP server(s) into {}: {}",
                imported.len(),
                crate::paths::tilde(&dest.to_string_lossy()),
                imported.join(", ")
            ))
        }
        other => Err(format!("unknown target `{other}` — supported: claude, codex, cursor, gemini")),
    }
}

fn upsert_json_mcp_server(path: &Path, name: &str, def: Value) -> Result<(), String> {
    let mut root: Value = if path.exists() {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        if text.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&text)
                .map_err(|e| format!("could not parse {}: {e}", path.display()))?
        }
    } else {
        json!({})
    };
    let obj = root
        .as_object_mut()
        .ok_or_else(|| format!("{} is not a JSON object", path.display()))?;
    let entry = obj
        .entry("mcpServers".to_string())
        .or_insert_with(|| json!({}));
    let map = entry
        .as_object_mut()
        .ok_or_else(|| format!("mcpServers in {} is not an object", path.display()))?;
    map.insert(name.to_string(), def);
    let encoded = serde_json::to_string_pretty(&root).map_err(|e| e.to_string())? + "\n";
    crate::cache::write_state(path, encoded.as_bytes()).map_err(|e| e.to_string())
}

fn upsert_codex_mcp_server(path: &Path, name: &str, command: &str, args: &[&str]) -> Result<(), String> {
    let existing = std::fs::read_to_string(path).unwrap_or_default();
    let header = format!("[mcp_servers.{name}]");
    let header_quoted = format!("[mcp_servers.\"{name}\"]");
    if existing.lines().any(|l| {
        let t = l.trim();
        t == header || t == header_quoted
    }) {
        return Ok(());
    }
    let mut out = existing;
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    let args_json = serde_json::to_string(args).unwrap_or_else(|_| "[]".to_string());
    let cmd_json = serde_json::to_string(command).unwrap_or_else(|_| "\"prelude\"".to_string());
    let sec_name = if name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        name.to_string()
    } else {
        format!("\"{name}\"")
    };
    out.push_str(&format!(
        "\n[mcp_servers.{sec_name}]\ncommand = {cmd_json}\nargs = {args_json}\nenabled = true\n"
    ));
    crate::cache::write_state(path, out.as_bytes()).map_err(|e| e.to_string())
}

// ─── JSON-RPC 2.0 MCP Stdio Server ───────────────────────────────────────

pub fn serve_stdio() -> i32 {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout().lock();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            let err = json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": {"code": -32700, "message": "Parse error"}
            });
            let _ = writeln!(stdout, "{err}");
            let _ = stdout.flush();
            continue;
        };
        if let Some(resp) = handle_rpc_message(&msg) {
            let _ = writeln!(stdout, "{resp}");
            let _ = stdout.flush();
        }
    }
    0
}

pub fn handle_rpc_message(msg: &Value) -> Option<Value> {
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    // Notifications (no id) must not receive a response.
    let id = msg.get("id")?.clone();

    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {
                "tools": {}
            },
            "serverInfo": {
                "name": "prelude",
                "version": env!("CARGO_PKG_VERSION")
            }
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tool_definitions() })),
        "tools/call" => {
            let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let arguments = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            match call_tool(name, &arguments) {
                Ok(payload) => Ok(json!({
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string_pretty(&payload).unwrap_or_default()
                    }]
                })),
                Err(e) => Ok(json!({
                    "isError": true,
                    "content": [{
                        "type": "text",
                        "text": e
                    }]
                })),
            }
        }
        other => Err((-32601, format!("Method not found: {other}"))),
    };

    Some(match result {
        Ok(res) => json!({ "jsonrpc": "2.0", "id": id, "result": res }),
        Err((code, message)) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message }
        }),
    })
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "prelude_search",
            "description": "Search Prelude's hot local index in sub-millisecond time across files, folders, apps, skills, MCP servers, sessions, and calculator/color expressions.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search query (supports prefixes like f:, dir:, s:, skill:, mcp:, c:, port:, proc:)" },
                    "tab": { "type": "string", "enum": ["home", "agents", "skills", "mcp", "sessions", "files", "clipboard"] },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "default": 15 }
                },
                "required": ["query"]
            }
        },
        {
            "name": "prelude_agents",
            "description": "List installed and currently running local coding agents with their skill counts, MCP server counts, session counts, and live working/waiting status.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "prelude_skills",
            "description": "Discover and search installed agent skills across ~/.agents/skills, Claude, Codex, Pi, OpenCode, Gemini, Cursor, and more.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Optional filter keyword or agent:<name>" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 30 }
                }
            }
        },
        {
            "name": "prelude_mcp_list",
            "description": "List all configured MCP servers across Claude, Codex, Cursor, Gemini, Antigravity, Kimi, Copilot, and OpenCode. Secret values are strictly redacted.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "prelude_sessions",
            "description": "Search past conversations across local coding agents (Claude, Codex, Pi, OpenCode).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Filter by keyword, project:<name>, or agent:<name>" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "default": 15 }
                }
            }
        },
        {
            "name": "prelude_clipboard",
            "description": "Search recent local clipboard history captured by Prelude.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Optional text filter" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 30, "default": 10 }
                }
            }
        },
        {
            "name": "prelude_stats",
            "description": "Return local-only Prelude activity and inventory statistics (total launches, top commands/skills, agent/MCP/session counts).",
            "inputSchema": { "type": "object", "properties": {} }
        }
    ])
}

fn call_tool(name: &str, args: &Value) -> Result<Value, String> {
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(15)
        .clamp(1, 100);

    match name {
        "prelude_search" => {
            let q = args.get("query").and_then(Value::as_str).unwrap_or("");
            let tab = args.get("tab").and_then(Value::as_str);
            if let Some(resp) = crate::server::rpc(&json!({
                "op": "query",
                "q": q,
                "tab": tab,
                "limit": limit
            })) {
                if let Some(rows) = resp.get("rows").and_then(Value::as_array) {
                    let compact: Vec<Value> = rows
                        .iter()
                        .map(|r| {
                            json!({
                                "kind": r["kind"],
                                "title": r["title"],
                                "detail": r["detail"],
                                "meta": r["meta"],
                                "cmd": r["item"]["cmd"],
                                "path": r["item"]["data"]["path"],
                            })
                        })
                        .collect();
                    return Ok(json!({
                        "elapsed_us": resp["elapsed_us"],
                        "count": compact.len(),
                        "rows": compact,
                    }));
                }
            }
            let items = crate::cache::gather();
            let q_low = q.to_lowercase();
            let hits: Vec<Value> = items
                .into_iter()
                .filter(|it| {
                    q_low.is_empty()
                        || it.title.to_lowercase().contains(&q_low)
                        || it.cmd.to_lowercase().contains(&q_low)
                })
                .take(limit)
                .map(|it| json!({"kind": it.kind, "title": it.title, "cmd": it.cmd}))
                .collect();
            Ok(json!({ "count": hits.len(), "rows": hits }))
        }
        "prelude_agents" => {
            let items = crate::cache::gather_agents();
            let agents: Vec<Value> = items
                .iter()
                .filter(|it| matches!(it.kind, crate::item::Kind::Agent | crate::item::Kind::Run))
                .map(|it| {
                    json!({
                        "kind": it.kind,
                        "name": it.title,
                        "agent": it.get("agent"),
                        "state": it.get("state"),
                        "project": it.get("project"),
                        "skills": it.get("skill_count"),
                        "mcp": it.get("mcp_count"),
                        "sessions": it.get("session_count"),
                        "running": it.get("run_count"),
                    })
                })
                .collect();
            Ok(json!({ "count": agents.len(), "agents": agents }))
        }
        "prelude_skills" => {
            let q = args.get("query").and_then(Value::as_str).unwrap_or("").to_lowercase();
            let skills: Vec<Value> = crate::sources::agents::skills()
                .into_iter()
                .filter(|it| {
                    q.is_empty()
                        || it.title.to_lowercase().contains(&q)
                        || it.get("agent").to_lowercase().contains(&q)
                        || it.get("desc").to_lowercase().contains(&q)
                })
                .take(limit)
                .map(|it| {
                    json!({
                        "name": it.title,
                        "agents": it.get("agent"),
                        "description": it.get("desc"),
                        "file": it.get("file"),
                    })
                })
                .collect();
            Ok(json!({ "count": skills.len(), "skills": skills }))
        }
        "prelude_mcp_list" => {
            let servers: Vec<Value> = crate::sources::mcp::servers()
                .into_iter()
                .map(|it| {
                    json!({
                        "name": it.title,
                        "agents": it.get("agent"),
                        "scope": it.get("scope"),
                        "transport": it.get("transport"),
                        "target": it.get("target"),
                        "enabled": it.get("enabled") != "false",
                        "env_keys": it.get("env_keys"),
                        "config_path": it.get("path"),
                    })
                })
                .collect();
            Ok(json!({ "count": servers.len(), "servers": servers }))
        }
        "prelude_sessions" => {
            let q = args.get("query").and_then(Value::as_str).unwrap_or("");
            let rows: Vec<Value> = crate::sources::sessions::search(q)
                .into_iter()
                .take(limit)
                .map(|it| {
                    json!({
                        "title": it.title,
                        "agent": it.get("agent"),
                        "id": it.get("id"),
                        "cwd": it.get("cwd"),
                        "resume_cmd": it.cmd,
                    })
                })
                .collect();
            Ok(json!({ "count": rows.len(), "sessions": rows }))
        }
        "prelude_clipboard" => {
            let q = args.get("query").and_then(Value::as_str).unwrap_or("").to_lowercase();
            let clips: Vec<Value> = crate::sources::user::clips()
                .into_iter()
                .filter(|it| {
                    let body = it.get("full");
                    !crate::secrets::looks_secret(body)
                        && (q.is_empty()
                            || it.title.to_lowercase().contains(&q)
                            || body.to_lowercase().contains(&q))
                })
                .take(limit)
                .map(|it| {
                    json!({
                        "kind": it.get("clip_kind"),
                        "title": it.title,
                        "text": if it.get("clip_kind") == "text" { it.get("full") } else { it.get("path") },
                    })
                })
                .collect();
            Ok(json!({ "count": clips.len(), "clips": clips }))
        }
        "prelude_stats" => Ok(crate::stats::summary_json()),
        other => Err(format!("unknown tool: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_initialize_and_tools_list_follow_jsonrpc_spec() {
        let init = handle_rpc_message(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {}
        }))
        .expect("initialize returns a response");
        assert_eq!(init["id"], 1);
        assert_eq!(init["result"]["serverInfo"]["name"], "prelude");

        let notif = handle_rpc_message(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }));
        assert!(notif.is_none(), "notifications must not send a reply");

        let list = handle_rpc_message(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list"
        }))
        .expect("tools/list returns tools");
        let tools = list["result"]["tools"].as_array().unwrap();
        assert!(tools.iter().any(|t| t["name"] == "prelude_search"));
        assert!(tools.iter().any(|t| t["name"] == "prelude_mcp_list"));
        assert!(tools.iter().any(|t| t["name"] == "prelude_stats"));
    }
}
