//! Just enough BSON for MongoDB commands. Documents are kept as the raw bytes the server sent,
//! so they go back exactly as they were.

use anyhow::{Result, bail};

pub const DOUBLE: u8 = 0x01;
pub const STRING: u8 = 0x02;
pub const DOC: u8 = 0x03;
pub const ARRAY: u8 = 0x04;
pub const BINARY: u8 = 0x05;
pub const BOOL: u8 = 0x08;
pub const INT32: u8 = 0x10;
pub const INT64: u8 = 0x12;

/// Writes a document, element by element.
pub struct Builder {
    buf: Vec<u8>,
}

impl Builder {
    pub fn new() -> Self {
        Self { buf: vec![0; 4] }
    }

    pub fn raw(mut self, key: &str, t: u8, v: &[u8]) -> Self {
        self.buf.push(t);
        self.buf.extend_from_slice(key.as_bytes());
        self.buf.push(0);
        self.buf.extend_from_slice(v);
        self
    }

    pub fn str(self, key: &str, v: &str) -> Self {
        let mut b = ((v.len() + 1) as i32).to_le_bytes().to_vec();
        b.extend_from_slice(v.as_bytes());
        b.push(0);
        self.raw(key, STRING, &b)
    }

    pub fn i32(self, key: &str, v: i32) -> Self {
        self.raw(key, INT32, &v.to_le_bytes())
    }

    pub fn i64(self, key: &str, v: i64) -> Self {
        self.raw(key, INT64, &v.to_le_bytes())
    }

    pub fn bool(self, key: &str, v: bool) -> Self {
        self.raw(key, BOOL, &[v as u8])
    }

    pub fn doc(self, key: &str, doc: &[u8]) -> Self {
        self.raw(key, DOC, doc)
    }

    pub fn bin(self, key: &str, data: &[u8]) -> Self {
        let mut b = (data.len() as i32).to_le_bytes().to_vec();
        b.push(0);
        b.extend_from_slice(data);
        self.raw(key, BINARY, &b)
    }

    /// An array of values, each given as (type, bytes).
    pub fn array(self, key: &str, items: &[(u8, &[u8])]) -> Self {
        let mut a = Builder::new();
        for (i, (t, v)) in items.iter().enumerate() {
            a = a.raw(&i.to_string(), *t, v);
        }
        self.raw(key, ARRAY, &a.finish())
    }

    pub fn finish(mut self) -> Vec<u8> {
        self.buf.push(0);
        let n = (self.buf.len() as i32).to_le_bytes();
        self.buf[..4].copy_from_slice(&n);
        self.buf
    }
}

impl Default for Builder {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Elem<'a> {
    pub key: &'a str,
    pub t: u8,
    pub v: &'a [u8],
}

fn i32_at(d: &[u8], at: usize) -> Result<usize> {
    match d.get(at..at + 4) {
        Some(b) => {
            let n = i32::from_le_bytes(b.try_into().expect("get(at..at + 4) is 4 bytes"));
            if n < 0 {
                bail!("damaged BSON");
            }
            Ok(n as usize)
        }
        None => bail!("damaged BSON"),
    }
}

fn cstr_len(d: &[u8]) -> Result<usize> {
    match d.iter().position(|&c| c == 0) {
        Some(n) => Ok(n + 1),
        None => bail!("damaged BSON"),
    }
}

/// Length of a value of type `t` at the start of `d`.
fn value_len(t: u8, d: &[u8]) -> Result<usize> {
    Ok(match t {
        0x01 | 0x09 | 0x11 | 0x12 => 8,
        0x02 | 0x0D | 0x0E => 4 + i32_at(d, 0)?,
        0x03 | 0x04 | 0x0F => i32_at(d, 0)?,
        0x05 => 5 + i32_at(d, 0)?,
        0x06 | 0x0A | 0xFF | 0x7F => 0,
        0x07 => 12,
        0x08 => 1,
        0x0B => {
            let a = cstr_len(d)?;
            a + cstr_len(&d[a..])?
        }
        0x0C => 4 + i32_at(d, 0)? + 12,
        0x10 => 4,
        0x13 => 16,
        _ => bail!("unknown BSON type {t}"),
    })
}

/// The elements of a document, in order.
pub fn elems(doc: &[u8]) -> Result<Vec<Elem<'_>>> {
    let n = i32_at(doc, 0)?;
    if n < 5 || n > doc.len() || doc[n - 1] != 0 {
        bail!("damaged BSON");
    }
    let mut d = &doc[4..n - 1];
    let mut out = vec![];
    while let Some((&t, rest)) = d.split_first() {
        let k = cstr_len(rest)?;
        let key = std::str::from_utf8(&rest[..k - 1])?;
        let rest = &rest[k..];
        let len = value_len(t, rest)?;
        if len > rest.len() {
            bail!("damaged BSON");
        }
        out.push(Elem {
            key,
            t,
            v: &rest[..len],
        });
        d = &rest[len..];
    }
    Ok(out)
}

pub fn get<'a>(doc: &'a [u8], key: &str) -> Option<Elem<'a>> {
    elems(doc).ok()?.into_iter().find(|e| e.key == key)
}

impl<'a> Elem<'a> {
    pub fn str(&self) -> Option<&'a str> {
        (self.t == STRING)
            .then(|| std::str::from_utf8(self.v.get(4..self.v.len() - 1)?).ok())
            .flatten()
    }

    pub fn num(&self) -> Option<f64> {
        match self.t {
            DOUBLE => Some(f64::from_le_bytes(self.v.try_into().ok()?)),
            INT32 => Some(i32::from_le_bytes(self.v.try_into().ok()?) as f64),
            INT64 => Some(i64::from_le_bytes(self.v.try_into().ok()?) as f64),
            BOOL => Some(self.v[0] as f64),
            _ => None,
        }
    }

    pub fn i64(&self) -> Option<i64> {
        match self.t {
            INT64 => Some(i64::from_le_bytes(self.v.try_into().ok()?)),
            _ => self.num().map(|n| n as i64),
        }
    }

    pub fn truthy(&self) -> bool {
        self.num().is_some_and(|n| n != 0.0)
    }

    /// A document or an array.
    pub fn doc(&self) -> Option<&'a [u8]> {
        matches!(self.t, DOC | ARRAY).then_some(self.v)
    }

    pub fn bin(&self) -> Option<&'a [u8]> {
        (self.t == BINARY).then(|| self.v.get(5..)).flatten()
    }
}

/// The documents in an array.
pub fn docs(array: &[u8]) -> Result<Vec<&[u8]>> {
    elems(array)?
        .into_iter()
        .map(|e| match e.doc() {
            Some(d) => Ok(d),
            None => bail!("expected a document"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_and_reads_documents() {
        let inner = Builder::new().i32("a", 1).finish();
        let d = Builder::new()
            .str("find", "users")
            .i64("n", 1 << 40)
            .bool("ok", true)
            .doc("filter", &inner)
            .bin("p", b"xy")
            .array(
                "ids",
                &[(INT32, &5i32.to_le_bytes()), (STRING, b"\x02\0\0\0z\0")],
            )
            .finish();
        let e = elems(&d).unwrap();
        assert_eq!(e.len(), 6);
        assert_eq!(e[0].str(), Some("users"));
        assert_eq!(e[1].i64(), Some(1 << 40));
        assert!(e[2].truthy());
        assert_eq!(get(e[3].doc().unwrap(), "a").unwrap().num(), Some(1.0));
        assert_eq!(e[4].bin(), Some(&b"xy"[..]));
        let ids = elems(e[5].doc().unwrap()).unwrap();
        assert_eq!((ids[1].key, ids[1].str()), ("1", Some("z")));
        // The bytes MongoDB itself writes for {"_id": 1, "s": "hi"}.
        let mongo = b"\x18\0\0\0\x10_id\0\x01\0\0\0\x02s\0\x03\0\0\0hi\0\0";
        assert_eq!(
            Builder::new().i32("_id", 1).str("s", "hi").finish(),
            mongo.to_vec()
        );
        assert!(elems(&mongo[..10]).is_err());
        assert!(elems(b"\x0c\0\0\0\x10a\0\x01\0\0").is_err());
    }
}
