//! MySQL and everything that speaks its protocol: MariaDB, PlanetScale, TiDB, Vitess, Aurora.
//!
//! MySQL cannot undo schema changes inside a transaction. So a table whose shape changed is
//! built next to the live one under another name, filled inside the same transaction as every
//! other row, and only after commit swapped in with one atomic RENAME. If anything fails before
//! that, the live tables are as they were.

use super::{BUCKETS, Col, Driver, Schema, Shape, Table, Val};
use anyhow::{Context, Result};
use mysql::prelude::Queryable;
use mysql::{Conn, OptsBuilder, SslOpts, Value};
use std::collections::HashMap;

pub struct Mysql {
    conn: Conn,
    /// Tables built next to the live ones: (name, temporary name, foreign keys to add after
    /// the swap). Foreign key names are unique per database, so they cannot exist twice.
    shadow: Vec<(String, String, Vec<String>)>,
    /// Tables that are new since the savepoint, removed at the swap.
    gone: Vec<String>,
    /// Triggers switched off for the restore: (table, name, SQL to create it).
    triggers_off: Vec<(String, String, String)>,
}

/// Tables of Undoable's own, left behind only if a restore was cut off.
const OWN: &str = "__undoable_";

/// A name for the table built in place of `name`. Names are at most 64 characters.
fn shadow_name(name: &str, what: &str) -> String {
    let full = format!("{OWN}{what}_{name}");
    if full.len() <= 64 {
        full
    } else {
        let h = blake3::hash(name.as_bytes()).to_hex();
        format!("{OWN}{what}_{}", h.as_str().get(..32).unwrap_or(""))
    }
}

/// The foreign key clauses of a CREATE TABLE as MySQL prints it, one per line.
fn fk_lines(ddl: &str) -> Vec<String> {
    ddl.lines()
        .map(str::trim)
        .filter(|l| l.starts_with("CONSTRAINT ") && l.contains(" FOREIGN KEY "))
        .map(|l| l.trim_end_matches(',').to_string())
        .collect()
}

/// The CREATE TABLE under another name and without its foreign keys.
fn shadow_ddl(ddl: &str, name: &str, shadow: &str) -> String {
    let head = format!("CREATE TABLE {}", qi(name));
    let ddl = match ddl.strip_prefix(&head) {
        Some(rest) => format!("CREATE TABLE {}{rest}", qi(shadow)),
        None => ddl.to_string(),
    };
    let mut lines: Vec<String> = vec![];
    for l in ddl.lines() {
        let t = l.trim();
        if t.starts_with("CONSTRAINT ") && t.contains(" FOREIGN KEY ") {
            continue;
        }
        if t.starts_with(')')
            && let Some(prev) = lines.last_mut()
        {
            // The clause before the closing parenthesis has no comma.
            if let Some(p) = prev.strip_suffix(',') {
                *prev = p.to_string();
            }
        }
        lines.push(l.to_string());
    }
    lines.join("\n")
}

fn qi(s: &str) -> String {
    format!("`{}`", s.replace('`', "``"))
}

fn text(v: &Value) -> String {
    match v {
        Value::Bytes(b) => String::from_utf8_lossy(b).into_owned(),
        Value::Int(i) => i.to_string(),
        Value::UInt(u) => u.to_string(),
        other => other.as_sql(true).trim_matches('\'').to_string(),
    }
}

fn to_value(v: &Val) -> Value {
    match v {
        Val::Null => Value::NULL,
        Val::Int(i) => Value::Int(*i),
        Val::Real(f) => Value::Double(*f),
        Val::Text(s) => Value::Bytes(s.clone().into_bytes()),
        Val::Bytes(b) => Value::Bytes(b.clone()),
    }
}

/// TLS settings read from the URL.
#[derive(Debug, Default, PartialEq)]
struct Tls {
    /// Some(true): TLS or nothing. Some(false): never. None: TLS when the server offers it.
    on: Option<bool>,
    /// A CA file for servers whose certificate is not from a public CA (RDS, self-hosted).
    ca: Option<String>,
}

/// Splits connection options out of the URL. Returns the URL without them and the TLS settings.
fn parse_url(url: &str) -> (String, Tls) {
    let url = url
        .strip_prefix("mariadb://")
        .map(|r| format!("mysql://{r}"))
        .unwrap_or_else(|| url.to_string());
    let Some((base, query)) = url.split_once('?') else {
        return (url, Tls::default());
    };
    let mut tls = Tls::default();
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let lower = v.to_ascii_lowercase();
        match k.to_ascii_lowercase().as_str() {
            "ssl-mode" | "sslmode" | "ssl_mode" => {
                tls.on = match lower.as_str() {
                    "disabled" | "disable" | "false" => Some(false),
                    "preferred" | "prefer" => None,
                    _ => Some(true),
                }
            }
            "sslaccept" | "ssl" | "tls" | "require_ssl" => {
                tls.on = Some(!matches!(lower.as_str(), "false" | "0" | "disabled"))
            }
            "ssl-ca" | "sslca" | "ssl_ca" | "sslrootcert" => {
                tls.ca = Some(super::percent_decode(v));
                tls.on.get_or_insert(true);
            }
            _ => {}
        }
    }
    (base.to_string(), tls)
}

fn is_local(url: &str) -> bool {
    let host = url
        .split("://")
        .nth(1)
        .unwrap_or("")
        .rsplit('@')
        .next()
        .unwrap_or("")
        .split(['/', ':'])
        .next()
        .unwrap_or("");
    matches!(
        host,
        "localhost" | "127.0.0.1" | "[" | "" | "db" | "mysql" | "mariadb"
    )
}

impl Mysql {
    pub fn connect(url: &str) -> Result<Self> {
        let (base, tls) = parse_url(url);
        let opts = mysql::Opts::from_url(&base)
            .map_err(|e| anyhow::anyhow!("the MySQL URL is not valid: {e}"))?;
        let attempt = |on: bool| {
            let mut b = OptsBuilder::from_opts(opts.clone()).prefer_socket(false);
            if on {
                let mut ssl = SslOpts::default();
                if let Some(ca) = &tls.ca {
                    ssl = ssl.with_root_cert_path(Some(std::path::PathBuf::from(ca)));
                }
                b = b.ssl_opts(ssl);
            }
            Conn::new(b)
        };
        let conn = match tls.on {
            Some(t) => attempt(t),
            // Local servers often have no TLS.
            None if is_local(&base) => attempt(false),
            // Hosted servers get TLS. Plain text only when the server says it has no TLS
            // at all: a certificate that fails to check is an error, never a downgrade.
            None => match attempt(true) {
                Err(mysql::Error::DriverError(mysql::DriverError::TlsNotSupported)) => {
                    attempt(false)
                }
                other => other,
            },
        }
        .map_err(|e| {
            let hint = if e.to_string().to_ascii_lowercase().contains("certificate") {
                " (for a private CA add ?ssl-ca=/path/to/ca.pem to the URL)"
            } else {
                ""
            };
            anyhow::anyhow!("could not connect to MySQL: {e}{hint}")
        })?;
        let mut me = Self {
            conn,
            shadow: vec![],
            gone: vec![],
            triggers_off: vec![],
        };
        me.conn.query_drop("SET NAMES utf8mb4")?;
        me.conn.query_drop("SET time_zone = '+00:00'")?;
        Ok(me)
    }

    fn strings(&mut self, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
        let rows: Vec<mysql::Row> = self.conn.query(sql)?;
        Ok(rows
            .into_iter()
            .map(|r| {
                r.unwrap()
                    .iter()
                    .map(|v| {
                        if *v == Value::NULL {
                            None
                        } else {
                            Some(text(v))
                        }
                    })
                    .collect()
            })
            .collect())
    }

    fn try_exec(&mut self, sql: &str, params: Vec<Value>) -> Result<()> {
        self.conn.query_drop("SAVEPOINT undoable_step")?;
        match self.conn.exec_drop(sql, params) {
            Ok(()) => {
                self.conn.query_drop("RELEASE SAVEPOINT undoable_step")?;
                Ok(())
            }
            Err(e) => {
                self.conn
                    .query_drop("ROLLBACK TO SAVEPOINT undoable_step")?;
                Err(e.into())
            }
        }
    }

    /// Where rows of `t` go during a restore: its temporary table when it is being built again.
    fn tid(&self, t: &Table) -> String {
        self.shadow
            .iter()
            .find(|s| s.0 == t.name)
            .map(|s| qi(&s.1))
            .unwrap_or_else(|| t.id.clone())
    }

    /// Triggers as (table, name, SQL that creates it), in the order they fire.
    fn triggers(&mut self) -> Result<Vec<(String, String, String)>> {
        Ok(self
            .strings(
                "SELECT EVENT_OBJECT_TABLE, TRIGGER_NAME, ACTION_TIMING, EVENT_MANIPULATION, ACTION_STATEMENT \
                 FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = DATABASE() \
                 ORDER BY EVENT_OBJECT_TABLE, ACTION_TIMING, EVENT_MANIPULATION, ACTION_ORDER",
            )?
            .into_iter()
            .map(|r| {
                let g = |i: usize| r.get(i).cloned().flatten().unwrap_or_default();
                let sql = format!(
                    "CREATE TRIGGER {} {} {} ON {} FOR EACH ROW {}",
                    qi(&g(1)),
                    g(2),
                    g(3),
                    qi(&g(0)),
                    g(4)
                );
                (g(0), g(1), sql)
            })
            .collect())
    }

    fn pk_expr(t: &Table) -> String {
        let pk: Vec<String> = t.pk.iter().map(|&i| qi(&t.cols[i].name)).collect();
        format!("CRC32(CONCAT_WS(0x1f, {})) % {BUCKETS}", pk.join(", "))
    }
}

fn norm_create(sql: &str) -> String {
    // The next auto increment value is not part of the shape.
    let mut out = String::new();
    for part in sql.split(' ') {
        if part.starts_with("AUTO_INCREMENT=") {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(part);
    }
    out
}

impl Driver for Mysql {
    fn read(&mut self) -> Result<Schema> {
        self.conn
            .query_drop("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")?;
        self.conn
            .query_drop("START TRANSACTION WITH CONSISTENT SNAPSHOT")?;
        let names: Vec<String> = self
            .strings(
                "SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND TABLE_TYPE = 'BASE TABLE' ORDER BY TABLE_NAME",
            )?
            .into_iter()
            .filter_map(|r| r.into_iter().next().flatten())
            .filter(|n| !n.starts_with(OWN))
            .collect();
        let triggers = self.triggers()?;
        let cols = self.strings(
            "SELECT TABLE_NAME, COLUMN_NAME, COLUMN_TYPE, EXTRA, IS_NULLABLE FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = DATABASE() ORDER BY TABLE_NAME, ORDINAL_POSITION",
        )?;
        let keys = self.strings(
            "SELECT TABLE_NAME, COLUMN_NAME FROM information_schema.KEY_COLUMN_USAGE WHERE TABLE_SCHEMA = DATABASE() AND CONSTRAINT_NAME = 'PRIMARY' ORDER BY TABLE_NAME, ORDINAL_POSITION",
        )?;
        let refs = self.strings(
            "SELECT TABLE_NAME, REFERENCED_TABLE_NAME FROM information_schema.KEY_COLUMN_USAGE WHERE TABLE_SCHEMA = DATABASE() AND REFERENCED_TABLE_NAME IS NOT NULL",
        )?;
        let mut schema = Schema::default();
        for name in names {
            let get =
                |r: &Vec<Option<String>>, i: usize| r.get(i).cloned().flatten().unwrap_or_default();
            let data: Vec<Col> = cols
                .iter()
                .filter(|r| get(r, 0) == name)
                .filter(|r| {
                    let extra = get(r, 3).to_uppercase();
                    !(extra.contains("VIRTUAL")
                        || extra.contains("STORED")
                        || extra.contains("PERSISTENT"))
                })
                .map(|r| Col {
                    name: get(r, 1),
                    ty: get(r, 2),
                    def: String::new(),
                    not_null: get(r, 4) == "NO",
                    insert_only: false,
                })
                .collect();
            let pk: Vec<usize> = keys
                .iter()
                .filter(|r| get(r, 0) == name)
                .filter_map(|r| data.iter().position(|c| c.name == get(r, 1)))
                .collect();
            let mut tref: Vec<String> = refs
                .iter()
                .filter(|r| get(r, 0) == name)
                .map(|r| get(r, 1))
                .collect();
            tref.sort();
            tref.dedup();
            let create: Vec<mysql::Row> = self
                .conn
                .query(format!("SHOW CREATE TABLE {}", qi(&name)))?;
            let ddl = create
                .first()
                .and_then(|r| r.as_ref(1))
                .map(text)
                .context("could not read the table definition")?;
            let ddl = norm_create(&ddl);
            schema.tables.push(Table {
                id: qi(&name),
                name: name.clone(),
                cols: data,
                pk,
                refs: tref,
                sig: ddl.clone(),
                create: vec![ddl],
                after: vec![],
                parts: Some(
                    triggers
                        .iter()
                        .filter(|tr| tr.0 == name)
                        .enumerate()
                        // Numbered so they are made again in the order they fire.
                        .map(|(i, tr)| {
                            (
                                format!("trigger {i:03} {}", tr.1),
                                tr.2.clone(),
                                format!("DROP TRIGGER IF EXISTS {}", qi(&tr.1)),
                            )
                        })
                        .collect(),
                ),
                only: false,
                exact: false,
            });
        }
        Ok(schema)
    }

    fn buckets(&mut self, t: &Table) -> Result<Option<Vec<(u16, String)>>> {
        let all: Vec<String> = t
            .cols
            .iter()
            .map(|c| format!("IFNULL(HEX(CAST({} AS BINARY)), '-')", qi(&c.name)))
            .collect();
        let sql = format!(
            "SELECT {b} AS b, CONCAT(COUNT(*), ':', BIT_XOR(CAST(CONV(SUBSTRING(SHA2(CONCAT_WS(0x1f, {}), 256), 1, 16), 16, 10) AS UNSIGNED))) FROM {} GROUP BY b",
            all.join(", "),
            t.id,
            b = Self::pk_expr(t)
        );
        Ok(Some(
            self.strings(&sql)?
                .into_iter()
                .filter_map(|r| {
                    let b: u16 = r.first()?.as_ref()?.parse().ok()?;
                    Some((b, r.get(1)?.clone()?))
                })
                .collect(),
        ))
    }

    fn scan(
        &mut self,
        t: &Table,
        only: Option<&[u16]>,
        f: &mut dyn FnMut(u16, Vec<Val>) -> Result<()>,
    ) -> Result<()> {
        let cols: Vec<String> = t.cols.iter().map(|c| qi(&c.name)).collect();
        let bucket = if t.pk.is_empty() {
            "0".to_string()
        } else {
            Self::pk_expr(t)
        };
        let mut sql = format!("SELECT {bucket}, {} FROM {}", cols.join(", "), t.id);
        if let Some(only) = only {
            let list: Vec<String> = only.iter().map(|b| b.to_string()).collect();
            sql += &format!(" WHERE {bucket} IN ({})", list.join(", "));
        }
        let mut result = self.conn.query_iter(sql)?;
        for row in result.by_ref() {
            let row = row?.unwrap();
            let b: u16 = text(&row[0]).parse().unwrap_or(0);
            let vals: Vec<Val> = row[1..]
                .iter()
                .map(|v| match v {
                    Value::NULL => Val::Null,
                    Value::Bytes(b) => Val::Bytes(b.clone()),
                    other => Val::Text(text(other)),
                })
                .collect();
            f(b, vals)?;
        }
        Ok(())
    }

    fn done_reading(&mut self) -> Result<()> {
        self.conn.query_drop("COMMIT")?;
        Ok(())
    }

    fn reshape(
        &mut self,
        target: &Schema,
        current: &Schema,
        _notes: &mut Vec<String>,
    ) -> Result<HashMap<String, Shape>> {
        self.conn.query_drop("SET FOREIGN_KEY_CHECKS = 0")?;
        // A restore that was cut off may have left its tables behind.
        let left: Vec<String> = self
            .strings(&format!(
                "SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME LIKE '{}%'",
                OWN.replace('_', "\\\\_")
            ))?
            .into_iter()
            .filter_map(|r| r.into_iter().next().flatten())
            .collect();
        for t in left {
            self.conn
                .query_drop(format!("DROP TABLE IF EXISTS {}", qi(&t)))?;
        }
        self.gone = current
            .tables
            .iter()
            .filter(|c| !target.tables.iter().any(|t| t.name == c.name))
            .map(|c| c.name.clone())
            .collect();
        let mut shapes = HashMap::new();
        for t in &target.tables {
            let shape = match current.tables.iter().find(|c| c.name == t.name) {
                Some(c) if c.sig == t.sig => Shape::Same,
                _ => {
                    let tmp = shadow_name(&t.name, "new");
                    let ddl = t.create.first().context("no table definition")?;
                    self.conn
                        .query_drop(shadow_ddl(ddl, &t.name, &tmp))
                        .with_context(|| format!("could not create table {}", t.name))?;
                    self.shadow.push((t.name.clone(), tmp, fk_lines(ddl)));
                    Shape::Empty
                }
            };
            shapes.insert(t.name.clone(), shape);
        }
        self.conn.query_drop("START TRANSACTION")?;
        Ok(shapes)
    }

    /// Triggers would fire for every restored row (an audit table filling up, a counter
    /// moving), so the ones on tables that get writes are dropped and made again in `finish`.
    fn before_writes(&mut self, touched: &[&Table], _notes: &mut Vec<String>) -> Result<()> {
        let names: Vec<&str> = touched
            .iter()
            .filter(|t| !self.shadow.iter().any(|s| s.0 == t.name))
            .map(|t| t.name.as_str())
            .collect();
        let off: Vec<_> = self
            .triggers()?
            .into_iter()
            .filter(|tr| names.contains(&tr.0.as_str()))
            .collect();
        if off.is_empty() {
            return Ok(());
        }
        // Dropping a trigger commits; nothing was written yet, so start again after.
        for (_, name, _) in &off {
            self.conn
                .query_drop(format!("DROP TRIGGER IF EXISTS {}", qi(name)))?;
        }
        self.triggers_off = off;
        self.conn.query_drop("START TRANSACTION")?;
        Ok(())
    }

    fn insert(&mut self, t: &Table, cols: &[usize], rows: &[Vec<Val>]) -> Result<()> {
        let names: Vec<String> = cols.iter().map(|&i| qi(&t.cols[i].name)).collect();
        let one = format!("({})", vec!["?"; cols.len()].join(", "));
        let sql = format!(
            "INSERT INTO {} ({}) VALUES {}",
            self.tid(t),
            names.join(", "),
            vec![one; rows.len()].join(", ")
        );
        self.try_exec(&sql, rows.iter().flatten().map(to_value).collect())
    }

    fn update(&mut self, t: &Table, row: &[Val]) -> Result<()> {
        let set: Vec<usize> = (0..t.cols.len()).filter(|i| !t.pk.contains(i)).collect();
        if set.is_empty() {
            return Ok(());
        }
        let sql = format!(
            "UPDATE {} SET {} WHERE {}",
            self.tid(t),
            set.iter()
                .map(|&i| format!("{} = ?", qi(&t.cols[i].name)))
                .collect::<Vec<_>>()
                .join(", "),
            t.pk.iter()
                .map(|&i| format!("{} = ?", qi(&t.cols[i].name)))
                .collect::<Vec<_>>()
                .join(" AND ")
        );
        let params = set
            .iter()
            .chain(t.pk.iter())
            .map(|&i| to_value(&row[i]))
            .collect();
        self.try_exec(&sql, params)
    }

    fn update_many(&mut self, t: &Table, rows: &[Vec<Val>]) -> Result<()> {
        if let [row] = rows {
            return self.update(t, row);
        }
        let set: Vec<usize> = (0..t.cols.len()).filter(|i| !t.pk.contains(i)).collect();
        if set.is_empty() || rows.is_empty() {
            return Ok(());
        }
        // UPDATE t JOIN (SELECT ? AS c0, ? AS c1 UNION ALL SELECT ?, ? ...) v ON t.pk = v.c0 SET ...
        let cols: Vec<usize> = t.pk.iter().chain(set.iter()).copied().collect();
        let first = (0..cols.len())
            .map(|k| format!("? AS c{k}"))
            .collect::<Vec<_>>()
            .join(", ");
        let rest = format!("SELECT {}", vec!["?"; cols.len()].join(", "));
        let mut selects = vec![format!("SELECT {first}")];
        selects.extend(std::iter::repeat_n(rest, rows.len() - 1));
        let on: Vec<String> =
            t.pk.iter()
                .enumerate()
                .map(|(k, &i)| format!("x.{} = v.c{k}", qi(&t.cols[i].name)))
                .collect();
        let sets: Vec<String> = set
            .iter()
            .enumerate()
            .map(|(k, &i)| format!("x.{} = v.c{}", qi(&t.cols[i].name), t.pk.len() + k))
            .collect();
        let sql = format!(
            "UPDATE {} AS x JOIN ({}) AS v ON {} SET {}",
            self.tid(t),
            selects.join(" UNION ALL "),
            on.join(" AND "),
            sets.join(", ")
        );
        let params = rows
            .iter()
            .flat_map(|r| cols.iter().map(|&i| to_value(&r[i])))
            .collect();
        self.try_exec(&sql, params)
    }

    fn delete(&mut self, t: &Table, keys: &[Vec<Val>]) -> Result<()> {
        let cols: Vec<String> = t.pk.iter().map(|&i| qi(&t.cols[i].name)).collect();
        let one = format!("({})", vec!["?"; cols.len()].join(", "));
        let sql = format!(
            "DELETE FROM {} WHERE ({}) IN ({})",
            self.tid(t),
            cols.join(", "),
            vec![one; keys.len()].join(", ")
        );
        self.try_exec(&sql, keys.iter().flatten().map(to_value).collect())
    }

    fn clear(&mut self, t: &Table) -> Result<()> {
        let id = self.tid(t);
        self.conn.query_drop(format!("DELETE FROM {id}"))?;
        Ok(())
    }

    fn finish(
        &mut self,
        target: &Schema,
        _shapes: &HashMap<String, Shape>,
        notes: &mut Vec<String>,
    ) -> Result<()> {
        self.conn.query_drop("COMMIT")?;
        let result = self
            .swap(notes)
            .and_then(|()| self.put_triggers_back(target, notes));
        let _ = self.conn.query_drop("SET FOREIGN_KEY_CHECKS = 1");
        result
    }

    fn rollback(&mut self) {
        let _ = self.conn.query_drop("ROLLBACK");
        for (_, tmp, _) in std::mem::take(&mut self.shadow) {
            let _ = self
                .conn
                .query_drop(format!("DROP TABLE IF EXISTS {}", qi(&tmp)));
        }
        self.gone.clear();
        for (_, _, sql) in std::mem::take(&mut self.triggers_off) {
            let _ = self.conn.query_drop(sql);
        }
        let _ = self.conn.query_drop("SET FOREIGN_KEY_CHECKS = 1");
    }
}

impl Mysql {
    /// Puts the rebuilt tables in place of the live ones in one RENAME, and removes the tables
    /// that are new since the savepoint. Foreign keys follow a renamed table, so the ones that
    /// point at a swapped table are taken off first and put back after, by name.
    fn swap(&mut self, notes: &mut Vec<String>) -> Result<()> {
        let shadow = std::mem::take(&mut self.shadow);
        let gone = std::mem::take(&mut self.gone);
        if shadow.is_empty() && gone.is_empty() {
            return Ok(());
        }
        let live: Vec<String> = self
            .strings(
                "SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE()",
            )?
            .into_iter()
            .filter_map(|r| r.into_iter().next().flatten())
            .collect();
        let swapped: Vec<&str> = shadow.iter().map(|s| s.0.as_str()).collect();
        let leaving: Vec<&str> = swapped
            .iter()
            .copied()
            .chain(gone.iter().map(String::as_str))
            .collect();
        // Foreign keys of other tables that point at a swapped table.
        let mut readd: Vec<(String, String)> = vec![];
        let refs = self.strings(
            "SELECT TABLE_NAME, CONSTRAINT_NAME, REFERENCED_TABLE_NAME FROM information_schema.REFERENTIAL_CONSTRAINTS WHERE CONSTRAINT_SCHEMA = DATABASE()",
        )?;
        let mut children: Vec<(String, String)> = vec![];
        for r in refs {
            let g = |i: usize| r.get(i).cloned().flatten().unwrap_or_default();
            if swapped.contains(&g(2).as_str()) && !leaving.contains(&g(0).as_str()) {
                children.push((g(0), g(1)));
            }
        }
        for (child, fk) in children {
            let ddl: Vec<mysql::Row> = self
                .conn
                .query(format!("SHOW CREATE TABLE {}", qi(&child)))?;
            let ddl = ddl
                .first()
                .and_then(|r| r.as_ref(1))
                .map(text)
                .unwrap_or_default();
            if let Some(line) = fk_lines(&ddl)
                .into_iter()
                .find(|l| l.starts_with(&format!("CONSTRAINT {} ", qi(&fk))))
            {
                self.conn.query_drop(format!(
                    "ALTER TABLE {} DROP FOREIGN KEY {}",
                    qi(&child),
                    qi(&fk)
                ))?;
                readd.push((child, line));
            }
        }
        let mut pairs = vec![];
        let mut old = vec![];
        for (name, tmp, _) in &shadow {
            if live.contains(name) {
                let o = shadow_name(name, "old");
                pairs.push(format!("{} TO {}", qi(name), qi(&o)));
                old.push(o);
            }
            pairs.push(format!("{} TO {}", qi(tmp), qi(name)));
        }
        for name in gone.iter().filter(|n| live.contains(n)) {
            let o = shadow_name(name, "old");
            pairs.push(format!("{} TO {}", qi(name), qi(&o)));
            old.push(o);
        }
        self.conn
            .query_drop(format!("RENAME TABLE {}", pairs.join(", ")))
            .context("could not swap the restored tables in")?;
        for o in old {
            self.conn
                .query_drop(format!("DROP TABLE IF EXISTS {}", qi(&o)))?;
        }
        let own = shadow
            .iter()
            .flat_map(|(name, _, fks)| fks.iter().map(move |l| (name.clone(), l.clone())));
        for (table, line) in own.chain(readd).collect::<Vec<_>>() {
            if let Err(e) = self
                .conn
                .query_drop(format!("ALTER TABLE {} ADD {line}", qi(&table)))
            {
                notes.push(format!("{table}: could not put back {line}: {e}"));
            }
        }
        Ok(())
    }

    /// Triggers as they were at the savepoint: the ones dropped for the restore, the ones lost
    /// with a rebuilt table, and the ones changed since.
    fn put_triggers_back(&mut self, target: &Schema, notes: &mut Vec<String>) -> Result<()> {
        let off = std::mem::take(&mut self.triggers_off);
        let live = self.triggers()?;
        let mut todo: Vec<(String, String)> = vec![];
        for t in &target.tables {
            let Some(parts) = &t.parts else {
                // Saved before triggers were: put back only what the restore took off.
                todo.extend(
                    off.iter()
                        .filter(|o| o.0 == t.name)
                        .map(|o| (t.name.clone(), o.2.clone())),
                );
                continue;
            };
            let want: Vec<&str> = parts.iter().map(|p| p.1.as_str()).collect();
            let here: Vec<&(String, String, String)> =
                live.iter().filter(|l| l.0 == t.name).collect();
            // Fire order matters, so a table whose triggers differ gets all of them again.
            let same = here.len() == want.len() && here.iter().zip(&want).all(|(l, w)| l.2 == *w);
            if same {
                continue;
            }
            for (_, name, _) in here {
                self.conn
                    .query_drop(format!("DROP TRIGGER IF EXISTS {}", qi(name)))?;
            }
            todo.extend(want.iter().map(|w| (t.name.clone(), w.to_string())));
        }
        for (table, sql) in todo {
            if let Err(e) = self.conn.query_drop(&sql) {
                notes.push(format!("{table}: could not put a trigger back: {e}"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_tls_from_the_url() {
        assert_eq!(
            parse_url("mysql://u:p@aws.connect.psdb.cloud/db?sslaccept=strict"),
            (
                "mysql://u:p@aws.connect.psdb.cloud/db".into(),
                Tls {
                    on: Some(true),
                    ca: None
                }
            )
        );
        assert_eq!(
            parse_url("mariadb://u@localhost/db"),
            ("mysql://u@localhost/db".into(), Tls::default())
        );
        assert_eq!(
            parse_url("mysql://h/db?ssl-mode=PREFERRED").1,
            Tls::default()
        );
        assert_eq!(
            parse_url("mysql://h/db?ssl-ca=%2Fetc%2Frds.pem").1,
            Tls {
                on: Some(true),
                ca: Some("/etc/rds.pem".into())
            }
        );
        assert!(is_local("mysql://u:p@localhost:3306/db"));
        assert!(!is_local("mysql://u:p@aws.connect.psdb.cloud/db"));
    }
}
