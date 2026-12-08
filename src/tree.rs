//! The state tree: a sorted map of key → value stored as a content defined Merkle tree.
//!
//! Where a node ends is decided by the content (a hash of the key, or of the child), never by
//! position. So two maps that differ in a few keys share every other node: a new savepoint of a
//! big table only stores the nodes around the rows that changed, and comparing two savepoints
//! skips every subtree whose hash is the same on both sides.

use crate::objects::Objects;
use anyhow::{Result, bail};
use std::collections::HashSet;

const LEAF_MASK: u64 = 63; // about 64 entries per leaf
const NODE_MASK: u8 = 31; // about 32 children per node
const MAX_NODE: usize = 64 * 1024;

fn key_hash(key: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in key {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^ (h >> 33)
}

pub fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

pub fn get_varint(data: &mut &[u8]) -> Result<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let Some((&b, rest)) = data.split_first() else {
            bail!("a stored node is damaged");
        };
        *data = rest;
        v |= ((b & 0x7f) as u64) << shift;
        if b < 0x80 {
            return Ok(v);
        }
    }
    bail!("a stored node is damaged")
}

pub fn get_bytes<'a>(data: &mut &'a [u8]) -> Result<&'a [u8]> {
    let n = get_varint(data)? as usize;
    if data.len() < n {
        bail!("a stored node is damaged");
    }
    let (a, b) = data.split_at(n);
    *data = b;
    Ok(a)
}

fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    put_varint(out, b.len() as u64);
    out.extend_from_slice(b);
}

enum Node {
    Leaf(Vec<(Vec<u8>, Vec<u8>)>),
    Inner(u8, Vec<(String, u64)>),
}

fn load(objs: &Objects, h: &str) -> Result<Node> {
    let bytes = objs.get(h)?;
    let mut d = &bytes[..];
    let Some((&level, rest)) = d.split_first() else {
        bail!("a stored node is damaged");
    };
    d = rest;
    let n = get_varint(&mut d)? as usize;
    if level == 0 {
        let mut items = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            let k = get_bytes(&mut d)?.to_vec();
            let v = get_bytes(&mut d)?.to_vec();
            items.push((k, v));
        }
        Ok(Node::Leaf(items))
    } else {
        let mut items = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            if d.len() < 32 {
                bail!("a stored node is damaged");
            }
            let (h, rest) = d.split_at(32);
            d = rest;
            let count = get_varint(&mut d)?;
            items.push((crate::offsite::hex(h), count));
        }
        Ok(Node::Inner(level, items))
    }
}

struct Level {
    buf: Vec<u8>,
    n: u64,
    count: u64,
    emitted: u64,
}

/// Builds a tree from entries pushed in sorted key order.
pub struct Builder<'a> {
    objs: &'a Objects,
    levels: Vec<Level>,
    total: u64,
    last: Option<Vec<u8>>,
}

impl<'a> Builder<'a> {
    pub fn new(objs: &'a Objects) -> Self {
        Self {
            objs,
            levels: vec![],
            total: 0,
            last: None,
        }
    }

    fn level(&mut self, l: usize) -> &mut Level {
        while self.levels.len() <= l {
            self.levels.push(Level {
                buf: vec![],
                n: 0,
                count: 0,
                emitted: 0,
            });
        }
        &mut self.levels[l]
    }

    pub fn push(&mut self, key: &[u8], val: &[u8]) -> Result<()> {
        if let Some(last) = &self.last
            && last.as_slice() >= key
        {
            bail!("tree keys must be unique and sorted");
        }
        self.last = Some(key.to_vec());
        self.total += 1;
        let lv = self.level(0);
        put_bytes(&mut lv.buf, key);
        put_bytes(&mut lv.buf, val);
        lv.n += 1;
        lv.count += 1;
        if key_hash(key) & LEAF_MASK == 0 || lv.buf.len() >= MAX_NODE {
            self.flush(0)?;
        }
        Ok(())
    }

    fn flush(&mut self, l: usize) -> Result<()> {
        let lv = &mut self.levels[l];
        let mut node = vec![l as u8];
        put_varint(&mut node, lv.n);
        node.append(&mut lv.buf);
        let count = lv.count;
        lv.n = 0;
        lv.count = 0;
        lv.emitted += 1;
        let h = self.objs.put(&node)?;
        self.add_child(l + 1, &h, count)
    }

    fn add_child(&mut self, l: usize, h: &str, count: u64) -> Result<()> {
        let raw = unhex32(h)?;
        let lv = self.level(l);
        lv.buf.extend_from_slice(&raw);
        put_varint(&mut lv.buf, count);
        lv.n += 1;
        lv.count += count;
        if raw[0] & NODE_MASK == 0 || lv.buf.len() >= MAX_NODE {
            self.flush(l)?;
        }
        Ok(())
    }

    /// Writes the remaining nodes. Returns the root hash and the number of entries.
    pub fn finish(mut self) -> Result<(String, u64)> {
        if self.total == 0 {
            return Ok((self.objs.put(&[0, 0])?, 0));
        }
        let mut l = 0;
        loop {
            let top = l + 1 >= self.levels.len();
            let lv = &self.levels[l];
            if l > 0 && top && lv.n == 1 && lv.emitted == 0 {
                let raw = &lv.buf[..32];
                return Ok((crate::offsite::hex(raw), self.total));
            }
            if lv.n > 0 {
                self.flush(l)?;
            }
            l += 1;
            if l >= self.levels.len() {
                bail!("could not finish the tree");
            }
        }
    }
}

fn unhex32(h: &str) -> Result<[u8; 32]> {
    let mut out = [0u8; 32];
    if h.len() != 64 {
        bail!("bad hash");
    }
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&h[i * 2..i * 2 + 2], 16)?;
    }
    Ok(out)
}

/// Builds a tree from entries in any order.
pub fn build(objs: &Objects, mut entries: Vec<(Vec<u8>, Vec<u8>)>) -> Result<(String, u64)> {
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries.dedup_by(|a, b| a.0 == b.0);
    let mut b = Builder::new(objs);
    for (k, v) in &entries {
        b.push(k, v)?;
    }
    b.finish()
}

/// Called with each key and value.
pub type Visit<'a> = dyn FnMut(&[u8], &[u8]) -> Result<()> + 'a;

/// Every entry in key order.
pub fn for_each(objs: &Objects, root: &str, f: &mut Visit) -> Result<()> {
    match load(objs, root)? {
        Node::Leaf(items) => {
            for (k, v) in &items {
                f(k, v)?;
            }
        }
        Node::Inner(_, children) => {
            for (h, _) in &children {
                for_each(objs, h, f)?;
            }
        }
    }
    Ok(())
}

/// Every object the tree is made of, for copying it somewhere else or checking it is whole.
pub fn nodes(objs: &Objects, root: &str, out: &mut Vec<String>) -> Result<()> {
    out.push(root.to_string());
    if let Node::Inner(_, children) = load(objs, root)? {
        for (h, _) in &children {
            nodes(objs, h, out)?;
        }
    }
    Ok(())
}

#[derive(Debug, PartialEq)]
pub struct Change {
    pub key: Vec<u8>,
    /// Value in the first tree, None if the key is only in the second.
    pub a: Option<Vec<u8>>,
    /// Value in the second tree, None if the key is only in the first.
    pub b: Option<Vec<u8>>,
}

enum Front {
    Sub(String, u8),
    Entry(Vec<u8>, Vec<u8>),
}

fn level_of(objs: &Objects, h: &str) -> Result<u8> {
    Ok(match load(objs, h)? {
        Node::Leaf(_) => 0,
        Node::Inner(l, _) => l,
    })
}

fn expand(objs: &Objects, front: Vec<Front>, level: u8) -> Result<Vec<Front>> {
    let mut out = Vec::with_capacity(front.len());
    for f in front {
        match f {
            Front::Sub(h, l) if l == level => match load(objs, &h)? {
                Node::Leaf(items) => out.extend(items.into_iter().map(|(k, v)| Front::Entry(k, v))),
                Node::Inner(l, children) => {
                    out.extend(children.into_iter().map(|(h, _)| Front::Sub(h, l - 1)))
                }
            },
            other => out.push(other),
        }
    }
    Ok(out)
}

/// Keys whose value differs between two trees. Subtrees with the same hash are never opened, so
/// the work follows the size of the change, not the size of the data.
pub fn diff(objs: &Objects, a: &str, b: &str) -> Result<Vec<Change>> {
    if a == b {
        return Ok(vec![]);
    }
    let mut fa = vec![Front::Sub(a.to_string(), level_of(objs, a)?)];
    let mut fb = vec![Front::Sub(b.to_string(), level_of(objs, b)?)];
    loop {
        let ha: HashSet<String> = fa
            .iter()
            .filter_map(|f| match f {
                Front::Sub(h, _) => Some(h.clone()),
                _ => None,
            })
            .collect();
        let common: HashSet<String> = fb
            .iter()
            .filter_map(|f| match f {
                Front::Sub(h, _) if ha.contains(h) => Some(h.clone()),
                _ => None,
            })
            .collect();
        let keep = |f: &Front| !matches!(f, Front::Sub(h, _) if common.contains(h));
        fa.retain(keep);
        fb.retain(keep);
        let top = fa
            .iter()
            .chain(fb.iter())
            .filter_map(|f| match f {
                Front::Sub(_, l) => Some(*l),
                _ => None,
            })
            .max();
        let Some(level) = top else { break };
        fa = expand(objs, fa, level)?;
        fb = expand(objs, fb, level)?;
    }
    let entries = |f: Vec<Front>| {
        let mut v: Vec<(Vec<u8>, Vec<u8>)> = f
            .into_iter()
            .filter_map(|f| match f {
                Front::Entry(k, v) => Some((k, v)),
                _ => None,
            })
            .collect();
        v.sort_by(|x, y| x.0.cmp(&y.0));
        v
    };
    let (ea, eb) = (entries(fa), entries(fb));
    let (mut i, mut j) = (0, 0);
    let mut out = vec![];
    while i < ea.len() || j < eb.len() {
        let ord = match (ea.get(i), eb.get(j)) {
            (Some(x), Some(y)) => x.0.cmp(&y.0),
            (Some(_), None) => std::cmp::Ordering::Less,
            _ => std::cmp::Ordering::Greater,
        };
        match ord {
            std::cmp::Ordering::Less => {
                out.push(Change {
                    key: ea[i].0.clone(),
                    a: Some(ea[i].1.clone()),
                    b: None,
                });
                i += 1;
            }
            std::cmp::Ordering::Greater => {
                out.push(Change {
                    key: eb[j].0.clone(),
                    a: None,
                    b: Some(eb[j].1.clone()),
                });
                j += 1;
            }
            std::cmp::Ordering::Equal => {
                if ea[i].1 != eb[j].1 {
                    out.push(Change {
                        key: ea[i].0.clone(),
                        a: Some(ea[i].1.clone()),
                        b: Some(eb[j].1.clone()),
                    });
                }
                i += 1;
                j += 1;
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn objs() -> (tempfile::TempDir, Objects) {
        let dir = tempfile::tempdir().unwrap();
        let o = Objects::at(dir.path().join("objects")).unwrap();
        (dir, o)
    }

    fn rows(n: u32, tweak: impl Fn(u32) -> Option<String>) -> Vec<(Vec<u8>, Vec<u8>)> {
        (0..n)
            .filter_map(|i| tweak(i).map(|v| (format!("k{i:08}").into_bytes(), v.into_bytes())))
            .collect()
    }

    #[test]
    fn same_content_same_root_and_small_diff() {
        let (_d, o) = objs();
        let a = rows(20_000, |i| Some(format!("row {i}")));
        let (ra, na) = build(&o, a.clone()).unwrap();
        assert_eq!(na, 20_000);
        assert_eq!(build(&o, a.clone()).unwrap().0, ra);

        let mut seen = 0;
        for_each(&o, &ra, &mut |_, _| {
            seen += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, 20_000);

        // Change one row, delete one, add one.
        let b = rows(20_001, |i| match i {
            7 => None,
            500 => Some("changed".into()),
            _ => Some(format!("row {i}")),
        });
        let (rb, _) = build(&o, b).unwrap();
        let d = diff(&o, &ra, &rb).unwrap();
        assert_eq!(d.len(), 3);
        assert_eq!(d[0].key, b"k00000007");
        assert!(d[0].b.is_none());
        assert_eq!(d[1].b.as_deref(), Some(&b"changed"[..]));
        assert!(d[2].a.is_none());

        // Most nodes are shared between the two trees.
        let (mut x, mut y) = (vec![], vec![]);
        nodes(&o, &ra, &mut x).unwrap();
        nodes(&o, &rb, &mut y).unwrap();
        let shared = y.iter().filter(|h| x.contains(h)).count();
        assert!(shared * 10 > y.len() * 8, "{shared} of {}", y.len());
    }

    #[test]
    fn empty_and_tiny_trees() {
        let (_d, o) = objs();
        let (e, n) = build(&o, vec![]).unwrap();
        assert_eq!(n, 0);
        let (one, _) = build(&o, vec![(b"a".to_vec(), b"1".to_vec())]).unwrap();
        let d = diff(&o, &e, &one).unwrap();
        assert_eq!(d.len(), 1);
        assert!(d[0].a.is_none());
    }
}
