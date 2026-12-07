//! SQLite layer. Saving uses SQLite's online backup, so it is safe while the app is running.
//! Going back restores the backup, then copies rows created after the savepoint (rowid above the
//! saved maximum) from the pre restore copy, so signups that came in meanwhile are kept.

use crate::store::{Layer, Project, TableMark};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, DatabaseName, OpenFlags};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

fn q(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn tables(conn: &Connection, schema: &str) -> Result<Vec<String>> {
    let sql = format!(
        "SELECT name FROM {schema}.sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name"
    );
    let mut stmt = conn.prepare(&sql)?;
    let names = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(names)
}

pub fn marks(conn: &Connection) -> Result<Vec<TableMark>> {
    let mut out = vec![];
    for name in tables(conn, "main")? {
        let with_rowid = conn.query_row(
            &format!("SELECT count(*), max(rowid) FROM {}", q(&name)),
            [],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?)),
        );
        let mark = match with_rowid {
            Ok((rows, max)) => TableMark {
                name,
                rows,
                max_rowid: Some(max.unwrap_or(0)),
            },
            Err(_) => {
                let rows =
                    conn.query_row(&format!("SELECT count(*) FROM {}", q(&name)), [], |r| {
                        r.get(0)
                    })?;
                TableMark {
                    name,
                    rows,
                    max_rowid: None,
                }
            }
        };
        out.push(mark);
    }
    Ok(out)
}

pub fn open_ro(path: &Path) -> Result<Connection> {
    Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("could not open {}", path.display()))
}

/// A savepoint copy ready for SQLite to open. Compressed copies (`.sqlite.gz`) are unpacked to a
/// private temporary file that is removed when this is dropped. Older copies are used in place.
pub struct Snapshot {
    path: PathBuf,
    temp: bool,
}

impl Snapshot {
    pub fn open(stored: &Path) -> Result<Self> {
        if stored.extension().is_none_or(|e| e != "gz") {
            return Ok(Self {
                path: stored.to_path_buf(),
                temp: false,
            });
        }
        let path = temp_path("restore")?;
        let mut out = private_file(&path)?;
        let file = std::fs::File::open(stored)
            .with_context(|| format!("could not open {}", stored.display()))?;
        let copied = std::io::copy(&mut flate2::read::GzDecoder::new(file), &mut out);
        let snap = Self { path, temp: true };
        copied.with_context(|| format!("{} is damaged", stored.display()))?;
        Ok(snap)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        if self.temp {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn temp_path(what: &str) -> Result<PathBuf> {
    let mut r = [0u8; 8];
    getrandom::getrandom(&mut r).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
    Ok(std::env::temp_dir().join(format!(
        "undoable-{what}-{}.sqlite",
        crate::offsite::hex(&r)
    )))
}

/// A new file only this user can read. Fails rather than follow something already there.
fn private_file(path: &Path) -> Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)
        .with_context(|| format!("could not create {}", path.display()))
}

pub fn save(project: &Project, name: &str, rel: &str, dir: &Path) -> Result<Layer> {
    let src = project.path(rel);
    if !src.is_file() {
        bail!("database \"{name}\" not found at {rel}");
    }
    let conn = open_ro(&src)?;
    let file = format!("db/{name}.sqlite.gz");
    let dest = dir.join(&file);
    std::fs::create_dir_all(dest.parent().unwrap())?;
    // Back up to a private temporary file, then store it compressed.
    let tmp = Snapshot {
        path: temp_path("save")?,
        temp: true,
    };
    conn.backup(DatabaseName::Main, tmp.path(), None)
        .with_context(|| format!("could not back up {rel}"))?;
    let tables = marks(&conn)?;
    let mut z = flate2::write::GzEncoder::new(private_file(&dest)?, flate2::Compression::default());
    let mut raw = std::fs::File::open(tmp.path())?;
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = raw.read(&mut buf)?;
        if n == 0 {
            break;
        }
        z.write_all(&buf[..n])?;
    }
    z.finish()?.sync_all()?;
    Ok(Layer::Sqlite {
        name: name.into(),
        path: rel.into(),
        file,
        tables,
    })
}

struct Column {
    name: String,
    decl: String,
    pk: i64,
}

fn columns(conn: &Connection, schema: &str, table: &str) -> Result<Vec<Column>> {
    let mut stmt = conn.prepare(&format!("PRAGMA {schema}.table_info({})", q(table)))?;
    let cols = stmt
        .query_map([], |r| {
            Ok(Column {
                name: r.get(1)?,
                decl: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                pk: r.get(5)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(cols)
}

#[derive(Default)]
pub struct SqliteRestore {
    pub kept: i64,
    pub skipped: i64,
}

/// `snapshot` is the savepoint copy to go back to, `current` is a copy of the database as it was
/// right before going back. With `keep_new`, rows created after the savepoint are copied over.
pub fn restore(
    project: &Project,
    rel: &str,
    snapshot: &Path,
    current: &Path,
    marks: &[TableMark],
    keep_new: bool,
) -> Result<SqliteRestore> {
    let live = project.path(rel);
    if let Some(parent) = live.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let snapshot = Snapshot::open(snapshot)?;
    let current = if current.is_file() {
        Some(Snapshot::open(current)?)
    } else {
        None
    };
    let mut conn = Connection::open(&live).with_context(|| format!("could not open {rel}"))?;
    conn.restore(
        DatabaseName::Main,
        snapshot.path(),
        None::<fn(rusqlite::backup::Progress)>,
    )
    .with_context(|| format!("could not restore {rel}"))?;
    let mut result = SqliteRestore::default();
    let Some(current) = current.as_ref().filter(|_| keep_new) else {
        return Ok(result);
    };
    let current = current.path();

    conn.execute_batch("PRAGMA foreign_keys = OFF")?;
    let uri = format!("file:{}?mode=ro", current.display());
    conn.execute("ATTACH DATABASE ?1 AS cur", [uri])
        .or_else(|_| {
            conn.execute(
                "ATTACH DATABASE ?1 AS cur",
                [current.to_string_lossy().to_string()],
            )
        })?;
    let now_tables = tables(&conn, "cur")?;
    let tx = conn.transaction()?;
    for m in marks {
        let Some(max) = m.max_rowid else { continue };
        if !now_tables.contains(&m.name) {
            continue;
        }
        let t = q(&m.name);
        let pending: i64 = tx.query_row(
            &format!("SELECT count(*) FROM cur.{t} WHERE rowid > ?1"),
            [max],
            |r| r.get(0),
        )?;
        if pending == 0 {
            continue;
        }
        let then_cols = columns(&tx, "main", &m.name)?;
        let now_cols = columns(&tx, "cur", &m.name)?;
        let shared: Vec<&Column> = then_cols
            .iter()
            .filter(|c| now_cols.iter().any(|n| n.name == c.name))
            .collect();
        if shared.is_empty() {
            result.skipped += pending;
            continue;
        }
        // An INTEGER PRIMARY KEY column is the rowid itself; otherwise carry the rowid explicitly.
        let pks: Vec<&Column> = then_cols.iter().filter(|c| c.pk > 0).collect();
        let alias = pks.len() == 1 && pks[0].decl.eq_ignore_ascii_case("INTEGER");
        let mut list: Vec<String> = shared.iter().map(|c| q(&c.name)).collect();
        if !alias {
            list.insert(0, "rowid".into());
        }
        let list = list.join(", ");
        let n = tx.execute(&format!("INSERT OR IGNORE INTO main.{t} ({list}) SELECT {list} FROM cur.{t} WHERE rowid > ?1"), [max])? as i64;
        result.kept += n;
        result.skipped += pending - n;
    }
    tx.commit()?;
    conn.execute("DETACH DATABASE cur", [])?;
    Ok(result)
}

pub struct TableDiff {
    pub name: String,
    pub then: Option<i64>,
    pub now: Option<i64>,
    pub new_rows: i64,
}

pub fn diff(project: &Project, rel: &str, saved: &[TableMark]) -> Result<Vec<TableDiff>> {
    let live = project.path(rel);
    let now = if live.is_file() {
        marks(&open_ro(&live)?)?
    } else {
        vec![]
    };
    let conn = if live.is_file() {
        Some(open_ro(&live)?)
    } else {
        None
    };
    let mut out = vec![];
    for m in saved {
        let current = now.iter().find(|n| n.name == m.name);
        let new_rows = match (&conn, current, m.max_rowid) {
            (Some(c), Some(_), Some(max)) => c
                .query_row(
                    &format!("SELECT count(*) FROM {} WHERE rowid > ?1", q(&m.name)),
                    [max],
                    |r| r.get(0),
                )
                .unwrap_or(0),
            _ => 0,
        };
        let now_rows = current.map(|c| c.rows);
        if now_rows != Some(m.rows) || new_rows > 0 {
            out.push(TableDiff {
                name: m.name.clone(),
                then: Some(m.rows),
                now: now_rows,
                new_rows,
            });
        }
    }
    for n in &now {
        if !saved.iter().any(|m| m.name == n.name) {
            out.push(TableDiff {
                name: n.name.clone(),
                then: None,
                now: Some(n.rows),
                new_rows: n.rows,
            });
        }
    }
    Ok(out)
}
