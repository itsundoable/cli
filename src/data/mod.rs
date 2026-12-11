//! Databases as state trees. Every engine is read the same way: a schema, then rows keyed by
//! primary key. Rows go into a state tree (see `tree`), so a savepoint of a big database only
//! stores what changed since the previous one.
//!
//! Saving asks the database for a fingerprint per bucket of rows first, and only reads the rows of
//! buckets whose fingerprint moved. Going back compares the savepoint's tree with the present one
//! and applies only the difference: changed and deleted rows come back, rows created since stay.

mod bson;
mod dns;
pub mod mongo;
pub mod mysql;
mod net;
pub mod pg;
pub mod redis;
pub mod sqlite;

use crate::config::{DatabaseConfig, DatabaseKind};
use crate::objects::Objects;
use crate::store::Project;
use crate::tree::{self, get_bytes, get_varint, put_varint};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Rows are put in one of this many buckets by a hash of their key.
pub const BUCKETS: u16 = 1024;

#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    Null,
    Int(i64),
    Real(f64),
    Text(String),
    Bytes(Vec<u8>),
}

impl Val {
    pub fn as_text(&self) -> Option<String> {
        match self {
            Val::Null => None,
            Val::Int(i) => Some(i.to_string()),
            Val::Real(f) => Some(f.to_string()),
            Val::Text(s) => Some(s.clone()),
            Val::Bytes(b) => Some(String::from_utf8_lossy(b).into_owned()),
        }
    }
}

pub fn encode(vals: &[Val]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vals.len() * 8);
    for v in vals {
        encode_val(&mut out, v);
    }
    out
}

fn encode_val(out: &mut Vec<u8>, v: &Val) {
    {
        match v {
            Val::Null => out.push(0),
            Val::Int(i) => {
                out.push(1);
                out.extend_from_slice(&i.to_be_bytes());
            }
            Val::Real(f) => {
                out.push(2);
                out.extend_from_slice(&f.to_bits().to_be_bytes());
            }
            Val::Text(s) => {
                out.push(3);
                put_varint(out, s.len() as u64);
                out.extend_from_slice(s.as_bytes());
            }
            Val::Bytes(b) => {
                out.push(4);
                put_varint(out, b.len() as u64);
                out.extend_from_slice(b);
            }
        }
    }
}

pub fn decode(mut d: &[u8]) -> Result<Vec<Val>> {
    let mut out = vec![];
    while let Some((&tag, rest)) = d.split_first() {
        d = rest;
        let fixed = |d: &mut &[u8]| -> Result<[u8; 8]> {
            if d.len() < 8 {
                bail!("a stored row is damaged");
            }
            let (a, b) = d.split_at(8);
            *d = b;
            Ok(a.try_into().expect("split_at(8) gives 8 bytes"))
        };
        out.push(match tag {
            0 => Val::Null,
            1 => Val::Int(i64::from_be_bytes(fixed(&mut d)?)),
            2 => Val::Real(f64::from_bits(u64::from_be_bytes(fixed(&mut d)?))),
            3 => Val::Text(String::from_utf8(get_bytes(&mut d)?.to_vec())?),
            4 => Val::Bytes(get_bytes(&mut d)?.to_vec()),
            _ => bail!("a stored row is damaged"),
        });
    }
    Ok(out)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Col {
    pub name: String,
    /// The engine's own type name.
    pub ty: String,
    /// The column as written in CREATE TABLE, for adding it back.
    #[serde(default)]
    pub def: String,
    #[serde(default)]
    pub not_null: bool,
    /// Writable only on insert (an identity column that is always generated).
    #[serde(default)]
    pub insert_only: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Table {
    /// Name shown to people, unique in the database.
    pub name: String,
    /// How SQL refers to it, quoted.
    pub id: String,
    /// Columns that hold data, in the order rows are stored.
    pub cols: Vec<Col>,
    /// Positions in `cols` of the primary key. Empty when there is none.
    pub pk: Vec<usize>,
    /// Tables this one points at with foreign keys.
    #[serde(default)]
    pub refs: Vec<String>,
    /// Statements that create the table, without what can wait until the rows are in.
    pub create: Vec<String>,
    /// Statements to run once the rows are in: indexes, foreign keys, triggers.
    #[serde(default)]
    pub after: Vec<String>,
    /// Same signature, same shape.
    pub sig: String,
    /// What the table holds besides rows and columns (constraints, indexes, triggers, policies,
    /// defaults, partitions), compared one by one: (key, SQL to create, SQL to drop, empty when
    /// it must never be dropped). None in savepoints made before these were saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parts: Option<Vec<(String, String, String)>>,
    /// Other tables inherit from this one, so its own rows are read and written with ONLY.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub only: bool,
    /// Always put back exactly as saved, rows created since included: the table belongs to
    /// something larger (a full text index) and mixing old and new rows would corrupt it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exact: bool,
}

impl Table {
    fn col(&self, name: &str) -> Option<usize> {
        self.cols.iter().position(|c| c.name == name)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Schema {
    pub tables: Vec<Table>,
    /// Views, triggers and indexes that are put back as a whole: (kind, name, sql).
    #[serde(default)]
    pub extra: Vec<(String, String, String)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TableState {
    pub name: String,
    pub rows: u64,
    /// Root of the state tree holding the rows.
    pub root: String,
    /// Bucket fingerprints from the database, to skip unchanged buckets next time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps: Option<String>,
}

/// How a table stands after the schema went back.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Shape {
    /// Same columns as the savepoint: only rows that differ are written.
    Same,
    /// Created again, so it is empty: every row is written.
    Empty,
    /// Columns were added, removed or retyped in place.
    Altered,
    /// Could not be created again (say a type it needs is gone): its rows are left out.
    Gone,
}

/// Starts a note that says what happened, not what went wrong: it does not make an undo
/// incomplete.
pub const INFO: &str = "\u{2139} ";

pub trait Driver {
    /// Starts a consistent read and returns the schema.
    fn read(&mut self) -> Result<Schema>;
    /// Fingerprint per bucket, or None when the engine cannot do it cheaply.
    fn buckets(&mut self, t: &Table) -> Result<Option<Vec<(u16, String)>>>;
    /// Rows of `t` (only those in `only` buckets, if given), each with its bucket.
    fn scan(
        &mut self,
        t: &Table,
        only: Option<&[u16]>,
        f: &mut dyn FnMut(u16, Vec<Val>) -> Result<()>,
    ) -> Result<()>;
    fn done_reading(&mut self) -> Result<()>;
    /// A hash of everything the database holds, cheaper than reading it, taken inside the read
    /// started by `read`. Equal digests must mean equal data. None when the engine cannot.
    fn digest(&mut self) -> Result<Option<String>> {
        Ok(None)
    }

    /// Starts writing and brings the schema back to `target`.
    fn reshape(
        &mut self,
        target: &Schema,
        current: &Schema,
        notes: &mut Vec<String>,
    ) -> Result<HashMap<String, Shape>>;
    /// Each call is all or nothing: on error nothing of it was applied and writing can go on.
    fn insert(&mut self, t: &Table, cols: &[usize], rows: &[Vec<Val>]) -> Result<()>;
    fn update(&mut self, t: &Table, row: &[Val]) -> Result<()>;
    /// Several updates in one statement where the engine can. All or nothing, like `insert`.
    fn update_many(&mut self, t: &Table, rows: &[Vec<Val>]) -> Result<()> {
        match rows {
            [row] => self.update(t, row),
            _ => bail!("one row at a time"),
        }
    }
    fn delete(&mut self, t: &Table, keys: &[Vec<Val>]) -> Result<()>;
    fn clear(&mut self, t: &Table) -> Result<()>;
    /// Called once before any row is written, with the tables that will get writes.
    fn before_writes(&mut self, _touched: &[&Table], _notes: &mut Vec<String>) -> Result<()> {
        Ok(())
    }
    /// Indexes, foreign keys, views, sequences. Then commits.
    fn finish(
        &mut self,
        target: &Schema,
        shapes: &HashMap<String, Shape>,
        notes: &mut Vec<String>,
    ) -> Result<()>;
    fn rollback(&mut self);
}

pub fn connect(project: &Project, db: &DatabaseConfig) -> Result<Box<dyn Driver>> {
    Ok(match db.kind {
        DatabaseKind::Sqlite => Box::new(sqlite::Sqlite::open(
            &project.path(db.path.as_deref().unwrap_or_default()),
        )?),
        DatabaseKind::Postgres => Box::new(pg::Pg::connect(&resolve_url(project, db)?)?),
        DatabaseKind::Mysql => Box::new(mysql::Mysql::connect(&resolve_url(project, db)?)?),
        DatabaseKind::Redis => Box::new(redis::Redis::connect(&resolve_url(project, db)?)?),
        DatabaseKind::Mongodb => Box::new(mongo::Mongo::connect(&resolve_url(project, db)?)?),
    })
}

pub fn resolve_url(project: &Project, db: &DatabaseConfig) -> Result<String> {
    let url = db.url.as_deref().unwrap_or_default();
    match url.strip_prefix("env:") {
        Some(name) => crate::envfiles::lookup(project, name)
            .with_context(|| format!("{name} is not set in the environment or the env files")),
        None => Ok(url.to_string()),
    }
}

pub fn local_bucket(pk: &[Val]) -> u16 {
    let h = blake3::hash(&encode(pk));
    u16::from_be_bytes([h.as_bytes()[0], h.as_bytes()[1]]) % BUCKETS
}

/// `local_bucket` of the key columns of `row`, without copying them out first.
pub fn row_bucket(t: &Table, row: &[Val], scratch: &mut Vec<u8>) -> u16 {
    scratch.clear();
    for &i in &t.pk {
        encode_val(scratch, &row[i]);
    }
    let h = blake3::hash(scratch);
    u16::from_be_bytes([h.as_bytes()[0], h.as_bytes()[1]]) % BUCKETS
}

fn key_of(t: &Table, bucket: u16, row: &[Val]) -> Vec<u8> {
    let mut k = Vec::with_capacity(24);
    key_into(&mut k, t, bucket, row);
    k
}

/// Appends the tree key of `row`: its bucket, then its primary key as `encode` writes it.
fn key_into(out: &mut Vec<u8>, t: &Table, bucket: u16, row: &[Val]) {
    out.extend_from_slice(&bucket.to_be_bytes());
    if t.pk.is_empty() {
        out.extend_from_slice(&blake3::hash(&encode(row)).as_bytes()[..16]);
    } else {
        for &i in &t.pk {
            encode_val(out, &row[i]);
        }
    }
}

/// The rows of one bucket as keys and values packed in one buffer: a million rows are a
/// thousand allocations instead of two million, which is most of the cost of reading them.
#[derive(Default)]
struct Packed {
    buf: Vec<u8>,
    /// Start of the key, length of the key, length of the value (which follows the key).
    idx: Vec<(usize, usize, usize)>,
}

impl Packed {
    fn push(&mut self, t: &Table, bucket: u16, row: &[Val]) {
        let start = self.buf.len();
        key_into(&mut self.buf, t, bucket, row);
        let klen = self.buf.len() - start;
        for v in row {
            encode_val(&mut self.buf, v);
        }
        self.idx.push((start, klen, self.buf.len() - start - klen));
    }

    fn get(&self, i: usize) -> (&[u8], &[u8]) {
        let (s, k, v) = self.idx[i];
        (&self.buf[s..s + k], &self.buf[s + k..s + k + v])
    }

    fn sort(&mut self) {
        let buf = &self.buf;
        self.idx
            .sort_unstable_by(|a, b| buf[a.0..a.0 + a.1].cmp(&buf[b.0..b.0 + b.1]));
    }

    fn is_empty(&self) -> bool {
        self.idx.is_empty()
    }

    fn len(&self) -> usize {
        self.idx.len()
    }
}

fn encode_fps(fps: &[(u16, String)]) -> Vec<u8> {
    let mut out = vec![];
    for (b, fp) in fps {
        put_varint(&mut out, *b as u64);
        put_varint(&mut out, fp.len() as u64);
        out.extend_from_slice(fp.as_bytes());
    }
    out
}

fn decode_fps(mut d: &[u8]) -> Result<BTreeMap<u16, String>> {
    let mut out = BTreeMap::new();
    while !d.is_empty() {
        let b = get_varint(&mut d)? as u16;
        out.insert(b, String::from_utf8(get_bytes(&mut d)?.to_vec())?);
    }
    Ok(out)
}

/// Rows without a primary key are keyed by their content. Identical rows get a counter so each
/// one stays.
fn unique_keys(entries: &mut [(Vec<u8>, Vec<u8>)]) {
    entries.sort();
    let mut run = 0u32;
    for i in 0..entries.len() {
        run = if i > 0 && entries[i].0 == entries[i - 1].0[..entries[i].0.len()] {
            run + 1
        } else {
            0
        };
        entries[i].0.extend_from_slice(&run.to_be_bytes());
    }
}

pub struct Snapshot {
    pub schema: Schema,
    pub schema_obj: String,
    pub tables: Vec<TableState>,
    pub digest: Option<String>,
}

/// The last stored snapshot of a database, to save only what changed since.
pub struct Prev {
    pub schema_obj: String,
    pub schema: Schema,
    pub tables: Vec<TableState>,
    pub digest: Option<String>,
}

pub fn load_schema(objs: &Objects, h: &str) -> Result<Schema> {
    serde_json::from_slice(&objs.get(h)?).context("the stored schema is damaged")
}

/// Reads the whole database into state trees. With `prev` (the last snapshot of the same
/// database), tables and buckets whose fingerprint did not move are taken from it unread.
pub fn capture(drv: &mut dyn Driver, objs: &Objects, prev: Option<&Prev>) -> Result<Snapshot> {
    let schema = drv.read()?;
    let digest = drv.digest()?;
    // Byte for byte the same database as last time: nothing to read.
    if let (Some(d), Some(p)) = (&digest, prev)
        && p.digest.as_ref() == Some(d)
        && objs.has(&p.schema_obj)
        && p.tables.iter().all(|t| objs.has(&t.root))
    {
        drv.done_reading()?;
        return Ok(Snapshot {
            schema: p.schema.clone(),
            schema_obj: p.schema_obj.clone(),
            tables: p.tables.clone(),
            digest,
        });
    }
    let mut tables = vec![];
    for t in &schema.tables {
        let before = prev.and_then(|p| {
            let pt = p
                .schema
                .tables
                .iter()
                .find(|x| x.name == t.name && x.sig == t.sig)?;
            let ps = p.tables.iter().find(|x| x.name == t.name)?;
            objs.has(&ps.root).then_some((pt, ps))
        });
        tables.push(
            capture_table(drv, objs, t, before)
                .with_context(|| format!("reading table {}", t.name))?,
        );
    }
    drv.done_reading()?;
    let schema_obj = objs.put(&serde_json::to_vec(&schema)?)?;
    Ok(Snapshot {
        schema,
        schema_obj,
        tables,
        digest,
    })
}

fn capture_table(
    drv: &mut dyn Driver,
    objs: &Objects,
    t: &Table,
    prev: Option<(&Table, &TableState)>,
) -> Result<TableState> {
    // The previous state of this table and its bucket fingerprints, when both are still stored.
    let before = prev.and_then(|(_, ps)| {
        let fps = ps.fps.as_ref().filter(|f| objs.has(f))?;
        Some((ps, fps.as_str()))
    });
    if t.pk.is_empty() {
        // Without a key there are no buckets to compare: the table is read and stored whole.
        let mut entries = vec![];
        drv.scan(t, None, &mut |b, row| {
            entries.push((key_of(t, b, &row), encode(&row)));
            Ok(())
        })?;
        unique_keys(&mut entries);
        let (root, rows) = tree::build(objs, entries)?;
        return Ok(TableState {
            name: t.name.clone(),
            rows,
            root,
            fps: None,
        });
    }

    // The database fingerprints its buckets itself: only changed buckets are read.
    if let Some(fps) = drv.buckets(t)? {
        let fps_obj = objs.put(&encode_fps(&fps))?;
        let Some((ps, old)) = before else {
            return build_packed(objs, t, scan_packed(drv, t)?, fps_obj);
        };
        if fps_obj == old {
            return Ok(TableState {
                fps: Some(fps_obj),
                ..ps.clone()
            });
        }
        let nonempty = fps.len();
        let changed = changed_buckets(&decode_fps(&objs.get(old)?)?, &fps.into_iter().collect());
        // Past a quarter of the buckets, one plain read and a fresh tree beat reading the old one.
        if changed.len() * 4 > nonempty.max(1) {
            return build_packed(objs, t, scan_packed(drv, t)?, fps_obj);
        }
        let list: Vec<u16> = changed.iter().copied().collect();
        let mut fresh = vec![];
        drv.scan(t, Some(&list), &mut |b, row| {
            // Only rows of the buckets asked for: splice replaces exactly those.
            if changed.contains(&b) {
                fresh.push((key_of(t, b, &row), encode(&row)));
            }
            Ok(())
        })?;
        fresh.sort_unstable();
        fresh.dedup_by(|a, b| a.0 == b.0);
        let (root, rows) = tree::splice(objs, &ps.root, &changed, &fresh)?;
        return Ok(TableState {
            name: t.name.clone(),
            rows,
            root,
            fps: Some(fps_obj),
        });
    }

    // A local database (SQLite): reading every row is cheap, building the tree is not. Rows are
    // fingerprinted per bucket here, and only buckets that changed since the last savepoint are
    // sorted and written; the rest of the old tree is reused as it is.
    let by_bucket = scan_packed(drv, t)?;
    let fps = local_fingerprints(&by_bucket);
    let fps_obj = objs.put(&encode_fps(&fps))?;
    if let Some((ps, old)) = before {
        if fps_obj == old {
            return Ok(TableState {
                fps: Some(fps_obj),
                ..ps.clone()
            });
        }
        let nonempty = fps.len();
        let changed = changed_buckets(&decode_fps(&objs.get(old)?)?, &fps.into_iter().collect());
        // Past a quarter of the buckets, reading the old tree costs more than building anew.
        if changed.len() * 4 > nonempty.max(1) {
            return build_packed(objs, t, by_bucket, fps_obj);
        }
        let mut fresh = vec![];
        for &b in &changed {
            let rows = &by_bucket[b as usize];
            fresh.extend((0..rows.len()).map(|i| {
                let (k, v) = rows.get(i);
                (k.to_vec(), v.to_vec())
            }));
        }
        fresh.sort_unstable();
        fresh.dedup_by(|a, b| a.0 == b.0);
        let (root, rows) = tree::splice(objs, &ps.root, &changed, &fresh)?;
        return Ok(TableState {
            name: t.name.clone(),
            rows,
            root,
            fps: Some(fps_obj),
        });
    }
    build_packed(objs, t, by_bucket, fps_obj)
}

/// Every row of `t`, packed per bucket.
fn scan_packed(drv: &mut dyn Driver, t: &Table) -> Result<Vec<Packed>> {
    let mut by_bucket: Vec<Packed> = (0..BUCKETS).map(|_| Packed::default()).collect();
    drv.scan(t, None, &mut |b, row| {
        by_bucket[(b % BUCKETS) as usize].push(t, b, &row);
        Ok(())
    })?;
    Ok(by_bucket)
}

fn build_packed(
    objs: &Objects,
    t: &Table,
    mut by_bucket: Vec<Packed>,
    fps_obj: String,
) -> Result<TableState> {
    sort_buckets(&mut by_bucket);
    let mut b = tree::Builder::new(objs);
    for rows in &by_bucket {
        let mut last: Option<&[u8]> = None;
        for i in 0..rows.len() {
            let (k, v) = rows.get(i);
            // Keys are unique per table, but a broken index could repeat one: keep the first.
            if last != Some(k) {
                b.push(k, v)?;
            }
            last = Some(k);
        }
    }
    let (root, rows) = b.finish()?;
    Ok(TableState {
        name: t.name.clone(),
        rows,
        root,
        fps: Some(fps_obj),
    })
}

/// Buckets whose fingerprint differs, or that exist on one side only.
fn changed_buckets(old: &BTreeMap<u16, String>, new: &BTreeMap<u16, String>) -> HashSet<u16> {
    old.keys()
        .chain(new.keys())
        .copied()
        .filter(|b| old.get(b) != new.get(b))
        .collect()
}

/// Count and two 64 bit sums of a hash of every row, order independent. Two buckets with the
/// same fingerprint hold the same rows (a collision is a 1 in 2^128 chance).
fn local_fingerprint(rows: &Packed) -> String {
    let (mut sum, mut xor) = (0u64, 0u64);
    for i in 0..rows.len() {
        let (k, v) = rows.get(i);
        let mut h = blake3::Hasher::new();
        h.update(&(k.len() as u64).to_le_bytes());
        h.update(k);
        h.update(v);
        let d = h.finalize();
        let d = d.as_bytes();
        sum = sum.wrapping_add(u64::from_le_bytes(d[..8].try_into().expect("8 bytes")));
        xor ^= u64::from_le_bytes(d[8..16].try_into().expect("8 bytes"));
    }
    format!("l{}:{sum:016x}:{xor:016x}", rows.len())
}

/// The fingerprint of every bucket that has rows, spread over the machine's cores.
fn local_fingerprints(by_bucket: &[Packed]) -> Vec<(u16, String)> {
    let per = by_bucket.len().div_ceil(cores()).max(1);
    std::thread::scope(|s| {
        let parts: Vec<_> = by_bucket
            .chunks(per)
            .enumerate()
            .map(|(c, chunk)| {
                s.spawn(move || {
                    chunk
                        .iter()
                        .enumerate()
                        .filter(|(_, rows)| !rows.is_empty())
                        .map(|(i, rows)| ((c * per + i) as u16, local_fingerprint(rows)))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        parts
            .into_iter()
            .flat_map(|p| p.join().expect("fingerprinting does not panic"))
            .collect()
    })
}

fn cores() -> usize {
    std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(8)
}

/// Sorts every bucket, spread over the machine's cores.
fn sort_buckets(by_bucket: &mut [Packed]) {
    let per = by_bucket.len().div_ceil(cores()).max(1);
    std::thread::scope(|s| {
        for chunk in by_bucket.chunks_mut(per) {
            s.spawn(move || {
                for rows in chunk {
                    rows.sort();
                }
            });
        }
    });
}

/// Parents before the tables that point at them.
fn ordered(tables: &[Table]) -> Vec<&Table> {
    let names: HashSet<&str> = tables.iter().map(|t| t.name.as_str()).collect();
    let mut done: HashSet<&str> = HashSet::new();
    let mut out = vec![];
    loop {
        let before = out.len();
        for t in tables {
            if done.contains(t.name.as_str()) {
                continue;
            }
            let ready = t
                .refs
                .iter()
                .all(|r| r == &t.name || !names.contains(r.as_str()) || done.contains(r.as_str()));
            if ready {
                done.insert(&t.name);
                out.push(t);
            }
        }
        if out.len() == tables.len() {
            return out;
        }
        if out.len() == before {
            // A cycle: the rest in any order, retries sort it out.
            for t in tables {
                if !done.contains(t.name.as_str()) {
                    done.insert(&t.name);
                    out.push(t);
                }
            }
            return out;
        }
    }
}

/// Values of `row` (shaped like `from`) placed in the columns of `to` that both have.
fn project(row: &[Val], from: &Table, to: &Table) -> (Vec<usize>, Vec<Val>) {
    let mut cols = vec![];
    let mut vals = vec![];
    for (i, c) in to.cols.iter().enumerate() {
        if let Some(j) = from.col(&c.name) {
            cols.push(i);
            vals.push(row[j].clone());
        }
    }
    (cols, vals)
}

#[derive(Default, Debug)]
pub struct Outcome {
    /// Rows written so the database matches the savepoint.
    pub back: u64,
    /// Rows created after the savepoint that were kept.
    pub kept: u64,
    /// Rows that could not be written (a unique value or a foreign key in the way).
    pub skipped: u64,
    pub notes: Vec<String>,
}

#[derive(Default)]
struct Work {
    deletes: Vec<Vec<Val>>,
    inserts: Vec<(Vec<usize>, Vec<Val>)>,
    updates: Vec<Vec<Val>>,
    clear: bool,
}

/// Rows per table that earlier savepoints had but `target` does not: rows deleted before the
/// savepoint. Each key maps to hashes of the values it had then. A row that is back now with
/// one of those values was put back (say by going to an older savepoint), so it is not new and
/// going back removes it again. A row that reuses the key with other values is new data (an
/// `INTEGER PRIMARY KEY` or a sequence hands out freed ids again) and is kept.
pub type Seen = HashMap<String, HashMap<Vec<u8>, HashSet<[u8; 32]>>>;

fn value_hash(v: &[u8]) -> [u8; 32] {
    *blake3::hash(v).as_bytes()
}

pub fn seen_before(
    objs: &Objects,
    target: &[TableState],
    older: &[Vec<TableState>],
) -> Result<Seen> {
    let mut seen = Seen::new();
    for snap in older {
        for t in target {
            let Some(o) = snap.iter().find(|o| o.name == t.name) else {
                continue;
            };
            if !objs.has(&o.root) {
                continue;
            }
            for ch in tree::diff(objs, &o.root, &t.root)? {
                if let (Some(a), None) = (&ch.a, &ch.b) {
                    seen.entry(t.name.clone())
                        .or_default()
                        .entry(ch.key)
                        .or_default()
                        .insert(value_hash(a));
                }
            }
        }
    }
    Ok(seen)
}

/// Puts the database back to `target`. `current` is a snapshot taken right before. Rows that
/// are in neither `target` nor `seen` were created since, and stay unless `keep_new` is false.
pub fn restore(
    drv: &mut dyn Driver,
    objs: &Objects,
    target: (&Schema, &[TableState]),
    current: (&Schema, &[TableState]),
    keep_new: bool,
    seen: &Seen,
) -> Result<Outcome> {
    let mut out = Outcome::default();
    match restore_inner(drv, objs, target, current, keep_new, seen, &mut out) {
        Ok(()) => Ok(out),
        Err(e) => {
            drv.rollback();
            Err(e)
        }
    }
}

fn restore_inner(
    drv: &mut dyn Driver,
    objs: &Objects,
    (ts, tstates): (&Schema, &[TableState]),
    (cs, cstates): (&Schema, &[TableState]),
    keep_new: bool,
    seen: &Seen,
    out: &mut Outcome,
) -> Result<()> {
    let shapes = drv.reshape(ts, cs, &mut out.notes)?;
    let order = ordered(&ts.tables);
    let mut work: Vec<(&Table, Work)> = vec![];
    for t in &order {
        let Some(tstate) = tstates.iter().find(|s| s.name == t.name) else {
            continue;
        };
        let cur = cs
            .tables
            .iter()
            .find(|c| c.name == t.name)
            .zip(cstates.iter().find(|s| s.name == t.name));
        let shape = shapes.get(&t.name).copied().unwrap_or(Shape::Empty);
        if shape == Shape::Gone {
            out.skipped += tstate.rows;
            continue;
        }
        let old = seen.get(&t.name);
        let keep_new = keep_new && !t.exact;
        // New unless this exact row was in an earlier savepoint and deleted before the target.
        let is_new = |key: &[u8], value: &[u8]| {
            keep_new
                && !old
                    .and_then(|o| o.get(key))
                    .is_some_and(|h| h.contains(&value_hash(value)))
        };
        let mut w = Work::default();
        match (shape, cur) {
            (Shape::Empty, cur) | (_, cur @ None) => {
                if shape != Shape::Empty {
                    w.clear = true;
                }
                let all: Vec<usize> = (0..t.cols.len()).collect();
                tree::for_each(objs, &tstate.root, &mut |_, v| {
                    w.inserts.push((all.clone(), decode(v)?));
                    Ok(())
                })?;
                if keep_new && let Some((ct, cst)) = cur {
                    for ch in tree::diff(objs, &tstate.root, &cst.root)? {
                        if let (None, Some(b)) = (&ch.a, &ch.b) {
                            if t.pk.is_empty() || !is_new(&ch.key, b) {
                                continue;
                            }
                            w.inserts.push(project(&decode(b)?, ct, t));
                            out.kept += 1;
                        }
                    }
                }
            }
            (_, Some((ct, cst))) => {
                let changes = tree::diff(objs, &tstate.root, &cst.root)?;
                if changes.is_empty() {
                    continue;
                }
                if t.pk.is_empty() {
                    // Without a key a row cannot be found again, so the table goes back as a whole.
                    w.clear = true;
                    let all: Vec<usize> = (0..t.cols.len()).collect();
                    tree::for_each(objs, &tstate.root, &mut |_, v| {
                        w.inserts.push((all.clone(), decode(v)?));
                        Ok(())
                    })?;
                } else {
                    let all: Vec<usize> = (0..t.cols.len()).collect();
                    for ch in changes {
                        match (ch.a, ch.b) {
                            (Some(a), None) => w.inserts.push((all.clone(), decode(&a)?)),
                            (Some(a), Some(_)) => w.updates.push(decode(&a)?),
                            (None, Some(b)) => {
                                if is_new(&ch.key, &b) {
                                    out.kept += 1;
                                } else {
                                    let row = decode(&b)?;
                                    let key: Option<Vec<Val>> = t
                                        .pk
                                        .iter()
                                        .map(|&i| ct.col(&t.cols[i].name).map(|j| row[j].clone()))
                                        .collect();
                                    if let Some(key) = key {
                                        w.deletes.push(key);
                                    }
                                }
                            }
                            (None, None) => {}
                        }
                    }
                }
            }
        }
        work.push((t, w));
    }

    let touched: Vec<&Table> = work
        .iter()
        .filter(|(_, w)| {
            w.clear || !w.deletes.is_empty() || !w.inserts.is_empty() || !w.updates.is_empty()
        })
        .map(|(t, _)| *t)
        .collect();
    drv.before_writes(&touched, &mut out.notes)?;

    // Children lose rows before their parents, parents get rows before their children.
    for (t, w) in work.iter().rev() {
        if w.clear {
            drv.clear(t)?;
        }
        for chunk in w.deletes.chunks(200) {
            if drv.delete(t, chunk).is_err() {
                for key in chunk {
                    match drv.delete(t, std::slice::from_ref(key)) {
                        Ok(()) => out.back += 1,
                        Err(_) => out.skipped += 1,
                    }
                }
            } else {
                out.back += chunk.len() as u64;
            }
        }
    }
    type Pending<'a> = (&'a Table, Vec<(Vec<usize>, Vec<Val>)>, Vec<Vec<Val>>);
    let mut pending: Vec<Pending> = work
        .into_iter()
        .map(|(t, w)| (t, w.inserts, w.updates))
        .filter(|(_, i, u)| !i.is_empty() || !u.is_empty())
        .collect();
    // A row that fails may need a row of another table first, so try again a few times.
    for pass in 0..4 {
        let last = pass == 3;
        let mut retry = vec![];
        for (t, inserts, updates) in pending {
            let mut fail_i = vec![];
            let mut groups: BTreeMap<Vec<usize>, Vec<Vec<Val>>> = BTreeMap::new();
            for (cols, row) in inserts {
                groups.entry(cols).or_default().push(row);
            }
            for (cols, rows) in groups {
                let per = (30_000 / cols.len().max(1)).clamp(1, 500);
                for chunk in rows.chunks(if last { 1 } else { per }) {
                    match drv.insert(t, &cols, chunk) {
                        Ok(()) => out.back += chunk.len() as u64,
                        Err(e) if last => {
                            out.skipped += chunk.len() as u64;
                            if out.notes.len() < 5 {
                                out.notes
                                    .push(format!("{}: a row could not come back: {e:#}", t.name));
                            }
                        }
                        Err(_) => fail_i.extend(chunk.iter().map(|r| (cols.clone(), r.clone()))),
                    }
                }
            }
            let mut fail_u = vec![];
            // Many rows per statement first: one round trip each instead of one per row, which
            // is what an undo of thousands of rows on a remote database spends its time on.
            let per = (30_000 / t.cols.len().max(1)).clamp(1, 500);
            for chunk in updates.chunks(if pass == 0 { per } else { 1 }) {
                match drv.update_many(t, chunk) {
                    Ok(()) => out.back += chunk.len() as u64,
                    Err(e) if last => {
                        out.skipped += chunk.len() as u64;
                        if out.notes.len() < 5 {
                            out.notes
                                .push(format!("{}: a row could not go back: {e:#}", t.name));
                        }
                    }
                    Err(_) => fail_u.extend(chunk.iter().cloned()),
                }
            }
            if !fail_i.is_empty() || !fail_u.is_empty() {
                retry.push((t, fail_i, fail_u));
            }
        }
        pending = retry;
        if pending.is_empty() {
            break;
        }
    }
    drv.finish(ts, &shapes, &mut out.notes)?;
    Ok(())
}

/// What changed in the schema besides columns, from `then` to `now`: "users: index x added".
/// Only what both snapshots recorded is compared.
pub fn schema_changes<'a>(then: &'a Schema, now: &'a Schema) -> Vec<String> {
    let mut out = vec![];
    let word = |a: Option<&str>, b: Option<&str>| match (a, b) {
        (Some(_), None) => Some("removed"),
        (None, Some(_)) => Some("added"),
        (Some(x), Some(y)) if x != y => Some("changed"),
        _ => None,
    };
    for t in &then.tables {
        let Some(n) = now.tables.iter().find(|n| n.name == t.name) else {
            continue;
        };
        let (Some(a), Some(b)) = (&t.parts, &n.parts) else {
            continue;
        };
        let mut keys: Vec<&str> = a.iter().chain(b).map(|p| p.0.as_str()).collect();
        keys.sort();
        keys.dedup();
        for k in keys {
            let get = |v: &'a [(String, String, String)]| -> Option<&'a str> {
                v.iter().find(|p| p.0 == k).map(|p| p.1.as_str())
            };
            if let Some(w) = word(get(a), get(b)) {
                out.push(format!("{}: {k} {w}", t.name));
            }
        }
    }
    // Objects only compared when both snapshots recorded them, so older savepoints say nothing.
    let recorded = |s: &Schema| !s.extra.is_empty() || s.tables.iter().any(|t| t.parts.is_some());
    if recorded(then) && recorded(now) {
        let mut keys: Vec<(&str, &str)> = then
            .extra
            .iter()
            .chain(&now.extra)
            .map(|e| (e.0.as_str(), e.1.as_str()))
            .collect();
        keys.sort();
        keys.dedup();
        for (k, name) in keys {
            let get = |v: &'a [(String, String, String)]| -> Option<&'a str> {
                v.iter()
                    .find(|e| e.0 == k && e.1 == name)
                    .map(|e| e.2.as_str())
            };
            let (a, b) = (get(&then.extra), get(&now.extra));
            // Counters only move forward and are not schema; settings saved by older versions
            // are not there to compare.
            if k == "sequence" || (k == "pragma" && (a.is_none() || b.is_none())) {
                continue;
            }
            if let Some(w) = word(a, b) {
                out.push(format!("{k} {name} {w}"));
            }
        }
    }
    out
}

/// What changed per table between two snapshots, for `undo diff`.
pub struct TableChange {
    pub name: String,
    pub then: Option<u64>,
    pub now: Option<u64>,
    pub added: u64,
    pub changed: u64,
    pub removed: u64,
    /// Columns were added, removed or changed.
    pub reshaped: bool,
}

pub fn compare(
    objs: &Objects,
    then: (&Schema, &[TableState]),
    now: (&Schema, &[TableState]),
) -> Result<Vec<TableChange>> {
    let mut out = vec![];
    for a in then.1 {
        let b = now.1.iter().find(|s| s.name == a.name);
        let mut c = TableChange {
            name: a.name.clone(),
            then: Some(a.rows),
            now: b.map(|b| b.rows),
            added: 0,
            changed: 0,
            removed: 0,
            reshaped: false,
        };
        if let Some(b) = b {
            let same_shape = then
                .0
                .tables
                .iter()
                .find(|t| t.name == a.name)
                .map(|t| &t.sig)
                == now
                    .0
                    .tables
                    .iter()
                    .find(|t| t.name == a.name)
                    .map(|t| &t.sig);
            for ch in tree::diff(objs, &a.root, &b.root)? {
                match (ch.a.is_some(), ch.b.is_some()) {
                    // When columns changed every row reads differently. Count only real ones.
                    (true, true) if same_shape => c.changed += 1,
                    (true, true) => {}
                    (true, false) => c.removed += 1,
                    _ => c.added += 1,
                }
            }
            c.reshaped = !same_shape;
            if c.added + c.changed + c.removed == 0 && same_shape {
                continue;
            }
        }
        out.push(c);
    }
    for b in now.1 {
        if !then.1.iter().any(|a| a.name == b.name) {
            out.push(TableChange {
                name: b.name.clone(),
                then: None,
                now: Some(b.rows),
                added: b.rows,
                changed: 0,
                removed: 0,
                reshaped: false,
            });
        }
    }
    Ok(out)
}

/// Every object a snapshot needs.
pub fn objects_of(objs: &Objects, schema_obj: &str, tables: &[TableState]) -> Result<Vec<String>> {
    let mut out = vec![schema_obj.to_string()];
    for t in tables {
        tree::nodes(objs, &t.root, &mut out)?;
        if let Some(f) = &t.fps {
            out.push(f.clone());
        }
    }
    Ok(out)
}

/// Checks every object is there and intact and the row counts add up.
pub fn verify(objs: &Objects, schema_obj: &str, tables: &[TableState]) -> Result<(usize, u64)> {
    load_schema(objs, schema_obj)?;
    let mut rows = 0;
    for t in tables {
        let mut n = 0u64;
        tree::for_each(objs, &t.root, &mut |_, v| {
            decode(v)?;
            n += 1;
            Ok(())
        })
        .with_context(|| format!("table {}", t.name))?;
        if n != t.rows {
            bail!("table {} has {n} rows, expected {}", t.name, t.rows);
        }
        rows += n;
    }
    Ok((tables.len(), rows))
}

/// Decodes %XX escapes in a URL option value.
pub(crate) fn percent_decode(v: &str) -> String {
    let b = v.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = b
            .get(i + 1..i + 3)
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (b[i], hex) {
            (b'%', Some(x)) => {
                out.push(x);
                i += 3;
            }
            (c, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_round_trip() {
        let row = vec![
            Val::Null,
            Val::Int(-5),
            Val::Real(1.5),
            Val::Text("héllo".into()),
            Val::Bytes(vec![0, 255]),
        ];
        assert_eq!(decode(&encode(&row)).unwrap(), row);
    }

    #[test]
    fn identical_rows_without_a_key_all_stay() {
        let mut e = vec![
            (vec![1, 2], vec![9]),
            (vec![1, 2], vec![9]),
            (vec![0, 1], vec![8]),
        ];
        unique_keys(&mut e);
        let keys: HashSet<_> = e.iter().map(|x| x.0.clone()).collect();
        assert_eq!(keys.len(), 3);
    }
}
