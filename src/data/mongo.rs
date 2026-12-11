//! MongoDB and everything that speaks its protocol: Atlas, DocumentDB, Cosmos DB.
//!
//! Each collection is a table. A document is a row keyed by its `_id` (as BSON bytes, type
//! first), holding the document's raw BSON, so it goes back byte for byte. The schema keeps each
//! collection's options and indexes, so a dropped collection comes back as it was.
//!
//! Without a database in the URL every database the user can see is saved, and tables are
//! named `database.collection`.

use super::bson::{self, Builder, Elem};
use super::dns;
use super::net::{self, Stream};
use super::{Col, Driver, Schema, Shape, Table, Val, local_bucket};
use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use std::collections::HashMap;
use std::io::{BufReader, Read, Write};

#[derive(Debug, Default, PartialEq)]
pub struct Uri {
    pub hosts: Vec<(String, u16)>,
    pub srv: bool,
    pub user: Option<String>,
    pub pass: Option<String>,
    pub db: Option<String>,
    /// Options with lowercase names.
    pub opts: Vec<(String, String)>,
}

impl Uri {
    fn opt(&self, k: &str) -> Option<&str> {
        self.opts
            .iter()
            .rev()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.as_str())
    }
    fn flag(&self, k: &str) -> Option<bool> {
        self.opt(k).map(|v| v.eq_ignore_ascii_case("true"))
    }
    fn tls(&self) -> bool {
        self.flag("tls")
            .or_else(|| self.flag("ssl"))
            .unwrap_or(self.srv)
    }
    fn insecure(&self) -> bool {
        [
            "tlsinsecure",
            "tlsallowinvalidcertificates",
            "sslallowinvalidcertificates",
        ]
        .iter()
        .any(|k| self.flag(k) == Some(true))
    }
}

fn options(query: &str, into: &mut Vec<(String, String)>) {
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        into.push((k.to_ascii_lowercase(), net::unescape(v)));
    }
}

/// `mongodb://[user:pass@]host[:port][,host...][/db][?options]` or `mongodb+srv://`.
pub fn parse_uri(s: &str) -> Result<Uri> {
    let (srv, rest) = if let Some(r) = s.strip_prefix("mongodb+srv://") {
        (true, r)
    } else if let Some(r) = s.strip_prefix("mongodb://") {
        (false, r)
    } else {
        bail!("a MongoDB URL starts with mongodb:// or mongodb+srv://");
    };
    let mut u = Uri {
        srv,
        ..Default::default()
    };
    let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (auth_hosts, db) = rest.split_once('/').unwrap_or((rest, ""));
    let (auth, hosts) = match auth_hosts.rsplit_once('@') {
        Some((a, h)) => (Some(a), h),
        None => (None, auth_hosts),
    };
    if let Some(a) = auth {
        let (user, pass) = a.split_once(':').unwrap_or((a, ""));
        u.user = Some(net::unescape(user));
        u.pass = Some(net::unescape(pass));
    }
    for h in hosts.split(',') {
        u.hosts.push(net::host_port(h, 27017)?);
    }
    if srv && (u.hosts.len() != 1 || hosts.contains(']') || hosts.contains(':')) {
        bail!("a mongodb+srv:// URL has one host name and no port");
    }
    let db = net::unescape(db);
    u.db = (!db.is_empty()).then_some(db);
    options(query, &mut u.opts);
    Ok(u)
}

/// Hosts and options behind a `mongodb+srv://` name.
fn resolve_srv(u: &mut Uri) -> Result<()> {
    let name = u.hosts[0].0.clone();
    let parent = name.split_once('.').map(|x| x.1).unwrap_or("").to_string();
    let mut hosts = vec![];
    for a in dns::lookup(&format!("_mongodb._tcp.{name}"), dns::SRV)? {
        if let dns::Answer::Srv(host, port) = a {
            let host = host.trim_end_matches('.').to_string();
            // Only hosts in the same domain, so DNS cannot send the password elsewhere.
            if !host.ends_with(&format!(".{parent}")) {
                bail!("{name} points at {host}, outside its own domain");
            }
            hosts.push((host, port));
        }
    }
    if hosts.is_empty() {
        bail!("{name} has no MongoDB servers in DNS");
    }
    u.hosts = hosts;
    let mut txt = vec![];
    for a in dns::lookup(&name, dns::TXT).unwrap_or_default() {
        if let dns::Answer::Txt(t) = a {
            options(&t, &mut txt);
        }
    }
    // Options in the URL win over the ones in DNS.
    txt.append(&mut u.opts);
    u.opts = txt;
    Ok(())
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Result<Vec<u8>> {
    crate::offsite::unhex(s).context("the stored schema is damaged")
}

pub struct Wire {
    io: BufReader<Stream>,
    next_id: i32,
}

impl Wire {
    /// Sends an OP_MSG with `body`, plus `docs` as the document sequence `seq`, and returns
    /// the reply. Fails when the reply says the command failed.
    fn send(&mut self, body: &[u8], seq: Option<(&str, &[&[u8]])>) -> Result<Vec<u8>> {
        self.next_id += 1;
        let mut m = vec![0u8; 16];
        m[4..8].copy_from_slice(&self.next_id.to_le_bytes());
        m[12..16].copy_from_slice(&2013i32.to_le_bytes());
        m.extend_from_slice(&0u32.to_le_bytes());
        m.push(0);
        m.extend_from_slice(body);
        if let Some((id, docs)) = seq {
            m.push(1);
            let size = 4 + id.len() + 1 + docs.iter().map(|d| d.len()).sum::<usize>();
            m.extend_from_slice(&(size as i32).to_le_bytes());
            m.extend_from_slice(id.as_bytes());
            m.push(0);
            for d in docs {
                m.extend_from_slice(d);
            }
        }
        let n = (m.len() as i32).to_le_bytes();
        m[..4].copy_from_slice(&n);
        let s = self.io.get_mut();
        s.write_all(&m)?;
        s.flush()?;

        let mut head = [0u8; 16];
        self.io.read_exact(&mut head)?;
        let len = i32::from_le_bytes(head[..4].try_into().expect("4 bytes"));
        let op = i32::from_le_bytes(head[12..16].try_into().expect("4 bytes"));
        if !(21..=64 << 20).contains(&len) || op != 2013 {
            bail!("the server did not answer like MongoDB");
        }
        let mut rest = vec![0u8; len as usize - 16];
        self.io.read_exact(&mut rest)?;
        if rest.get(4) != Some(&0) {
            bail!("the server did not answer like MongoDB");
        }
        let reply = rest[5..].to_vec();
        let ok = bson::get(&reply, "ok").is_some_and(|e| e.truthy());
        if !ok {
            let msg = bson::get(&reply, "errmsg")
                .and_then(|e| e.str().map(str::to_string))
                .unwrap_or_else(|| "the command failed".into());
            bail!("{msg}");
        }
        Ok(reply)
    }

    fn run(&mut self, body: Vec<u8>) -> Result<Vec<u8>> {
        self.send(&body, None)
    }
}

/// A command: its name first, then `$db`.
fn cmd(name: &str, arg: impl FnOnce(Builder, &str) -> Builder, db: &str) -> Vec<u8> {
    arg(Builder::new(), name).str("$db", db).finish()
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Mech {
    Sha1,
    Sha256,
}

/// The SCRAM proof for the server's first message, and the signature the server must send back.
/// The client nonce is `nonce`, `bare` is the client's first message without its GS2 header.
pub fn scram_proof(
    mech: Mech,
    user: &str,
    pass: &str,
    bare: &str,
    server_first: &str,
    nonce: &str,
) -> Result<(String, String)> {
    use ring::{digest, hmac, pbkdf2};
    let field = |k: &str| {
        server_first
            .split(',')
            .find_map(|p| p.strip_prefix(k))
            .with_context(|| format!("the server's SCRAM message has no {k}"))
    };
    let r = field("r=")?;
    if !r.starts_with(nonce) {
        bail!("the server's SCRAM nonce is wrong");
    }
    let salt = B64
        .decode(field("s=")?)
        .context("the server's SCRAM salt is damaged")?;
    let iters: u32 = field("i=")?.parse().context("bad SCRAM iteration count")?;
    let iters = std::num::NonZeroU32::new(iters).context("bad SCRAM iteration count")?;
    let (prf, mac, dig, len) = match mech {
        Mech::Sha256 => (
            pbkdf2::PBKDF2_HMAC_SHA256,
            hmac::HMAC_SHA256,
            &digest::SHA256,
            32,
        ),
        Mech::Sha1 => (
            pbkdf2::PBKDF2_HMAC_SHA1,
            hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY,
            &digest::SHA1_FOR_LEGACY_USE_ONLY,
            20,
        ),
    };
    let secret = match mech {
        Mech::Sha256 => pass.to_string(),
        Mech::Sha1 => {
            use md5::Digest;
            hex(&md5::Md5::digest(format!("{user}:mongo:{pass}").as_bytes()))
        }
    };
    let mut salted = vec![0u8; len];
    pbkdf2::derive(prf, iters, &salt, secret.as_bytes(), &mut salted);
    let sign = |key: &[u8], msg: &[u8]| hmac::sign(&hmac::Key::new(mac, key), msg);
    let client_key = sign(&salted, b"Client Key");
    let stored = digest::digest(dig, client_key.as_ref());
    let without_proof = format!("c=biws,r={r}");
    let auth = format!("{bare},{server_first},{without_proof}");
    let sig = sign(stored.as_ref(), auth.as_bytes());
    let proof: Vec<u8> = client_key
        .as_ref()
        .iter()
        .zip(sig.as_ref())
        .map(|(a, b)| a ^ b)
        .collect();
    let server_key = sign(&salted, b"Server Key");
    let server_sig = sign(server_key.as_ref(), auth.as_bytes());
    Ok((
        format!("{without_proof},p={}", B64.encode(proof)),
        B64.encode(server_sig.as_ref()),
    ))
}

impl Wire {
    fn open(host: &str, port: u16, u: &Uri) -> Result<Self> {
        Ok(Self {
            io: BufReader::with_capacity(1 << 16, net::open(host, port, u.tls(), u.insecure())?),
            next_id: 0,
        })
    }

    fn hello(&mut self, u: &Uri, source: &str) -> Result<Vec<u8>> {
        let build = |name: &str| {
            cmd(
                name,
                |b, n| {
                    let mut b = b.i32(n, 1);
                    if let Some(user) = &u.user {
                        b = b.str("saslSupportedMechs", &format!("{source}.{user}"));
                    }
                    if u.flag("loadbalanced") == Some(true) {
                        b = b.bool("loadBalanced", true);
                    }
                    b
                },
                "admin",
            )
        };
        // `hello` came in 4.4.2. Older servers and some clones know only `isMaster`.
        self.run(build("hello"))
            .or_else(|_| self.run(build("isMaster")))
    }

    fn auth(&mut self, u: &Uri, source: &str, hello: &[u8]) -> Result<()> {
        let Some(user) = &u.user else {
            return Ok(());
        };
        let pass = u.pass.as_deref().unwrap_or("");
        let mech = match u.opt("authmechanism") {
            Some("SCRAM-SHA-256") => Mech::Sha256,
            Some("SCRAM-SHA-1") => Mech::Sha1,
            Some(m) => bail!("signing in with {m} is not supported. Use a user with a password."),
            None => {
                let offers_256 = bson::get(hello, "saslSupportedMechs")
                    .and_then(|e| e.doc())
                    .and_then(|a| bson::elems(a).ok())
                    .is_some_and(|a| a.iter().any(|e| e.str() == Some("SCRAM-SHA-256")));
                if offers_256 { Mech::Sha256 } else { Mech::Sha1 }
            }
        };
        let mut nonce = [0u8; 24];
        getrandom::getrandom(&mut nonce).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
        let nonce = B64.encode(nonce);
        let name = user.replace('=', "=3D").replace(',', "=2C");
        let bare = format!("n={name},r={nonce}");
        let mech_name = if mech == Mech::Sha256 {
            "SCRAM-SHA-256"
        } else {
            "SCRAM-SHA-1"
        };
        let options = Builder::new().bool("skipEmptyExchange", true).finish();
        let reply = self.run(cmd(
            "saslStart",
            |b, n| {
                b.i32(n, 1)
                    .str("mechanism", mech_name)
                    .bin("payload", format!("n,,{bare}").as_bytes())
                    .i32("autoAuthorize", 1)
                    .doc("options", &options)
            },
            source,
        ))?;
        let payload = |r: &[u8]| -> Result<String> {
            let p = bson::get(r, "payload")
                .and_then(|e| e.bin())
                .context("the server sent no SCRAM payload")?;
            Ok(String::from_utf8_lossy(p).into_owned())
        };
        let conv = bson::get(&reply, "conversationId").context("no conversationId")?;
        let (conv_t, conv_v) = (conv.t, conv.v.to_vec());
        let (fin, server_sig) = scram_proof(mech, user, pass, &bare, &payload(&reply)?, &nonce)?;
        let mut reply = self.run(cmd(
            "saslContinue",
            |b, n| {
                b.i32(n, 1)
                    .raw("conversationId", conv_t, &conv_v)
                    .bin("payload", fin.as_bytes())
            },
            source,
        ))?;
        if payload(&reply)?.strip_prefix("v=") != Some(server_sig.as_str()) {
            bail!("the server could not prove who it is");
        }
        for _ in 0..3 {
            if bson::get(&reply, "done").is_some_and(|e| e.truthy()) {
                return Ok(());
            }
            reply = self.run(cmd(
                "saslContinue",
                |b, n| {
                    b.i32(n, 1)
                        .raw("conversationId", conv_t, &conv_v)
                        .bin("payload", b"")
                },
                source,
            ))?;
        }
        bail!("signing in did not finish")
    }
}

/// Connects to the server that takes writes.
fn connect_primary(u: &Uri) -> Result<Wire> {
    let source = u
        .opt("authsource")
        .map(str::to_string)
        .or_else(|| u.db.clone())
        .unwrap_or_else(|| "admin".into());
    let single = u.hosts.len() == 1
        && (u.flag("directconnection") == Some(true) || u.opt("replicaset").is_none());
    let lb = u.flag("loadbalanced") == Some(true);
    let mut last: Option<anyhow::Error> = None;
    let mut tried = vec![];
    let mut queue: Vec<(String, u16)> = u.hosts.clone();
    while let Some((host, port)) = queue.first().cloned() {
        queue.remove(0);
        if tried.contains(&(host.clone(), port)) {
            continue;
        }
        tried.push((host.clone(), port));
        let attempt = (|| -> Result<Option<Wire>> {
            let mut w = Wire::open(&host, port, u)?;
            let hello = w.hello(u, &source)?;
            let writable = ["isWritablePrimary", "ismaster"]
                .iter()
                .any(|k| bson::get(&hello, k).is_some_and(|e| e.truthy()));
            let primary = bson::get(&hello, "primary").and_then(|e| e.str());
            if writable || lb || (single && primary.is_none()) {
                w.auth(u, &source, &hello)
                    .context("MongoDB did not accept the user name and password")?;
                return Ok(Some(w));
            }
            // A secondary: writes go to the primary it names.
            if let Some(p) = primary {
                queue.insert(0, net::host_port(p, 27017)?);
            }
            Ok(None)
        })();
        match attempt {
            Ok(Some(w)) => return Ok(w),
            Ok(None) => {}
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("no server takes writes right now")))
        .context("could not connect to MongoDB")
}

pub struct Mongo {
    w: Wire,
    db: Option<String>,
    /// Replacements waiting to be sent together: (namespace, _id, document).
    pending: Vec<(String, Vec<u8>, Vec<u8>)>,
    /// The cluster time every collection of this save is read at, so they agree with each
    /// other. None on a standalone server, which has no snapshots.
    at: Option<Vec<u8>>,
    /// When `at` was taken. Servers keep a snapshot about five minutes, so a long save reads
    /// its later collections as they are now instead of failing.
    at_since: Option<std::time::Instant>,
}

/// A document's `_id` (type byte first) and its bytes.
type IdDoc = (Vec<u8>, Vec<u8>);

const SKIP_DBS: &[&str] = &["admin", "local", "config"];

/// `_id` stored as its BSON type byte, then its value.
fn id_val(e: &Elem) -> Vec<u8> {
    let mut k = vec![e.t];
    k.extend_from_slice(e.v);
    k
}

fn split_ns(ns: &str) -> (&str, &str) {
    ns.split_once('.').unwrap_or(("test", ns))
}

fn id_of(v: &Val) -> Result<(u8, &[u8])> {
    match v {
        Val::Bytes(b) if !b.is_empty() => Ok((b[0], &b[1..])),
        _ => bail!("a stored _id is damaged"),
    }
}

fn doc_of(v: &Val) -> &[u8] {
    match v {
        Val::Bytes(b) => b,
        _ => &[],
    }
}

/// What a collection was created with, minus what is not ours to set.
fn clean_options(opts: &[u8]) -> Result<Vec<u8>> {
    let mut b = Builder::new();
    for e in bson::elems(opts)? {
        if !matches!(e.key, "uuid" | "autoIndexId") {
            b = b.raw(e.key, e.t, e.v);
        }
    }
    Ok(b.finish())
}

fn clean_index(spec: &[u8]) -> Result<Vec<u8>> {
    let mut b = Builder::new();
    for e in bson::elems(spec)? {
        if !matches!(e.key, "v" | "ns") {
            b = b.raw(e.key, e.t, e.v);
        }
    }
    Ok(b.finish())
}

fn index_name(spec_hex: &str) -> String {
    unhex(spec_hex)
        .ok()
        .and_then(|s| bson::get(&s, "name").and_then(|e| e.str().map(str::to_string)))
        .unwrap_or_default()
}

impl Mongo {
    pub fn connect(url: &str) -> Result<Self> {
        let mut u = parse_uri(url)?;
        if u.srv {
            resolve_srv(&mut u)?;
        }
        Ok(Self {
            w: connect_primary(&u)?,
            db: u.db.clone(),
            pending: vec![],
            at: None,
            at_since: None,
        })
    }

    /// Every document a cursor command returns.
    fn cursor(
        &mut self,
        db: &str,
        body: Vec<u8>,
        f: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        let mut reply = self.w.run(body)?;
        let mut first = true;
        loop {
            let c = bson::get(&reply, "cursor")
                .and_then(|e| e.doc())
                .context("the server sent no cursor")?;
            let batch = bson::get(c, if first { "firstBatch" } else { "nextBatch" })
                .and_then(|e| e.doc())
                .context("the server sent no batch")?;
            for d in bson::docs(batch)? {
                f(d)?;
            }
            let id = bson::get(c, "id").and_then(|e| e.i64()).unwrap_or(0);
            if id == 0 {
                return Ok(());
            }
            let ns = bson::get(c, "ns").and_then(|e| e.str()).unwrap_or("");
            let coll = split_ns(ns).1.to_string();
            reply = self.w.run(cmd(
                "getMore",
                |b, n| {
                    b.i64(n, id)
                        .str("collection", &coll)
                        .i32("batchSize", 10_000)
                },
                db,
            ))?;
            first = false;
        }
    }

    fn databases(&mut self) -> Result<Vec<String>> {
        if let Some(db) = &self.db {
            return Ok(vec![db.clone()]);
        }
        let reply = self.w.run(cmd(
            "listDatabases",
            |b, n| {
                b.i32(n, 1)
                    .bool("nameOnly", true)
                    .bool("authorizedDatabases", true)
            },
            "admin",
        ));
        let Ok(reply) = reply else {
            // Users who may not list databases still have the default one.
            return Ok(vec!["test".into()]);
        };
        let list = bson::get(&reply, "databases")
            .and_then(|e| e.doc())
            .context("listDatabases sent no list")?;
        let mut out = vec![];
        for d in bson::docs(list)? {
            if let Some(name) = bson::get(d, "name").and_then(|e| e.str())
                && !SKIP_DBS.contains(&name)
            {
                out.push(name.to_string());
            }
        }
        out.sort();
        Ok(out)
    }

    fn schema(&mut self) -> Result<Schema> {
        let mut schema = Schema::default();
        let single = self.db.is_some();
        for db in self.databases()? {
            let mut colls: Vec<(String, String, Vec<u8>)> = vec![];
            self.cursor(
                &db,
                cmd(
                    "listCollections",
                    |b, n| {
                        b.i32(n, 1)
                            .doc("cursor", &Builder::new().finish())
                            .bool("authorizedCollections", true)
                    },
                    &db,
                ),
                &mut |d| {
                    let name = bson::get(d, "name").and_then(|e| e.str()).unwrap_or("");
                    let ty = bson::get(d, "type")
                        .and_then(|e| e.str())
                        .unwrap_or("collection");
                    let opts = bson::get(d, "options")
                        .and_then(|e| e.doc())
                        .map(clean_options)
                        .transpose()?
                        .unwrap_or_else(|| Builder::new().finish());
                    if !name.starts_with("system.") {
                        colls.push((name.to_string(), ty.to_string(), opts));
                    }
                    Ok(())
                },
            )?;
            colls.sort();
            for (name, ty, opts) in colls {
                let ns = format!("{db}.{name}");
                let display = if single { name.clone() } else { ns.clone() };
                if ty == "view" {
                    schema.extra.push(("view".into(), ns, hex(&opts)));
                    continue;
                }
                if ty != "collection" {
                    continue;
                }
                let mut indexes = vec![];
                self.cursor(
                    &db,
                    cmd(
                        "listIndexes",
                        |b, n| b.str(n, &name).doc("cursor", &Builder::new().finish()),
                        &db,
                    ),
                    &mut |d| {
                        if bson::get(d, "name").and_then(|e| e.str()) != Some("_id_") {
                            indexes.push(hex(&clean_index(d)?));
                        }
                        Ok(())
                    },
                )?;
                indexes.sort();
                let col = |name: &str| Col {
                    name: name.into(),
                    ty: "bson".into(),
                    def: String::new(),
                    not_null: true,
                    insert_only: false,
                };
                schema.tables.push(Table {
                    name: display,
                    id: ns,
                    cols: vec![col("_id"), col("document")],
                    pk: vec![0],
                    refs: vec![],
                    create: vec![hex(&opts)],
                    after: indexes,
                    sig: "mongodb 1".into(),
                    ..Default::default()
                });
            }
        }
        Ok(schema)
    }

    fn write(&mut self, body: Vec<u8>, seq: (&str, &[&[u8]])) -> Result<Vec<u8>> {
        let reply = self.w.send(&body, Some(seq))?;
        if let Some(e) = bson::get(&reply, "writeConcernError").and_then(|e| e.doc()) {
            let msg = bson::get(e, "errmsg")
                .and_then(|e| e.str())
                .unwrap_or("write concern failed");
            bail!("{msg}");
        }
        Ok(reply)
    }

    /// Writes documents in place by `_id`, creating them when missing.
    fn replace(&mut self, ns: &str, items: &[IdDoc]) -> Result<Vec<String>> {
        let (db, coll) = split_ns(ns);
        let mut failed = vec![];
        for chunk in sized(items.iter().map(|(_, d)| d.len()).collect(), 1000) {
            let updates: Vec<Vec<u8>> = items[chunk.clone()]
                .iter()
                .map(|(id, doc)| {
                    let q = Builder::new().raw("_id", id[0], &id[1..]).finish();
                    Builder::new()
                        .doc("q", &q)
                        .doc("u", doc)
                        .bool("upsert", true)
                        .finish()
                })
                .collect();
            let refs: Vec<&[u8]> = updates.iter().map(|u| u.as_slice()).collect();
            let body = cmd(
                "update",
                |b, n| {
                    b.str(n, coll)
                        .bool("ordered", false)
                        .bool("bypassDocumentValidation", true)
                },
                db,
            );
            let reply = self.write(body, ("updates", &refs))?;
            failed.extend(write_errors(&reply));
        }
        Ok(failed)
    }

    fn flush(&mut self) -> Result<Vec<String>> {
        let mut by_ns: HashMap<String, Vec<IdDoc>> = HashMap::new();
        for (ns, id, doc) in std::mem::take(&mut self.pending) {
            by_ns.entry(ns).or_default().push((id, doc));
        }
        let mut failed = vec![];
        for (ns, items) in by_ns {
            failed.extend(self.replace(&ns, &items)?);
        }
        Ok(failed)
    }
}

/// Ranges of at most `max` items and about 16 MB, so each fits in one message.
fn sized(lens: Vec<usize>, max: usize) -> Vec<std::ops::Range<usize>> {
    let mut out = vec![];
    let (mut start, mut bytes) = (0, 0);
    for (i, len) in lens.iter().enumerate() {
        if i > start && (i - start >= max || bytes + len > 16 << 20) {
            out.push(start..i);
            start = i;
            bytes = 0;
        }
        bytes += len;
    }
    if start < lens.len() {
        out.push(start..lens.len());
    }
    out
}

fn write_errors(reply: &[u8]) -> Vec<String> {
    let Some(list) = bson::get(reply, "writeErrors").and_then(|e| e.doc()) else {
        return vec![];
    };
    bson::docs(list)
        .unwrap_or_default()
        .into_iter()
        .map(|e| {
            bson::get(e, "errmsg")
                .and_then(|m| m.str())
                .unwrap_or("a write failed")
                .to_string()
        })
        .collect()
}

impl Driver for Mongo {
    fn read(&mut self) -> Result<Schema> {
        // A replica set or cluster stamps every reply with the time it was answered at.
        self.at = self
            .w
            .run(cmd("ping", |b, n| b.i32(n, 1), "admin"))
            .ok()
            .and_then(|r| {
                bson::get(&r, "operationTime")
                    .filter(|e| e.t == 0x11)
                    .map(|e| e.v.to_vec())
            });
        self.at_since = Some(std::time::Instant::now());
        self.schema()
    }

    fn buckets(&mut self, _t: &Table) -> Result<Option<Vec<(u16, String)>>> {
        // No hash that DocumentDB, Cosmos DB and old servers all have. Reading is the check.
        Ok(None)
    }

    fn scan(
        &mut self,
        t: &Table,
        _only: Option<&[u16]>,
        f: &mut dyn FnMut(u16, Vec<Val>) -> Result<()>,
    ) -> Result<()> {
        let (db, coll) = split_ns(&t.id);
        let (db, coll) = (db.to_string(), coll.to_string());
        let find = |at: Option<&[u8]>| {
            cmd(
                "find",
                |b, n| {
                    let b = b
                        .str(n, &coll)
                        .doc("filter", &Builder::new().finish())
                        .i32("batchSize", 1000);
                    match at {
                        Some(ts) => b.doc(
                            "readConcern",
                            &Builder::new()
                                .str("level", "snapshot")
                                .raw("atClusterTime", 0x11, ts)
                                .finish(),
                        ),
                        None => b,
                    }
                },
                &db,
            )
        };
        let mut each = |d: &[u8]| -> Result<()> {
            let id = bson::get(d, "_id")
                .with_context(|| format!("{} has a document without an _id", t.name))?;
            let row = vec![Val::Bytes(id_val(&id)), Val::Bytes(d.to_vec())];
            f(local_bucket(&row[..1]), row)
        };
        if self
            .at_since
            .is_some_and(|t| t.elapsed() > std::time::Duration::from_secs(120))
        {
            self.at = None;
        }
        if let Some(at) = self.at.clone() {
            let mut seen = false;
            let r = self.cursor(&db, find(Some(&at)), &mut |d| {
                seen = true;
                each(d)
            });
            match r {
                Ok(()) => return Ok(()),
                // Snapshots not offered here, or this read took longer than the server keeps
                // them: read the rest as they are now.
                Err(_) if !seen => self.at = None,
                Err(e) => return Err(e),
            }
        }
        self.cursor(&db, find(None), &mut each)
    }

    fn done_reading(&mut self) -> Result<()> {
        Ok(())
    }

    fn reshape(
        &mut self,
        target: &Schema,
        _current: &Schema,
        notes: &mut Vec<String>,
    ) -> Result<HashMap<String, Shape>> {
        self.pending.clear();
        let live = self.schema()?;
        for c in &live.tables {
            if !target.tables.iter().any(|t| t.id == c.id) {
                notes.push(format!(
                    "{}collection {} is new since the savepoint and was kept",
                    super::INFO,
                    c.name
                ));
            }
        }
        let mut shapes = HashMap::new();
        for t in &target.tables {
            let (db, coll) = split_ns(&t.id);
            let opts = unhex(t.create.first().map(String::as_str).unwrap_or(""))?;
            let shape = match live.tables.iter().find(|c| c.id == t.id) {
                None => {
                    let mut b = Builder::new().str("create", coll);
                    if !opts.is_empty() {
                        for e in bson::elems(&opts)? {
                            b = b.raw(e.key, e.t, e.v);
                        }
                    }
                    self.w
                        .run(b.str("$db", db).finish())
                        .with_context(|| format!("could not create collection {}", t.name))?;
                    Shape::Empty
                }
                Some(c) => {
                    if c.create != t.create && !opts.is_empty() {
                        // Validation rules the agent changed go back. Other options cannot change in place.
                        let get = |k: &str| bson::get(&opts, k);
                        let empty = Builder::new().finish();
                        let validator = get("validator").and_then(|e| e.doc()).unwrap_or(&empty);
                        let level = get("validationLevel")
                            .and_then(|e| e.str())
                            .unwrap_or("strict");
                        let action = get("validationAction")
                            .and_then(|e| e.str())
                            .unwrap_or("error");
                        if let Err(e) = self.w.run(cmd(
                            "collMod",
                            |b, n| {
                                b.str(n, coll)
                                    .doc("validator", validator)
                                    .str("validationLevel", level)
                                    .str("validationAction", action)
                            },
                            db,
                        )) {
                            notes.push(format!("{}: options could not go back: {e}", t.name));
                        }
                    }
                    Shape::Same
                }
            };
            shapes.insert(t.name.clone(), shape);
        }
        Ok(shapes)
    }

    fn insert(&mut self, t: &Table, cols: &[usize], rows: &[Vec<Val>]) -> Result<()> {
        if cols != [0, 1] {
            bail!("a stored document is damaged");
        }
        let (db, coll) = split_ns(&t.id);
        let docs: Vec<&[u8]> = rows.iter().map(|r| doc_of(&r[1])).collect();
        let mut dup = vec![];
        for chunk in sized(docs.iter().map(|d| d.len()).collect(), 1000) {
            let body = cmd(
                "insert",
                |b, n| {
                    b.str(n, coll)
                        .bool("ordered", false)
                        .bool("bypassDocumentValidation", true)
                },
                db,
            );
            let reply = self.write(body, ("documents", &docs[chunk.clone()]))?;
            if let Some(list) = bson::get(&reply, "writeErrors").and_then(|e| e.doc()) {
                for e in bson::docs(list)? {
                    let code = bson::get(e, "code").and_then(|c| c.i64()).unwrap_or(0);
                    let i = bson::get(e, "index").and_then(|c| c.i64()).unwrap_or(-1);
                    let msg = bson::get(e, "errmsg").and_then(|m| m.str()).unwrap_or("");
                    match rows.get(chunk.start + i.max(0) as usize) {
                        // Already there, from an earlier try or written meanwhile: put it in place.
                        Some(r) if code == 11000 && i >= 0 => {
                            let (ty, v) = id_of(&r[0])?;
                            let mut id = vec![ty];
                            id.extend_from_slice(v);
                            dup.push((id, doc_of(&r[1]).to_vec()));
                        }
                        _ => bail!("{msg}"),
                    }
                }
            }
        }
        if !dup.is_empty()
            && let Some(e) = self.replace(&t.id, &dup)?.into_iter().next()
        {
            bail!("{e}");
        }
        Ok(())
    }

    fn update(&mut self, t: &Table, row: &[Val]) -> Result<()> {
        // Sent in batches: one round trip per document is slow on a hosted server.
        let (ty, v) = id_of(&row[0])?;
        let mut id = vec![ty];
        id.extend_from_slice(v);
        self.pending
            .push((t.id.clone(), id, doc_of(&row[1]).to_vec()));
        if self.pending.len() >= 1000
            && let Some(e) = self.flush()?.into_iter().next()
        {
            bail!("{e}");
        }
        Ok(())
    }

    /// Replaces the documents now and reports a failure, so a document that did not go back
    /// is retried and counted as skipped instead of as back.
    fn update_many(&mut self, t: &Table, rows: &[Vec<Val>]) -> Result<()> {
        let mut docs = Vec::with_capacity(rows.len());
        for row in rows {
            let (ty, v) = id_of(&row[0])?;
            let mut id = vec![ty];
            id.extend_from_slice(v);
            docs.push((id, doc_of(&row[1]).to_vec()));
        }
        match self.replace(&t.id, &docs)?.into_iter().next() {
            Some(e) => bail!("{e}"),
            None => Ok(()),
        }
    }

    fn delete(&mut self, t: &Table, keys: &[Vec<Val>]) -> Result<()> {
        let (db, coll) = split_ns(&t.id);
        let ids: Vec<(u8, &[u8])> = keys.iter().map(|k| id_of(&k[0])).collect::<Result<_>>()?;
        let q = Builder::new()
            .doc("_id", &Builder::new().array("$in", &ids).finish())
            .finish();
        let del = Builder::new().doc("q", &q).i32("limit", 0).finish();
        let reply = self.write(
            cmd("delete", |b, n| b.str(n, coll), db),
            ("deletes", &[&del]),
        )?;
        match write_errors(&reply).into_iter().next() {
            Some(e) => bail!("{e}"),
            None => Ok(()),
        }
    }

    fn clear(&mut self, t: &Table) -> Result<()> {
        let (db, coll) = split_ns(&t.id);
        let del = Builder::new()
            .doc("q", &Builder::new().finish())
            .i32("limit", 0)
            .finish();
        self.write(
            cmd("delete", |b, n| b.str(n, coll), db),
            ("deletes", &[&del]),
        )?;
        Ok(())
    }

    fn finish(
        &mut self,
        target: &Schema,
        _shapes: &HashMap<String, Shape>,
        notes: &mut Vec<String>,
    ) -> Result<()> {
        let failed = self.flush()?;
        if let Some(e) = failed.first() {
            notes.push(format!("{} documents could not go back: {e}", failed.len()));
        }
        let live = self.schema()?;
        for t in &target.tables {
            let (db, coll) = split_ns(&t.id);
            let now: &[String] = live
                .tables
                .iter()
                .find(|c| c.id == t.id)
                .map(|c| c.after.as_slice())
                .unwrap_or(&[]);
            for spec in &t.after {
                if now.contains(spec) {
                    continue;
                }
                let name = index_name(spec);
                // Same name, different keys or options: put the savepoint's one back.
                if now.iter().any(|s| index_name(s) == name) {
                    let _ = self.w.run(cmd(
                        "dropIndexes",
                        |b, n| b.str(n, coll).str("index", &name),
                        db,
                    ));
                }
                let raw = unhex(spec)?;
                let r = self.w.run(cmd(
                    "createIndexes",
                    |b, n| b.str(n, coll).array("indexes", &[(bson::DOC, &raw)]),
                    db,
                ));
                if let Err(e) = r {
                    notes.push(format!("{}: index {name} could not come back: {e}", t.name));
                }
            }
        }
        for (kind, ns, opts) in &target.extra {
            if kind != "view" || live.extra.iter().any(|e| &e.1 == ns) {
                continue;
            }
            let (db, coll) = split_ns(ns);
            let mut b = Builder::new().str("create", coll);
            for e in bson::elems(&unhex(opts)?)? {
                b = b.raw(e.key, e.t, e.v);
            }
            if let Err(e) = self.w.run(b.str("$db", db).finish()) {
                notes.push(format!("view {ns} could not come back: {e}"));
            }
        }
        Ok(())
    }

    fn rollback(&mut self) {
        self.pending.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_uris() {
        let u = parse_uri("mongodb://localhost").unwrap();
        assert_eq!(u.hosts, [("localhost".to_string(), 27017)]);
        assert_eq!(
            (u.user.as_deref(), u.db.as_deref(), u.tls()),
            (None, None, false)
        );

        let u = parse_uri(
            "mongodb://app:p%40ss@a:27018,b/shop?replicaSet=rs0&authSource=admin&tls=true",
        )
        .unwrap();
        assert_eq!(u.hosts.len(), 2);
        assert_eq!(u.hosts[1], ("b".to_string(), 27017));
        assert_eq!(
            (u.user.as_deref(), u.pass.as_deref()),
            (Some("app"), Some("p@ss"))
        );
        assert_eq!(u.db.as_deref(), Some("shop"));
        assert_eq!(
            (u.opt("authsource"), u.opt("replicaset")),
            (Some("admin"), Some("rs0"))
        );
        assert!(u.tls() && !u.insecure());

        let u = parse_uri("mongodb+srv://u:p@cluster0.ab1.mongodb.net/?retryWrites=true").unwrap();
        assert!(u.srv && u.tls() && u.db.is_none());
        let u = parse_uri("mongodb+srv://h.x.net/?tls=false&tlsInsecure=true").unwrap();
        assert!(!u.tls() && u.insecure());
        assert!(parse_uri("mongodb+srv://h.x.net:27017").is_err());
        assert!(parse_uri("postgres://h").is_err());
    }

    #[test]
    fn scram_matches_rfc_7677() {
        let (fin, sig) = scram_proof(
            Mech::Sha256,
            "user",
            "pencil",
            "n=user,r=rOprNGfwEbeRWgbNEkqO",
            "r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096",
            "rOprNGfwEbeRWgbNEkqO",
        )
        .unwrap();
        assert_eq!(
            fin,
            "c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ="
        );
        assert_eq!(sig, "6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4=");
        assert!(
            scram_proof(
                Mech::Sha256,
                "u",
                "p",
                "n=u,r=abc",
                "r=xyz,s=AA==,i=1",
                "abc"
            )
            .is_err()
        );
    }

    #[test]
    fn batches_stay_small() {
        assert_eq!(sized(vec![1; 5], 2), [0..2, 2..4, 4..5]);
        assert_eq!(sized(vec![10 << 20; 3], 100), [0..1, 1..2, 2..3]);
        assert!(sized(vec![], 2).is_empty());
    }
}
