//! `undo mcp`: an MCP server over stdio, so coding agents can save and go back with tools.
//!
//! JSON-RPC 2.0, one message per line. stdout carries protocol messages and nothing else.

use crate::store::{self, Layer, Project};
use crate::{cloud, hooks, ops};
use anyhow::Result;
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::path::PathBuf;

const PROTOCOL: &str = "2025-06-18";
const SUPPORTED: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

fn tools() -> Value {
    json!([
        {
            "name": "undo_save",
            "title": "Save a savepoint",
            "description": "Save the whole app (code, database, env files) as a savepoint. Call it yourself, without being asked, BEFORE anything risky: migrations, schema changes, deleting or moving files, bulk data edits, editing .env, big rewrites. Cheap: only what changed is stored.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "message": { "type": "string", "description": "What you are about to do, e.g. \"before dropping the orders table\"" }
                },
                "required": ["message"]
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": false }
        },
        {
            "name": "undo_list",
            "title": "List savepoints",
            "description": "List recent savepoints, newest first: id, time, who made it, message. Use it to pick the right one when the user wants to go back to a certain moment (\"before the login change\", \"this morning\").",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "description": "How many to show (default 20)" }
                }
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false }
        },
        {
            "name": "undo_diff",
            "title": "What changed",
            "description": "Show what changed in code, database and env files since a savepoint (default: the last one). Use it to see what going back would undo, or what you changed.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "savepoint": { "type": "string", "description": "A savepoint id, or \"last\" (default)" }
                }
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false }
        },
        {
            "name": "undo_to",
            "title": "Go back to a savepoint",
            "description": "Go back to a savepoint: code, database and env files are put back. Use it when the user asks to go back, undo, revert, restore or roll back, or says it broke, in any language (\"undo that\", \"balikin\", \"go back to before you broke it\"). Also use it when you broke something. New database rows are kept unless exact is true. Going back is itself undoable: the result names a safety savepoint. Afterwards tell the user in plain words what came back.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "savepoint": { "type": "string", "description": "\"last\" for the newest savepoint, or an id from undo_list" },
                    "exact": { "type": "boolean", "description": "Also drop database rows created after the savepoint. Only when the user asks for it." },
                    "only": { "type": "array", "items": { "type": "string" }, "description": "Put back only these layers, like [\"dns\"] or [\"db:main\"]: code, env, db, files, infra, dns, custom. Leave out to put back everything. Use it when the user names one part (\"just the DNS\")." }
                },
                "required": ["savepoint"]
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": false }
        },
        {
            "name": "undo_status",
            "title": "What is protected",
            "description": "Show what Undoable protects in this project (code, env files, databases) and the last savepoint. It also lists data the project uses that is NOT protected yet; offer the user to protect it (undo_add_source for data without a driver).",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": { "readOnlyHint": true, "openWorldHint": false }
        },
        {
            "name": "undo_add_source",
            "title": "Protect more data",
            "description": "Make savepoints also hold data Undoable has no driver for (Firestore, S3, a search index, an internal API): give a command that exports it into {dir} and one that imports it back from {dir}. Undoable runs the export once to test it, then adds it to undoable.toml; the user then approves it with `undo approve` in their terminal before it is saved. Use it when undo_status lists unprotected data, with the user's OK. Never put secret values in a command: use $VARIABLE and list its name in env; values are read from .env when the command runs. Command output is never shown.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Short lowercase name, e.g. \"firestore\"" },
                    "save": { "type": "string", "description": "Shell command that writes the data into {dir}, e.g. \"elasticdump --input=$ES_URL/items --output={dir}/items.json\"" },
                    "restore": { "type": "string", "description": "Shell command that puts the data back from {dir}" },
                    "check": { "type": "string", "description": "Optional command that exits 0 when {dir} holds a good export" },
                    "env": { "type": "array", "items": { "type": "string" }, "description": "Names of env variables the commands use, e.g. [\"ES_URL\"]" },
                    "timeout": { "type": "integer", "description": "Seconds before a command is stopped (default 600)" }
                },
                "required": ["name", "save", "restore"]
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true }
        }
    ])
}

pub fn run(dir: Option<PathBuf>) -> Result<i32> {
    if let Some(dir) = dir.filter(|d| d.is_dir()) {
        std::env::set_current_dir(dir)?;
    }
    let mut out = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => handle(&msg),
            Err(e) => Some(error(Value::Null, -32700, &format!("parse error: {e}"))),
        };
        if let Some(reply) = reply {
            writeln!(out, "{reply}")?;
            out.flush()?;
        }
    }
    Ok(0)
}

fn error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// The reply to one message. Notifications (no id) and responses (no method) get none.
fn handle(msg: &Value) -> Option<Value> {
    let id = msg.get("id")?.clone();
    let method = msg.get("method")?.as_str().unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or(json!({}));
    let result = match method {
        "initialize" => initialize(&params),
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools() }),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            match call(name, &args) {
                Some(Ok(text)) => {
                    json!({ "content": [{ "type": "text", "text": text }], "isError": false })
                }
                Some(Err(e)) => {
                    json!({ "content": [{ "type": "text", "text": format!("{e:#}") }], "isError": true })
                }
                None => return Some(error(id, -32602, &format!("unknown tool: {name}"))),
            }
        }
        _ => return Some(error(id, -32601, &format!("method not found: {method}"))),
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn initialize(params: &Value) -> Value {
    if let Some(name) = params.pointer("/clientInfo/name").and_then(Value::as_str) {
        let name = name.to_lowercase();
        store::set_actor(if name.contains("cursor") {
            "cursor"
        } else if name.contains("claude") {
            "claude code"
        } else {
            name.trim()
        });
    }
    let asked = params
        .get("protocolVersion")
        .and_then(Value::as_str)
        .unwrap_or(PROTOCOL);
    let version = if SUPPORTED.contains(&asked) {
        asked
    } else {
        PROTOCOL
    };
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": { "name": "undoable", "title": "Undoable", "version": env!("CARGO_PKG_VERSION") },
        "instructions": hooks::RULES,
    })
}

fn text_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn call(name: &str, args: &Value) -> Option<Result<String>> {
    Some(match name {
        "undo_save" => save(text_arg(args, "message").unwrap_or("savepoint")),
        "undo_list" => list(args.get("limit").and_then(Value::as_u64).unwrap_or(20)),
        "undo_diff" => Project::find()
            .and_then(|p| crate::diff_text(&p, text_arg(args, "savepoint").unwrap_or("last"))),
        "undo_to" => go_to(
            text_arg(args, "savepoint").unwrap_or("last"),
            args.get("exact").and_then(Value::as_bool).unwrap_or(false),
            &args
                .get("only")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default(),
        ),
        "undo_status" => crate::status_text(),
        "undo_add_source" => add_source(args),
        _ => return None,
    })
}

fn add_source(args: &Value) -> Result<String> {
    let project = Project::find()?;
    let need = |k: &str| {
        text_arg(args, k)
            .map(str::to_string)
            .ok_or_else(|| anyhow::anyhow!("{k} is required"))
    };
    let src = crate::custom::CustomSource {
        name: need("name")?,
        save: need("save")?,
        restore: need("restore")?,
        check: text_arg(args, "check").map(str::to_string),
        env: args
            .get("env")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .collect()
            })
            .unwrap_or_default(),
        timeout: args.get("timeout").and_then(Value::as_u64),
    };
    crate::custom::add(&project, src)
}

fn labels(layers: &[Layer]) -> String {
    layers
        .iter()
        .map(Layer::label)
        .collect::<Vec<_>>()
        .join(" ")
}

fn save(message: &str) -> Result<String> {
    let project = Project::find()?;
    let (sp, _) = ops::save(&project, message, false)?;
    cloud::sync_quietly(&project, &sp);
    Ok(format!(
        "Saved {} ({}). To go back here: undo_to {}",
        sp.id,
        labels(&sp.layers),
        sp.id
    ))
}

fn list(limit: u64) -> Result<String> {
    let project = Project::find()?;
    let all = store::list(&project)?;
    if all.is_empty() {
        return Ok("No savepoints yet.".into());
    }
    let mut out =
        String::from("Newest first. \"last\" is the newest one not made by undoable itself.\n");
    for sp in all.iter().rev().take(limit.clamp(1, 200) as usize) {
        let when = sp.created_at.with_timezone(&chrono::Local);
        out += &format!(
            "{}  {}  {}  {}{}  [{}]\n",
            sp.id,
            when.format("%Y-%m-%d %H:%M"),
            sp.by,
            sp.message,
            if sp.automatic { " (automatic)" } else { "" },
            labels(&sp.layers)
        );
    }
    Ok(out)
}

fn go_to(wanted: &str, exact: bool, only: &[String]) -> Result<String> {
    let project = Project::find()?;
    let mut lines = vec![];
    let r = crate::go_back(&project, wanted, exact, only, &mut |l| lines.push(l))?;
    if r.problems > 0 {
        lines.push(
            "Not everything came back (see the lines marked !). Tell the user exactly what is still missing; do not report this undo as a success.".into(),
        );
    }
    lines.push(format!(
        "Tell the user in plain words what came back. To undo this, call undo_to with savepoint \"{}\".",
        r.safety.id
    ));
    Ok(lines.join("\n"))
}
