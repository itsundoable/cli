//! `undo verify`: proves a savepoint can actually be restored, instead of hoping it can.
//!
//! Code: the saved commit and every file in it are still in git. Env: each stored copy is there
//! with the same keys. SQLite: the stored database passes `integrity_check` and has the row counts
//! recorded at save time. Postgres: `pg_restore` can read the whole dump. Databases stored as
//! state trees: every block is there, matches its hash, and the rows add up. Offsite: the copy
//! downloads, decrypts and holds this savepoint.

use crate::store::{self, Layer, Project, Savepoint};
use crate::{cloud, envfiles, offsite, sqlite, ui};
use anyhow::{Context, Result, bail};
use std::process::Command;

fn check(project: &Project, sp: &Savepoint) -> Vec<(String, Result<String>)> {
    let dir = project.savepoint_dir(&sp.id);
    let mut out = vec![];
    for layer in &sp.layers {
        let r = match layer {
            Layer::Code { commit, files, .. } => (|| {
                let o = Command::new("git")
                    .current_dir(&project.root)
                    .args(["ls-tree", "-r", "--name-only", commit])
                    .output()?;
                if !o.status.success() {
                    bail!(
                        "commit {} is missing from git",
                        commit.get(..10).unwrap_or(commit)
                    );
                }
                let n = String::from_utf8_lossy(&o.stdout).lines().count();
                if n != *files {
                    bail!("{n} files, expected {files}");
                }
                let o = Command::new("git")
                    .current_dir(&project.root)
                    .args(["rev-list", "--objects", "--missing=print", commit])
                    .output()?;
                if String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .any(|l| l.starts_with('?'))
                {
                    bail!("some file contents are missing from git");
                }
                Ok(format!("{files} files readable"))
            })(),
            Layer::Env { files } => (|| {
                for f in files {
                    if let Some(stored) = &f.stored {
                        let text = std::fs::read_to_string(dir.join(stored))
                            .with_context(|| format!("{} is missing", f.path))?;
                        let keys = envfiles::parse(&text).len();
                        if keys != f.keys {
                            bail!("{} has {keys} keys, expected {}", f.path, f.keys);
                        }
                    }
                }
                Ok(format!("{} files intact", files.len()))
            })(),
            Layer::Sqlite { file, tables, .. } => (|| {
                let snap = sqlite::Snapshot::open(&dir.join(file))?;
                let conn = sqlite::open_ro(snap.path())?;
                let ok: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
                if ok != "ok" {
                    bail!("integrity check: {ok}");
                }
                let now = sqlite::marks(&conn)?;
                for t in tables {
                    let rows = now.iter().find(|m| m.name == t.name).map(|m| m.rows);
                    if rows != Some(t.rows) {
                        bail!("table {} has {rows:?} rows, expected {}", t.name, t.rows);
                    }
                }
                let rows: i64 = tables.iter().map(|t| t.rows).sum();
                Ok(format!(
                    "{} tables, {rows} rows, integrity ok",
                    tables.len()
                ))
            })(),
            Layer::Data { schema, tables, .. } => (|| {
                let objs = crate::objects::Objects::open(project)?;
                let (n, rows) = crate::data::verify(&objs, schema, tables)?;
                Ok(format!("{n} tables, {rows} rows, every block intact"))
            })(),
            Layer::Infra { .. } => crate::objects::Objects::open(project)
                .and_then(|objs| crate::infra::verify(&objs, layer)),
            Layer::Dns { .. } => crate::objects::Objects::open(project)
                .and_then(|objs| crate::dns::verify(&objs, layer)),
            Layer::Files { .. } => crate::files::verify(project, layer),
            Layer::Custom { .. } => crate::custom::verify(project, layer),
            Layer::Postgres { file, bytes, .. } => (|| {
                let path = dir.join(file);
                let size = std::fs::metadata(&path)
                    .context("the dump is missing")?
                    .len();
                if size != *bytes {
                    bail!("the dump is {size} bytes, expected {bytes}");
                }
                let o = Command::new("pg_restore")
                    .arg("--list")
                    .arg(&path)
                    .output()
                    .context("pg_restore is not installed")?;
                if !o.status.success() {
                    bail!("{}", String::from_utf8_lossy(&o.stderr).trim());
                }
                let objects = String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .filter(|l| !l.starts_with(';') && !l.trim().is_empty())
                    .count();
                Ok(format!("dump readable, {objects} objects"))
            })(),
        };
        out.push((layer.label(), r));
    }
    if offsite::is_offsite(project, &sp.id)
        && let Some(creds) = cloud::load()
    {
        let r = offsite::download(&creds, project, &sp.id).and_then(|plain| {
            let entries = offsite::unpack(&plain)?;
            let manifest = entries
                .iter()
                .find(|(p, _)| p == "savepoint.json")
                .context("the copy has no savepoint details")?;
            let copy: Savepoint = serde_json::from_slice(&manifest.1)?;
            if copy.id != sp.id {
                bail!("the copy holds {}", copy.id);
            }
            Ok(format!(
                "downloaded and decrypted, {} KB",
                plain.len() / 1024
            ))
        });
        out.push(("offsite".into(), r));
    }
    out
}

/// Checks one savepoint (default: the newest) or all of them. Returns false if any failed.
pub fn run(project: &Project, wanted: Option<&str>, all: bool, quiet: bool) -> Result<bool> {
    let list = if all {
        store::list(project)?
    } else {
        let newest = store::list(project)?
            .into_iter()
            .last()
            .context("there are no savepoints yet")?;
        vec![match wanted {
            Some(w) => store::resolve(project, w)?,
            None => newest,
        }]
    };
    let mut good = true;
    for sp in &list {
        let results = check(project, sp);
        let ok = results.iter().all(|(_, r)| r.is_ok());
        good &= ok;
        let detail = results
            .iter()
            .map(|(l, r)| match r {
                Ok(m) => format!("{l}: {m}"),
                Err(e) => format!("{l}: FAILED {e:#}"),
            })
            .collect::<Vec<_>>()
            .join("; ");
        cloud::report_verify(project, &sp.id, ok, &detail);
        let failed: Vec<_> = results.iter().filter(|(_, r)| r.is_err()).collect();
        if quiet && failed.is_empty() {
            continue;
        }
        println!(
            "{} {} {}",
            if ok { ui::ok("✓") } else { ui::bad("✗") },
            ui::bold(&sp.id),
            ui::dim(&sp.message)
        );
        for (layer, r) in &results {
            match r {
                Ok(m) => println!("  {} {:<9} {}", ui::ok("✓"), layer, ui::dim(m)),
                Err(e) => println!("  {} {:<9} {e:#}", ui::bad("✗"), layer),
            }
        }
    }
    Ok(good)
}
