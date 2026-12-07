//! Save, go back and compare, across every layer in the config.

use crate::config::DatabaseKind;
use crate::store::{self, Layer, Project, Savepoint};
use crate::{code, envfiles, postgres, sqlite};
use anyhow::{Context, Result};
use std::time::{Duration, Instant};

pub fn save(project: &Project, message: &str, automatic: bool) -> Result<(Savepoint, Duration)> {
    let start = Instant::now();
    store::private_dir(&project.data_dir())?;
    std::fs::create_dir_all(project.savepoints_dir())?;
    let id = store::new_id(project);
    // Written under a hidden name and renamed at the end, so a failed save never looks like a savepoint.
    let partial = project.savepoints_dir().join(format!(".{id}.partial"));
    std::fs::create_dir_all(&partial)?;
    let result = (|| -> Result<Vec<Layer>> {
        let mut layers = vec![];
        if project.config.code.enabled {
            layers.push(code::save(project, &id, message).context("saving code")?);
        }
        if !project.config.env.files.is_empty() {
            layers.push(envfiles::save(project, &partial).context("saving env files")?);
        }
        for db in &project.config.database {
            let layer = match db.kind {
                DatabaseKind::Sqlite => sqlite::save(
                    project,
                    &db.name,
                    db.path.as_deref().unwrap_or_default(),
                    &partial,
                ),
                DatabaseKind::Postgres => postgres::save(
                    project,
                    &db.name,
                    db.url.as_deref().unwrap_or_default(),
                    &partial,
                ),
            };
            layers.push(layer.with_context(|| format!("saving database \"{}\"", db.name))?);
        }
        Ok(layers)
    })();
    let layers = match result {
        Ok(l) => l,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&partial);
            return Err(e);
        }
    };
    let sp = Savepoint {
        id: id.clone(),
        message: message.to_string(),
        created_at: chrono::Utc::now(),
        by: if automatic {
            "undoable".into()
        } else {
            store::actor()
        },
        automatic,
        layers,
    };
    store::write_manifest(&partial, &sp)?;
    store::seal(&partial)?;
    std::fs::rename(&partial, project.savepoint_dir(&id))?;
    Ok((sp, start.elapsed()))
}

pub struct Restored {
    pub safety: Savepoint,
    pub lines: Vec<(String, String)>,
    pub notes: Vec<String>,
    pub took: Duration,
}

/// Saves the present first (so going back can itself be undone), then restores each layer.
pub fn go_to(project: &Project, target: &Savepoint, keep_new: bool) -> Result<Restored> {
    let start = Instant::now();
    let (safety, _) = save(project, &format!("before undo to {}", target.id), true)
        .context("could not save the current state, so nothing was changed")?;
    let target_dir = project.savepoint_dir(&target.id);
    let safety_dir = project.savepoint_dir(&safety.id);
    let mut lines = vec![];
    let mut notes = vec![];

    for layer in &target.layers {
        match layer {
            Layer::Code { commit, .. } => {
                let current = safety.layers.iter().find_map(|l| {
                    if let Layer::Code { commit, .. } = l {
                        Some(commit.clone())
                    } else {
                        None
                    }
                });
                match current {
                    Some(current) => {
                        let r = code::restore(project, commit, &current)?;
                        let mut msg = format!("{} files in place", r.written);
                        if r.removed > 0 {
                            msg += &format!(
                                ", {} new {} removed",
                                r.removed,
                                if r.removed == 1 { "file" } else { "files" }
                            );
                        }
                        lines.push(("code".into(), msg));
                    }
                    None => notes.push(
                        "code is no longer enabled in undoable.toml, so it was left as is".into(),
                    ),
                }
            }
            Layer::Env { files } => {
                let changed = envfiles::restore(project, &target_dir, files)?;
                lines.push((
                    "env".into(),
                    if changed.is_empty() {
                        "no changes".into()
                    } else {
                        changed.join(", ")
                    },
                ));
            }
            Layer::Sqlite {
                name,
                path,
                file,
                tables,
            } => {
                let current = safety
                    .layers
                    .iter()
                    .find_map(|l| match l {
                        Layer::Sqlite { name: n, file, .. } if n == name => {
                            Some(safety_dir.join(file))
                        }
                        _ => None,
                    })
                    .unwrap_or_default();
                let r = sqlite::restore(
                    project,
                    path,
                    &target_dir.join(file),
                    &current,
                    tables,
                    keep_new,
                )?;
                let mut msg = if keep_new {
                    format!("{} new rows kept", r.kept)
                } else {
                    "restored exactly, new rows dropped".into()
                };
                if r.skipped > 0 {
                    msg += &format!(", {} skipped because their key was taken", r.skipped);
                }
                lines.push((format!("db {name}"), msg));
            }
            Layer::Postgres { name, file, .. } => {
                let db = project
                    .config
                    .database
                    .iter()
                    .find(|d| &d.name == name && d.kind == DatabaseKind::Postgres)
                    .with_context(|| {
                        format!("database \"{name}\" is no longer in undoable.toml")
                    })?;
                let r = postgres::restore(
                    project,
                    db.url.as_deref().unwrap_or_default(),
                    &target_dir.join(file),
                    keep_new,
                )?;
                lines.push((
                    format!("db {name}"),
                    if keep_new {
                        format!("{} new rows kept", r.kept)
                    } else {
                        "restored exactly, new rows dropped".into()
                    },
                ));
                if r.skipped_tables > 0 {
                    notes.push(format!(
                        "{name}: new rows in {} tables could not come back because they point at rows the savepoint does not have. They are in the safety savepoint {}.",
                        r.skipped_tables, safety.id
                    ));
                }
            }
        }
    }
    Ok(Restored {
        safety,
        lines,
        notes,
        took: start.elapsed(),
    })
}
