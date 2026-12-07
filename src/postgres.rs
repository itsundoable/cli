//! Postgres layer: `pg_dump` in custom format, restored with `pg_restore --clean`.
//! Going back restores the database to the savepoint. Rows created since are copied aside first
//! and put back afterwards (unless --exact), so customers who signed up after the savepoint stay.

use crate::envfiles;
use crate::store::{Layer, Project};
use anyhow::{Context, Result, bail};
use std::path::Path;
use std::process::Command;

pub fn resolve_url(project: &Project, url: &str) -> Result<String> {
    match url.strip_prefix("env:") {
        Some(name) => envfiles::lookup(project, name)
            .with_context(|| format!("{name} is not set in the environment or the env files")),
        None => Ok(url.to_string()),
    }
}

fn run(mut c: Command, what: &str) -> Result<()> {
    let out = c
        .output()
        .with_context(|| format!("could not run {what}. Install the Postgres client tools."))?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

pub fn save(project: &Project, name: &str, url: &str, dir: &Path) -> Result<Layer> {
    let url = resolve_url(project, url)?;
    let file = format!("db/{name}.pgdump");
    let dest = dir.join(&file);
    std::fs::create_dir_all(dest.parent().unwrap())?;
    let mut c = Command::new("pg_dump");
    c.args(["--format=custom", "--no-owner", "--no-privileges", "--file"])
        .arg(&dest)
        .arg("--dbname")
        .arg(&url);
    run(c, "pg_dump")?;
    let bytes = std::fs::metadata(&dest)?.len();
    Ok(Layer::Postgres {
        name: name.into(),
        file,
        bytes,
    })
}

fn psql(url: &str, sql: &str) -> Result<String> {
    let out = Command::new("psql")
        .args([
            "-X",
            "-q",
            "-At",
            "-v",
            "ON_ERROR_STOP=1",
            "--dbname",
            url,
            "-c",
            sql,
        ])
        .output()
        .context("could not run psql. Install the Postgres client tools.")?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Copies every user table that has a primary key into the `undoable_keep` schema.
const KEEP_COPY: &str = r#"
DROP SCHEMA IF EXISTS undoable_keep CASCADE;
CREATE SCHEMA undoable_keep;
DO $$
DECLARE t record;
BEGIN
  FOR t IN
    SELECT n.nspname AS s, c.relname AS r
    FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
    WHERE c.relkind IN ('r', 'p') AND NOT c.relispartition
      AND n.nspname NOT IN ('pg_catalog', 'information_schema', 'undoable_keep') AND n.nspname NOT LIKE 'pg_%'
      AND EXISTS (SELECT 1 FROM pg_constraint k WHERE k.conrelid = c.oid AND k.contype = 'p')
  LOOP
    EXECUTE format('CREATE TABLE undoable_keep.%I AS TABLE %I.%I', t.s || '.' || t.r, t.s, t.r);
  END LOOP;
END $$;
"#;

/// Puts back rows the savepoint does not have, matching on shared columns. A row whose key is
/// taken again is skipped. Tables are retried so foreign keys can land in any order.
/// Prints "kept skipped".
const KEEP_MERGE: &str = r#"
CREATE TEMP TABLE undoable_result (kept bigint, skipped bigint);
DO $$
DECLARE
  t record; cols text; n bigint; total bigint := 0; skipped bigint := 0;
  pending text[]; failed text[]; pass int := 0; s text; r text; seq record;
BEGIN
  SELECT coalesce(array_agg(c.relname), '{}') INTO pending
  FROM pg_class c JOIN pg_namespace ns ON ns.oid = c.relnamespace
  WHERE ns.nspname = 'undoable_keep' AND c.relkind = 'r';
  WHILE array_length(pending, 1) > 0 AND pass < 8 LOOP
    pass := pass + 1; failed := '{}';
    FOREACH r IN ARRAY pending LOOP
      s := split_part(r, '.', 1);
      IF to_regclass(format('%I.%I', s, substr(r, length(s) + 2))) IS NULL THEN CONTINUE; END IF;
      SELECT string_agg(format('%I', a.attname), ', ') INTO cols
      FROM pg_attribute a
      WHERE a.attrelid = format('%I.%I', s, substr(r, length(s) + 2))::regclass AND a.attnum > 0 AND NOT a.attisdropped AND a.attgenerated = ''
        AND EXISTS (SELECT 1 FROM pg_attribute b WHERE b.attrelid = format('undoable_keep.%I', r)::regclass AND b.attname = a.attname AND NOT b.attisdropped);
      IF cols IS NULL THEN CONTINUE; END IF;
      BEGIN
        EXECUTE format('INSERT INTO %I.%I (%s) OVERRIDING SYSTEM VALUE SELECT %s FROM undoable_keep.%I ON CONFLICT DO NOTHING', s, substr(r, length(s) + 2), cols, cols, r);
        GET DIAGNOSTICS n = ROW_COUNT;
        total := total + n;
      EXCEPTION WHEN foreign_key_violation OR not_null_violation OR check_violation THEN
        failed := failed || r;
      END;
    END LOOP;
    EXIT WHEN failed = pending;
    pending := failed;
  END LOOP;
  skipped := coalesce(array_length(pending, 1), 0);
  -- Sequences behind serial and identity columns must move past the rows that came back.
  FOR seq IN
    SELECT ns.nspname AS s, c.relname AS r, a.attname AS col, pg_get_serial_sequence(format('%I.%I', ns.nspname, c.relname), a.attname) AS q
    FROM pg_class c JOIN pg_namespace ns ON ns.oid = c.relnamespace JOIN pg_attribute a ON a.attrelid = c.oid
    WHERE c.relkind = 'r' AND a.attnum > 0 AND NOT a.attisdropped AND ns.nspname NOT IN ('pg_catalog', 'information_schema', 'undoable_keep')
      AND pg_get_serial_sequence(format('%I.%I', ns.nspname, c.relname), a.attname) IS NOT NULL
  LOOP
    EXECUTE format('SELECT setval(%L, greatest((SELECT max(%I) FROM %I.%I), 1))', seq.q, seq.col, seq.s, seq.r);
  END LOOP;
  INSERT INTO undoable_result VALUES (total, skipped);
END $$;
DROP SCHEMA undoable_keep CASCADE;
SELECT kept || ' ' || skipped FROM undoable_result;
"#;

pub struct PgRestore {
    pub kept: u64,
    /// Tables whose new rows could not come back (for example a foreign key to a row the savepoint does not have).
    pub skipped_tables: u64,
}

pub fn restore(project: &Project, url: &str, dump: &Path, keep_new: bool) -> Result<PgRestore> {
    let url = resolve_url(project, url)?;
    if keep_new {
        psql(&url, KEEP_COPY).context("copying new rows aside")?;
    }
    if let Err(e) = restore_dump(&url, dump) {
        if keep_new {
            let _ = psql(&url, "DROP SCHEMA IF EXISTS undoable_keep CASCADE");
        }
        return Err(e);
    }
    if !keep_new {
        return Ok(PgRestore {
            kept: 0,
            skipped_tables: 0,
        });
    }
    let out = psql(&url, KEEP_MERGE).context("putting new rows back")?;
    let mut it = out
        .lines()
        .last()
        .unwrap_or("0 0")
        .split(' ')
        .map(|n| n.parse().unwrap_or(0));
    Ok(PgRestore {
        kept: it.next().unwrap_or(0),
        skipped_tables: it.next().unwrap_or(0),
    })
}

fn restore_dump(url: &str, dump: &Path) -> Result<()> {
    let mut c = Command::new("pg_restore");
    c.args([
        "--clean",
        "--if-exists",
        "--no-owner",
        "--no-privileges",
        "--single-transaction",
        "--dbname",
    ])
    .arg(url)
    .arg(dump);
    run(c, "pg_restore")
}
