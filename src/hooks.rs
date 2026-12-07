//! Installs `undo guard` into coding agents so savepoints happen without anyone asking.

use crate::ui;
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::path::Path;

const CLAUDE_GUARD: &str = "guard --agent claude";
const CLAUDE_START: &str = "guard --agent claude --session-start";
const CURSOR_GUARD: &str = "guard --agent cursor";

/// `undo` when it is on PATH, otherwise the full path of this binary (for example when run through npx).
fn undo() -> String {
    let names: &[&str] = if cfg!(windows) {
        &["undo.exe", "undo.cmd"]
    } else {
        &["undo"]
    };
    let on_path = std::env::var_os("PATH").is_some_and(|p| {
        std::env::split_paths(&p).any(|d| names.iter().any(|n| d.join(n).is_file()))
    });
    if on_path {
        return "undo".into();
    }
    match std::env::current_exe() {
        Ok(exe) => format!("\"{}\"", exe.display()),
        Err(_) => "undo".into(),
    }
}
const MARK_START: &str = "<!-- undoable:start -->";
const MARK_END: &str = "<!-- undoable:end -->";

fn read_json(path: &Path) -> Result<Value> {
    match std::fs::read_to_string(path) {
        Ok(text) if !text.trim().is_empty() => serde_json::from_str(&text)
            .with_context(|| format!("{} is not valid JSON, so it was left alone", path.display())),
        _ => Ok(json!({})),
    }
}

fn write_json(path: &Path, v: &Value) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, serde_json::to_string_pretty(v)? + "\n")?;
    Ok(())
}

fn has_command(list: &Value, command: &str) -> bool {
    list.to_string().contains(command)
}

fn push(list: &mut Value, entry: Value) {
    if !list.is_array() {
        *list = json!([]);
    }
    list.as_array_mut().unwrap().push(entry);
}

/// `.claude/settings.json`: PreToolUse on shell and MCP tools, plus a savepoint at session start.
fn claude(root: &Path) -> Result<bool> {
    let path = root.join(".claude").join("settings.json");
    let mut v = read_json(&path)?;
    let hooks = v
        .as_object_mut()
        .context("settings.json is not an object")?
        .entry("hooks")
        .or_insert(json!({}));
    let mut changed = false;
    let pre = hooks
        .as_object_mut()
        .context("hooks is not an object")?
        .entry("PreToolUse")
        .or_insert(json!([]));
    if !has_command(pre, CLAUDE_GUARD) {
        push(
            pre,
            json!({ "matcher": "Bash|mcp__.*", "hooks": [{ "type": "command", "command": CLAUDE_GUARD, "timeout": 120 }] }),
        );
        changed = true;
    }
    let start = hooks
        .as_object_mut()
        .unwrap()
        .entry("SessionStart")
        .or_insert(json!([]));
    if !has_command(start, CLAUDE_START) {
        push(
            start,
            json!({ "hooks": [{ "type": "command", "command": CLAUDE_START, "timeout": 120 }] }),
        );
        changed = true;
    }
    if changed {
        write_json(&path, &v)?;
    }
    Ok(changed)
}

/// `.cursor/hooks.json`: before every shell command and MCP call.
fn cursor(root: &Path) -> Result<bool> {
    let path = root.join(".cursor").join("hooks.json");
    let mut v = read_json(&path)?;
    let obj = v.as_object_mut().context("hooks.json is not an object")?;
    obj.entry("version").or_insert(json!(1));
    let hooks = obj.entry("hooks").or_insert(json!({}));
    let mut changed = false;
    for event in ["beforeShellExecution", "beforeMCPExecution"] {
        let list = hooks
            .as_object_mut()
            .context("hooks is not an object")?
            .entry(event)
            .or_insert(json!([]));
        if !has_command(list, CURSOR_GUARD) {
            push(
                list,
                json!({ "command": format!("{} {CURSOR_GUARD}", undo()) }),
            );
            changed = true;
        }
    }
    if changed {
        write_json(&path, &v)?;
    }
    Ok(changed)
}

/// A short note in AGENTS.md for agents without hooks (Codex, Copilot, Windsurf and others).
fn agents_md(root: &Path) -> Result<bool> {
    let path = root.join("AGENTS.md");
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    if text.contains(MARK_START) {
        return Ok(false);
    }
    let block = format!(
        "{MARK_START}\n## Undoable\n\nThis project is protected by Undoable (code, database and env files).\n\n- Before changing data, the schema or env files, or deleting files: `undo save \"<what you are about to do>\"`\n- See what changed since then: `undo diff`\n- Something broke: `undo to last`, then tell the user what happened. Going back is itself undoable.\n- Never delete the `.undoable` folder.\n{MARK_END}\n"
    );
    let new = if text.is_empty() {
        block
    } else {
        format!("{}\n\n{block}", text.trim_end())
    };
    std::fs::write(&path, new)?;
    Ok(true)
}

pub fn install(root: &Path) -> Result<()> {
    let report = |name: &str, r: Result<bool>| match r {
        Ok(true) => println!("  {} {name}", ui::ok("✓")),
        Ok(false) => println!("  {} {name} {}", ui::ok("✓"), ui::dim("(already set up)")),
        Err(e) => println!("  {} {name} {}", ui::warn("!"), ui::dim(&format!("{e:#}"))),
    };
    println!("Agent hooks:");
    report("Claude Code   .claude/settings.json", claude(root));
    report("Cursor        .cursor/hooks.json", cursor(root));
    report("Other agents  AGENTS.md", agents_md(root));
    Ok(())
}
