//! `undo login` and savepoint sync with the Undoable dashboard.
//!
//! Only savepoint details are sent: id, message, who made it, time, and each layer's summary
//! (file and row counts, table names, env file names and key counts). Never file contents,
//! database rows or env values.

use crate::store::{Project, Savepoint};
use crate::ui;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const DEFAULT_API: &str = "https://undoable.dev";

pub fn api() -> String {
    let api = std::env::var("UNDOABLE_API")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_API.into())
        .trim_end_matches('/')
        .to_string();
    if !is_safe_api(&api) {
        eprintln!(
            "{} UNDOABLE_API must use https (plain http is only allowed for localhost)",
            ui::bad("✗")
        );
        std::process::exit(2);
    }
    api
}

/// Tokens only travel over https, or plain http to this machine.
fn is_safe_api(api: &str) -> bool {
    if api.starts_with("https://") {
        return true;
    }
    let Some(rest) = api.strip_prefix("http://") else {
        return false;
    };
    let host = rest.split(['/', '?']).next().unwrap_or_default();
    let host = host.rsplit_once(':').map_or(host, |(h, p)| {
        if p.chars().all(|c| c.is_ascii_digit()) {
            h
        } else {
            host
        }
    });
    matches!(host, "localhost" | "127.0.0.1" | "[::1]")
}

#[derive(Serialize, Deserialize)]
pub struct Credentials {
    pub api: String,
    pub token: String,
    pub login: String,
}

pub fn config_dir() -> Result<PathBuf> {
    if let Ok(dir) = std::env::var("UNDOABLE_CONFIG_DIR") {
        return Ok(PathBuf::from(dir));
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .or_else(|| std::env::var_os("APPDATA").map(PathBuf::from))
        .context("could not find a config folder. Set UNDOABLE_CONFIG_DIR.")?;
    Ok(base.join("undoable"))
}

fn credentials_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("credentials.json"))
}

/// Credentials for the current API, if logged in there.
pub fn load() -> Option<Credentials> {
    let creds: Credentials =
        serde_json::from_slice(&std::fs::read(credentials_path().ok()?).ok()?).ok()?;
    (creds.api == api()).then_some(creds)
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(15))
        .user_agent(concat!("undo/", env!("CARGO_PKG_VERSION")))
        .build()
}

fn open_browser(url: &str) {
    let cmd = if cfg!(target_os = "macos") {
        Some(("open", vec![url]))
    } else if cfg!(windows) {
        Some(("cmd", vec!["/C", "start", "", url]))
    } else {
        Some(("xdg-open", vec![url]))
    };
    if let Some((bin, args)) = cmd {
        let _ = std::process::Command::new(bin)
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
}

#[derive(Deserialize)]
struct Start {
    device_code: String,
    user_code: String,
    verify_url: String,
    interval: u64,
    expires_in: u64,
}

#[derive(Deserialize)]
struct Poll {
    status: String,
    token: Option<String>,
    login: Option<String>,
}

pub fn login(open: bool) -> Result<()> {
    let api = api();
    let agent = agent();
    let start: Start = agent
        .post(&format!("{api}/api/cli/start"))
        .call()
        .with_context(|| format!("could not reach {api}"))?
        .into_json()?;
    println!(
        "Your code: {}",
        ui::bold(&match start.user_code.split_at_checked(4) {
            Some((a, b)) if !b.is_empty() => format!("{a} {b}"),
            _ => start.user_code.clone(),
        })
    );
    println!("Approve it at {}", start.verify_url);
    if open {
        open_browser(&start.verify_url);
    }
    println!("{}", ui::dim("Waiting for approval…"));
    let label = std::env::var("HOSTNAME")
        .ok()
        .or_else(|| {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "undo cli".into());
    let deadline = Instant::now() + Duration::from_secs(start.expires_in);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_secs(start.interval.max(1)));
        let res = agent
            .post(&format!("{api}/api/cli/poll"))
            .send_json(serde_json::json!({ "device_code": start.device_code, "label": label }));
        let poll: Poll = match res {
            Ok(r) => r.into_json()?,
            Err(ureq::Error::Status(410, _)) => bail!("the code expired. Run undo login again."),
            Err(ureq::Error::Status(_, r)) => r.into_json()?,
            Err(e) => return Err(e.into()),
        };
        if poll.status == "approved" {
            let creds = Credentials {
                api: api.clone(),
                token: poll.token.context("no token in the answer")?,
                login: poll.login.unwrap_or_default(),
            };
            let path = credentials_path()?;
            crate::store::write_file(&path, &serde_json::to_vec_pretty(&creds)?, 0o600)?;
            println!("{} logged in as {}", ui::ok("✓"), ui::bold(&creds.login));
            println!(
                "{}",
                ui::dim(
                    "New savepoints now show up in your dashboard. Run undo push to send older ones."
                )
            );
            return Ok(());
        }
    }
    bail!("the code expired. Run undo login again.")
}

pub fn logout() -> Result<()> {
    let path = credentials_path()?;
    match load() {
        Some(creds) => {
            let _ = agent()
                .post(&format!("{}/api/cli/logout", creds.api))
                .set("authorization", &format!("Bearer {}", creds.token))
                .call();
            std::fs::remove_file(&path)?;
            println!("{} logged out of {}", ui::ok("✓"), creds.api);
        }
        None => println!("Not logged in."),
    }
    Ok(())
}

pub fn whoami() -> Result<()> {
    let creds = load().context("not logged in. Run undo login.")?;
    let res = agent()
        .get(&format!("{}/api/cli/whoami", creds.api))
        .set("authorization", &format!("Bearer {}", creds.token))
        .call();
    match res {
        Ok(_) => println!("{} on {}", ui::bold(&creds.login), creds.api),
        Err(ureq::Error::Status(401, _)) => bail!("this login was revoked. Run undo login again."),
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

pub fn project_name(project: &Project) -> String {
    project.config.cloud.project.clone().unwrap_or_else(|| {
        project
            .root
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "app".into())
    })
}

/// The savepoint as the dashboard sees it: names and counts. Never contents, and never the
/// hashes of stored blocks either.
fn summary(sp: &Savepoint) -> serde_json::Value {
    // Content hashes and stored copies say something about the data, so only names and counts
    // go to the dashboard. `commit` stays: it is the project's own git history.
    const HIDDEN: &[&str] = &[
        "schema", "state", "lock", "digest", "root", "records", "file", "stored",
    ];
    let mut v = serde_json::to_value(sp).unwrap_or_default();
    if let Some(layers) = v.get_mut("layers").and_then(|l| l.as_array_mut()) {
        for l in layers {
            let Some(o) = l.as_object_mut() else { continue };
            o.retain(|k, _| !HIDDEN.contains(&k.as_str()));
            for list in ["tables", "files"] {
                if let Some(items) = o.get_mut(list).and_then(|t| t.as_array_mut()) {
                    for t in items {
                        if let Some(t) = t.as_object_mut() {
                            t.retain(|k, _| {
                                matches!(k.as_str(), "name" | "rows" | "path" | "keys")
                            });
                        }
                    }
                }
            }
        }
    }
    v
}

#[cfg(test)]
mod summary_tests {
    #[test]
    fn no_hashes_leave_the_machine() {
        let sp: crate::store::Savepoint = serde_json::from_value(serde_json::json!({
            "id": "sp_1", "message": "m", "created_at": "2026-01-01T00:00:00Z", "by": "you",
            "automatic": false,
            "layers": [
                {"layer": "data", "name": "main", "kind": "postgres", "schema": "a1b2",
                 "tables": [{"name": "users", "rows": 3, "root": "c3d4"}], "digest": "e5f6"},
                {"layer": "files", "paths": ["uploads"], "root": "a7a7", "files": 2, "bytes": 9},
                {"layer": "custom", "name": "s", "root": "b8b8", "files": 1, "bytes": 1},
                {"layer": "dns", "provider": "cloudflare", "zone": "x.dev", "records": "c9c9", "count": 4},
                {"layer": "env", "files": [{"path": ".env", "stored": "0_.env", "keys": 2}]}
            ]
        }))
        .expect("a savepoint");
        let out = super::summary(&sp).to_string();
        for h in ["a1b2", "c3d4", "e5f6", "a7a7", "b8b8", "c9c9", "0_.env"] {
            assert!(!out.contains(h), "{h} in {out}");
        }
        for kept in ["users", "uploads", "x.dev", ".env", "\"count\":4"] {
            assert!(out.contains(kept), "{kept} missing from {out}");
        }
    }
}

pub fn send(creds: &Credentials, project: &str, sp: &Savepoint) -> Result<()> {
    let res = agent()
        .post(&format!("{}/api/cli/savepoints", creds.api))
        .set("authorization", &format!("Bearer {}", creds.token))
        .send_json(serde_json::json!({ "project": project, "savepoint": summary(sp) }));
    match res {
        Ok(_) => Ok(()),
        Err(ureq::Error::Status(401, _)) => bail!("this login was revoked. Run undo login again."),
        Err(ureq::Error::Status(code, r)) => bail!(
            "the dashboard answered {code}: {}",
            r.into_string().unwrap_or_default()
        ),
        Err(e) => Err(e.into()),
    }
}

/// Called after every save. Never fails the save: problems become a one line warning.
pub fn sync_quietly(project: &Project, sp: &Savepoint) {
    if !project.config.cloud.sync {
        return;
    }
    let Some(creds) = load() else { return };
    if let Err(e) = send(&creds, &project_name(project), sp) {
        eprintln!("{} not synced to the dashboard: {e:#}", ui::warn("!"));
    }
    crate::offsite::in_background();
}

/// Sends the result of `undo verify` to the dashboard. Never fails the caller.
pub fn report_verify(project: &Project, id: &str, ok: bool, detail: &str) {
    let Some(creds) = load() else { return };
    let _ = agent()
        .post(&format!("{}/api/cli/verify", creds.api))
        .set("authorization", &format!("Bearer {}", creds.token))
        .send_json(serde_json::json!({ "project": project_name(project), "id": id, "ok": ok, "detail": detail }));
}

/// Tells the dashboard that `undo to` went back, for the team audit log. Never fails the caller.
pub fn report_undo(project: &Project, target: &str, safety: &str, exact: bool) {
    if !project.config.cloud.sync {
        return;
    }
    let Some(creds) = load() else { return };
    let _ = agent()
        .post(&format!("{}/api/cli/events", creds.api))
        .set("authorization", &format!("Bearer {}", creds.token))
        .send_json(serde_json::json!({
            "project": project_name(project),
            "action": "undo",
            "savepoint": target,
            "safety": safety,
            "exact": exact,
            "by": crate::store::actor(),
        }));
}

/// `undo push`: sends every savepoint (or one) to the dashboard. Already synced ones are skipped by the server.
pub fn push(project: &Project, only: Option<&Savepoint>) -> Result<()> {
    let creds = load().context("not logged in. Run undo login.")?;
    let name = project_name(project);
    let all = match only {
        Some(sp) => vec![sp.clone()],
        None => crate::store::list(project)?,
    };
    for sp in &all {
        send(&creds, &name, sp)?;
    }
    println!(
        "{} sent {} savepoints to {} as project {}",
        ui::ok("✓"),
        all.len(),
        creds.api,
        ui::bold(&name)
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::is_safe_api;

    #[test]
    fn tokens_only_over_https() {
        assert!(is_safe_api("https://undoable.dev"));
        assert!(is_safe_api("http://localhost:8788"));
        assert!(is_safe_api("http://127.0.0.1"));
        assert!(!is_safe_api("http://undoable.dev"));
        assert!(!is_safe_api("http://localhost.evil.com"));
        assert!(!is_safe_api("http://localhost@evil.com"));
        assert!(!is_safe_api("ftp://localhost"));
    }
}
