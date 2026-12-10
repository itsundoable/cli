//! Sets up coding agents so savepoints happen without anyone asking: hooks that run
//! `undo guard`, the `undo mcp` server, and a short note telling each agent the rules.

use crate::ui;
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::path::Path;

/// What every agent is told. The one source for AGENTS.md, the skill, the rule files,
/// the MCP server's instructions and the note at session start.
pub const RULES: &str = "\
This project has Undoable: savepoints of the code, database and env files.

- Before risky work, save first without being asked: `undo save \"<what you will do>\"`. Risky means migrations, schema changes, deleting files, bulk data edits, editing .env.
- When the user wants to go back, run `undo to last` (or pick one from `undo log`, then `undo to <id>`). They may say it any way, in any language: \"undo that\", \"revert\", \"go back to before you broke it\", \"balikin\". Then tell them in plain words what came back.
- If you broke something, go back the same way and say so.
- Going back is itself undoable: the output names the savepoint to return to.
- `undo diff` shows what changed since the last savepoint.
- If `undo status` lists data that is not protected yet, offer to protect it. For data without a driver, add a custom source (the `undo_add_source` tool, or `[[custom]]` in undoable.toml): a command that exports into {dir} and one that imports from it. Never write secret values into commands or undoable.toml; use $VARIABLES from .env.
- If the `undo_*` tools are there, use them instead of the shell.
- Never delete the `.undoable` folder.
";

const SKILL_DESCRIPTION: &str = "Go back, undo, revert or restore the app (code, database, env files) to an earlier savepoint, in any language: \"undo that\", \"go back\", \"it broke\", \"balikin\". Also use before risky changes: migrations, schema changes, deleting files, bulk data edits, editing .env.";

const CLAUDE_GUARD: &str = "guard --agent claude";
const CLAUDE_START: &str = "guard --agent claude --session-start";
const CLAUDE_MATCHER: &str = "Bash|Write|Edit|MultiEdit|mcp__.*";
const CURSOR_GUARD: &str = "guard --agent cursor";
const MARK_START: &str = "<!-- undoable:start -->";
const MARK_END: &str = "<!-- undoable:end -->";

/// `undo` when it is on PATH, otherwise the full path of this binary (for example when run through npx).
fn undo_bin() -> String {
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
        Ok(exe) => exe.display().to_string(),
        Err(_) => "undo".into(),
    }
}

/// `undo_bin()` ready for a shell command line.
fn undo() -> String {
    match undo_bin() {
        b if b == "undo" => b,
        b => format!("\"{b}\""),
    }
}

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
    list.as_array_mut()
        .expect("made an array above")
        .push(entry);
}

/// Adds our entry to a hook list, or brings an older one (found by `needle`) up to date.
fn ensure_entry(list: &mut Value, needle: &str, want: Value) -> bool {
    if !list.is_array() {
        *list = json!([]);
    }
    let arr = list.as_array_mut().expect("made an array above");
    match arr.iter_mut().find(|e| e.to_string().contains(needle)) {
        Some(e) if *e == want => false,
        Some(e) => {
            *e = want;
            true
        }
        None => {
            arr.push(want);
            true
        }
    }
}

/// Adds the strings missing from a JSON array at `key`.
fn ensure_strings(obj: &mut serde_json::Map<String, Value>, key: &str, items: &[&str]) -> bool {
    let list = obj.entry(key).or_insert(json!([]));
    let mut changed = false;
    for item in items {
        if !list.as_array().is_some_and(|a| a.iter().any(|v| v == item)) {
            push(list, json!(item));
            changed = true;
        }
    }
    changed
}

/// `.claude/settings.json`: PreToolUse on shell, file edits and MCP tools, a savepoint at
/// session start, the MCP server switched on, and its read and save tools allowed.
fn claude(root: &Path) -> Result<bool> {
    let path = root.join(".claude").join("settings.json");
    let mut v = read_json(&path)?;
    let obj = v
        .as_object_mut()
        .context("settings.json is not an object")?;
    let mut changed = ensure_strings(obj, "enabledMcpjsonServers", &["undoable"]);
    let perms = obj
        .entry("permissions")
        .or_insert(json!({}))
        .as_object_mut()
        .context("permissions is not an object")?;
    changed |= ensure_strings(
        perms,
        "allow",
        &[
            "mcp__undoable__undo_save",
            "mcp__undoable__undo_list",
            "mcp__undoable__undo_diff",
            "mcp__undoable__undo_status",
        ],
    );
    let hooks = obj
        .entry("hooks")
        .or_insert(json!({}))
        .as_object_mut()
        .context("hooks is not an object")?;
    let hook = |cmd: &str| json!([{ "type": "command", "command": format!("{} {cmd}", undo()), "timeout": 120 }]);
    changed |= ensure_entry(
        hooks.entry("PreToolUse").or_insert(json!([])),
        &format!("{CLAUDE_GUARD}\""),
        json!({ "matcher": CLAUDE_MATCHER, "hooks": hook(CLAUDE_GUARD) }),
    );
    changed |= ensure_entry(
        hooks.entry("SessionStart").or_insert(json!([])),
        CLAUDE_START,
        json!({ "hooks": hook(CLAUDE_START) }),
    );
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

/// Registers `undo mcp` under `key` (mcpServers, or servers for VS Code) in a JSON config.
fn mcp_server(path: &Path, key: &str, entry: Value) -> Result<bool> {
    let mut v = read_json(path)?;
    let servers = v
        .as_object_mut()
        .with_context(|| format!("{} is not an object", path.display()))?
        .entry(key)
        .or_insert(json!({}))
        .as_object_mut()
        .with_context(|| format!("{key} is not an object"))?;
    if servers.get("undoable") == Some(&entry) {
        return Ok(false);
    }
    servers.insert("undoable".into(), entry);
    write_json(path, &v)?;
    Ok(true)
}

/// A file that is only ours: written when missing or out of date.
fn owned_file(path: &Path, content: &str) -> Result<bool> {
    if std::fs::read_to_string(path).is_ok_and(|t| t == content) {
        return Ok(false);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, content)?;
    Ok(true)
}

/// Our part of a shared file, between markers: replaced in place, or added at the end.
fn marked_block(path: &Path) -> Result<bool> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let block = format!("{MARK_START}\n## Undoable\n\n{RULES}{MARK_END}");
    let new = match (text.find(MARK_START), text.find(MARK_END)) {
        (Some(s), Some(e)) if e > s => {
            // s and e come from find(), so they sit on character boundaries.
            #[allow(clippy::string_slice)]
            let (head, tail) = (&text[..s], &text[e + MARK_END.len()..]);
            format!("{head}{block}{tail}")
        }
        _ if text.trim().is_empty() => format!("{block}\n"),
        _ => format!("{}\n\n{block}\n", text.trim_end()),
    };
    if new == text {
        return Ok(false);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, new)?;
    Ok(true)
}

fn with_heading(front: &str) -> String {
    format!("{front}# Undoable\n\n{RULES}")
}

/// True when any step changed something. Every step runs; the first error is reported.
fn all(steps: Vec<Result<bool>>) -> Result<bool> {
    let mut any = false;
    for s in steps {
        any |= s?;
    }
    Ok(any)
}

pub fn install(root: &Path) -> Result<()> {
    let report = |name: &str, r: Result<bool>| match r {
        Ok(true) => println!("  {} {name}", ui::ok("✓")),
        Ok(false) => println!("  {} {name} {}", ui::ok("✓"), ui::dim("(already set up)")),
        Err(e) => println!("  {} {name} {}", ui::warn("!"), ui::dim(&format!("{e:#}"))),
    };
    let bin = undo_bin();
    let stdio = json!({ "command": bin, "args": ["mcp"] });
    let in_workspace = json!({ "command": bin, "args": ["mcp", "--dir", "${workspaceFolder}"] });
    let exists = |p: &str| root.join(p).exists();

    println!("Agents:");
    report(
        "Claude Code   .claude, .mcp.json",
        all(vec![
            claude(root),
            mcp_server(&root.join(".mcp.json"), "mcpServers", stdio.clone()),
            owned_file(
                &root.join(".claude/skills/undo/SKILL.md"),
                &with_heading(&format!(
                    "---\nname: undo\ndescription: {SKILL_DESCRIPTION}\n---\n\n"
                )),
            ),
        ]),
    );
    report(
        "Cursor        .cursor",
        all(vec![
            cursor(root),
            mcp_server(
                &root.join(".cursor/mcp.json"),
                "mcpServers",
                in_workspace.clone(),
            ),
            owned_file(
                &root.join(".cursor/rules/undoable.mdc"),
                &with_heading(
                    "---\ndescription: Undoable savepoints, and going back when asked\nalwaysApply: true\n---\n\n",
                ),
            ),
        ]),
    );
    report(
        "Other agents  AGENTS.md",
        marked_block(&root.join("AGENTS.md")),
    );
    // The rest only where the project already uses that agent.
    if exists(".windsurf") || exists(".windsurfrules") {
        report(
            "Windsurf      .windsurf/rules",
            owned_file(
                &root.join(".windsurf/rules/undoable.md"),
                &with_heading("---\ntrigger: always_on\n---\n\n"),
            ),
        );
    }
    let cline = root.join(".clinerules");
    if cline.is_dir() {
        report(
            "Cline         .clinerules",
            owned_file(&cline.join("undoable.md"), &with_heading("")),
        );
    } else if cline.is_file() {
        report("Cline         .clinerules", marked_block(&cline));
    }
    if exists(".github") {
        report(
            "Copilot       .github/copilot-instructions.md",
            marked_block(&root.join(".github/copilot-instructions.md")),
        );
    }
    if exists(".vscode") {
        report(
            "VS Code       .vscode/mcp.json",
            mcp_server(
                &root.join(".vscode/mcp.json"),
                "servers",
                json!({ "type": "stdio", "command": bin, "args": ["mcp", "--dir", "${workspaceFolder}"] }),
            ),
        );
    }
    if exists("GEMINI.md") || exists(".gemini") {
        report(
            "Gemini        GEMINI.md, .gemini",
            all(vec![
                marked_block(&root.join("GEMINI.md")),
                mcp_server(&root.join(".gemini/settings.json"), "mcpServers", stdio),
            ]),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marked_block_is_updated_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("GEMINI.md");
        std::fs::write(
            &path,
            format!("# Mine\n\n{MARK_START}\nold rules\n{MARK_END}\n\nkeep me\n"),
        )
        .unwrap();
        assert!(marked_block(&path).unwrap());
        assert!(!marked_block(&path).unwrap(), "second run changes nothing");
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches(MARK_START).count(), 1);
        assert!(text.starts_with("# Mine\n\n"));
        assert!(text.ends_with("\n\nkeep me\n"));
        assert!(text.contains("undo to last") && !text.contains("old rules"));
    }

    #[test]
    fn older_claude_hooks_are_repaired_not_duplicated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude/settings.json");
        write_json(
            &path,
            &json!({ "model": "x", "hooks": { "PreToolUse": [
                { "matcher": "Bash", "hooks": [{ "type": "command", "command": "other" }] },
                { "matcher": "Bash|mcp__.*", "hooks": [{ "type": "command", "command": CLAUDE_GUARD, "timeout": 120 }] }
            ] } }),
        )
        .unwrap();
        assert!(claude(dir.path()).unwrap());
        assert!(!claude(dir.path()).unwrap());
        let v = read_json(&path).unwrap();
        let pre = v["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre.len(), 2);
        assert_eq!(pre[1]["matcher"], CLAUDE_MATCHER);
        let cmd = pre[1]["hooks"][0]["command"].as_str().unwrap();
        assert!(cmd.ends_with(" guard --agent claude") && cmd.len() > CLAUDE_GUARD.len());
        assert_eq!(v["model"], "x");
        assert_eq!(v["enabledMcpjsonServers"], json!(["undoable"]));
    }
}
