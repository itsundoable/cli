//! SQLite (and libSQL files). The file is read inside one read transaction, so a savepoint is
//! consistent while the app keeps writing.

use super::{Col, Driver, Schema, Shape, Table, Val, row_bucket};
use anyhow::{Context, Result};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags, params_from_iter};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub struct Sqlite {
    path: PathBuf,
    conn: Option<Connection>,
}

fn q(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn norm(sql: &str) -> String {
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn to_val(v: ValueRef) -> Val {
    match v {
        ValueRef::Null => Val::Null,
        ValueRef::Integer(i) => Val::Int(i),
        ValueRef::Real(f) => Val::Real(f),
        ValueRef::Text(t) => match std::str::from_utf8(t) {
            Ok(s) => Val::Text(s.to_string()),
            Err(_) => Val::Bytes(t.to_vec()),
        },
        ValueRef::Blob(b) => Val::Bytes(b.to_vec()),
    }
}

fn to_sql(v: &Val) -> rusqlite::types::Value {
    use rusqlite::types::Value;
    match v {
        Val::Null => Value::Null,
        Val::Int(i) => Value::Integer(*i),
        Val::Real(f) => Value::Real(*f),
        Val::Text(s) => Value::Text(s.clone()),
        Val::Bytes(b) => Value::Blob(b.clone()),
    }
}

impl Sqlite {
    pub fn open(path: &Path) -> Result<Self> {
        Ok(Self {
            path: path.to_path_buf(),
            conn: None,
        })
    }

    fn conn(&mut self) -> Result<&mut Connection> {
        self.conn.as_mut().context("the database is not open")
    }

    fn savepoint<T>(&mut self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let c = self.conn()?;
        c.execute_batch("SAVEPOINT undoable_row")?;
        match f(c) {
            Ok(v) => {
                c.execute_batch("RELEASE undoable_row")?;
                Ok(v)
            }
            Err(e) => {
                c.execute_batch("ROLLBACK TO undoable_row; RELEASE undoable_row")?;
                Err(e)
            }
        }
    }

    fn schema_of(conn: &Connection) -> Result<Schema> {
        let mut stmt = conn.prepare(
            "SELECT type, name, tbl_name, sql FROM sqlite_master WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY type, name",
        )?;
        let items = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut schema = Schema::default();
        let virtuals: Vec<String> = items
            .iter()
            .filter(|i| i.0 == "table" && i.3.to_uppercase().starts_with("CREATE VIRTUAL"))
            .map(|i| i.1.clone())
            .collect();
        let shadows = shadow_tables(conn, &virtuals);
        for (kind, name, table, sql) in &items {
            if kind != "table" {
                if virtuals.contains(table) {
                    continue;
                }
                schema.extra.push((kind.clone(), name.clone(), sql.clone()));
                continue;
            }
            if virtuals.contains(name) {
                // Made again as a whole; its rows live in its shadow tables.
                schema
                    .extra
                    .push(("virtual".into(), name.clone(), sql.clone()));
                continue;
            }
            let shadow = shadows.contains(name);
            let mut cols = vec![];
            let mut pk: Vec<(i64, usize)> = vec![];
            let mut info = conn.prepare(&format!("PRAGMA table_xinfo({})", q(name)))?;
            let rows = info
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, i64>(6)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            for (cname, ty, notnull, pkn, hidden) in rows {
                if hidden != 0 {
                    continue;
                }
                if pkn > 0 {
                    pk.push((pkn, cols.len()));
                }
                cols.push(Col {
                    name: cname,
                    ty,
                    def: String::new(),
                    not_null: notnull != 0,
                    insert_only: false,
                });
            }
            pk.sort();
            let mut pk: Vec<usize> = pk.into_iter().map(|p| p.1).collect();
            let rowid_table = !sql.to_uppercase().contains("WITHOUT ROWID");
            let alias = pk.len() == 1 && cols[pk[0]].ty.eq_ignore_ascii_case("INTEGER");
            if rowid_table && !alias {
                // The hidden rowid is the real key. Carry it so rows keep their identity.
                cols.insert(
                    0,
                    Col {
                        name: "rowid".into(),
                        ty: "ROWID".into(),
                        def: String::new(),
                        not_null: true,
                        insert_only: false,
                    },
                );
                pk = vec![0];
            }
            let mut fks = conn.prepare(&format!("PRAGMA foreign_key_list({})", q(name)))?;
            let mut refs: Vec<String> = fks
                .query_map([], |r| r.get::<_, String>(2))?
                .collect::<Result<Vec<_>, _>>()?;
            refs.sort();
            refs.dedup();
            schema.tables.push(Table {
                name: name.clone(),
                id: q(name),
                cols,
                pk,
                refs,
                // A shadow table is made by its virtual table, never on its own.
                create: if shadow { vec![] } else { vec![sql.clone()] },
                after: vec![],
                sig: norm(sql),
                exact: shadow,
                ..Default::default()
            });
        }
        for p in ["user_version", "application_id"] {
            let v: i64 = conn.query_row(&format!("PRAGMA {p}"), [], |r| r.get(0))?;
            schema
                .extra
                .push(("pragma".into(), p.into(), v.to_string()));
        }
        // AUTOINCREMENT counters.
        if let Ok(mut st) = conn.prepare("SELECT name, seq FROM sqlite_sequence ORDER BY name") {
            let seqs = st
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            for (name, seq) in seqs {
                schema
                    .extra
                    .push(("sequence".into(), name, seq.to_string()));
            }
        }
        Ok(schema)
    }

    fn select_list(t: &Table) -> String {
        t.cols
            .iter()
            .map(|c| {
                if c.ty == "ROWID" {
                    "rowid".to_string()
                } else {
                    q(&c.name)
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// The tables a virtual table (full text search, R-tree) keeps its data in.
fn shadow_tables(conn: &Connection, virtuals: &[String]) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    if virtuals.is_empty() {
        return out;
    }
    if let Ok(mut st) =
        conn.prepare("SELECT name FROM pragma_table_list WHERE schema = 'main' AND type = 'shadow'")
        && let Ok(rows) = st.query_map([], |r| r.get::<_, String>(0))
    {
        out.extend(rows.flatten());
    }
    // Modules this build does not know still use these names.
    const SUFFIXES: &[&str] = &[
        "data", "idx", "content", "docsize", "config", "segments", "segdir", "stat", "node",
        "rowid", "parent",
    ];
    for v in virtuals {
        for s in SUFFIXES {
            out.insert(format!("{v}_{s}"));
        }
    }
    out
}

impl Driver for Sqlite {
    fn read(&mut self) -> Result<Schema> {
        if !self.path.is_file() {
            // Deleted, perhaps by the agent. An empty database, so going back can recreate it.
            self.conn = None;
            return Ok(Schema::default());
        }
        let conn = Connection::open_with_flags(
            &self.path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("could not open {}", self.path.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        conn.execute_batch("BEGIN")?;
        let schema = Self::schema_of(&conn)?;
        self.conn = Some(conn);
        Ok(schema)
    }

    fn buckets(&mut self, _t: &Table) -> Result<Option<Vec<(u16, String)>>> {
        // The file is local: reading it is as cheap as fingerprinting it.
        Ok(None)
    }

    fn scan(
        &mut self,
        t: &Table,
        _only: Option<&[u16]>,
        f: &mut dyn FnMut(u16, Vec<Val>) -> Result<()>,
    ) -> Result<()> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(&format!("SELECT {} FROM {}", Self::select_list(t), t.id))?;
        let n = t.cols.len();
        let mut rows = stmt.query([])?;
        let mut scratch = Vec::with_capacity(32);
        while let Some(r) = rows.next()? {
            let row: Vec<Val> = (0..n).map(|i| to_val(r.get_ref_unwrap(i))).collect();
            let b = if t.pk.is_empty() {
                0
            } else {
                row_bucket(t, &row, &mut scratch)
            };
            f(b, row)?;
        }
        Ok(())
    }

    /// The database file and its WAL or rollback journal, hashed as bytes while the read is
    /// open. SQLite's own content is a function of exactly these bytes, so the same hash means
    /// the same data. A checkpoint running meanwhile can only make the hash differ (a full read
    /// follows), never make different data look the same.
    fn digest(&mut self) -> Result<Option<String>> {
        if self.conn.is_none() {
            return Ok(None);
        }
        let mut h = blake3::Hasher::new();
        for suffix in ["", "-wal", "-journal"] {
            let mut p = self.path.clone().into_os_string();
            p.push(suffix);
            h.update(suffix.as_bytes());
            match std::fs::File::open(&p) {
                Ok(f) => {
                    let len = f.metadata()?.len();
                    h.update(&len.to_le_bytes());
                    let mut r = std::io::BufReader::with_capacity(1 << 20, f);
                    std::io::copy(&mut r, &mut h)?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    h.update(b"none");
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(Some(format!("sqlite:{}", h.finalize().to_hex())))
    }

    fn done_reading(&mut self) -> Result<()> {
        if let Some(c) = self.conn.take() {
            let _ = c.execute_batch("COMMIT");
        }
        Ok(())
    }

    fn reshape(
        &mut self,
        target: &Schema,
        current: &Schema,
        _notes: &mut Vec<String>,
    ) -> Result<HashMap<String, Shape>> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(&self.path)
            .with_context(|| format!("could not open {}", self.path.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        conn.execute_batch("PRAGMA foreign_keys = OFF; BEGIN IMMEDIATE")?;
        self.conn = Some(conn);
        let conn = self.conn()?;
        // Views and triggers come off while rows are written, and go back as they were.
        let live = Self::schema_of(conn)?;
        for (kind, name, _) in &live.extra {
            if kind == "view" || kind == "trigger" {
                conn.execute_batch(&format!(
                    "DROP {} IF EXISTS {}",
                    kind.to_uppercase(),
                    q(name)
                ))?;
            }
        }
        // Virtual tables first: they make their shadow tables, which hold the rows.
        let virt = |s: &Schema| -> Vec<(String, String)> {
            s.extra
                .iter()
                .filter(|e| e.0 == "virtual")
                .map(|e| (e.1.clone(), norm(&e.2)))
                .collect()
        };
        let (want, have) = (virt(target), virt(&live));
        for v in have.iter().filter(|v| !want.contains(v)) {
            conn.execute_batch(&format!("DROP TABLE IF EXISTS {}", q(&v.0)))?;
        }
        let mut made: Vec<String> = vec![];
        for (k, name, sql) in &target.extra {
            if k == "virtual" && !have.contains(&(name.clone(), norm(sql))) {
                conn.execute_batch(sql)
                    .with_context(|| format!("could not create table {name}"))?;
                made.push(name.clone());
            }
        }
        let live = if made.is_empty() && have.iter().all(|v| want.contains(v)) {
            live
        } else {
            Self::schema_of(conn)?
        };
        let mut shapes = HashMap::new();
        for t in &live.tables {
            if !t.exact && !target.tables.iter().any(|x| x.name == t.name) {
                conn.execute_batch(&format!("DROP TABLE IF EXISTS {}", t.id))?;
            }
        }
        for t in &target.tables {
            let now = live.tables.iter().find(|x| x.name == t.name);
            let was = current.tables.iter().find(|x| x.name == t.name);
            if t.exact {
                // A shadow table of a virtual table made just now holds its first rows (the
                // module's settings): they are replaced by the saved ones.
                let fresh = made.iter().any(|v| t.name.starts_with(&format!("{v}_")));
                let shape = match now {
                    Some(n) if !fresh && n.sig == t.sig && was.is_some() => Shape::Same,
                    Some(_) => {
                        conn.execute_batch(&format!("DELETE FROM {}", t.id))?;
                        Shape::Empty
                    }
                    None => Shape::Gone,
                };
                shapes.insert(t.name.clone(), shape);
                continue;
            }
            let shape = match now {
                Some(n) if n.sig == t.sig && was.is_some() => Shape::Same,
                Some(_) => {
                    conn.execute_batch(&format!("DROP TABLE {}", t.id))?;
                    Shape::Empty
                }
                None => Shape::Empty,
            };
            if shape == Shape::Empty {
                for s in &t.create {
                    conn.execute_batch(s)
                        .with_context(|| format!("could not create table {}", t.name))?;
                }
            }
            shapes.insert(t.name.clone(), shape);
        }
        Ok(shapes)
    }

    fn insert(&mut self, t: &Table, cols: &[usize], rows: &[Vec<Val>]) -> Result<()> {
        let names: Vec<String> = cols
            .iter()
            .map(|&i| {
                if t.cols[i].ty == "ROWID" {
                    "rowid".into()
                } else {
                    q(&t.cols[i].name)
                }
            })
            .collect();
        let one = format!("({})", vec!["?"; cols.len()].join(", "));
        let sql = format!(
            "INSERT INTO {} ({}) VALUES {}",
            t.id,
            names.join(", "),
            vec![one; rows.len()].join(", ")
        );
        let params: Vec<rusqlite::types::Value> = rows.iter().flatten().map(to_sql).collect();
        self.savepoint(|c| {
            c.execute(&sql, params_from_iter(params))?;
            Ok(())
        })
    }

    fn update(&mut self, t: &Table, row: &[Val]) -> Result<()> {
        let set: Vec<usize> = (0..t.cols.len()).filter(|i| !t.pk.contains(i)).collect();
        if set.is_empty() {
            return Ok(());
        }
        let name = |i: usize| {
            if t.cols[i].ty == "ROWID" {
                "rowid".into()
            } else {
                q(&t.cols[i].name)
            }
        };
        let sql = format!(
            "UPDATE {} SET {} WHERE {}",
            t.id,
            set.iter()
                .map(|&i| format!("{} = ?", name(i)))
                .collect::<Vec<_>>()
                .join(", "),
            t.pk.iter()
                .map(|&i| format!("{} = ?", name(i)))
                .collect::<Vec<_>>()
                .join(" AND ")
        );
        let params: Vec<rusqlite::types::Value> = set
            .iter()
            .chain(t.pk.iter())
            .map(|&i| to_sql(&row[i]))
            .collect();
        self.savepoint(|c| {
            c.execute(&sql, params_from_iter(params))?;
            Ok(())
        })
    }

    fn delete(&mut self, t: &Table, keys: &[Vec<Val>]) -> Result<()> {
        let name = |i: usize| {
            if t.cols[i].ty == "ROWID" {
                "rowid".into()
            } else {
                q(&t.cols[i].name)
            }
        };
        let cols: Vec<String> = t.pk.iter().map(|&i| name(i)).collect();
        let one = format!("({})", vec!["?"; cols.len()].join(", "));
        let sql = format!(
            "DELETE FROM {} WHERE ({}) IN (VALUES {})",
            t.id,
            cols.join(", "),
            vec![one; keys.len()].join(", ")
        );
        let params: Vec<rusqlite::types::Value> = keys.iter().flatten().map(to_sql).collect();
        self.savepoint(|c| {
            c.execute(&sql, params_from_iter(params))?;
            Ok(())
        })
    }

    fn clear(&mut self, t: &Table) -> Result<()> {
        self.conn()?
            .execute_batch(&format!("DELETE FROM {}", t.id))?;
        Ok(())
    }

    fn finish(
        &mut self,
        target: &Schema,
        _shapes: &HashMap<String, Shape>,
        notes: &mut Vec<String>,
    ) -> Result<()> {
        let conn = self.conn()?;
        let live = Self::schema_of(conn)?;
        for (kind, name, sql) in &live.extra {
            if kind == "index"
                && !target
                    .extra
                    .iter()
                    .any(|e| &e.1 == name && norm(&e.2) == norm(sql))
            {
                conn.execute_batch(&format!("DROP INDEX IF EXISTS {}", q(name)))?;
            }
        }
        let live = Self::schema_of(conn)?;
        for kind in ["index", "view", "trigger"] {
            for (k, name, sql) in &target.extra {
                if k != kind || live.extra.iter().any(|e| &e.1 == name) {
                    continue;
                }
                if let Err(e) = conn.execute_batch(sql) {
                    notes.push(format!("{kind} {name} could not come back: {e}"));
                }
            }
        }
        for (k, name, v) in &target.extra {
            let Ok(n) = v.parse::<i64>() else { continue };
            match k.as_str() {
                "pragma" if name == "user_version" || name == "application_id" => {
                    conn.execute_batch(&format!("PRAGMA {name} = {n}"))?;
                }
                // Never back: AUTOINCREMENT promises an id is not handed out twice.
                "sequence" => {
                    let set = conn
                        .execute(
                            "UPDATE sqlite_sequence SET seq = max(seq, ?2) WHERE name = ?1",
                            rusqlite::params![name, n],
                        )
                        .unwrap_or(0);
                    if set == 0 {
                        let _ = conn.execute(
                            "INSERT INTO sqlite_sequence (name, seq) SELECT ?1, ?2 WHERE EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                            rusqlite::params![name, n],
                        );
                    }
                }
                _ => {}
            }
        }
        conn.execute_batch("COMMIT")?;
        self.conn = None;
        Ok(())
    }

    fn rollback(&mut self) {
        if let Some(c) = self.conn.take() {
            let _ = c.execute_batch("ROLLBACK");
        }
    }
}
