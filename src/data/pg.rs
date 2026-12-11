//! Postgres and everything that speaks its protocol: Supabase, Neon, Railway, RDS, CockroachDB,
//! Timescale. Talks to the server directly, no client tools needed.
//!
//! Every value goes through its text form (`col::text` out, `$1::text::type` in), which every
//! Postgres type supports, so custom types, arrays and JSON all come back as they were.

use super::{BUCKETS, Col, Driver, Schema, Shape, Table, Val};
use anyhow::{Context, Result, bail};
use postgres::fallible_iterator::FallibleIterator;
use postgres::types::ToSql;
use std::collections::HashMap;
use std::sync::Arc;

/// Schemas that belong to Postgres itself or to the platform around it, not to the app.
const SKIP_SCHEMAS: &[&str] = &[
    "information_schema",
    "auth",
    "storage",
    "realtime",
    "_realtime",
    "extensions",
    "graphql",
    "graphql_public",
    "supabase_functions",
    "supabase_migrations",
    "vault",
    "pgsodium",
    "pgsodium_masks",
    "net",
    "cron",
    "pgbouncer",
    "_analytics",
    "neon_auth",
    "crdb_internal",
    "timescaledb_information",
    "_timescaledb_catalog",
    "_timescaledb_internal",
    "_timescaledb_config",
    "_timescaledb_cache",
];

pub struct Pg {
    client: postgres::Client,
    triggers_off: Vec<String>,
    /// Foreign key checks are off for the whole restore (session_replication_role = replica).
    quiet: bool,
    /// Foreign keys dropped for the restore, put back before commit: (table, name, definition).
    fks_off: Vec<(String, String, String)>,
    /// Parts of tables to create once the rows are in: (table, SQL).
    parts_todo: Vec<(String, String)>,
    /// Views, materialized views and their indexes to make again before commit.
    views_todo: Vec<(String, String, String)>,
}

/// Fixed formats, so the same data always reads back as the same bytes. Set again inside every
/// transaction: behind a pooler in transaction mode (pgbouncer, Supavisor) each transaction can
/// run on another server connection, where settings made outside it do not exist.
const FORMATS: &str = "SET LOCAL TimeZone = 'UTC'; SET LOCAL DateStyle = 'ISO, MDY'; SET LOCAL IntervalStyle = 'postgres'; \
     SET LOCAL extra_float_digits = 3; SET LOCAL bytea_output = 'hex'; SET LOCAL client_encoding = 'UTF8'";

/// The table as SQL names it for its own rows: with ONLY when other tables inherit from it.
fn rel(t: &Table) -> String {
    if t.only {
        format!("ONLY {}", t.id)
    } else {
        t.id.clone()
    }
}

fn qi(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

fn param(c: &Col, n: usize) -> String {
    if c.ty == "bytea" {
        format!("decode(substr(${n}::text, 3), 'hex')")
    } else {
        format!("${n}::text::{}", c.ty)
    }
}

/// How much of the server certificate to check, from `sslmode` and `sslrootcert`.
#[derive(Debug, Default, PartialEq)]
struct Check {
    /// verify-ca or verify-full.
    chain: bool,
    /// verify-full: the certificate must also name the host.
    name: bool,
    /// A CA file to trust in place of the public roots (RDS, Cloud SQL, self-hosted).
    root: Option<String>,
}

/// Keeps only the connection options this client understands (apps add their own, like
/// `pgbouncer=true` or `schema=`), and reads whether the server certificate must be checked.
fn clean_url(url: &str) -> (String, Check) {
    let mut check = Check::default();
    let Some((base, query)) = url.split_once('?') else {
        return (url.to_string(), check);
    };
    const KNOWN: &[&str] = &[
        "user",
        "password",
        "dbname",
        "options",
        "application_name",
        "host",
        "hostaddr",
        "port",
        "connect_timeout",
        "keepalives",
        "keepalives_idle",
        "target_session_attrs",
        "channel_binding",
        "load_balance_hosts",
    ];
    let mut kept = vec![];
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == "sslmode" {
            let mode = match v {
                "disable" => "disable",
                "require" => "require",
                "verify-ca" | "verify-full" => {
                    check.chain = true;
                    check.name = v == "verify-full";
                    "require"
                }
                _ => "prefer",
            };
            kept.push(format!("sslmode={mode}"));
        } else if k == "sslrootcert" && !v.is_empty() {
            check.root = Some(super::percent_decode(v));
        } else if KNOWN.contains(&k) {
            kept.push(pair.to_string());
        }
    }
    // libpq: a root certificate file with sslmode=require checks the chain like verify-ca.
    if check.root.is_some() && !check.chain && kept.iter().any(|k| k == "sslmode=require") {
        check.chain = true;
    }
    if kept.is_empty() {
        (base.to_string(), check)
    } else {
        (format!("{base}?{}", kept.join("&")), check)
    }
}

/// The first words of a statement, for a note.
fn short(sql: &str) -> String {
    let s: String = sql.chars().take(80).collect();
    if s.len() < sql.len() {
        format!("{s}...")
    } else {
        s
    }
}

/// True when an enum now has every label it had at the savepoint (labels were only added).
/// Those labels cannot be removed in a transaction, and the saved rows fit the enum as it is.
fn enum_grew(then: &str, now: &str) -> bool {
    let labels = |sql: &str| -> Vec<String> {
        sql.split_once("ENUM (")
            .map(|(_, rest)| rest.trim_end_matches(')'))
            .unwrap_or("")
            .split("', '")
            .map(|l| l.trim_matches('\'').to_string())
            .collect()
    };
    let now = labels(now);
    labels(then).iter().all(|l| now.contains(l))
}

pub(super) mod tls {
    use rustls::SignatureScheme;
    use rustls::client::WebPkiServerVerifier;
    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::crypto::CryptoProvider;
    use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
    use rustls::{CertificateError, DigitallySignedStruct};
    use std::sync::Arc;

    /// Encrypts without checking who signed the certificate, like `sslmode=require` in libpq.
    /// Hosted Postgres often uses its own certificate authority.
    #[derive(Debug)]
    pub struct Encrypt(pub Arc<CryptoProvider>);

    impl ServerCertVerifier for Encrypt {
        fn verify_server_cert(
            &self,
            _: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: &ServerName<'_>,
            _: &[u8],
            _: UnixTime,
        ) -> Result<ServerCertVerified, rustls::Error> {
            Ok(ServerCertVerified::assertion())
        }
        fn verify_tls12_signature(
            &self,
            m: &[u8],
            c: &CertificateDer<'_>,
            d: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls12_signature(
                m,
                c,
                d,
                &self.0.signature_verification_algorithms,
            )
        }
        fn verify_tls13_signature(
            &self,
            m: &[u8],
            c: &CertificateDer<'_>,
            d: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls13_signature(
                m,
                c,
                d,
                &self.0.signature_verification_algorithms,
            )
        }
        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.0.signature_verification_algorithms.supported_schemes()
        }
    }

    /// `sslmode=verify-ca`: the chain must lead to a trusted root, but the name is not checked.
    #[derive(Debug)]
    pub struct ChainOnly(pub Arc<WebPkiServerVerifier>);

    impl ServerCertVerifier for ChainOnly {
        fn verify_server_cert(
            &self,
            end: &CertificateDer<'_>,
            mid: &[CertificateDer<'_>],
            name: &ServerName<'_>,
            ocsp: &[u8],
            now: UnixTime,
        ) -> Result<ServerCertVerified, rustls::Error> {
            match self.0.verify_server_cert(end, mid, name, ocsp, now) {
                Err(rustls::Error::InvalidCertificate(
                    CertificateError::NotValidForName
                    | CertificateError::NotValidForNameContext { .. },
                )) => Ok(ServerCertVerified::assertion()),
                other => other,
            }
        }
        fn verify_tls12_signature(
            &self,
            m: &[u8],
            c: &CertificateDer<'_>,
            d: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            self.0.verify_tls12_signature(m, c, d)
        }
        fn verify_tls13_signature(
            &self,
            m: &[u8],
            c: &CertificateDer<'_>,
            d: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            self.0.verify_tls13_signature(m, c, d)
        }
        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.0.supported_verify_schemes()
        }
    }
}

impl Pg {
    pub fn connect(url: &str) -> Result<Self> {
        let (url, check) = clean_url(url);
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()?;
        let config = if check.chain {
            let mut roots = rustls::RootCertStore::empty();
            match &check.root {
                Some(file) => {
                    use rustls::pki_types::pem::PemObject;
                    let certs: Vec<_> = rustls::pki_types::CertificateDer::pem_file_iter(file)
                        .with_context(|| format!("could not read sslrootcert {file}"))?
                        .collect::<Result<_, _>>()
                        .with_context(|| format!("sslrootcert {file} is not a PEM file"))?;
                    let (added, _) = roots.add_parsable_certificates(certs);
                    if added == 0 {
                        bail!("sslrootcert {file} holds no usable certificate");
                    }
                }
                None => roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
            }
            let webpki = rustls::client::WebPkiServerVerifier::builder_with_provider(
                Arc::new(roots),
                provider.clone(),
            )
            .build()?;
            let verifier: Arc<dyn rustls::client::danger::ServerCertVerifier> = if check.name {
                webpki
            } else {
                Arc::new(tls::ChainOnly(webpki))
            };
            builder
                .dangerous()
                .with_custom_certificate_verifier(verifier)
                .with_no_client_auth()
        } else {
            builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(tls::Encrypt(provider)))
                .with_no_client_auth()
        };
        let mut client =
            postgres::Client::connect(&url, tokio_postgres_rustls::MakeRustlsConnect::new(config))
                .map_err(|e| anyhow::anyhow!("could not connect to Postgres: {e}"))?;
        // Fixed formats, so the same data always reads back as the same bytes.
        client.batch_execute(&FORMATS.replace("SET LOCAL", "SET"))?;
        Ok(Self {
            client,
            triggers_off: vec![],
            quiet: false,
            fks_off: vec![],
            parts_todo: vec![],
            views_todo: vec![],
        })
    }

    /// Creates a table that is not there now. Gone when it cannot be made (say a type it needs
    /// is missing): the other tables still come back.
    fn create_table(&mut self, t: &Table, notes: &mut Vec<String>) -> Shape {
        if t.create.is_empty() {
            notes.push(format!(
                "table {} is gone and this savepoint cannot make it again, so its rows were left out",
                t.name
            ));
            return Shape::Gone;
        }
        let main = format!("CREATE TABLE {} (", t.id);
        for s in &t.create {
            if let Err(e) = self.try_sql(s) {
                if s.starts_with(&main) {
                    notes.push(format!(
                        "could not create table {} again ({e}), so its rows were left out",
                        t.name
                    ));
                    return Shape::Gone;
                }
                notes.push(format!("{}: {e}", t.name));
            }
        }
        Shape::Empty
    }

    /// Drops what the table has now but did not have at the savepoint (a constraint, index,
    /// trigger, policy, default), before rows are written, and lines up what it is missing for
    /// `finish`. Partitions are made now, since rows go into them.
    fn parts_before(&mut self, t: &Table, c: &Table, notes: &mut Vec<String>) {
        let (Some(want), Some(have)) = (&t.parts, &c.parts) else {
            return;
        };
        let wanted: HashMap<&str, &str> =
            want.iter().map(|p| (p.0.as_str(), p.1.as_str())).collect();
        let had: HashMap<&str, &str> = have.iter().map(|p| (p.0.as_str(), p.1.as_str())).collect();
        for (key, create, drop) in have {
            if wanted.get(key.as_str()) != Some(&create.as_str())
                && !drop.is_empty()
                && let Err(e) = self.try_sql(drop)
            {
                notes.push(format!("{}: could not remove {key}: {e}", t.name));
            }
        }
        for (key, create, _) in want {
            if had.get(key.as_str()) == Some(&create.as_str()) {
                continue;
            }
            if key.starts_with("partition ") {
                if let Err(e) = self.try_sql(create) {
                    notes.push(format!("{}: could not make {key} again: {e}", t.name));
                }
            } else {
                self.parts_todo.push((t.name.clone(), create.clone()));
            }
        }
    }

    /// Types and functions that are gone come back before the tables that use them. Views that
    /// changed are dropped here and, with the ones that are gone, made again in `finish`.
    /// Objects that are new since the savepoint are left alone.
    fn objects_before(&mut self, target: &Schema, current: &Schema, notes: &mut Vec<String>) {
        let have: HashMap<(&str, &str), &str> = current
            .extra
            .iter()
            .map(|(k, n, sql)| ((k.as_str(), n.as_str()), sql.as_str()))
            .collect();
        for kind in ["enum", "domain", "composite", "function"] {
            for (k, n, sql) in target.extra.iter().filter(|e| e.0 == kind) {
                match have.get(&(k.as_str(), n.as_str())) {
                    None => {
                        if let Err(e) = self.try_sql(sql) {
                            notes.push(format!("could not make {kind} {n} again: {e}"));
                        }
                    }
                    Some(now) if now != sql => {
                        if kind == "function" {
                            // pg_get_functiondef writes CREATE OR REPLACE. A changed return type
                            // needs the old one dropped first.
                            if self.try_sql(sql).is_err()
                                && let Err(e) = self.try_sql(&format!("DROP FUNCTION {n}; {sql}"))
                            {
                                notes.push(format!("could not put function {n} back: {e}"));
                            }
                        } else if !(kind == "enum" && enum_grew(sql, now)) {
                            notes.push(format!(
                                "{kind} {n} changed since the savepoint and was left as it is now"
                            ));
                        }
                    }
                    _ => {}
                }
            }
        }
        for (k, n, sql) in &current.extra {
            let changed = target
                .extra
                .iter()
                .any(|(tk, tn, tsql)| tk == k && tn == n && tsql != sql);
            if changed && (k == "view" || k == "matview") {
                let what = if k == "view" {
                    "VIEW"
                } else {
                    "MATERIALIZED VIEW"
                };
                let _ = self.try_sql(&format!("DROP {what} IF EXISTS {n} CASCADE"));
            }
        }
        self.views_todo = target
            .extra
            .iter()
            .filter(|e| matches!(e.0.as_str(), "view" | "matview" | "index"))
            .cloned()
            .collect();
    }

    /// Makes the views, materialized views and their indexes that are missing. A view can use
    /// another view, so this goes round until nothing more can be made.
    fn views_after(&mut self, notes: &mut Vec<String>) {
        let mut todo = std::mem::take(&mut self.views_todo);
        let mut errors: Vec<String> = vec![];
        for _ in 0..8 {
            let before = todo.len();
            let mut left = vec![];
            errors.clear();
            for (kind, name, sql) in todo {
                let there = self
                    .client
                    .query_one("SELECT to_regclass($1) IS NOT NULL", &[&name])
                    .map(|r| r.get::<_, bool>(0))
                    .unwrap_or(false);
                if there {
                    continue;
                }
                if let Err(e) = self.try_sql(&sql) {
                    errors.push(format!("could not make {kind} {name} again: {e}"));
                    left.push((kind, name, sql));
                }
            }
            let stuck = left.len() == before;
            todo = left;
            if todo.is_empty() || stuck {
                break;
            }
        }
        notes.extend(errors);
    }

    fn try_sql(&mut self, sql: &str) -> Result<()> {
        self.client.batch_execute("SAVEPOINT undoable_step")?;
        match self.client.batch_execute(sql) {
            Ok(()) => {
                self.client
                    .batch_execute("RELEASE SAVEPOINT undoable_step")?;
                Ok(())
            }
            Err(e) => {
                self.client.batch_execute(
                    "ROLLBACK TO SAVEPOINT undoable_step; RELEASE SAVEPOINT undoable_step",
                )?;
                Err(anyhow::anyhow!("{}", pg_error(&e)))
            }
        }
    }

    fn try_exec(&mut self, sql: &str, params: &[Option<String>]) -> Result<()> {
        let refs: Vec<&(dyn ToSql + Sync)> =
            params.iter().map(|p| p as &(dyn ToSql + Sync)).collect();
        self.client.batch_execute("SAVEPOINT undoable_step")?;
        match self.client.execute(sql, &refs) {
            Ok(_) => {
                self.client
                    .batch_execute("RELEASE SAVEPOINT undoable_step")?;
                Ok(())
            }
            Err(e) => {
                self.client.batch_execute(
                    "ROLLBACK TO SAVEPOINT undoable_step; RELEASE SAVEPOINT undoable_step",
                )?;
                Err(anyhow::anyhow!("{}", pg_error(&e)))
            }
        }
    }

    fn schema(&mut self) -> Result<Schema> {
        let skip = SKIP_SCHEMAS
            .iter()
            .map(|s| format!("'{s}'"))
            .collect::<Vec<_>>()
            .join(", ");
        let tabs = format!(
            "WITH tabs AS (SELECT c.oid, n.nspname AS s, c.relname AS r, c.relkind, c.relrowsecurity AS rls, c.relforcerowsecurity AS frls, \
             EXISTS (SELECT 1 FROM pg_inherits i JOIN pg_class ch ON ch.oid = i.inhrelid WHERE i.inhparent = c.oid AND NOT ch.relispartition) AS inh \
             FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relkind IN ('r', 'p') AND NOT c.relispartition AND n.nspname NOT IN ({skip}) AND n.nspname NOT LIKE 'pg\\_%' \
             AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.deptype = 'e')) "
        );
        let display = |s: &str, r: &str| {
            if s == "public" {
                r.to_string()
            } else {
                format!("{s}.{r}")
            }
        };

        struct Raw {
            oid: i64,
            name: String,
            id: String,
            partitioned: bool,
            rls: bool,
            frls: bool,
            data: Vec<Col>,
            defs: Vec<String>,
            sig: Vec<String>,
            seqs: Vec<(String, String)>,
            pk: Vec<String>,
            cons: Vec<String>,
            fks: Vec<String>,
            refs: Vec<String>,
            indexes: Vec<String>,
            policies: Vec<String>,
            triggers: Vec<String>,
            only: bool,
            parts: Vec<(String, String, String)>,
            partkey: Option<String>,
            partitions: Vec<String>,
        }
        let mut raws: Vec<Raw> = vec![];
        for r in self.client.query(
            &format!("{tabs} SELECT oid::int8, s::text, r::text, relkind::text, rls, frls, inh, \
                      CASE WHEN relkind = 'p' THEN pg_get_partkeydef(oid) END FROM tabs ORDER BY s, r"),
            &[],
        )? {
            let (s, t): (String, String) = (r.get(1), r.get(2));
            raws.push(Raw {
                oid: r.get(0),
                name: display(&s, &t),
                id: format!("{}.{}", qi(&s), qi(&t)),
                partitioned: r.get::<_, String>(3) == "p",
                rls: r.get(4),
                frls: r.get(5),
                data: vec![],
                defs: vec![],
                sig: vec![],
                seqs: vec![],
                pk: vec![],
                cons: vec![],
                fks: vec![],
                refs: vec![],
                indexes: vec![],
                policies: vec![],
                triggers: vec![],
                only: r.get(6),
                parts: vec![],
                partkey: r.get(7),
                partitions: vec![],
            });
        }
        let by_oid: HashMap<i64, usize> =
            raws.iter().enumerate().map(|(i, r)| (r.oid, i)).collect();

        for r in self.client.query(
            &format!(
                "{tabs} SELECT a.attrelid::int8, a.attname::text, format_type(a.atttypid, a.atttypmod), a.attnotnull, \
                 pg_get_expr(d.adbin, d.adrelid), a.attidentity::text, a.attgenerated::text \
                 FROM pg_attribute a JOIN tabs t ON t.oid = a.attrelid \
                 LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
                 WHERE a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attrelid, a.attnum"
            ),
            &[],
        )? {
            let Some(&i) = by_oid.get(&r.get::<_, i64>(0)) else { continue };
            let raw = &mut raws[i];
            let name: String = r.get(1);
            let ty: String = r.get(2);
            let not_null: bool = r.get(3);
            let default: Option<String> = r.get(4);
            let identity: String = r.get(5);
            let generated: String = r.get(6);
            if generated == "s" {
                let def = format!(
                    "{} {ty} GENERATED ALWAYS AS ({}) STORED",
                    qi(&name),
                    default.unwrap_or_default()
                );
                raw.sig.push(def.clone());
                raw.defs.push(def);
                continue;
            }
            let mut def = format!("{} {ty}", qi(&name));
            match identity.as_str() {
                "a" => def += " GENERATED ALWAYS AS IDENTITY",
                "d" => def += " GENERATED BY DEFAULT AS IDENTITY",
                _ => {
                    if let Some(d) = &default {
                        raw.parts.push((
                            format!("default {name}"),
                            format!("ALTER TABLE {} ALTER COLUMN {} SET DEFAULT {d}", raw.id, qi(&name)),
                            format!("ALTER TABLE {} ALTER COLUMN {} DROP DEFAULT", raw.id, qi(&name)),
                        ));
                        def += &format!(" DEFAULT {d}");
                        if let Some(rest) = d.strip_prefix("nextval('")
                            && let Some(seq) = rest.split("'::regclass").next()
                        {
                            raw.seqs.push((seq.replace("''", "'"), name.clone()));
                        }
                    }
                }
            }
            raw.sig.push(format!("{} {ty} {identity}", qi(&name)));
            raw.defs.push(format!("{def}{}", if not_null { " NOT NULL" } else { "" }));
            raw.data.push(Col {
                name,
                ty,
                def,
                not_null,
                insert_only: identity == "a",
            });
        }

        for r in self.client.query(
            &format!(
                "{tabs} SELECT k.conrelid::int8, k.conname::text, k.contype::text, pg_get_constraintdef(k.oid), \
                 rt.s::text, rt.r::text, \
                 array(SELECT a.attname::text FROM unnest(k.conkey) WITH ORDINALITY u(n, o) \
                       JOIN pg_attribute a ON a.attrelid = k.conrelid AND a.attnum = u.n ORDER BY u.o), \
                 k.conislocal \
                 FROM pg_constraint k JOIN tabs t ON t.oid = k.conrelid LEFT JOIN tabs rt ON rt.oid = k.confrelid \
                 WHERE k.contype IN ('p', 'u', 'c', 'f', 'x') ORDER BY 1, 2"
            ),
            &[],
        )? {
            let Some(&i) = by_oid.get(&r.get::<_, i64>(0)) else { continue };
            let raw = &mut raws[i];
            let name: String = r.get(1);
            let kind: String = r.get(2);
            let def: String = r.get(3);
            let stmt = format!("CONSTRAINT {} {def}", qi(&name));
            if kind != "p" && r.get::<_, bool>(7) {
                raw.parts.push((
                    format!("constraint {name}"),
                    format!("ALTER TABLE {} ADD {stmt}", raw.id),
                    format!("ALTER TABLE {} DROP CONSTRAINT {}", raw.id, qi(&name)),
                ));
            }
            match kind.as_str() {
                "f" => {
                    raw.fks.push(format!("ALTER TABLE {} ADD {stmt}", raw.id));
                    if let (Some(s), Some(t)) = (r.get::<_, Option<String>>(4), r.get::<_, Option<String>>(5)) {
                        raw.refs.push(display(&s, &t));
                    }
                }
                k => {
                    if k == "p" {
                        raw.pk = r.get(6);
                        raw.sig.push(format!("pk {}", raw.pk.join(",")));
                    }
                    raw.cons.push(stmt);
                }
            }
        }
        for r in self.client.query(
            &format!(
                "{tabs} SELECT i.indrelid::int8, pg_get_indexdef(i.indexrelid), quote_ident(t.s) || '.' || quote_ident(ic.relname) \
                 FROM pg_index i JOIN tabs t ON t.oid = i.indrelid JOIN pg_class ic ON ic.oid = i.indexrelid \
                 WHERE NOT EXISTS (SELECT 1 FROM pg_constraint k WHERE k.conindid = i.indexrelid AND k.conrelid = i.indrelid) ORDER BY 1, 2"
            ),
            &[],
        )? {
            if let Some(&i) = by_oid.get(&r.get::<_, i64>(0)) {
                let (def, name): (String, String) = (r.get(1), r.get(2));
                raws[i].parts.push((format!("index {name}"), def.clone(), format!("DROP INDEX {name}")));
                raws[i].indexes.push(def);
            }
        }
        for r in self.client.query(
            &format!(
                "{tabs} SELECT p.polrelid::int8, p.polname::text, p.polpermissive, p.polcmd::text, \
                 coalesce((SELECT string_agg(CASE WHEN x = 0 THEN 'PUBLIC' ELSE quote_ident(pg_get_userbyid(x)::text) END, ', ') FROM unnest(p.polroles) x), 'PUBLIC'), \
                 pg_get_expr(p.polqual, p.polrelid), pg_get_expr(p.polwithcheck, p.polrelid) \
                 FROM pg_policy p JOIN tabs t ON t.oid = p.polrelid ORDER BY 1, 2"
            ),
            &[],
        )? {
            let Some(&i) = by_oid.get(&r.get::<_, i64>(0)) else { continue };
            let cmd = match r.get::<_, String>(3).as_str() {
                "r" => "SELECT",
                "a" => "INSERT",
                "w" => "UPDATE",
                "d" => "DELETE",
                _ => "ALL",
            };
            let mut s = format!(
                "CREATE POLICY {} ON {} AS {} FOR {cmd} TO {}",
                qi(&r.get::<_, String>(1)),
                raws[i].id,
                if r.get::<_, bool>(2) { "PERMISSIVE" } else { "RESTRICTIVE" },
                r.get::<_, String>(4)
            );
            if let Some(u) = r.get::<_, Option<String>>(5) {
                s += &format!(" USING ({u})");
            }
            if let Some(c) = r.get::<_, Option<String>>(6) {
                s += &format!(" WITH CHECK ({c})");
            }
            let drop = format!("DROP POLICY {} ON {}", qi(&r.get::<_, String>(1)), raws[i].id);
            raws[i].parts.push((format!("policy {}", r.get::<_, String>(1)), s.clone(), drop));
            raws[i].policies.push(s);
        }
        for r in self.client.query(
            &format!(
                "{tabs} SELECT g.tgrelid::int8, pg_get_triggerdef(g.oid), g.tgname::text FROM pg_trigger g JOIN tabs t ON t.oid = g.tgrelid \
                 WHERE NOT g.tgisinternal ORDER BY 1, 2"
            ),
            &[],
        )? {
            if let Some(&i) = by_oid.get(&r.get::<_, i64>(0)) {
                let (def, name): (String, String) = (r.get(1), r.get(2));
                let drop = format!("DROP TRIGGER {} ON {}", qi(&name), raws[i].id);
                raws[i].parts.push((format!("trigger {name}"), def.clone(), drop));
                raws[i].triggers.push(def);
            }
        }
        // Partitions are read through their parent, so they are made again with it.
        let partitions = format!(
            "{} , p AS (SELECT i.inhparent AS root, i.inhrelid AS oid, i.inhparent AS parent, 1 AS depth \
             FROM pg_inherits i JOIN tabs t ON t.oid = i.inhparent JOIN pg_class c ON c.oid = i.inhrelid WHERE c.relispartition \
             UNION ALL SELECT p.root, i.inhrelid, i.inhparent, p.depth + 1 FROM p JOIN pg_inherits i ON i.inhparent = p.oid) \
             SELECT p.root::int8, p.oid::regclass::text, p.parent::regclass::text, pg_get_expr(c.relpartbound, c.oid), \
             CASE WHEN c.relkind = 'p' THEN pg_get_partkeydef(c.oid) END \
             FROM p JOIN pg_class c ON c.oid = p.oid ORDER BY 1, p.depth, 2",
            tabs.trim_end().replacen("WITH ", "WITH RECURSIVE ", 1)
        );
        for r in self.client.query(&partitions, &[])? {
            let Some(&i) = by_oid.get(&r.get::<_, i64>(0)) else {
                continue;
            };
            let (name, parent, bound): (String, String, String) = (r.get(1), r.get(2), r.get(3));
            let mut sql = format!("CREATE TABLE {name} PARTITION OF {parent} {bound}");
            if let Some(key) = r.get::<_, Option<String>>(4) {
                sql += &format!(" PARTITION BY {key}");
            }
            // Never dropped: a partition holds rows.
            raws[i]
                .parts
                .push((format!("partition {name}"), sql.clone(), String::new()));
            raws[i].partitions.push(sql);
        }

        let mut schema = Schema::default();
        for mut raw in raws {
            // Rows are stored with columns by name, so a column added back at the end of the
            // table reads the same as before.
            raw.data.sort_by(|a, b| a.name.cmp(&b.name));
            raw.sig.sort();
            let pk: Vec<usize> = raw
                .pk
                .iter()
                .filter_map(|n| raw.data.iter().position(|c| &c.name == n))
                .collect();
            for c in raw
                .data
                .iter()
                .filter(|c| c.not_null && !raw.pk.contains(&c.name))
            {
                raw.parts.push((
                    format!("not null {}", c.name),
                    format!(
                        "ALTER TABLE {} ALTER COLUMN {} SET NOT NULL",
                        raw.id,
                        qi(&c.name)
                    ),
                    format!(
                        "ALTER TABLE {} ALTER COLUMN {} DROP NOT NULL",
                        raw.id,
                        qi(&c.name)
                    ),
                ));
            }
            if raw.rls {
                raw.parts.push((
                    "row level security".into(),
                    format!("ALTER TABLE {} ENABLE ROW LEVEL SECURITY", raw.id),
                    format!("ALTER TABLE {} DISABLE ROW LEVEL SECURITY", raw.id),
                ));
            }
            if raw.frls {
                raw.parts.push((
                    "forced row level security".into(),
                    format!("ALTER TABLE {} FORCE ROW LEVEL SECURITY", raw.id),
                    format!("ALTER TABLE {} NO FORCE ROW LEVEL SECURITY", raw.id),
                ));
            }
            raw.parts.sort();
            let mut create = vec![];
            if !raw.partitioned || raw.partkey.is_some() {
                for (seq, _) in &raw.seqs {
                    create.push(format!("CREATE SEQUENCE IF NOT EXISTS {seq}"));
                }
                let mut body = raw.defs.clone();
                body.extend(raw.cons.iter().cloned());
                let by = raw
                    .partkey
                    .as_ref()
                    .map(|k| format!(" PARTITION BY {k}"))
                    .unwrap_or_default();
                create.push(format!("CREATE TABLE {} ({}){by}", raw.id, body.join(", ")));
                create.extend(raw.partitions.iter().cloned());
                if raw.rls {
                    create.push(format!("ALTER TABLE {} ENABLE ROW LEVEL SECURITY", raw.id));
                }
                if raw.frls {
                    create.push(format!("ALTER TABLE {} FORCE ROW LEVEL SECURITY", raw.id));
                }
                create.extend(raw.policies.iter().cloned());
            }
            let mut after = raw.indexes.clone();
            after.extend(raw.fks.iter().cloned());
            after.extend(raw.triggers.iter().cloned());
            for (seq, col) in &raw.seqs {
                after.push(format!(
                    "ALTER SEQUENCE {seq} OWNED BY {}.{}",
                    raw.id,
                    qi(col)
                ));
            }
            let mut refs = raw.refs.clone();
            refs.sort();
            refs.dedup();
            schema.tables.push(Table {
                name: raw.name,
                id: raw.id,
                cols: raw.data,
                pk: if pk.len() == raw.pk.len() { pk } else { vec![] },
                refs,
                create,
                after,
                sig: raw.sig.join("\n"),
                parts: Some(raw.parts),
                only: raw.only,
                exact: false,
            });
        }
        schema.extra = self.objects(&skip)?;
        Ok(schema)
    }

    /// Types, functions and views of the app's schemas: (kind, name, SQL that creates it).
    /// Each kind is read on its own, so a server that lacks one (an older Postgres, a
    /// compatible database) still saves the rest.
    fn objects(&mut self, skip: &str) -> Result<Vec<(String, String, String)>> {
        let ns = format!(
            "n.nspname NOT IN ({skip}) AND n.nspname NOT LIKE 'pg\\_%' AND n.nspname <> 'information_schema'"
        );
        let mine = |class: &str, oid: &str| {
            format!(
                "NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = '{class}'::regclass AND d.objid = {oid} AND d.deptype = 'e')"
            )
        };
        let name = "quote_ident(n.nspname) || '.' || quote_ident";
        let queries = [
            (
                "enum",
                format!(
                    "SELECT {name}(t.typname), 'CREATE TYPE ' || {name}(t.typname) || ' AS ENUM (' || \
                     coalesce((SELECT string_agg(quote_literal(e.enumlabel), ', ' ORDER BY e.enumsortorder) FROM pg_enum e WHERE e.enumtypid = t.oid), '') || ')' \
                     FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace WHERE t.typtype = 'e' AND {ns} AND {}",
                    mine("pg_type", "t.oid")
                ),
            ),
            (
                "domain",
                format!(
                    "SELECT {name}(t.typname), 'CREATE DOMAIN ' || {name}(t.typname) || ' AS ' || format_type(t.typbasetype, t.typtypmod) || \
                     coalesce(' DEFAULT ' || t.typdefault, '') || CASE WHEN t.typnotnull THEN ' NOT NULL' ELSE '' END || \
                     coalesce((SELECT string_agg(' CONSTRAINT ' || quote_ident(c.conname) || ' ' || pg_get_constraintdef(c.oid), '' ORDER BY c.conname) \
                               FROM pg_constraint c WHERE c.contypid = t.oid), '') \
                     FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace WHERE t.typtype = 'd' AND {ns} AND {}",
                    mine("pg_type", "t.oid")
                ),
            ),
            (
                "composite",
                format!(
                    "SELECT {name}(t.typname), 'CREATE TYPE ' || {name}(t.typname) || ' AS (' || \
                     coalesce((SELECT string_agg(quote_ident(a.attname) || ' ' || format_type(a.atttypid, a.atttypmod), ', ' ORDER BY a.attnum) \
                               FROM pg_attribute a WHERE a.attrelid = t.typrelid AND a.attnum > 0 AND NOT a.attisdropped), '') || ')' \
                     FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace JOIN pg_class c ON c.oid = t.typrelid \
                     WHERE t.typtype = 'c' AND c.relkind = 'c' AND {ns} AND {}",
                    mine("pg_type", "t.oid")
                ),
            ),
            (
                "function",
                format!(
                    "SELECT {name}(p.proname) || '(' || pg_get_function_identity_arguments(p.oid) || ')', pg_get_functiondef(p.oid) \
                     FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace WHERE p.prokind IN ('f', 'p') AND {ns} AND {}",
                    mine("pg_proc", "p.oid")
                ),
            ),
            (
                "view",
                format!(
                    "SELECT {name}(c.relname), 'CREATE VIEW ' || {name}(c.relname) || ' AS ' || pg_get_viewdef(c.oid) \
                     FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind = 'v' AND {ns} AND {}",
                    mine("pg_class", "c.oid")
                ),
            ),
            (
                "matview",
                format!(
                    "SELECT {name}(c.relname), 'CREATE MATERIALIZED VIEW ' || {name}(c.relname) || ' AS ' || pg_get_viewdef(c.oid) \
                     FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind = 'm' AND {ns} AND {}",
                    mine("pg_class", "c.oid")
                ),
            ),
            (
                "index",
                format!(
                    "SELECT {name}(ic.relname), pg_get_indexdef(i.indexrelid) FROM pg_index i \
                     JOIN pg_class c ON c.oid = i.indrelid JOIN pg_class ic ON ic.oid = i.indexrelid \
                     JOIN pg_namespace n ON n.oid = ic.relnamespace WHERE c.relkind = 'm' AND {ns}"
                ),
            ),
        ];
        let mut out = vec![];
        for (kind, sql) in queries {
            self.client.batch_execute("SAVEPOINT undoable_objects")?;
            match self.client.query(&format!("{sql} ORDER BY 1"), &[]) {
                Ok(rows) => {
                    self.client
                        .batch_execute("RELEASE SAVEPOINT undoable_objects")?;
                    for r in rows {
                        let (n, def): (Option<String>, Option<String>) = (r.get(0), r.get(1));
                        if let (Some(n), Some(def)) = (n, def) {
                            out.push((
                                kind.to_string(),
                                n,
                                def.trim_end().trim_end_matches(';').to_string(),
                            ));
                        }
                    }
                }
                Err(_) => {
                    self.client
                        .batch_execute("ROLLBACK TO SAVEPOINT undoable_objects; RELEASE SAVEPOINT undoable_objects")?;
                }
            }
        }
        Ok(out)
    }

    fn bucket_expr(t: &Table) -> String {
        let pk: Vec<String> =
            t.pk.iter()
                .map(|&i| format!("x.{}", qi(&t.cols[i].name)))
                .collect();
        format!(
            "(hashtext(ROW({}, 0)::text) & {})::int4",
            pk.join(", "),
            BUCKETS - 1
        )
    }
}

fn pg_error(e: &postgres::Error) -> String {
    match e.as_db_error() {
        Some(db) => db.message().to_string(),
        None => e.to_string(),
    }
}

impl Driver for Pg {
    fn read(&mut self) -> Result<Schema> {
        self.client
            .batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")?;
        self.client.batch_execute(FORMATS)?;
        self.schema()
    }

    fn buckets(&mut self, t: &Table) -> Result<Option<Vec<(u16, String)>>> {
        // Each row is turned into text once and hashed twice, and the bigint sums are added in
        // 128 bits instead of numeric. The text that comes out is exactly what older versions
        // stored, so their fingerprints still match.
        let sql = format!(
            "SELECT b, count(*)::text || ':' || sum(hashtextextended(s, 0))::text || ':' || sum(hashtextextended(s, 7))::text \
             FROM (SELECT {b} AS b, x::text AS s FROM {} x) y GROUP BY 1",
            rel(t),
            b = Self::bucket_expr(t)
        );
        let rows = self
            .client
            .query(&sql, &[])
            .map_err(|e| anyhow::anyhow!("{}", pg_error(&e)))?;
        Ok(Some(
            rows.iter()
                .map(|r| (r.get::<_, i32>(0) as u16, r.get::<_, String>(1)))
                .collect(),
        ))
    }

    fn scan(
        &mut self,
        t: &Table,
        only: Option<&[u16]>,
        f: &mut dyn FnMut(u16, Vec<Val>) -> Result<()>,
    ) -> Result<()> {
        let cols: Vec<String> = t
            .cols
            .iter()
            .map(|c| format!("x.{}::text", qi(&c.name)))
            .collect();
        let bucket = if t.pk.is_empty() {
            "0::int4".to_string()
        } else {
            Self::bucket_expr(t)
        };
        let mut sql = format!("SELECT {bucket}, {} FROM {} x", cols.join(", "), rel(t));
        let params: Vec<&(dyn ToSql + Sync)> = vec![];
        if let Some(only) = only {
            // Written into the SQL rather than passed as a parameter: a constant array is looked
            // up with a hash (Postgres 14+), a parameter is searched end to end for every row.
            let list: Vec<String> = only.iter().map(u16::to_string).collect();
            sql += &format!(" WHERE {bucket} = ANY('{{{}}}'::int4[])", list.join(","));
        }
        let mut it = self
            .client
            .query_raw(&sql, params.iter().map(|p| *p as &dyn ToSql))
            .map_err(|e| anyhow::anyhow!("{}", pg_error(&e)))?;
        while let Some(r) = it.next()? {
            let b = r.get::<_, i32>(0) as u16;
            let row: Vec<Val> = (1..=t.cols.len())
                .map(|i| match r.get::<_, Option<String>>(i) {
                    Some(s) => Val::Text(s),
                    None => Val::Null,
                })
                .collect();
            f(b, row)?;
        }
        Ok(())
    }

    fn done_reading(&mut self) -> Result<()> {
        self.client.batch_execute("COMMIT")?;
        Ok(())
    }

    fn reshape(
        &mut self,
        target: &Schema,
        current: &Schema,
        notes: &mut Vec<String>,
    ) -> Result<HashMap<String, Shape>> {
        self.client.batch_execute("BEGIN")?;
        self.client.batch_execute(FORMATS)?;
        // Owners and superusers can switch triggers and foreign key checks off for this
        // transaction. Otherwise triggers are switched off per table below.
        let quiet = self
            .try_sql("SET LOCAL session_replication_role = replica")
            .is_ok();
        self.quiet = quiet;
        // Functions are made before the tables and views they serve, so their bodies are
        // checked when they run, not now.
        let _ = self.try_sql("SET LOCAL check_function_bodies = off");
        self.objects_before(target, current, notes);
        for c in &current.tables {
            if !target.tables.iter().any(|t| t.name == c.name)
                && let Err(e) = self.try_sql(&format!("DROP TABLE {} CASCADE", c.id))
            {
                notes.push(format!(
                    "table {} is new since the savepoint and could not be removed: {e}",
                    c.name
                ));
            }
        }
        let mut shapes = HashMap::new();
        for t in super::ordered(&target.tables) {
            if let Some(c) = current.tables.iter().find(|c| c.name == t.name) {
                self.parts_before(t, c, notes);
            }
            let shape = match current.tables.iter().find(|c| c.name == t.name) {
                None => self.create_table(t, notes),
                Some(c) if c.sig == t.sig => Shape::Same,
                Some(c) => {
                    for col in &c.cols {
                        if !t.cols.iter().any(|x| x.name == col.name)
                            && let Err(e) = self.try_sql(&format!(
                                "ALTER TABLE {} DROP COLUMN {}",
                                t.id,
                                qi(&col.name)
                            ))
                        {
                            notes
                                .push(format!("{}.{} could not be removed: {e}", t.name, col.name));
                        }
                    }
                    for col in &t.cols {
                        match c.cols.iter().find(|x| x.name == col.name) {
                            None => {
                                self.try_sql(&format!(
                                    "ALTER TABLE {} ADD COLUMN {}",
                                    t.id, col.def
                                ))
                                .with_context(|| {
                                    format!("could not add {}.{} back", t.name, col.name)
                                })?;
                            }
                            Some(old) if old.ty != col.ty => {
                                let alter = format!(
                                    "ALTER TABLE {} ALTER COLUMN {} TYPE {} USING {}::text::{}",
                                    t.id,
                                    qi(&col.name),
                                    col.ty,
                                    qi(&col.name),
                                    col.ty
                                );
                                if self.try_sql(&alter).is_err() {
                                    self.try_sql(&format!(
                                        "ALTER TABLE {} DROP COLUMN {}; ALTER TABLE {} ADD COLUMN {}",
                                        t.id,
                                        qi(&col.name),
                                        t.id,
                                        col.def
                                    ))
                                    .with_context(|| format!("could not change {}.{} back", t.name, col.name))?;
                                }
                            }
                            _ => {}
                        }
                    }
                    Shape::Altered
                }
            };
            shapes.insert(t.name.clone(), shape);
        }
        Ok(shapes)
    }

    fn insert(&mut self, t: &Table, cols: &[usize], rows: &[Vec<Val>]) -> Result<()> {
        let names: Vec<String> = cols.iter().map(|&i| qi(&t.cols[i].name)).collect();
        let mut values = vec![];
        let mut params = vec![];
        for row in rows {
            let mut one = vec![];
            for (k, &i) in cols.iter().enumerate() {
                params.push(row[k].as_text());
                one.push(param(&t.cols[i], params.len()));
            }
            values.push(format!("({})", one.join(", ")));
        }
        let sql = format!(
            "INSERT INTO {} ({}) OVERRIDING SYSTEM VALUE VALUES {}",
            t.id,
            names.join(", "),
            values.join(", ")
        );
        self.try_exec(&sql, &params)
    }

    fn update(&mut self, t: &Table, row: &[Val]) -> Result<()> {
        let set: Vec<usize> = (0..t.cols.len())
            .filter(|i| !t.pk.contains(i) && !t.cols[*i].insert_only)
            .collect();
        if set.is_empty() {
            return Ok(());
        }
        let mut params = vec![];
        let mut sets = vec![];
        for &i in &set {
            params.push(row[i].as_text());
            sets.push(format!(
                "{} = {}",
                qi(&t.cols[i].name),
                param(&t.cols[i], params.len())
            ));
        }
        let mut wh = vec![];
        for &i in &t.pk {
            params.push(row[i].as_text());
            wh.push(format!(
                "{} = {}",
                qi(&t.cols[i].name),
                param(&t.cols[i], params.len())
            ));
        }
        let sql = format!(
            "UPDATE {} SET {} WHERE {}",
            rel(t),
            sets.join(", "),
            wh.join(" AND ")
        );
        self.try_exec(&sql, &params)
    }

    fn update_many(&mut self, t: &Table, rows: &[Vec<Val>]) -> Result<()> {
        if rows.len() == 1 {
            return self.update(t, &rows[0]);
        }
        let set: Vec<usize> = (0..t.cols.len())
            .filter(|i| !t.pk.contains(i) && !t.cols[*i].insert_only)
            .collect();
        if set.is_empty() || rows.is_empty() {
            return Ok(());
        }
        // UPDATE t SET a = v.c1 ... FROM (VALUES (...), (...)) v(c0, c1 ...) WHERE t.pk = v.c0
        let cols: Vec<usize> = t.pk.iter().copied().chain(set.iter().copied()).collect();
        let mut params = vec![];
        let mut values = vec![];
        for row in rows {
            let mut one = vec![];
            for &i in &cols {
                params.push(row[i].as_text());
                one.push(param(&t.cols[i], params.len()));
            }
            values.push(format!("({})", one.join(", ")));
        }
        let names: Vec<String> = (0..cols.len()).map(|k| format!("c{k}")).collect();
        let sets: Vec<String> = set
            .iter()
            .enumerate()
            .map(|(k, &i)| format!("{} = v.c{}", qi(&t.cols[i].name), t.pk.len() + k))
            .collect();
        let wh: Vec<String> =
            t.pk.iter()
                .enumerate()
                .map(|(k, &i)| format!("x.{} = v.c{k}", qi(&t.cols[i].name)))
                .collect();
        let sql = format!(
            "UPDATE {} AS x SET {} FROM (VALUES {}) AS v({}) WHERE {}",
            rel(t),
            sets.join(", "),
            values.join(", "),
            names.join(", "),
            wh.join(" AND ")
        );
        self.try_exec(&sql, &params)
    }

    fn delete(&mut self, t: &Table, keys: &[Vec<Val>]) -> Result<()> {
        let cols: Vec<String> = t.pk.iter().map(|&i| qi(&t.cols[i].name)).collect();
        let mut params = vec![];
        let mut tuples = vec![];
        for key in keys {
            let mut one = vec![];
            for (k, &i) in t.pk.iter().enumerate() {
                params.push(key[k].as_text());
                one.push(param(&t.cols[i], params.len()));
            }
            tuples.push(format!("({})", one.join(", ")));
        }
        let sql = format!(
            "DELETE FROM {} WHERE ({}) IN ({})",
            rel(t),
            cols.join(", "),
            tuples.join(", ")
        );
        self.try_exec(&sql, &params)
    }

    fn clear(&mut self, t: &Table) -> Result<()> {
        self.try_sql(&format!("DELETE FROM {}", rel(t)))
    }

    /// Without replica mode, foreign keys stay on and reject rows whose parent is not back yet:
    /// a table that points at itself or two tables that point at each other lose rows. In
    /// replica mode they are not checked at all, so a restore could commit rows that point at
    /// nothing. Either way the foreign keys on and into the tables that get writes are dropped
    /// for this transaction and added back, which checks them, in `finish`, before commit.
    fn before_writes(&mut self, touched: &[&Table], notes: &mut Vec<String>) -> Result<()> {
        if touched.is_empty() {
            return Ok(());
        }
        // Without replica mode user triggers would fire on every restored row. Switched off
        // only on tables that get writes: it locks the table until commit.
        if !self.quiet {
            for t in touched {
                if self
                    .try_sql(&format!("ALTER TABLE {} DISABLE TRIGGER USER", t.id))
                    .is_ok()
                {
                    self.triggers_off.push(t.id.clone());
                }
            }
        }
        let ids: Vec<String> = touched.iter().map(|t| t.id.clone()).collect();
        let rows = self
            .client
            .query(
                "SELECT DISTINCT c.conrelid::regclass::text, c.conname, pg_get_constraintdef(c.oid) \
                 FROM pg_constraint c, unnest($1::text[]) AS t(id) \
                 WHERE c.contype = 'f' AND c.conparentid = 0 \
                   AND (c.conrelid = to_regclass(t.id) OR c.confrelid = to_regclass(t.id))",
                &[&ids],
            )
            .map_err(|e| anyhow::anyhow!("{}", pg_error(&e)))?;
        for r in rows {
            let (table, name, def): (String, String, String) = (r.get(0), r.get(1), r.get(2));
            match self.try_sql(&format!(
                "ALTER TABLE {table} DROP CONSTRAINT {}",
                qi(&name)
            )) {
                Ok(()) => self.fks_off.push((table, name, def)),
                // Not the owner: the key stays on, and rows it rejects are retried and reported.
                Err(e) => {
                    if notes.len() < 5 {
                        notes.push(format!(
                            "foreign key {name} on {table} stays on during the restore ({e}), so rows that need each other may be skipped"
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    fn finish(
        &mut self,
        target: &Schema,
        shapes: &HashMap<String, Shape>,
        notes: &mut Vec<String>,
    ) -> Result<()> {
        for (table, name, def) in std::mem::take(&mut self.fks_off) {
            let add = format!("ALTER TABLE {table} ADD CONSTRAINT {} {def}", qi(&name));
            if self.try_sql(&add).is_ok() {
                continue;
            }
            // Some rows point at rows that are gone (say new rows kept whose parent was not in
            // the savepoint). Keep the data and the key for new writes, and say so.
            let unchecked = if def.ends_with("NOT VALID") {
                add.clone()
            } else {
                format!("{add} NOT VALID")
            };
            match self.try_sql(&unchecked) {
                Ok(()) => notes.push(format!(
                    "foreign key {name} on {table} is back as NOT VALID: some rows point at rows that are gone. Fix them, then run ALTER TABLE {table} VALIDATE CONSTRAINT {}",
                    qi(&name)
                )),
                Err(e) => bail!("could not put foreign key {name} on {table} back: {e}"),
            }
        }
        for t in &target.tables {
            match shapes.get(&t.name) {
                Some(Shape::Empty) => {
                    for s in &t.after {
                        if let Err(e) = self.try_sql(s) {
                            notes.push(format!("{}: {e}", t.name));
                        }
                    }
                }
                Some(Shape::Altered) => {
                    for c in t.cols.iter().filter(|c| c.not_null) {
                        if let Err(e) = self.try_sql(&format!(
                            "ALTER TABLE {} ALTER COLUMN {} SET NOT NULL",
                            t.id,
                            qi(&c.name)
                        )) {
                            notes.push(format!("{}.{} stays nullable: {e}", t.name, c.name));
                        }
                    }
                }
                _ => {}
            }
        }
        for (table, sql) in std::mem::take(&mut self.parts_todo) {
            if let Err(e) = self.try_sql(&sql) {
                notes.push(format!("{table}: could not put back {}: {e}", short(&sql)));
            }
        }
        self.views_after(notes);
        for t in &target.tables {
            // Sequences must move past rows that came back with their old ids, but never go
            // back: ids handed out since may be stored elsewhere (logs, payments, other systems),
            // and reusing them would make a new row look like one that was deleted.
            for c in &t.cols {
                if !matches!(c.ty.as_str(), "integer" | "bigint" | "smallint") {
                    continue;
                }
                let sql = format!(
                    "SELECT CASE WHEN m.v IS NOT NULL AND (m.v > q.last_value OR (m.v = q.last_value AND NOT q.is_called)) \
                     THEN setval(s, m.v, true) END \
                     FROM pg_get_serial_sequence($1, $2) s, \
                     LATERAL pg_sequence_last_value(s::regclass) lv, \
                     LATERAL (SELECT coalesce(lv, (SELECT seqstart FROM pg_sequence WHERE seqrelid = s::regclass)) AS last_value, lv IS NOT NULL AS is_called) q, \
                     LATERAL (SELECT max({col})::bigint AS v FROM {id}) m \
                     WHERE s IS NOT NULL",
                    col = qi(&c.name),
                    id = t.id
                );
                let args = [Some(t.id.clone()), Some(c.name.clone())];
                if self.try_exec(&sql, &args).is_err() {
                    // No pg_sequence_last_value (before Postgres 10, some compatible servers):
                    // at least move past the rows that came back.
                    let sql = format!(
                        "SELECT setval(s, coalesce((SELECT max({col}) FROM {id}), 1), (SELECT max({col}) FROM {id}) IS NOT NULL) \
                         FROM pg_get_serial_sequence($1, $2) s WHERE s IS NOT NULL",
                        col = qi(&c.name),
                        id = t.id
                    );
                    let _ = self.try_exec(&sql, &args);
                }
            }
        }
        for id in std::mem::take(&mut self.triggers_off) {
            let _ = self.try_sql(&format!("ALTER TABLE {id} ENABLE TRIGGER USER"));
        }
        self.client
            .batch_execute("COMMIT")
            .map_err(|e| anyhow::anyhow!("{}", pg_error(&e)))?;
        Ok(())
    }

    fn rollback(&mut self) {
        self.triggers_off.clear();
        self.fks_off.clear();
        self.parts_todo.clear();
        self.views_todo.clear();
        let _ = self.client.batch_execute("ROLLBACK");
    }
}

#[cfg(test)]
mod tests {
    use super::{Check, clean_url};

    #[test]
    fn drops_options_meant_for_other_tools() {
        assert_eq!(
            clean_url("postgres://a:b@h/db?pgbouncer=true&sslmode=require&connection_limit=1"),
            (
                "postgres://a:b@h/db?sslmode=require".into(),
                Check::default()
            )
        );
        assert_eq!(
            clean_url("postgres://a@h/db?sslmode=verify-full"),
            (
                "postgres://a@h/db?sslmode=require".into(),
                Check {
                    chain: true,
                    name: true,
                    root: None
                }
            )
        );
        assert_eq!(
            clean_url("postgres://a@h/db?sslmode=verify-ca&sslrootcert=%2Ftmp%2Frds.pem").1,
            Check {
                chain: true,
                name: false,
                root: Some("/tmp/rds.pem".into())
            }
        );
        assert_eq!(
            clean_url("postgres://a@h/db"),
            ("postgres://a@h/db".into(), Check::default())
        );
    }
}
