//! Local-only activity & productivity summary (`prelude stats`).
//!
//! Inspired by Raycast Wrapped (v2.17): 100% local, zero cloud, zero telemetry.
//! Reads Prelude's own frecency log, installed agents, skills, MCP servers,
//! sessions, and clipboard count to give an instant overview.

use crate::item::{Item, Kind};
use serde_json::{json, Value};

pub fn summary_json() -> Value {
    let freq = crate::frecency::load();
    let total_launches: u64 = freq.values().map(|(n, _)| *n).sum();
    let mut top: Vec<(String, u64)> = freq.iter().map(|(k, (n, _))| (k.clone(), *n)).collect();
    top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    top.truncate(8);

    let sessions = crate::cache::read_cached("sessions");
    let runs = crate::sources::running::live_with_sessions(&sessions);
    let skills = crate::sources::agents::skills_with(&sessions);
    let mcps = crate::sources::mcp::servers();
    let agents = crate::agent::installed();
    let clips = crate::sources::user::clips();

    let shared_skills = skills
        .iter()
        .filter(|it| it.get("agent").split(',').any(|a| a.trim() == "shared"))
        .count();

    json!({
        "total_launches": total_launches,
        "unique_commands": freq.len(),
        "installed_agents": agents,
        "running_agents": runs.len(),
        "skills": skills.len(),
        "shared_skills": shared_skills,
        "mcp_servers": mcps.len(),
        "sessions": sessions.len(),
        "clipboard_items": clips.len(),
        "top_used": top.into_iter().map(|(cmd, count)| json!({"cmd": cmd, "count": count})).collect::<Vec<_>>(),
    })
}

pub fn cli(args: &[&str]) -> i32 {
    let data = summary_json();
    if args.contains(&"--json") {
        println!("{}", serde_json::to_string_pretty(&data).unwrap_or_default());
        return 0;
    }
    println!("Prelude Local Stats (100% local · zero telemetry)\n");
    println!("  Launches tracked   {}", data["total_launches"].as_u64().unwrap_or(0));
    println!("  Unique items used  {}", data["unique_commands"].as_u64().unwrap_or(0));
    println!(
        "  Agents             {} installed ({} running now)",
        data["installed_agents"].as_array().map(Vec::len).unwrap_or(0),
        data["running_agents"].as_u64().unwrap_or(0),
    );
    println!(
        "  Skills             {} total ({} shared across all agents)",
        data["skills"].as_u64().unwrap_or(0),
        data["shared_skills"].as_u64().unwrap_or(0),
    );
    println!("  MCP Servers        {}", data["mcp_servers"].as_u64().unwrap_or(0));
    println!("  Agent Sessions     {}", data["sessions"].as_u64().unwrap_or(0));
    println!("  Clipboard Items    {}", data["clipboard_items"].as_u64().unwrap_or(0));
    if let Some(top) = data["top_used"].as_array() {
        if !top.is_empty() {
            println!("\n  Most Used:");
            for entry in top.iter().take(6) {
                println!(
                    "    {:>4}×  {}",
                    entry["count"].as_u64().unwrap_or(0),
                    crate::width::dtrunc(entry["cmd"].as_str().unwrap_or(""), 64),
                );
            }
        }
    }
    0
}

/// Interactive summary row when the user types `stats` or `wrapped` in Root Search.
pub fn stats_row(items: &[Item]) -> Item {
    let freq = crate::frecency::load();
    let launches: u64 = freq.values().map(|(n, _)| *n).sum();
    let agents = items.iter().filter(|it| it.kind == Kind::Agent).count();
    let running = items.iter().filter(|it| it.kind == Kind::Run).count();
    let skills = items.iter().filter(|it| it.kind == Kind::Skill && crate::archive::visible(it)).count();
    let mcps = items.iter().filter(|it| it.kind == Kind::Mcp).count();
    let sessions = items.iter().filter(|it| it.kind == Kind::Session).count();

    let summary = format!(
        "{launches} launches · {agents} agents ({running} live) · {skills} skills · {mcps} mcp · {sessions} sessions"
    );
    Item::new("prelude stats", Kind::Calc)
        .title(format!("Prelude Activity · {launches} launches"))
        .sub(summary)
        .put("stats", "true")
}
