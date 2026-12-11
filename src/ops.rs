//! Save, go back and compare, across every layer in the config.

use crate::config::{DatabaseConfig, DatabaseKind};
use crate::objects::Objects;
use crate::store::{self, Layer, Project, Savepoint};
use crate::{code, custom, data, dns, envfiles, files, infra, pgdump, sqlite};
use anyhow::{Context, Result};
use std::time::{Duration, Instant};

pub fn save(project: &Project, message: &str, automatic: bool) -> Result<(Savepoint, Duration)> {
    let start = Instant::now();
    project.ensure_data_dir()?;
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
        if !project.config.files.paths.is_empty() {
            layers.push(files::save(project).context("saving files")?);
        }
        if !project.config.database.is_empty() {
            let objs = Objects::open(project)?;
            let history = store::list(project).unwrap_or_default();
            for db in &project.config.database {
                layers.push(
                    save_db(project, &objs, db, &history)
                        .with_context(|| format!("saving database \"{}\"", db.name))?,
                );
            }
        }
        // Infra state. A tool that is missing or logged out skips its layer with a note.
        if !project.config.infra.is_empty() {
            let objs = Objects::open(project)?;
            for ic in &project.config.infra {
                layers.extend(infra::save(project, &objs, ic));
            }
        }
        // DNS zones. A missing token skips the zone with a note.
        if !project.config.dns.is_empty() {
            let objs = Objects::open(project)?;
            for dc in &project.config.dns {
                layers.extend(dns::save(project, &objs, dc));
            }
        }
        // Custom sources. One that fails or is not approved is left out with a note.
        if !project.config.custom.is_empty() {
            let objs = Objects::open(project)?;
            layers.extend(custom::save(project, &objs));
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

fn kind_name(k: DatabaseKind) -> &'static str {
    match k {
        DatabaseKind::Sqlite => "sqlite",
        DatabaseKind::Postgres => "postgres",
        DatabaseKind::Mysql => "mysql",
        DatabaseKind::Redis => "redis",
        DatabaseKind::Mongodb => "mongodb",
    }
}

/// The newest stored snapshot of this database, so unchanged data is not read again.
fn previous(objs: &Objects, db: &DatabaseConfig, history: &[Savepoint]) -> Option<data::Prev> {
    history.iter().rev().find_map(|sp| {
        sp.layers.iter().find_map(|l| match l {
            Layer::Data {
                name,
                kind,
                schema,
                tables,
                digest,
            } if name == &db.name && kind == kind_name(db.kind) => {
                data::load_schema(objs, schema).ok().map(|s| data::Prev {
                    schema_obj: schema.clone(),
                    schema: s,
                    tables: tables.clone(),
                    digest: digest.clone(),
                })
            }
            _ => None,
        })
    })
}

fn save_db(
    project: &Project,
    objs: &Objects,
    db: &DatabaseConfig,
    history: &[Savepoint],
) -> Result<Layer> {
    let mut drv = data::connect(project, db)?;
    let prev = previous(objs, db, history);
    let snap = data::capture(drv.as_mut(), objs, prev.as_ref())?;
    Ok(Layer::Data {
        name: db.name.clone(),
        kind: kind_name(db.kind).into(),
        schema: snap.schema_obj,
        tables: snap.tables,
        digest: snap.digest,
    })
}

/// The database as it is now, as a snapshot (stored, so the next save can reuse it).
pub fn snapshot_now(
    project: &Project,
    objs: &Objects,
    name: &str,
) -> Result<(data::Schema, Vec<data::TableState>)> {
    let db = project
        .config
        .database
        .iter()
        .find(|d| d.name == name)
        .with_context(|| format!("database \"{name}\" is no longer in undoable.toml"))?;
    let history = store::list(project).unwrap_or_default();
    let mut drv = data::connect(project, db)?;
    let snap = data::capture(drv.as_mut(), objs, previous(objs, db, &history).as_ref())?;
    Ok((snap.schema, snap.tables))
}

pub struct Restored {
    pub safety: Savepoint,
    pub lines: Vec<(String, String)>,
    pub notes: Vec<String>,
    /// Layers where something could not come back (rows skipped, objects not recreated, a
    /// custom import that failed). Zero means everything is as it was in the savepoint.
    pub problems: u32,
    pub took: Duration,
}

/// Saves the present first (so going back can itself be undone), then restores each layer.
pub fn go_to(project: &Project, target: &Savepoint, keep_new: bool) -> Result<Restored> {
    let start = Instant::now();
    let (safety, _) = save(project, &format!("before undo to {}", target.id), true)
        .context("could not save the current state, so nothing was changed")?;
    let target_dir = project.savepoint_dir(&target.id);
    let mut lines = vec![];
    let mut notes = vec![];
    let mut problems = 0u32;
    // Layers before a failing one are already back: point at the way out.
    let r = restore_layers(
        project,
        target,
        &safety,
        &target_dir,
        keep_new,
        &mut lines,
        &mut notes,
        &mut problems,
    );
    if let Err(e) = r {
        return Err(e.context(format!(
            "undo stopped part way. To return to how everything was before it, run: undo to {}",
            safety.id
        )));
    }
    Ok(Restored {
        safety,
        lines,
        notes,
        problems,
        took: start.elapsed(),
    })
}

#[allow(clippy::too_many_arguments)]
fn restore_layers(
    project: &Project,
    target: &Savepoint,
    safety: &Savepoint,
    target_dir: &std::path::Path,
    keep_new: bool,
    lines: &mut Vec<(String, String)>,
    notes: &mut Vec<String>,
    problems: &mut u32,
) -> Result<()> {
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
                let changed = envfiles::restore(project, target_dir, files)?;
                lines.push((
                    "env".into(),
                    if changed.is_empty() {
                        "no changes".into()
                    } else {
                        changed.join(", ")
                    },
                ));
            }
            Layer::Files { .. } => {
                let (msg, n) = files::go_to(project, layer, safety)?;
                lines.push(("files".into(), msg));
                notes.extend(n);
            }
            Layer::Custom { name, .. } => match custom::go_to(project, layer, safety) {
                Ok((msg, n)) => {
                    lines.push((format!("custom {name}"), msg));
                    notes.extend(n);
                }
                // The rest has gone back already; say what failed instead of stopping half way.
                Err(e) => {
                    *problems += 1;
                    notes.push(format!("custom {name} did not go back: {e:#}"));
                }
            },
            Layer::Data {
                name,
                schema,
                tables,
                ..
            } => {
                let objs = Objects::open(project)?;
                let db = project
                    .config
                    .database
                    .iter()
                    .find(|d| &d.name == name)
                    .with_context(|| {
                        format!("database \"{name}\" is no longer in undoable.toml")
                    })?;
                let target_schema = data::load_schema(&objs, schema)?;
                let (cur_schema, cur_tables) = match safety.layers.iter().find_map(|l| match l {
                    Layer::Data {
                        name: n,
                        schema,
                        tables,
                        ..
                    } if n == name => Some((schema, tables)),
                    _ => None,
                }) {
                    Some((s, t)) => (data::load_schema(&objs, s)?, t.clone()),
                    None => (data::Schema::default(), vec![]),
                };
                // Earlier snapshots of this database, newest first, to tell new rows from old ones.
                let older: Vec<Vec<data::TableState>> = store::list(project)?
                    .into_iter()
                    .rev()
                    .filter(|sp| sp.created_at < target.created_at)
                    .filter_map(|sp| {
                        sp.layers.into_iter().find_map(|l| match l {
                            Layer::Data {
                                name: n, tables, ..
                            } if &n == name => Some(tables),
                            _ => None,
                        })
                    })
                    .take(10)
                    .collect();
                // Only needed to tell new rows from old ones, so not with --exact, and only for
                // tables that changed since the savepoint.
                let seen = if keep_new {
                    let changed: Vec<data::TableState> = tables
                        .iter()
                        .filter(|t| {
                            !cur_tables
                                .iter()
                                .any(|c| c.name == t.name && c.root == t.root)
                        })
                        .cloned()
                        .collect();
                    data::seen_before(&objs, &changed, &older)?
                } else {
                    data::Seen::new()
                };
                let schema_changes = data::schema_changes(&cur_schema, &target_schema).len();
                let mut drv = data::connect(project, db)?;
                let r = data::restore(
                    drv.as_mut(),
                    &objs,
                    (&target_schema, tables),
                    (&cur_schema, &cur_tables),
                    keep_new,
                    &seen,
                )
                .with_context(|| format!("putting database \"{name}\" back"))?;
                let mut msg = if r.back == 0 && schema_changes == 0 {
                    "no changes".to_string()
                } else if r.back == 0 {
                    format!(
                        "{schema_changes} schema {}",
                        if schema_changes == 1 {
                            "change"
                        } else {
                            "changes"
                        }
                    )
                } else {
                    format!(
                        "{} {} back",
                        r.back,
                        match (db.kind, r.back == 1) {
                            (DatabaseKind::Redis, true) => "key",
                            (DatabaseKind::Redis, false) => "keys",
                            (DatabaseKind::Mongodb, true) => "document",
                            (DatabaseKind::Mongodb, false) => "documents",
                            (_, true) => "row",
                            (_, false) => "rows",
                        }
                    )
                };
                if r.back > 0 && schema_changes > 0 {
                    msg += &format!(
                        ", {schema_changes} schema {}",
                        if schema_changes == 1 {
                            "change"
                        } else {
                            "changes"
                        }
                    );
                }
                if keep_new && r.kept > 0 {
                    msg += &format!(", {} new kept", r.kept);
                }
                if r.skipped > 0 {
                    msg += &format!(", {} skipped", r.skipped);
                }
                if r.skipped > 0 || r.notes.iter().any(|n| !n.starts_with(data::INFO)) {
                    *problems += 1;
                }
                lines.push((format!("db {name}"), msg));
                for n in r.notes {
                    notes.push(match n.strip_prefix(data::INFO) {
                        Some(rest) => format!("{}{name}: {rest}", data::INFO),
                        None => format!("{name}: {n}"),
                    });
                }
            }
            Layer::Sqlite {
                name,
                path,
                file,
                tables,
            } => {
                let current = sqlite::live_copy(project, path)?;
                let r = sqlite::restore(
                    project,
                    path,
                    &target_dir.join(file),
                    current
                        .as_ref()
                        .map(|c| c.path())
                        .unwrap_or(std::path::Path::new("")),
                    tables,
                    keep_new,
                )?;
                let mut msg = if keep_new {
                    format!("{} new rows kept", r.kept)
                } else {
                    "restored exactly, new rows dropped".into()
                };
                if r.skipped > 0 {
                    *problems += 1;
                    msg += &format!(", {} skipped because their key was taken", r.skipped);
                }
                lines.push((format!("db {name}"), msg));
            }
            Layer::Infra { tool, dir, .. } => {
                let objs = Objects::open(project)?;
                let current = safety.layers.iter().find(
                    |l| matches!(l, Layer::Infra { tool: t, dir: d, .. } if t == tool && d == dir),
                );
                let (name, msg, n) = infra::restore(project, &objs, target, layer, current)?;
                lines.push((name, msg));
                notes.extend(n);
            }
            Layer::Dns { zone, provider, .. } => {
                let objs = Objects::open(project)?;
                let current = safety.layers.iter().find(
                    |l| matches!(l, Layer::Dns { zone: z, provider: p, .. } if z == zone && p == provider),
                );
                let (name, msg, n) = dns::restore(project, &objs, target, layer, current)?;
                lines.push((name, msg));
                if !n.is_empty() {
                    *problems += 1;
                }
                notes.extend(n);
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
                let r = pgdump::restore(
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
                    *problems += 1;
                    notes.push(format!(
                        "{name}: new rows in {} tables could not come back because they point at rows the savepoint does not have. They are in the safety savepoint {}.",
                        r.skipped_tables, safety.id
                    ));
                }
            }
        }
    }
    Ok(())
}
