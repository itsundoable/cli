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

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Risk {
    None,
    /// A savepoint can take this back.
    Undoable,
    /// Leaves this machine or the configured layers: save, then ask a human.
    Irreversible,
}

fn undoable() -> &'static [Regex] {
    static SET: OnceLock<Vec<Regex>> = OnceLock::new();
    SET.get_or_init(|| {
        compile(&[
            r"\bdrop\s+(table|column|index|view|schema|type|trigger|function)\b",
            r"\btruncate\b",
            r"\bdelete\s+from\b",
            r"\balter\s+table\b",
            r"\bupdate\s+[\w.]+\s+set\b",
            r"\brm\s+(-\S+\s+)*-\S*[rf]",
            r"\bgit\s+(reset\s+--hard|clean\s+-\S*f|checkout\s+(--\s|\.)|restore\s|stash\s+(drop|clear))",
            r"\b(migrate|migration|db:push|db\s+push|db:reset|db\s+reset|db:drop|db:rollback|schema:load|seed)\b",
            r"(>|\btee\b|\bsed\s+-i\b.*)\s*\S*\.env\b",
            r"\bmv\s+.*\.(db|sqlite|sqlite3|env)\b",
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
            r"\brm\s+(-\S+\s+)*-\S*r\S*\s+(/|~|\$home)(\s|/?$)",
            r"\b(stripe|sendgrid|mailgun|resend)\b.*\b(refund|send|delete)\b",
        ])
    })
}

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

/// Local state files: the infra layer has a copy.
fn infra_undoable() -> &'static [Regex] {
    static SET: OnceLock<Vec<Regex>> = OnceLock::new();
    SET.get_or_init(|| compile(&[r"\b(rm|mv)\b[^|;&\n]*\.tfstate\b"]))
}

// ---- end infra ----

fn compile(patterns: &[&str]) -> Vec<Regex> {
    patterns
        .iter()
        .map(|p| Regex::new(p).expect("valid pattern"))
        .collect()
}

fn any(set: &[Regex], t: &str) -> bool {
    set.iter().any(|r| r.is_match(t))
}

pub fn classify(text: &str) -> Risk {
    let t = text.to_lowercase();
    if any(irreversible(), &t) || any(infra_irreversible(), &t) {
        Risk::Irreversible
    } else if any(undoable(), &t) || any(infra_undoable(), &t) {
        Risk::Undoable
    } else {
        Risk::None
    }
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
    let Ok(project) = Project::find() else {
        return Verdict::Allow(None);
    };
    let saved = ops::save(&project, &format!("before: {}", short(text)), false);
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
        (_, id) => Verdict::Ask(format!(
            "Undoable cannot take this back: it changes something outside this project's savepoints (a remote, a cloud resource, a whole database, or a message that leaves your system).{}",
            id.map(|i| format!(" Local savepoint {i} was made anyway.")).unwrap_or_default()
        )),
    }
}

pub fn run(agent: &str, session_start: bool) -> Result<i32> {
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    let event: Value = serde_json::from_str(&input).unwrap_or(Value::Null);
    if let Some(cwd) = event.get("cwd").and_then(Value::as_str) {
        let _ = std::env::set_current_dir(cwd);
    }

    if session_start {
        // A fresh savepoint for every agent session, and a note so the agent knows how to go back.
        let Ok(project) = Project::find() else {
            return Ok(0);
        };
        if let Ok((sp, _)) = ops::save(&project, "agent session started", false) {
            offsite::in_background();
            let note = format!(
                "Undoable is on in this project. Savepoint {} was made as this session started. Risky commands are saved automatically before they run. If something breaks, run `undo to last` (or `undo to {}`) and tell the user.",
                sp.id, sp.id
            );
            println!(
                "{}",
                json!({ "hookSpecificOutput": { "hookEventName": "SessionStart", "additionalContext": note } })
            );
        }
        return Ok(0);
    }

    let mut parts = vec![];
    strings(event.get("tool_input").unwrap_or(&event), &mut parts);
    if let Some(c) = event.get("command").and_then(Value::as_str) {
        parts.push(c.to_string());
    }
    let verdict = decide(&parts.join("\n"));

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

    #[test]
    fn sorts_commands_by_risk() {
        for c in [
            "ls -la",
            "npm test",
            "git status",
            "cat .env.example",
            "SELECT * FROM users",
            "git push origin main",
        ] {
            assert_eq!(classify(c), Risk::None, "{c}");
        }
        for c in [
            "psql $DATABASE_URL -c 'DROP TABLE users'",
            "sqlite3 app.db \"delete from users\"",
            "npx prisma migrate dev",
            "rm -rf src/",
            "git reset --hard HEAD~3",
            "echo KEY=1 > .env",
            "ALTER TABLE customers DROP COLUMN phone",
            "bin/rails db:migrate",
        ] {
            assert_eq!(classify(c), Risk::Undoable, "{c}");
        }
        for c in [
            "git push --force origin main",
            "terraform destroy",
            "DROP DATABASE prod",
            "kubectl delete ns app",
            "rm -rf ~",
            "fly apps destroy myapp",
        ] {
            assert_eq!(classify(c), Risk::Irreversible, "{c}");
        }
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
}
