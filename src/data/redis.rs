//! Redis and everything that speaks its protocol: Valkey, Upstash, KeyDB, Dragonfly, Redis Cloud.
//!
//! The logical database in the URL is one table, `keys`. Each key is a row: its name, its value
//! as the server's own DUMP payload (any type, modules too) and when it expires, as a Unix time
//! in milliseconds. An absolute time means a key that did not change reads the same at every
//! save, and a key that has expired since the savepoint does not come back.

use super::net::{self, Stream};
use super::{Col, Driver, Schema, Shape, Table, Val, local_bucket};
use anyhow::{Context, Result, bail};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};

#[derive(Debug, PartialEq)]
pub struct Url {
    pub host: String,
    pub port: u16,
    pub tls: bool,
    pub insecure: bool,
    pub user: Option<String>,
    pub pass: Option<String>,
    pub db: u32,
}

/// `redis://[user[:pass]@]host[:port][/db]`, `rediss://` for TLS.
pub fn parse_url(url: &str) -> Result<Url> {
    let (scheme, rest) = url
        .split_once("://")
        .context("a Redis URL starts with redis:// or rediss://")?;
    let tls = match scheme.to_ascii_lowercase().as_str() {
        "redis" | "valkey" => false,
        "rediss" | "valkeys" => true,
        _ => bail!("a Redis URL starts with redis:// or rediss://"),
    };
    let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (auth_host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let (auth, host) = match auth_host.rsplit_once('@') {
        Some((a, h)) => (Some(a), h),
        None => (None, auth_host),
    };
    let (user, pass) = match auth {
        None => (None, None),
        Some(a) => match a.split_once(':') {
            Some((u, p)) => (Some(net::unescape(u)), Some(net::unescape(p))),
            None => (Some(net::unescape(a)), None),
        },
    };
    let user = user.filter(|u| !u.is_empty());
    let (host, port) = net::host_port(host, 6379)?;
    let mut db: u32 = match path.trim_matches('/') {
        "" => 0,
        p => p
            .parse()
            .with_context(|| format!("{p} is not a database number"))?,
    };
    let mut insecure = false;
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        match k {
            "db" => {
                db = v
                    .parse()
                    .with_context(|| format!("{v} is not a database number"))?
            }
            "ssl_cert_reqs" | "tls_insecure" | "skip_verify" => {
                insecure = matches!(
                    v.to_ascii_lowercase().as_str(),
                    "none" | "cert_none" | "true" | "1"
                )
            }
            _ => {}
        }
    }
    Ok(Url {
        host,
        port,
        tls,
        insecure,
        user,
        pass,
        db,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Nil,
    Status(String),
    Error(String),
    Int(i64),
    Bulk(Vec<u8>),
    Array(Vec<Reply>),
}

impl Reply {
    fn ok(self) -> Result<Reply> {
        match self {
            Reply::Error(e) => bail!("{e}"),
            r => Ok(r),
        }
    }
    fn int(&self) -> Option<i64> {
        match self {
            Reply::Int(i) => Some(*i),
            Reply::Bulk(b) => std::str::from_utf8(b).ok()?.parse().ok(),
            _ => None,
        }
    }
}

fn read_line(r: &mut impl BufRead) -> Result<Vec<u8>> {
    let mut line = vec![];
    if r.read_until(b'\n', &mut line)? == 0 {
        bail!("the server closed the connection");
    }
    while matches!(line.last(), Some(b'\n' | b'\r')) {
        line.pop();
    }
    Ok(line)
}

/// One reply, RESP2 or RESP3.
pub fn read_reply(r: &mut impl BufRead) -> Result<Reply> {
    loop {
        let line = read_line(r)?;
        let (&kind, rest) = line
            .split_first()
            .context("the server sent an empty line")?;
        let text = String::from_utf8_lossy(rest).into_owned();
        let num = || -> Result<i64> {
            text.parse()
                .with_context(|| format!("the server sent {text:?} for a number"))
        };
        let items = |r: &mut dyn BufRead, n: i64| -> Result<Vec<Reply>> {
            (0..n).map(|_| read_reply(&mut &mut *r)).collect()
        };
        return Ok(match kind {
            b'+' => Reply::Status(text),
            b'-' => Reply::Error(text),
            b':' => Reply::Int(num()?),
            b'$' | b'=' | b'!' => {
                let n = num()?;
                if n < 0 {
                    Reply::Nil
                } else {
                    let mut b = vec![0u8; n as usize + 2];
                    r.read_exact(&mut b)?;
                    b.truncate(n as usize);
                    match kind {
                        // Verbatim strings start with their format, like `txt:`.
                        b'=' => Reply::Bulk(b.get(4..).unwrap_or_default().to_vec()),
                        b'!' => Reply::Error(String::from_utf8_lossy(&b).into_owned()),
                        _ => Reply::Bulk(b),
                    }
                }
            }
            b'*' | b'~' | b'>' => {
                let n = num()?;
                if n < 0 {
                    Reply::Nil
                } else {
                    Reply::Array(items(r, n)?)
                }
            }
            b'%' => Reply::Array(items(r, num()? * 2)?),
            b'|' => {
                // Attributes describe the reply that follows. Not needed here.
                items(r, num()? * 2)?;
                continue;
            }
            b'_' => Reply::Nil,
            b'#' => Reply::Int((rest == b"t") as i64),
            b',' | b'(' => Reply::Bulk(rest.to_vec()),
            _ => bail!("the server sent something that is not Redis"),
        });
    }
}

pub fn encode_cmd(out: &mut Vec<u8>, args: &[&[u8]]) {
    out.extend_from_slice(format!("*{}\r\n", args.len()).as_bytes());
    for a in args {
        out.extend_from_slice(format!("${}\r\n", a.len()).as_bytes());
        out.extend_from_slice(a);
        out.extend_from_slice(b"\r\n");
    }
}

pub struct Conn {
    io: BufReader<Stream>,
}

impl Conn {
    pub fn connect(u: &Url) -> Result<Self> {
        let stream =
            net::open(&u.host, u.port, u.tls, u.insecure).context("could not connect to Redis")?;
        let mut c = Self {
            io: BufReader::with_capacity(1 << 16, stream),
        };
        if let Some(pass) = &u.pass {
            let r = match &u.user {
                Some(user) => {
                    let r = c.cmd(&[b"AUTH", user.as_bytes(), pass.as_bytes()]);
                    // Before Redis 6 there are no users, only a password.
                    if user == "default" && r.is_err() {
                        c.cmd(&[b"AUTH", pass.as_bytes()])
                    } else {
                        r
                    }
                }
                None => c.cmd(&[b"AUTH", pass.as_bytes()]),
            };
            r.context("Redis did not accept the password")?;
        }
        if u.db != 0 {
            c.cmd(&[b"SELECT", u.db.to_string().as_bytes()])?;
        }
        Ok(c)
    }

    /// Sends every command at once, then reads every reply.
    pub fn pipeline(&mut self, cmds: &[Vec<&[u8]>]) -> Result<Vec<Reply>> {
        let mut out = vec![];
        for c in cmds {
            encode_cmd(&mut out, c);
        }
        self.io.get_mut().write_all(&out)?;
        self.io.get_mut().flush()?;
        cmds.iter().map(|_| read_reply(&mut self.io)).collect()
    }

    pub fn cmd(&mut self, args: &[&[u8]]) -> Result<Reply> {
        self.pipeline(&[args.to_vec()])?.remove(0).ok()
    }
}

pub struct Redis {
    conn: Conn,
    /// PEXPIRETIME (Redis 7, Valkey). Without it the expiry is worked out from PTTL and TIME.
    expiretime: bool,
    /// Server time in milliseconds when writing started.
    now: i64,
}

const TABLE: &str = "keys";

fn table() -> Table {
    let col = |name: &str, ty: &str| Col {
        name: name.into(),
        ty: ty.into(),
        def: String::new(),
        not_null: true,
        insert_only: false,
    };
    Table {
        name: TABLE.into(),
        id: TABLE.into(),
        cols: vec![
            col("key", "bytes"),
            col("value", "dump"),
            col("expires", "ms"),
        ],
        pk: vec![0],
        refs: vec![],
        create: vec![],
        after: vec![],
        sig: "redis keys 1".into(),
        ..Default::default()
    }
}

fn bytes(v: &Val) -> &[u8] {
    match v {
        Val::Bytes(b) => b,
        Val::Text(s) => s.as_bytes(),
        _ => &[],
    }
}

impl Redis {
    pub fn connect(url: &str) -> Result<Self> {
        let u = parse_url(url)?;
        let mut conn = Conn::connect(&u)?;
        let expiretime = conn
            .cmd(&[b"PEXPIRETIME", b"undoable:probe"])
            .is_ok_and(|r| r == Reply::Int(-2));
        Ok(Self {
            conn,
            expiretime,
            now: 0,
        })
    }

    fn server_ms(&mut self) -> Result<i64> {
        match self.conn.cmd(&[b"TIME"])? {
            Reply::Array(a) if a.len() == 2 => {
                let s = a[0].int().context("TIME gave no seconds")?;
                let us = a[1].int().context("TIME gave no microseconds")?;
                Ok(s * 1000 + us / 1000)
            }
            _ => bail!("TIME gave an unexpected reply"),
        }
    }

    /// Every key name, once each (SCAN may return a key twice).
    fn keys(&mut self, mut f: impl FnMut(&mut Self, Vec<Vec<u8>>) -> Result<()>) -> Result<()> {
        let mut cursor = b"0".to_vec();
        let mut seen: HashSet<Vec<u8>> = HashSet::new();
        loop {
            let r = self.conn.cmd(&[b"SCAN", &cursor, b"COUNT", b"1000"])?;
            let Reply::Array(mut parts) = r else {
                bail!("SCAN gave an unexpected reply");
            };
            if parts.len() != 2 {
                bail!("SCAN gave an unexpected reply");
            }
            let batch = match parts.pop() {
                Some(Reply::Array(keys)) => keys
                    .into_iter()
                    .filter_map(|k| match k {
                        Reply::Bulk(b) => Some(b),
                        _ => None,
                    })
                    .filter(|k| seen.insert(k.clone()))
                    .collect::<Vec<_>>(),
                _ => bail!("SCAN gave an unexpected reply"),
            };
            cursor = match parts.pop() {
                Some(Reply::Bulk(c)) => c,
                Some(Reply::Int(i)) => i.to_string().into_bytes(),
                _ => bail!("SCAN gave an unexpected reply"),
            };
            if !batch.is_empty() {
                f(self, batch)?;
            }
            if cursor == b"0" {
                return Ok(());
            }
        }
    }

    /// Writes each command inside MULTI/EXEC, so a batch lands at once.
    fn multi(&mut self, cmds: Vec<Vec<&[u8]>>) -> Result<()> {
        if cmds.is_empty() {
            return Ok(());
        }
        let mut all: Vec<Vec<&[u8]>> = vec![vec![b"MULTI"]];
        let n = cmds.len();
        all.extend(cmds);
        all.push(vec![b"EXEC"]);
        let mut replies = self.conn.pipeline(&all)?;
        let exec = replies.pop().context("no reply to EXEC")?;
        for r in &replies {
            if let Reply::Error(e) = r {
                bail!("{e}");
            }
        }
        match exec {
            Reply::Array(results) if results.len() == n => {
                for r in results {
                    r.ok()?;
                }
                Ok(())
            }
            Reply::Error(e) => bail!("{e}"),
            _ => bail!("the batch was not applied"),
        }
    }
}

impl Driver for Redis {
    fn read(&mut self) -> Result<Schema> {
        Ok(Schema {
            tables: vec![table()],
            extra: vec![],
        })
    }

    fn buckets(&mut self, _t: &Table) -> Result<Option<Vec<(u16, String)>>> {
        // Redis has no cheap way to fingerprint a range of keys.
        Ok(None)
    }

    fn scan(
        &mut self,
        _t: &Table,
        _only: Option<&[u16]>,
        f: &mut dyn FnMut(u16, Vec<Val>) -> Result<()>,
    ) -> Result<()> {
        self.keys(|me, batch| {
            let mut cmds: Vec<Vec<&[u8]>> = vec![];
            if !me.expiretime {
                cmds.push(vec![b"TIME"]);
            }
            for k in &batch {
                cmds.push(vec![b"DUMP", k]);
                cmds.push(vec![
                    if me.expiretime {
                        b"PEXPIRETIME"
                    } else {
                        b"PTTL"
                    },
                    k,
                ]);
            }
            let mut replies = me.conn.pipeline(&cmds)?.into_iter();
            let now = if me.expiretime {
                0
            } else {
                match replies.next() {
                    Some(Reply::Array(a)) if a.len() == 2 => {
                        a[0].int().unwrap_or(0) * 1000 + a[1].int().unwrap_or(0) / 1000
                    }
                    _ => bail!("TIME gave an unexpected reply"),
                }
            };
            for key in batch {
                let dump = replies.next().context("a reply is missing")?.ok()?;
                let ttl = replies.next().context("a reply is missing")?.ok()?;
                let Reply::Bulk(payload) = dump else {
                    // Gone since SCAN saw it.
                    continue;
                };
                let expires = match ttl.int() {
                    Some(-2) => continue,
                    Some(t) if t < 0 => 0,
                    Some(t) if me.expiretime => t,
                    // To the second, so a key reads the same at every save.
                    Some(t) => (now + t + 500) / 1000 * 1000,
                    None => 0,
                };
                let row = vec![Val::Bytes(key), Val::Bytes(payload), Val::Int(expires)];
                f(local_bucket(&row[..1]), row)?;
            }
            Ok(())
        })
    }

    fn done_reading(&mut self) -> Result<()> {
        Ok(())
    }

    fn reshape(
        &mut self,
        _target: &Schema,
        current: &Schema,
        _notes: &mut Vec<String>,
    ) -> Result<HashMap<String, Shape>> {
        self.now = self.server_ms()?;
        let shape = if current.tables.iter().any(|t| t.name == TABLE) {
            Shape::Same
        } else {
            Shape::Empty
        };
        Ok(HashMap::from([(TABLE.to_string(), shape)]))
    }

    fn insert(&mut self, _t: &Table, cols: &[usize], rows: &[Vec<Val>]) -> Result<()> {
        if cols != [0, 1, 2] {
            bail!("a stored key is damaged");
        }
        let ttls: Vec<String> = rows
            .iter()
            .map(|r| match r[2] {
                Val::Int(0) => "0".to_string(),
                Val::Int(at) => (at - self.now).to_string(),
                _ => "0".to_string(),
            })
            .collect();
        let cmds = rows
            .iter()
            .zip(&ttls)
            .map(|(r, ttl)| {
                if ttl.starts_with('-') || ttl.as_str() == "0" && r[2] != Val::Int(0) {
                    // Expired since the savepoint: it would be gone by now anyway.
                    vec![b"DEL" as &[u8], bytes(&r[0])]
                } else {
                    vec![
                        b"RESTORE" as &[u8],
                        bytes(&r[0]),
                        ttl.as_bytes(),
                        bytes(&r[1]),
                        b"REPLACE",
                    ]
                }
            })
            .collect();
        self.multi(cmds)
    }

    fn update(&mut self, t: &Table, row: &[Val]) -> Result<()> {
        self.insert(t, &[0, 1, 2], &[row.to_vec()])
    }

    fn delete(&mut self, _t: &Table, keys: &[Vec<Val>]) -> Result<()> {
        let mut cmd: Vec<&[u8]> = vec![b"DEL"];
        cmd.extend(keys.iter().map(|k| bytes(&k[0])));
        self.conn.cmd(&cmd)?;
        Ok(())
    }

    fn clear(&mut self, _t: &Table) -> Result<()> {
        self.keys(|me, batch| {
            let mut cmd: Vec<&[u8]> = vec![b"DEL"];
            cmd.extend(batch.iter().map(|k| k.as_slice()));
            me.conn.cmd(&cmd)?;
            Ok(())
        })
    }

    fn finish(
        &mut self,
        _target: &Schema,
        _shapes: &HashMap<String, Shape>,
        _notes: &mut Vec<String>,
    ) -> Result<()> {
        Ok(())
    }

    fn rollback(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &[u8]) -> Reply {
        read_reply(&mut &s[..]).unwrap()
    }

    #[test]
    fn reads_resp2_and_resp3() {
        assert_eq!(parse(b"+OK\r\n"), Reply::Status("OK".into()));
        assert_eq!(parse(b"-ERR no\r\n"), Reply::Error("ERR no".into()));
        assert_eq!(parse(b":-7\r\n"), Reply::Int(-7));
        assert_eq!(parse(b"$-1\r\n"), Reply::Nil);
        assert_eq!(parse(b"$4\r\na\r\nb\r\n"), Reply::Bulk(b"a\r\nb".to_vec()));
        assert_eq!(
            parse(b"*2\r\n$1\r\n0\r\n*1\r\n$1\r\nk\r\n"),
            Reply::Array(vec![
                Reply::Bulk(b"0".to_vec()),
                Reply::Array(vec![Reply::Bulk(b"k".to_vec())])
            ])
        );
        assert_eq!(parse(b"_\r\n"), Reply::Nil);
        assert_eq!(parse(b"#t\r\n"), Reply::Int(1));
        assert_eq!(parse(b",1.5\r\n"), Reply::Bulk(b"1.5".to_vec()));
        assert_eq!(parse(b"=7\r\ntxt:abc\r\n"), Reply::Bulk(b"abc".to_vec()));
        assert_eq!(parse(b"!3\r\nbad\r\n"), Reply::Error("bad".into()));
        assert_eq!(
            parse(b"%1\r\n+a\r\n:1\r\n"),
            Reply::Array(vec![Reply::Status("a".into()), Reply::Int(1)])
        );
        assert_eq!(parse(b"|1\r\n+k\r\n+v\r\n:5\r\n"), Reply::Int(5));
        assert!(read_reply(&mut &b""[..]).is_err());
        assert!(read_reply(&mut &b"$5\r\nab\r\n"[..]).is_err());
    }

    #[test]
    fn writes_commands() {
        let mut out = vec![];
        encode_cmd(&mut out, &[b"GET", b"k\r"]);
        assert_eq!(out, b"*2\r\n$3\r\nGET\r\n$2\r\nk\r\r\n");
    }

    #[test]
    fn reads_urls() {
        assert_eq!(
            parse_url("redis://localhost").unwrap(),
            Url {
                host: "localhost".into(),
                port: 6379,
                tls: false,
                insecure: false,
                user: None,
                pass: None,
                db: 0
            }
        );
        let u = parse_url("rediss://default:p%40ss@eu1-x.upstash.io:6380/2").unwrap();
        assert_eq!(
            (u.tls, u.user.as_deref(), u.pass.as_deref(), u.port, u.db),
            (true, Some("default"), Some("p@ss"), 6380, 2)
        );
        let u = parse_url("redis://:secret@[::1]:7000?db=3&ssl_cert_reqs=none").unwrap();
        assert_eq!(
            (u.host.as_str(), u.user, u.pass.as_deref(), u.db, u.insecure),
            ("::1", None, Some("secret"), 3, true)
        );
        assert!(parse_url("https://x.upstash.io").is_err());
        assert!(parse_url("redis://h/x").is_err());
    }
}
