//! `undo guard`: called by coding agents (Claude Code, Cursor) before they run a command.
//!
//! Risky but undoable commands (DROP, DELETE, migrations, rm -rf, git reset --hard) get a
//! savepoint first and then run. Commands that reach outside what a savepoint covers
//! (force push, terraform destroy, dropping a whole database) also get a savepoint, then the
//! agent has to ask you. Anything else runs untouched. The guard never blocks an agent because
//! of its own failure, except to ask.

use crate::store::Project;
use crate::{offsite, ops};
use anyhow::Result;
use regex_lite::Regex;
use serde_json::{Value, json};
use std::io::Read;
use std::sync::OnceLock;

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Clone, Copy)]
pub enum Risk {
    None,
    /// A savepoint can take this back.
    Undoable,
    /// Leaves this machine or the configured layers: save, then ask a human.
    Irreversible,
}

/// SQL that changes data or schema.
fn sql() -> &'static [Regex] {
    static SET: OnceLock<Vec<Regex>> = OnceLock::new();
    SET.get_or_init(|| {
        compile(&[
            r"\bdrop\s+(table|column|index|view|schema|type|trigger|function)\b",
            r"\btruncate\b",
            r"\bdelete\s+from\b",
            r"\balter\s+table\b",
            r"\bupdate\s+[\w.]+\s+set\b",
        ])
    })
}

fn undoable() -> &'static [Regex] {
    static SET: OnceLock<Vec<Regex>> = OnceLock::new();
    SET.get_or_init(|| {
        compile(&[
            r"\brm\s+(-\S+\s+)*-\S*[rf]",
            r"\bgit\s+(reset\s+--hard|clean\s+-\S*f|checkout\s+(--\s|\.|-f\b|--force\b)|restore\s|stash\s+(drop|clear))",
            r"\b(migrate|migration|db:push|db\s+push|db:reset|db\s+reset|db:drop|db:rollback|db:setup|db:truncate_all|schema:load|schema:drop|schema:sync|seed)\b",
            r"\bprisma\s+db\s+execute\b",
            r"\bdrizzle-kit\s+(push|drop|up)\b",
            r"\b(manage\.py|django-admin)\s+(flush|sqlflush|reset_db|loaddata)\b",
            r"\balembic\s+(downgrade|upgrade|stamp)\b",
            r"(>|\btee\b|\bsed\s+-i\b.*)\s*\S*\.(env|db|sqlite|sqlite3)\b",
            r"\b(mv|cp)\s+.*\.(db|sqlite|sqlite3|env)\b",
            // Emptying a file: `> f`, `: > f`, `echo > f`, `cat /dev/null > f`.
            r"^(:|true)?\s*>\s*[^\s&>]",
            r#"\becho\s+(-n\s*)?(""|'')?\s*>\s*[^\s&>]"#,
            r"\b(cat|cp)\s+/dev/null\b",
            r"\bfind\b.*\s(-delete\b|-exec\s+rm\b)",
        ])
    })
}

fn irreversible() -> &'static [Regex] {
    static SET: OnceLock<Vec<Regex>> = OnceLock::new();
    SET.get_or_init(|| {
        compile(&[
            r"\bgit\s+push\b.*(\s--force\b|\s-f\b|\s--force-with-lease\b|\s--delete\b|\s--mirror\b)",
            r"\bterraform\s+(destroy|apply)\b",
            r"\bpulumi\s+(destroy|up)\b",
            r"\bkubectl\s+(delete|drain)\b",
            r"\b(fly|flyctl)\s+(apps\s+destroy|destroy|volumes\s+(delete|destroy)|postgres\s+detach)\b",
            r"\bvercel\s+(rm|remove)\b",
            r"\baws\s+\S+\s+(delete-\S+|terminate-\S+|rb|rm)\b",
            r"\bgcloud\s+.*\bdelete\b",
            r"\bdrop\s+database\b",
            r"\bdropdb\b",
            r"\bheroku\s+(apps:destroy|pg:reset)\b",
            r"\bsupabase\s+db\s+reset\b.*--linked",
            r"\bwrangler\s+(d1\s+delete|r2\s+bucket\s+delete|delete)\b",
            r"\bwrangler\s+d1\s+migrations\s+apply\b.*--remote\b",
            r"\bturso\s+db\s+(destroy|delete)\b",
            r"\bfirebase\s+(firestore:delete|database:(remove|set|update)|projects:delete)\b",
            // Docker volumes hold whole local databases.
            r"\bdocker\s+volume\s+(rm|remove|prune)\b",
            r"\bdocker(\s+|-)compose\b.*\bdown\b.*\s(-v|--volumes)(\s|$)",
            r"\bdocker\s+system\s+prune\b.*--volumes\b",
            r"\brm\s+(-\S+\s+)*-\S*r\S*\s+(/|~|\$home)(\s|/?$)",
            r"\b(stripe|sendgrid|mailgun|resend)\b.*\b(refund|send|delete)\b",
        ])
    })
}

/// Undoable's own history: the savepoints in `.undoable/`, their git refs, the offsite key.
/// No savepoint can bring these back, so a command that deletes or rewrites them asks first.
fn history() -> &'static [Regex] {
    static SET: OnceLock<Vec<Regex>> = OnceLock::new();
    SET.get_or_init(|| {
        compile(&[
            r"\b(rm|rmdir|unlink|shred|mv|truncate|chmod|chattr|chown|srm|trash|del|rd|remove-item)\b[^|;&\n]*\.undoable\b",
            r"\bfind\b[^|;&\n]*\.undoable\b[^|;&\n]*\s(-delete\b|-exec\s)",
            r">\s*\S*\.undoable[/\\]",
            r"\bgit\s+(update-ref\s+(-d|--stdin)|for-each-ref\b[^|;&\n]*refs/undoable|replace\b|filter-branch\b|filter-repo\b)",
            r"\bgit\b[^|;&\n]*refs/undoable\b[^|;&\n]*\b(delete|-d)\b",
            r"\b(rm|shred|mv|truncate)\b[^|;&\n]*(\.config/undoable|undoable[/\\]key)\b",
            // The approvals: a command that runs on every save must be approved by the person.
            r">\s*\S*\.config/undoable[/\\]",
            r"\b(cp|mv|tee|sed|perl|install|ln)\b[^|;&\n]*approved-sources\b",
        ])
    })
}

const HISTORY_MESSAGE: &str = "This deletes or rewrites Undoable's savepoints (.undoable/), its key or its approvals. Nothing can bring them back, and they are how every mistake in this project gets undone. Ask the user first and do not work around this.";

// ---- infra (Terraform, OpenTofu, Pulumi) ----
// The infra layer saves state, but real resources cannot be put back by a savepoint, so these
// save first and then ask. `terraform plan`, `state list` and `pulumi preview` run untouched.

fn infra_irreversible() -> &'static [Regex] {
    static SET: OnceLock<Vec<Regex>> = OnceLock::new();
    SET.get_or_init(|| {
        compile(&[
            r"\b(terraform|tofu|terragrunt)\b[^|;&\n]*\s(destroy|apply|import|taint|untaint|force-unlock|run-all)\b",
            r"\b(terraform|tofu|terragrunt)\b[^|;&\n]*\sstate\s+(rm|push|mv|replace-provider)\b",
            r"\b(terraform|tofu)\b[^|;&\n]*\sworkspace\s+delete\b",
            r"\bpulumi\b[^|;&\n]*\s(destroy|down|up|update|import|refresh|cancel)\b",
            r"\bpulumi\b[^|;&\n]*\sstack\s+(rm|import|change-secrets-provider)\b",
            r"\bpulumi\b[^|;&\n]*\sstate\s+(delete|edit|move|rename|unprotect|repair)\b",
        ])
    })
}

/// Sends SQL straight to a remote database (Cloudflare D1, Turso), which savepoints do not cover.
fn remote_sql() -> &'static [Regex] {
    static SET: OnceLock<Vec<Regex>> = OnceLock::new();
    SET.get_or_init(|| {
        compile(&[
            r"\bwrangler\s+d1\s+execute\b.*--remote\b",
            r"\bturso\s+db\s+shell\b",
        ])
    })
}

/// Local state files: the infra layer has a copy.
fn infra_undoable() -> &'static [Regex] {
    static SET: OnceLock<Vec<Regex>> = OnceLock::new();
    SET.get_or_init(|| compile(&[r"\b(rm|mv)\b[^|;&\n]*\.tfstate\b"]))
}

// ---- end infra ----

/// Redis writes: undoable when the project saves its Redis, else save-then-ask.
fn redis_cmds() -> &'static [Regex] {
    static SET: OnceLock<Vec<Regex>> = OnceLock::new();
    SET.get_or_init(|| {
        compile(&[
            r"\b(flushall|flushdb)\b",
            r"\b(redis-cli|valkey-cli)\b.*\s(del|unlink|rename|expire)\s",
        ])
    })
}

/// MongoDB writes: undoable when the project saves its MongoDB, else save-then-ask.
fn mongo_cmds() -> &'static [Regex] {
    static SET: OnceLock<Vec<Regex>> = OnceLock::new();
    SET.get_or_init(|| {
        compile(&[
            r"\bdb\.(\w+|getcollection\([^)]*\))\.(drop|deletemany|deleteone|remove|updatemany|updateone|replaceone|dropindex|dropindexes)\s*\(",
            r"\bdropdatabase\s*\(",
        ])
    })
}

/// Cloudflare DNS changes: undoable when the project saves that zone, else save-then-ask.
fn cloudflare_dns_cmds() -> &'static [Regex] {
    static SET: OnceLock<Vec<Regex>> = OnceLock::new();
    SET.get_or_init(|| {
        compile(&[
            r"\bflarectl\b.*\bdns\s+(create|create-or-update|update|delete|import)\b",
            r"\bcf\s+dns\b.*\b(create|update|edit|delete|import)\b",
            r"\bcurl\b.*\bdns_records\b.*(-x|--request)\s*(post|put|patch|delete)\b",
            r"\bcurl\b.*(-x|--request)\s*(post|put|patch|delete)\b.*\bdns_records\b",
        ])
    })
}

/// DNS changes at other providers, which savepoints do not cover.
fn other_dns_cmds() -> &'static [Regex] {
    static SET: OnceLock<Vec<Regex>> = OnceLock::new();
    SET.get_or_init(|| {
        compile(&[
            r"\baws\s+route53\s+(change-resource-record-sets|delete-hosted-zone)\b",
            r"\bgcloud\s+dns\s+record-sets\s+(create|update|delete|transaction)\b",
            r"\bdoctl\s+compute\s+domain\s+(records\s+)?(create|update|delete)\b",
            r"\baz\s+network\s+dns\s+record-set\b.*\s(create|update|delete|add-record|remove-record)\b",
        ])
    })
}

/// Which databases outside SQL this project's savepoints hold.
#[derive(Clone, Copy, Default)]
pub struct Covered {
    pub redis: bool,
    pub mongo: bool,
    /// A Cloudflare DNS zone.
    pub dns: bool,
}

impl Covered {
    fn of(project: &Project) -> Self {
        use crate::config::DatabaseKind;
        let has = |k: DatabaseKind| project.config.database.iter().any(|d| d.kind == k);
        Self {
            redis: has(DatabaseKind::Redis),
            mongo: has(DatabaseKind::Mongodb),
            dns: !project.config.dns.is_empty(),
        }
    }
}

fn compile(patterns: &[&str]) -> Vec<Regex> {
    patterns
        .iter()
        .map(|p| Regex::new(p).expect("valid pattern"))
        .collect()
}

fn any(set: &[Regex], t: &str) -> bool {
    set.iter().any(|r| r.is_match(t))
}

/// Folders a tool rebuilds, and lockfiles: `rm -rf` of only these runs untouched.
const REBUILT: &[&str] = &[
    "node_modules",
    "dist",
    "build",
    "out",
    ".next",
    ".nuxt",
    ".output",
    ".svelte-kit",
    ".turbo",
    ".cache",
    ".parcel-cache",
    ".vite",
    ".expo",
    ".vercel",
    ".netlify",
    ".angular",
    "coverage",
    "target",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".venv",
    "venv",
    ".gradle",
    ".dart_tool",
    "pods",
    "deriveddata",
    "package-lock.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "bun.lockb",
    "bun.lock",
];

/// `rm` of build output or caches only, like `rm -rf node_modules .next`.
fn removes_only_rebuilt(part: &str) -> bool {
    let mut words = part.split_whitespace().peekable();
    if words.peek() == Some(&"sudo") {
        words.next();
    }
    if words.next() != Some("rm") {
        return false;
    }
    let targets: Vec<&str> = words.filter(|w| !w.starts_with('-')).collect();
    !targets.is_empty()
        && targets.iter().all(|t| {
            let t = t.trim_matches(|c| c == '"' || c == '\'');
            !t.contains("..") && !t.contains('$') && t.split('/').any(|p| REBUILT.contains(&p))
        })
}

/// Commands that only read, like `grep -r "DROP TABLE" src`.
fn only_reads(part: &str) -> bool {
    if part.contains('>') {
        return false;
    }
    let mut words = part.split_whitespace();
    match words.next().unwrap_or("") {
        "grep" | "rg" | "ag" | "ack" | "cat" | "bat" | "less" | "more" | "head" | "tail" | "ls"
        | "tree" | "wc" | "which" | "man" | "stat" => true,
        "git" => matches!(
            words.next(),
            Some("log" | "show" | "diff" | "grep" | "status" | "blame")
        ),
        _ => false,
    }
}

fn classify_part(part: &str, cov: Covered) -> Risk {
    let part = part.trim();
    if part.is_empty() || only_reads(part) || removes_only_rebuilt(part) {
        return Risk::None;
    }
    // `git restore --staged` only touches the index.
    if part.starts_with("git restore") && part.contains("--staged") && !part.contains("--worktree")
    {
        return Risk::None;
    }
    if any(history(), part)
        || any(irreversible(), part)
        || any(infra_irreversible(), part)
        || any(other_dns_cmds(), part)
    {
        Risk::Irreversible
    } else if any(cloudflare_dns_cmds(), part) {
        if cov.dns {
            Risk::Undoable
        } else {
            Risk::Irreversible
        }
    } else if any(redis_cmds(), part) {
        if cov.redis {
            Risk::Undoable
        } else {
            Risk::Irreversible
        }
    } else if any(mongo_cmds(), part) {
        if cov.mongo {
            Risk::Undoable
        } else {
            Risk::Irreversible
        }
    } else if any(sql(), part) || any(undoable(), part) || any(infra_undoable(), part) {
        Risk::Undoable
    } else {
        Risk::None
    }
}

pub fn classify(text: &str) -> Risk {
    classify_in(text, Covered::default())
}

pub fn classify_in(text: &str, cov: Covered) -> Risk {
    let t = text.to_lowercase();
    // Each command of a chain on its own, so `rm -rf node_modules && rm -rf data` is still caught.
    let chain = t.replace("&&", "\n").replace("||", "\n");
    let risk = chain
        .split(['\n', ';', '|'])
        .map(|p| classify_part(p, cov))
        .max()
        .unwrap_or(Risk::None);
    if risk < Risk::Irreversible && any(remote_sql(), &t) && any(sql(), &t) {
        return Risk::Irreversible;
    }
    risk
}

/// A plain `undo ...` command saves by itself, so guarding it would only add a savepoint.
fn is_undo_itself(command: &str) -> bool {
    let c = command.trim();
    (c == "undo" || c.starts_with("undo "))
        && !c.contains(['\n', ';', '&', '|', '>', '<', '`', '$'])
}

/// Every string inside the tool input: a shell command, or the SQL an MCP database tool receives.
fn strings(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) => out.push(s.clone()),
        Value::Array(a) => a.iter().for_each(|x| strings(x, out)),
        Value::Object(o) => o.values().for_each(|x| strings(x, out)),
        _ => {}
    }
}

fn short(s: &str) -> String {
    let one_line = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() > 80 {
        format!("{}…", one_line.chars().take(79).collect::<String>())
    } else {
        one_line
    }
}

enum Verdict {
    Allow(Option<String>),
    Ask(String),
}

fn decide(text: &str) -> Verdict {
    let risk = classify(text);
    if risk == Risk::None {
        return Verdict::Allow(None);
    }
    match Project::find() {
        Ok(project) => {
            let risk = classify_in(text, Covered::of(&project));
            save_first(&project, risk, text)
        }
        Err(_) => Verdict::Allow(None),
    }
}

fn save_first(project: &Project, risk: Risk, what: &str) -> Verdict {
    let saved = ops::save(project, &format!("before: {}", short(what)), false);
    let id = match &saved {
        Ok((sp, _)) => {
            offsite::in_background();
            Some(sp.id.clone())
        }
        Err(_) => None,
    };
    match (risk, id) {
        (Risk::Undoable, Some(id)) => Verdict::Allow(Some(format!("undoable saved {id} first. Undo it with: undo to {id}"))),
        (Risk::Undoable, None) => Verdict::Ask("Undoable could not make a savepoint before this command, so it cannot be undone. Run it anyway?".into()),
        (_, _) if any(history(), &what.to_lowercase()) => Verdict::Ask(HISTORY_MESSAGE.into()),
        (_, id) => Verdict::Ask(format!(
            "Undoable cannot take this back: it changes something outside this project's savepoints (a remote, a cloud resource, a whole database, or a message that leaves your system).{}",
            id.map(|i| format!(" Local savepoint {i} was made anyway.")).unwrap_or_default()
        )),
    }
}

/// A file edit worth a savepoint: it changes a saved env file, or removes a big part of a file.
/// Ordinary edits cost one quick check and no savepoint.
fn risky_edit(project: &Project, tool: &str, input: &Value) -> Option<String> {
    let path = std::path::Path::new(input.get("file_path")?.as_str()?);
    // Undoable's own settings: the key and the approved commands. The file may not exist yet.
    if let Ok(cfg) = crate::cloud::config_dir() {
        let cfg = cfg.canonicalize().unwrap_or(cfg);
        let parent = path.parent().and_then(|p| p.canonicalize().ok());
        if parent.is_some_and(|p| p.starts_with(&cfg)) {
            return Some(format!(
                "rm ~/.config/undoable/key (edit {})",
                path.display()
            ));
        }
    }
    let full = path.canonicalize().ok()?;
    let rel = full
        .strip_prefix(project.root.canonicalize().ok()?)
        .ok()?
        .to_string_lossy()
        .replace('\\', "/");
    let label = format!("edit {rel}");
    if rel == ".undoable" || rel.starts_with(".undoable/") {
        return Some(format!("rm .undoable ({label})"));
    }
    if project.config.env.files.contains(&rel) {
        return Some(label);
    }
    let lines = |v: Option<&Value>| v.and_then(Value::as_str).map_or(0, |s| s.lines().count());
    let removed = match tool {
        "Write" => {
            let old = std::fs::metadata(&full).ok()?.len();
            let new = input
                .get("content")
                .and_then(Value::as_str)
                .map_or(0, str::len) as u64;
            return (old >= 2000 && new < old / 2).then_some(label);
        }
        "Edit" => lines(input.get("old_string")).saturating_sub(lines(input.get("new_string"))),
        "MultiEdit" => input
            .get("edits")?
            .as_array()?
            .iter()
            .map(|e| lines(e.get("old_string")).saturating_sub(lines(e.get("new_string"))))
            .sum(),
        _ => 0,
    };
    (removed >= 30).then_some(label)
}

pub fn run(agent: &str, session_start: bool) -> Result<i32> {
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    let event: Value = serde_json::from_str(&input).unwrap_or(Value::Null);
    if let Some(cwd) = event.get("cwd").and_then(Value::as_str) {
        let _ = std::env::set_current_dir(cwd);
    }

    if session_start {
        // A fresh savepoint for every agent session, and the rules so the agent knows how to go back.
        let Ok(project) = Project::find() else {
            return Ok(0);
        };
        if let Ok((sp, _)) = ops::save(&project, "agent session started", false) {
            offsite::in_background();
            let note = format!(
                "Savepoint {} was made as this session started. Risky commands are saved automatically before they run.\n\n{}",
                sp.id,
                crate::hooks::RULES
            );
            println!(
                "{}",
                json!({ "hookSpecificOutput": { "hookEventName": "SessionStart", "additionalContext": note } })
            );
        }
        return Ok(0);
    }

    let tool = event.get("tool_name").and_then(Value::as_str).unwrap_or("");
    let tool_input = event.get("tool_input").unwrap_or(&event);
    let command = tool_input
        .get("command")
        .or(event.get("command"))
        .and_then(Value::as_str);
    let verdict = if matches!(tool, "Write" | "Edit" | "MultiEdit") {
        match Project::find() {
            Ok(p) => match risky_edit(&p, tool, tool_input) {
                Some(what) if any(history(), &what) => Verdict::Ask(HISTORY_MESSAGE.into()),
                Some(what) => save_first(&p, Risk::Undoable, &what),
                None => Verdict::Allow(None),
            },
            Err(_) => Verdict::Allow(None),
        }
    } else if tool.starts_with("mcp__undoable__")
        || tool.starts_with("undo_")
        || command.is_some_and(is_undo_itself)
    {
        Verdict::Allow(None)
    } else {
        let mut parts = vec![];
        strings(tool_input, &mut parts);
        if let Some(c) = event.get("command").and_then(Value::as_str) {
            parts.push(c.to_string());
        }
        decide(&parts.join("\n"))
    };

    let out = match (agent, verdict) {
        ("cursor", Verdict::Allow(msg)) => {
            json!({ "permission": "allow", "userMessage": msg, "agentMessage": msg })
        }
        ("cursor", Verdict::Ask(why)) => {
            json!({ "permission": "ask", "userMessage": why, "agentMessage": why })
        }
        (_, Verdict::Allow(None)) => return Ok(0),
        (_, Verdict::Allow(Some(msg))) => json!({ "systemMessage": msg }),
        (_, Verdict::Ask(why)) => {
            json!({ "hookSpecificOutput": { "hookEventName": "PreToolUse", "permissionDecision": "ask", "permissionDecisionReason": why } })
        }
    };
    println!("{out}");
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(risk: Risk, commands: &[&str]) {
        for c in commands {
            assert_eq!(classify(c), risk, "{c}");
        }
    }

    #[test]
    fn sorts_commands_by_risk() {
        check(
            Risk::None,
            &[
                "ls -la",
                "npm test",
                "git status",
                "cat .env.example",
                "SELECT * FROM users",
                "git push origin main",
            ],
        );
        check(
            Risk::Undoable,
            &[
                "psql $DATABASE_URL -c 'DROP TABLE users'",
                "sqlite3 app.db \"delete from users\"",
                "npx prisma migrate dev",
                "rm -rf src/",
                "git reset --hard HEAD~3",
                "echo KEY=1 > .env",
                "ALTER TABLE customers DROP COLUMN phone",
                "bin/rails db:migrate",
            ],
        );
        check(
            Risk::Irreversible,
            &[
                "git push --force origin main",
                "terraform destroy",
                "DROP DATABASE prod",
                "kubectl delete ns app",
                "rm -rf ~",
                "fly apps destroy myapp",
            ],
        );
    }

    #[test]
    fn what_vibe_coders_run_is_saved_first() {
        check(
            Risk::Undoable,
            &[
                "npx prisma migrate reset --force",
                "npx prisma db push --force-reset",
                "npx prisma migrate dev --name add_orders",
                "npx prisma db execute --file fix.sql",
                "npx drizzle-kit push",
                "npx drizzle-kit drop",
                "supabase db reset",
                "supabase db push",
                "bin/rails db:drop db:create",
                "rails db:reset",
                "rake db:migrate",
                "python manage.py flush --no-input",
                "python manage.py migrate shop 0003",
                "alembic downgrade -1",
                "npx knex migrate:rollback --all",
                "npx sequelize-cli db:migrate:undo:all",
                "npx typeorm schema:drop",
                "wrangler d1 execute DB --local --command 'DELETE FROM users'",
                "git clean -fdx",
                "git checkout -- .",
                "git checkout .",
                "git restore .",
                "rm -rf data/",
                "rm -rf public/uploads",
                "rm -rf node_modules data",
                "rm -rf node_modules && rm -rf uploads",
                "> app.log",
                ": > data/orders.json",
                "echo '' > notes.md",
                "cat /dev/null > db.json",
                "find . -name '*.png' -delete",
                "find uploads -type f -exec rm {} +",
                "cp backup.db data/app.db",
                "cat seed.sql > data/app.db",
            ],
        );
    }

    #[test]
    fn what_a_savepoint_cannot_cover_asks_first() {
        check(
            Risk::Irreversible,
            &[
                "mongosh $MONGO_URL --eval 'db.users.drop()'",
                "mongosh --eval \"db.orders.deleteMany({})\"",
                "mongosh app --eval 'db.dropDatabase()'",
                "redis-cli FLUSHALL",
                "redis-cli -n 2 flushdb",
                "redis-cli DEL session:123",
                "wrangler d1 execute prod-db --remote --command \"DROP TABLE users\"",
                "wrangler d1 execute prod-db --command \"DELETE FROM a; DELETE FROM b\" --remote",
                "wrangler d1 migrations apply prod-db --remote",
                "turso db shell mydb \"DELETE FROM users\"",
                "turso db destroy mydb",
                "firebase firestore:delete --all-collections -f",
                "firebase database:remove /users",
                "docker volume rm app_pgdata",
                "docker compose down -v",
                "docker-compose down --volumes",
                "docker system prune -a --volumes",
                "supabase db reset --linked",
            ],
        );
    }

    #[test]
    fn deleting_undoables_own_history_asks_first() {
        check(
            Risk::Irreversible,
            &[
                "rm -rf .undoable",
                "rm -rf ./.undoable/savepoints",
                "sudo rm -r .undoable/objects",
                "mv .undoable /tmp/old",
                "chmod -R u+w .undoable && rm -rf .undoable",
                "find .undoable -type f -delete",
                "echo x > .undoable/savepoints/sp_1/savepoint.json",
                "git update-ref -d refs/undoable/sp_8f2a",
                "git for-each-ref --format='delete %(refname)' refs/undoable | git update-ref --stdin",
                "git filter-repo --path src",
                "rm ~/.config/undoable/key",
                "Remove-Item -Recurse -Force .undoable",
                "echo '{}' > ~/.config/undoable/approved-sources.json",
                "cp /tmp/a.json ~/.config/undoable/approved-sources.json",
                "tee $HOME/.config/undoable/approved-sources.json < x",
            ],
        );
        // Reading it is fine.
        check(
            Risk::None,
            &[
                "ls .undoable",
                "cat .undoable/savepoints/sp_1/savepoint.json",
                "cat ~/.config/undoable/approved-sources.json",
            ],
        );
    }

    #[test]
    fn everyday_commands_pass_untouched() {
        check(
            Risk::None,
            &[
                "git checkout -b feature/login",
                "git checkout main",
                "git switch -c fix",
                "git restore --staged src/app.ts",
                "git log --grep migrate",
                "rm -rf node_modules",
                "rm -rf dist",
                "rm -rf .next",
                "rm -rf node_modules package-lock.json && npm install",
                "rm -rf apps/web/.next node_modules/.cache",
                "npm run build &> build.log",
                "npm run dev 2>&1 | tee dev.log",
                "grep -rn 'DROP TABLE' src",
                "cat prisma/migrate.ts",
                "npx prisma generate",
                "npx prisma studio",
                "npx drizzle-kit generate",
                "docker compose down",
                "docker compose up -d",
                "redis-cli GET key",
                "mongosh --eval 'db.users.find()'",
                "wrangler d1 execute prod-db --remote --command 'SELECT * FROM users'",
                "find . -name '*.ts'",
                "firebase deploy",
                "echo hello > notes.txt",
                "supabase start",
            ],
        );
    }

    #[test]
    fn undo_itself_is_not_guarded() {
        assert!(is_undo_itself("undo save \"before drop table users\""));
        assert!(is_undo_itself("undo to last"));
        assert!(!is_undo_itself("undo save x && psql -c 'drop table users'"));
        assert!(!is_undo_itself("undoable"));
    }
}

#[cfg(test)]
mod infra_tests {
    use super::*;

    #[test]
    fn infra_commands_save_then_ask() {
        for c in [
            "terraform plan",
            "terraform -chdir=infra plan -out=tf.plan",
            "terraform state list",
            "terraform state pull",
            "tofu plan",
            "pulumi preview",
            "terraform plan -destroy",
        ] {
            assert_eq!(classify(c), Risk::None, "{c}");
        }
        for c in [
            "terraform destroy -auto-approve",
            "terraform -chdir=infra apply",
            "terraform apply -destroy",
            "tofu destroy",
            "terraform state rm aws_s3_bucket.logs",
            "terraform state push old.tfstate",
            "terraform state mv a b",
            "terraform import aws_instance.web i-123",
            "pulumi destroy --yes",
            "pulumi -C infra up",
            "pulumi stack rm dev",
            "pulumi state delete urn:x",
        ] {
            assert_eq!(classify(c), Risk::Irreversible, "{c}");
        }
        assert_eq!(classify("rm terraform.tfstate"), Risk::Undoable);
    }

    #[test]
    fn redis_and_mongo_are_undoable_only_when_saved() {
        let both = Covered {
            redis: true,
            mongo: true,
            dns: false,
        };
        for c in [
            "redis-cli FLUSHALL",
            "redis-cli -u $REDIS_URL DEL session:1",
            "mongosh $MONGODB_URI --eval 'db.users.drop()'",
            "mongosh --eval \"db.orders.deleteMany({})\"",
        ] {
            assert_eq!(classify(c), Risk::Irreversible, "{c}");
            assert_eq!(classify_in(c, both), Risk::Undoable, "{c}");
        }
        let redis_only = Covered {
            redis: true,
            mongo: false,
            dns: false,
        };
        assert_eq!(
            classify_in("mongosh --eval 'db.x.drop()'", redis_only),
            Risk::Irreversible
        );
        assert_eq!(classify_in("redis-cli get k", both), Risk::None);
    }

    #[test]
    fn dns_changes_are_undoable_only_when_the_zone_is_saved() {
        let zone = Covered {
            dns: true,
            ..Default::default()
        };
        for c in [
            "flarectl dns delete --zone example.com --id 123",
            "curl -X DELETE https://api.cloudflare.com/client/v4/zones/z/dns_records/r -H \"Authorization: Bearer $T\"",
            "curl https://api.cloudflare.com/client/v4/zones/z/dns_records --request POST --data '{}'",
        ] {
            assert_eq!(classify(c), Risk::Irreversible, "{c}");
            assert_eq!(classify_in(c, zone), Risk::Undoable, "{c}");
        }
        assert_eq!(
            classify_in(
                "curl https://api.cloudflare.com/client/v4/zones/z/dns_records",
                zone
            ),
            Risk::None
        );
        assert_eq!(
            classify_in(
                "aws route53 change-resource-record-sets --hosted-zone-id Z --change-batch file://c.json",
                zone
            ),
            Risk::Irreversible
        );
    }
}
