//! MySQL and everything that speaks its protocol: MariaDB, PlanetScale, TiDB, Vitess, Aurora.
//!
//! MySQL cannot undo schema changes inside a transaction, so tables whose shape changed are
//! created again from the savepoint first, then all rows go in inside one transaction.

use super::{BUCKETS, Col, Driver, Schema, Shape, Table, Val};
use anyhow::{Context, Result};
use mysql::prelude::Queryable;
use mysql::{Conn, OptsBuilder, SslOpts, Value};
use std::collections::HashMap;

pub struct Mysql {
    conn: Conn,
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
        let mut me = Self { conn };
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
            .collect();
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
                name,
                cols: data,
                pk,
                refs: tref,
                sig: ddl.clone(),
                create: vec![ddl],
                after: vec![],
                ..Default::default()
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
        for c in &current.tables {
            if !target.tables.iter().any(|t| t.name == c.name) {
                self.conn
                    .query_drop(format!("DROP TABLE IF EXISTS {}", c.id))?;
            }
        }
        let mut shapes = HashMap::new();
        for t in &target.tables {
            let shape = match current.tables.iter().find(|c| c.name == t.name) {
                Some(c) if c.sig == t.sig => Shape::Same,
                other => {
                    if other.is_some() {
                        self.conn
                            .query_drop(format!("DROP TABLE IF EXISTS {}", t.id))?;
                    }
                    for s in &t.create {
                        self.conn
                            .query_drop(s)
                            .with_context(|| format!("could not create table {}", t.name))?;
                    }
                    Shape::Empty
                }
            };
            shapes.insert(t.name.clone(), shape);
        }
        self.conn.query_drop("START TRANSACTION")?;
        Ok(shapes)
    }

    fn insert(&mut self, t: &Table, cols: &[usize], rows: &[Vec<Val>]) -> Result<()> {
        let names: Vec<String> = cols.iter().map(|&i| qi(&t.cols[i].name)).collect();
        let one = format!("({})", vec!["?"; cols.len()].join(", "));
        let sql = format!(
            "INSERT INTO {} ({}) VALUES {}",
            t.id,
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
            t.id,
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

    fn delete(&mut self, t: &Table, keys: &[Vec<Val>]) -> Result<()> {
        let cols: Vec<String> = t.pk.iter().map(|&i| qi(&t.cols[i].name)).collect();
        let one = format!("({})", vec!["?"; cols.len()].join(", "));
        let sql = format!(
            "DELETE FROM {} WHERE ({}) IN ({})",
            t.id,
            cols.join(", "),
            vec![one; keys.len()].join(", ")
        );
        self.try_exec(&sql, keys.iter().flatten().map(to_value).collect())
    }

    fn clear(&mut self, t: &Table) -> Result<()> {
        self.conn.query_drop(format!("DELETE FROM {}", t.id))?;
        Ok(())
    }

    fn finish(
        &mut self,
        _target: &Schema,
        _shapes: &HashMap<String, Shape>,
        _notes: &mut Vec<String>,
    ) -> Result<()> {
        self.conn.query_drop("COMMIT")?;
        self.conn.query_drop("SET FOREIGN_KEY_CHECKS = 1")?;
        Ok(())
    }

    fn rollback(&mut self) {
        let _ = self.conn.query_drop("ROLLBACK");
        let _ = self.conn.query_drop("SET FOREIGN_KEY_CHECKS = 1");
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
