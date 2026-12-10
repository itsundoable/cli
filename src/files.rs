//! Files layer: folders and files git ignores but the app needs, such as user uploads, local data
//! folders and generated keys. Saved as a state tree (see `tree`) of path → entry.
//!
//! A file's content is cut into chunks where the content says so (a gear rolling hash, about 1 MB
//! on average), and each chunk is an object in `.undoable/objects`. So a small change in a big file
//! stores only the chunks around it, and the same content is stored once however often it appears.
//! Files are read in a stream, never whole. A stat cache in `.undoable/files-cache.json` skips
//! reading files whose size, mtime, ctime and inode did not move since the last save.
//!
//! Symlinks are stored as symlinks and never followed. Going back writes each file to a temporary
//! name next to it and renames it in place, and removes files created since.

use crate::objects::Objects;
use crate::store::{self, Layer, Project, Savepoint};
use crate::tree::{self, get_bytes, get_varint, put_varint};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

// ---------------------------------------------------------------------------------------------
// Content defined chunking

const MIN_CHUNK: usize = 256 * 1024;
const AVG_CHUNK: usize = 1024 * 1024;
const MAX_CHUNK: usize = 4 * 1024 * 1024;
/// Harder to hit before the average size, easier after it, so sizes bunch around the average.
const MASK_S: u64 = !0 << 42;
const MASK_L: u64 = !0 << 46;

const GEAR: [u64; 256] = {
    let mut t = [0u64; 256];
    let mut s: u64 = 0x2545_f491_4f6c_dd1d;
    let mut i = 0;
    while i < 256 {
        s = s.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = s;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        t[i] = z ^ (z >> 31);
        i += 1;
    }
    t
};

/// Where the first chunk of `d` ends. `d` holds at least MAX_CHUNK bytes unless the file ends.
fn cut(d: &[u8]) -> usize {
    if d.len() <= MIN_CHUNK {
        return d.len();
    }
    let n = d.len().min(MAX_CHUNK);
    let avg = AVG_CHUNK.min(n);
    let mut h = 0u64;
    let mut i = MIN_CHUNK;
    while i < avg {
        h = (h << 1).wrapping_add(GEAR[d[i] as usize]);
        if h & MASK_S == 0 {
            return i + 1;
        }
        i += 1;
    }
    while i < n {
        h = (h << 1).wrapping_add(GEAR[d[i] as usize]);
        if h & MASK_L == 0 {
            return i + 1;
        }
        i += 1;
    }
    n
}

/// Calls `f` with each chunk of `r`, in order, holding at most MAX_CHUNK bytes. Returns the size.
fn chunks(mut r: impl Read, mut f: impl FnMut(&[u8]) -> Result<()>) -> Result<u64> {
    let mut buf = vec![0u8; MAX_CHUNK];
    let mut len = 0;
    let mut eof = false;
    let mut total = 0u64;
    loop {
        while !eof && len < MAX_CHUNK {
            match r.read(&mut buf[len..]) {
                Ok(0) => eof = true,
                Ok(n) => len += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.into()),
            }
        }
        if len == 0 {
            return Ok(total);
        }
        let c = cut(&buf[..len]);
        f(&buf[..c])?;
        total += c as u64;
        buf.copy_within(c..len, 0);
        len -= c;
    }
}

// ---------------------------------------------------------------------------------------------
// Entries

const FILE: u8 = 0;
const LINK: u8 = 1;
const DIR: u8 = 2;

#[derive(Debug, Clone, PartialEq)]
enum Entry {
    File {
        mode: u32,
        size: u64,
        chunks: Vec<String>,
    },
    Link {
        target: Vec<u8>,
    },
    Dir {
        mode: u32,
    },
}

fn encode(e: &Entry) -> Vec<u8> {
    let mut out = vec![];
    match e {
        Entry::File { mode, size, chunks } => {
            out.push(FILE);
            put_varint(&mut out, *mode as u64);
            put_varint(&mut out, *size);
            put_varint(&mut out, chunks.len() as u64);
            for c in chunks {
                out.extend_from_slice(&unhex(c));
            }
        }
        Entry::Link { target } => {
            out.push(LINK);
            put_varint(&mut out, target.len() as u64);
            out.extend_from_slice(target);
        }
        Entry::Dir { mode } => {
            out.push(DIR);
            put_varint(&mut out, *mode as u64);
        }
    }
    out
}

fn decode(mut d: &[u8]) -> Result<Entry> {
    let Some((&kind, rest)) = d.split_first() else {
        bail!("a stored file entry is damaged");
    };
    d = rest;
    Ok(match kind {
        FILE => {
            let mode = get_varint(&mut d)? as u32;
            let size = get_varint(&mut d)?;
            let n = get_varint(&mut d)? as usize;
            if d.len() != n * 32 {
                bail!("a stored file entry is damaged");
            }
            let chunks = d.chunks(32).map(crate::offsite::hex).collect();
            Entry::File { mode, size, chunks }
        }
        LINK => Entry::Link {
            target: get_bytes(&mut d)?.to_vec(),
        },
        DIR => Entry::Dir {
            mode: get_varint(&mut d)? as u32,
        },
        _ => bail!("a stored file entry is damaged"),
    })
}

fn unhex(h: &str) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = h
            .get(i * 2..i * 2 + 2)
            .and_then(|s| u8::from_str_radix(s, 16).ok())
            .unwrap_or(0);
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Paths

/// A configured path, cleaned up: relative, forward slashes, no `..`.
pub fn clean(rel: &str) -> Result<String> {
    let s = rel.trim().replace('\\', "/");
    let s = s.trim_start_matches("./").trim_end_matches('/');
    if s.is_empty()
        || s.starts_with('/')
        || s.contains(':')
        || s.split('/').any(|p| p == ".." || p == "." || p.is_empty())
    {
        bail!("files path \"{rel}\" must be a folder or file inside the project");
    }
    Ok(s.to_string())
}

fn under(key: &[u8], paths: &[String]) -> bool {
    paths.iter().any(|p| {
        let p = p.as_bytes();
        key == p || (key.len() > p.len() && key.starts_with(p) && key[p.len()] == b'/')
    })
}

fn safe_key(key: &[u8]) -> bool {
    !key.is_empty()
        && key[0] != b'/'
        && !key.contains(&b'\\')
        && !key.contains(&0)
        && key
            .split(|&b| b == b'/')
            .all(|p| !p.is_empty() && p != b"." && p != b"..")
}

#[cfg(unix)]
fn key_of(rel: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    rel.as_os_str().as_bytes().to_vec()
}

#[cfg(not(unix))]
fn key_of(rel: &Path) -> Vec<u8> {
    rel.to_string_lossy().replace('\\', "/").into_bytes()
}

#[cfg(unix)]
fn rel_of(key: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(std::ffi::OsStr::from_bytes(key))
}

#[cfg(not(unix))]
fn rel_of(key: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(key).into_owned())
}

/// True when no folder between the root and `rel` is a symlink, so writing there stays inside.
fn inside(root: &Path, rel: &Path) -> bool {
    let mut p = root.to_path_buf();
    let comps: Vec<Component> = rel.components().collect();
    for c in &comps[..comps.len().saturating_sub(1)] {
        match c {
            Component::Normal(n) => p.push(n),
            _ => return false,
        }
        match std::fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_symlink() => return false,
            _ => {}
        }
    }
    true
}

/// Paths other layers own: the database files and env files. Never saved here.
fn owned(project: &Project) -> HashSet<Vec<u8>> {
    let mut out: HashSet<Vec<u8>> = HashSet::new();
    out.insert(crate::config::DATA_DIR.as_bytes().to_vec());
    out.insert(crate::config::CONFIG_FILE.as_bytes().to_vec());
    out.insert(b".git".to_vec());
    for f in &project.config.env.files {
        out.insert(f.as_bytes().to_vec());
    }
    for db in &project.config.database {
        if let Some(p) = &db.path {
            for suffix in ["", "-wal", "-shm", "-journal"] {
                out.insert(format!("{p}{suffix}").into_bytes());
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Saving

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Cached {
    size: u64,
    mtime: i128,
    ctime: i128,
    ino: u64,
    chunks: Vec<String>,
}

fn cache_path(project: &Project) -> PathBuf {
    project.data_dir().join("files-cache.json")
}

fn stamp(m: &std::fs::Metadata) -> (i128, i128, u64) {
    let mtime = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (
            mtime,
            m.ctime() as i128 * 1_000_000_000 + m.ctime_nsec() as i128,
            m.ino(),
        )
    }
    #[cfg(not(unix))]
    (mtime, 0, 0)
}

fn mode_of(m: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        m.permissions().mode() & 0o7777
    }
    #[cfg(not(unix))]
    {
        if m.permissions().readonly() {
            0o444
        } else {
            0o644
        }
    }
}

#[cfg(unix)]
fn link_target(path: &Path) -> Result<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt;
    Ok(std::fs::read_link(path)?.as_os_str().as_bytes().to_vec())
}

#[cfg(not(unix))]
fn link_target(path: &Path) -> Result<Vec<u8>> {
    Ok(std::fs::read_link(path)?
        .to_string_lossy()
        .replace('\\', "/")
        .into_bytes())
}

struct Walk<'a> {
    root: &'a Path,
    objs: &'a Objects,
    owned: HashSet<Vec<u8>>,
    old: HashMap<String, Cached>,
    new: HashMap<String, Cached>,
    /// Files changed less than this long ago are read again next time (their mtime may move again
    /// within the clock's resolution).
    fresh: i128,
    entries: Vec<(Vec<u8>, Vec<u8>)>,
    files: u64,
    bytes: u64,
}

impl Walk<'_> {
    fn visit(&mut self, rel: &Path) -> Result<()> {
        let key = key_of(rel);
        if self.owned.contains(&key) {
            return Ok(());
        }
        let path = self.root.join(rel);
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            return Ok(());
        };
        let ft = meta.file_type();
        let entry = if ft.is_symlink() {
            Entry::Link {
                target: link_target(&path)?,
            }
        } else if ft.is_dir() {
            let mut names: Vec<_> = std::fs::read_dir(&path)
                .with_context(|| format!("could not read {}", rel.display()))?
                .filter_map(|e| e.ok().map(|e| e.file_name()))
                .collect();
            names.sort();
            for n in names {
                self.visit(&rel.join(n))?;
            }
            Entry::Dir {
                mode: mode_of(&meta),
            }
        } else if ft.is_file() {
            self.file(rel, &path, &meta)?
        } else {
            // Sockets, pipes and devices are not data.
            return Ok(());
        };
        self.entries.push((key, encode(&entry)));
        Ok(())
    }

    fn file(&mut self, rel: &Path, path: &Path, meta: &std::fs::Metadata) -> Result<Entry> {
        let (mtime, ctime, ino) = stamp(meta);
        let name = rel.to_str().map(str::to_string);
        let hit = name.as_ref().and_then(|n| self.old.get(n)).filter(|c| {
            c.size == meta.len()
                && c.mtime == mtime
                && c.ctime == ctime
                && c.ino == ino
                && c.chunks.iter().all(|h| self.objs.has(h))
        });
        let (size, list) = match hit {
            Some(c) => (c.size, c.chunks.clone()),
            None => {
                let f = std::fs::File::open(path)
                    .with_context(|| format!("could not read {}", rel.display()))?;
                let mut list = vec![];
                let size = chunks(f, |c| {
                    list.push(self.objs.put(c)?);
                    Ok(())
                })
                .with_context(|| format!("could not read {}", rel.display()))?;
                (size, list)
            }
        };
        if let Some(n) = name
            && size == meta.len()
            && mtime < self.fresh
            && ctime < self.fresh
        {
            self.new.insert(
                n,
                Cached {
                    size,
                    mtime,
                    ctime,
                    ino,
                    chunks: list.clone(),
                },
            );
        }
        self.files += 1;
        self.bytes += size;
        Ok(Entry::File {
            mode: mode_of(meta),
            size,
            chunks: list,
        })
    }
}

pub struct Snapshot {
    pub root: String,
    pub files: u64,
    pub bytes: u64,
}

/// Reads the configured paths as they are now into a state tree.
pub fn capture(project: &Project, objs: &Objects, paths: &[String]) -> Result<Snapshot> {
    let old: HashMap<String, Cached> = std::fs::read(cache_path(project))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0);
    let mut w = Walk {
        root: &project.root,
        objs,
        owned: owned(project),
        old,
        new: HashMap::new(),
        fresh: now - 2_000_000_000,
        entries: vec![],
        files: 0,
        bytes: 0,
    };
    for p in paths {
        w.visit(Path::new(&clean(p)?))?;
    }
    let (root, _) = tree::build(objs, std::mem::take(&mut w.entries))?;
    // Keep entries of paths not walked this time (another config may come back to them).
    let mut cache = w.old;
    let walked: Vec<String> = paths.iter().filter_map(|p| clean(p).ok()).collect();
    cache.retain(|k, _| !under(k.as_bytes(), &walked));
    cache.extend(w.new);
    let tmp = cache_path(project).with_extension("tmp");
    if std::fs::write(&tmp, serde_json::to_vec(&cache)?).is_ok() {
        let _ = std::fs::rename(&tmp, cache_path(project));
    }
    Ok(Snapshot {
        root,
        files: w.files,
        bytes: w.bytes,
    })
}

/// A whole folder on its own (a custom source's export), without the stat cache.
pub fn capture_dir(objs: &Objects, dir: &Path) -> Result<Snapshot> {
    let mut w = Walk {
        root: dir,
        objs,
        owned: HashSet::new(),
        old: HashMap::new(),
        new: HashMap::new(),
        fresh: 0,
        entries: vec![],
        files: 0,
        bytes: 0,
    };
    let mut names: Vec<_> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.file_name()))
        .collect();
    names.sort();
    for n in names {
        w.visit(Path::new(&n))?;
    }
    let (root, _) = tree::build(objs, std::mem::take(&mut w.entries))?;
    Ok(Snapshot {
        root,
        files: w.files,
        bytes: w.bytes,
    })
}

/// Writes a stored folder out into `dir`, which should be empty.
pub fn materialize(objs: &Objects, root: &str, dir: &Path) -> Result<()> {
    tree::for_each(objs, root, &mut |k, v| {
        if !safe_key(k) {
            bail!("a stored path leads outside the folder");
        }
        let dest = dir.join(rel_of(k));
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        write_entry(objs, &dest, &decode(v)?, None)
    })
}

pub fn save(project: &Project) -> Result<Layer> {
    let objs = Objects::open(project)?;
    let paths: Vec<String> = project
        .config
        .files
        .paths
        .iter()
        .map(|p| clean(p))
        .collect::<Result<_>>()?;
    let snap = capture(project, &objs, &paths)?;
    Ok(Layer::Files {
        paths,
        root: snap.root,
        files: snap.files,
        bytes: snap.bytes,
    })
}

// ---------------------------------------------------------------------------------------------
// Going back

fn tmp_name(dest: &Path) -> PathBuf {
    let mut r = [0u8; 6];
    let _ = getrandom::getrandom(&mut r);
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    dest.with_file_name(format!(".{name}.undo-{}", crate::offsite::hex(&r)))
}

fn remove_any(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_dir() => std::fs::remove_dir_all(path)?,
        Ok(_) => std::fs::remove_file(path)?,
        Err(_) => {}
    }
    Ok(())
}

fn write_entry(objs: &Objects, dest: &Path, entry: &Entry, now: Option<&Entry>) -> Result<()> {
    match entry {
        Entry::Dir { mode } => {
            match std::fs::symlink_metadata(dest) {
                Ok(m) if m.file_type().is_dir() => {}
                Ok(_) => {
                    remove_any(dest)?;
                    std::fs::create_dir(dest)?;
                }
                Err(_) => std::fs::create_dir_all(dest)?,
            }
            store::set_mode(dest, *mode)?;
        }
        Entry::File { mode, chunks, .. } => {
            // Same content, only the mode moved.
            if let Some(Entry::File { chunks: c, .. }) = now
                && c == chunks
                && std::fs::symlink_metadata(dest).is_ok_and(|m| m.is_file())
            {
                return store::set_mode(dest, *mode);
            }
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let tmp = tmp_name(dest);
            let result = (|| -> Result<()> {
                let mut f = std::fs::File::create(&tmp)?;
                for h in chunks {
                    f.write_all(&objs.get(h)?)?;
                }
                f.sync_all()?;
                drop(f);
                store::set_mode(&tmp, *mode)?;
                if std::fs::symlink_metadata(dest).is_ok_and(|m| m.is_dir()) {
                    std::fs::remove_dir_all(dest)?;
                }
                std::fs::rename(&tmp, dest)?;
                Ok(())
            })();
            if result.is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
            result?;
        }
        Entry::Link { target } => {
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let tmp = tmp_name(dest);
            symlink(target, &tmp)?;
            if std::fs::symlink_metadata(dest).is_ok_and(|m| m.is_dir()) {
                std::fs::remove_dir_all(dest)?;
            }
            if let Err(e) = std::fs::rename(&tmp, dest) {
                let _ = std::fs::remove_file(&tmp);
                return Err(e.into());
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn symlink(target: &[u8], at: &Path) -> Result<()> {
    std::os::unix::fs::symlink(rel_of(target), at)?;
    Ok(())
}

#[cfg(windows)]
fn symlink(target: &[u8], at: &Path) -> Result<()> {
    let t = rel_of(target);
    let dir = at.parent().map(|p| p.join(&t).is_dir()).unwrap_or(false);
    if dir {
        std::os::windows::fs::symlink_dir(t, at)?;
    } else {
        std::os::windows::fs::symlink_file(t, at)?;
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn symlink(_: &[u8], _: &Path) -> Result<()> {
    bail!("symlinks are not supported here")
}

pub struct Restore {
    pub back: usize,
    pub removed: usize,
    pub notes: Vec<String>,
}

/// Makes the files under `paths` match the tree `target`. `current` is the tree of the same files
/// as they are now (saved in the safety savepoint just before). Only paths covered by both are
/// touched, so nothing is changed that the safety savepoint does not hold.
fn restore(
    project: &Project,
    objs: &Objects,
    (target, target_paths): (&str, &[String]),
    (current, current_paths): (&str, &[String]),
) -> Result<Restore> {
    let mut changes = tree::diff(objs, target, current)?;
    changes.retain(|c| under(&c.key, target_paths) && under(&c.key, current_paths));
    let mut r = Restore {
        back: 0,
        removed: 0,
        notes: vec![],
    };
    let mut unsafe_paths = 0;
    // Removals first, children before their folder.
    for c in changes.iter().rev().filter(|c| c.a.is_none()) {
        let rel = rel_of(&c.key);
        if !safe_key(&c.key) || !inside(&project.root, &rel) {
            unsafe_paths += 1;
            continue;
        }
        let path = project.root.join(&rel);
        let gone = match decode(c.b.as_deref().unwrap_or_default())? {
            Entry::Dir { .. } => std::fs::remove_dir(&path).is_ok(),
            _ => std::fs::remove_file(&path).is_ok(),
        };
        if gone {
            r.removed += 1;
        }
    }
    // Then everything that changed or went away, folders before what is in them.
    for c in changes.iter().filter(|c| c.a.is_some()) {
        let rel = rel_of(&c.key);
        if !safe_key(&c.key) || !inside(&project.root, &rel) {
            unsafe_paths += 1;
            continue;
        }
        let entry = decode(c.a.as_deref().unwrap_or_default())?;
        let now = c.b.as_deref().map(decode).transpose()?;
        write_entry(objs, &project.root.join(&rel), &entry, now.as_ref())
            .with_context(|| format!("putting {} back", rel.display()))?;
        if !matches!(entry, Entry::Dir { .. }) {
            r.back += 1;
        }
    }
    if unsafe_paths > 0 {
        r.notes.push(format!(
            "files: {unsafe_paths} paths were skipped because they lead outside the project"
        ));
    }
    Ok(r)
}

/// `undo to` for the files layer. Returns the line to print and any notes.
pub fn go_to(
    project: &Project,
    layer: &Layer,
    safety: &Savepoint,
) -> Result<(String, Vec<String>)> {
    let Layer::Files { paths, root, .. } = layer else {
        bail!("not a files layer");
    };
    let Some((cur_root, cur_paths)) = safety.layers.iter().find_map(|l| match l {
        Layer::Files { paths, root, .. } => Some((root, paths)),
        _ => None,
    }) else {
        return Ok((
            "left as is".into(),
            vec!["files is no longer in undoable.toml, so they were left as is".into()],
        ));
    };
    let objs = Objects::open(project)?;
    let r = restore(project, &objs, (root, paths), (cur_root, cur_paths))?;
    let mut msg = if r.back == 0 && r.removed == 0 {
        "no changes".to_string()
    } else {
        format!(
            "{} {} back",
            r.back,
            if r.back == 1 { "file" } else { "files" }
        )
    };
    if r.removed > 0 {
        msg += &format!(", {} new removed", r.removed);
    }
    Ok((msg, r.notes))
}

// ---------------------------------------------------------------------------------------------
// Diff, verify, offsite

/// Changes from the savepoint to now, as (status letter, path). A = added since, D = deleted
/// since, M = changed. Folders are left out.
pub fn diff(project: &Project, layer: &Layer) -> Result<Vec<(char, String)>> {
    let Layer::Files { paths, root, .. } = layer else {
        return Ok(vec![]);
    };
    let objs = Objects::open(project)?;
    let now = capture(project, &objs, paths)?;
    let mut out = vec![];
    for c in tree::diff(&objs, root, &now.root)? {
        let is_dir = |v: &Option<Vec<u8>>| {
            v.as_deref()
                .map(|v| matches!(decode(v), Ok(Entry::Dir { .. })))
                .unwrap_or(true)
        };
        if is_dir(&c.a) && is_dir(&c.b) {
            continue;
        }
        let tag = match (&c.a, &c.b) {
            (None, _) => 'A',
            (_, None) => 'D',
            _ => 'M',
        };
        out.push((tag, String::from_utf8_lossy(&c.key).into_owned()));
    }
    Ok(out)
}

/// Every object the tree needs: its nodes and every chunk.
pub fn objects_of(objs: &Objects, root: &str) -> Result<Vec<String>> {
    let mut out = vec![];
    tree::nodes(objs, root, &mut out)?;
    let mut seen: HashSet<String> = out.iter().cloned().collect();
    tree::for_each(objs, root, &mut |_, v| {
        if let Entry::File { chunks, .. } = decode(v)? {
            for h in chunks {
                if seen.insert(h.clone()) {
                    out.push(h);
                }
            }
        }
        Ok(())
    })?;
    Ok(out)
}

/// Reads every chunk back, checks it matches its hash, and that the sizes add up.
pub fn verify(project: &Project, layer: &Layer) -> Result<String> {
    let Layer::Files {
        root, files, bytes, ..
    } = layer
    else {
        bail!("not a files layer");
    };
    verify_tree(&Objects::open(project)?, root, *files, *bytes)
}

pub fn verify_tree(objs: &Objects, root: &str, files: u64, bytes: u64) -> Result<String> {
    let (mut n, mut total) = (0u64, 0u64);
    let mut checked: HashMap<String, u64> = HashMap::new();
    tree::for_each(objs, root, &mut |k, v| {
        if let Entry::File { size, chunks, .. } = decode(v)? {
            let mut got = 0u64;
            for h in &chunks {
                got += match checked.get(h) {
                    Some(len) => *len,
                    None => {
                        let len = objs.get(h)?.len() as u64;
                        checked.insert(h.clone(), len);
                        len
                    }
                };
            }
            if got != size {
                bail!(
                    "{} is {got} bytes, expected {size}",
                    String::from_utf8_lossy(k)
                );
            }
            n += 1;
            total += size;
        }
        Ok(())
    })?;
    if n != files || total != bytes {
        bail!("{n} files, expected {files}");
    }
    Ok(format!(
        "{n} files, {}, every chunk intact",
        size_text(total)
    ))
}

pub fn size_text(b: u64) -> String {
    match b {
        b if b >= 1 << 30 => format!("{:.1} GB", b as f64 / (1u64 << 30) as f64),
        b if b >= 1 << 20 => format!("{:.1} MB", b as f64 / (1u64 << 20) as f64),
        b if b >= 1 << 10 => format!("{} KB", b >> 10),
        b => format!("{b} bytes"),
    }
}

// ---------------------------------------------------------------------------------------------
// `undo init`: data folders git ignores

/// Common places apps keep data that is not code.
const CANDIDATES: &[&str] = &[
    "public/uploads",
    "uploads",
    "storage/app",
    "media",
    "data",
    ".data",
    "db",
    "files",
    "keys",
    "certs",
    "volumes",
    "docker-data",
    ".docker-data",
    "supabase/volumes",
    "firebase-data",
    "emulator-data",
    ".firebase-emulator",
    ".wrangler/state",
    "db.json",
    "data.json",
    "database.json",
];

/// Build output, dependencies and caches. Never picked on their own.
const NOT_DATA: &[&str] = &[
    "node_modules",
    ".next",
    "dist",
    "build",
    "target",
    ".venv",
    "venv",
    "vendor",
    "__pycache__",
    ".cache",
    "coverage",
    ".turbo",
    ".svelte-kit",
    ".nuxt",
    ".output",
    ".git",
    crate::config::DATA_DIR,
];

pub const AUTO_LIMIT: u64 = 2 << 30;

/// Folders bound into containers in a compose file, like `- ./uploads:/app/uploads`.
fn compose_mounts(root: &Path) -> Vec<String> {
    let re = regex_lite::Regex::new(r#"^\s*-\s*["']?\./([^:"'\s]+):/"#).expect("a valid regex");
    let mut out = vec![];
    for f in [
        "docker-compose.yml",
        "docker-compose.yaml",
        "compose.yml",
        "compose.yaml",
    ] {
        if let Ok(text) = std::fs::read_to_string(root.join(f)) {
            for line in text.lines() {
                if let Some(c) = re.captures(line) {
                    out.push(c[1].to_string());
                }
            }
        }
    }
    out
}

fn ignored(root: &Path, rel: &str) -> bool {
    std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["check-ignore", "-q", "--", rel])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Size and file count, stopping once past `limit`. Skips what other layers own.
fn measure(root: &Path, rel: &Path, owned: &[String], limit: u64, acc: &mut (u64, u64, bool)) {
    let key = rel.to_string_lossy().replace('\\', "/");
    if owned.iter().any(|o| o == &key) {
        acc.2 = true;
        return;
    }
    let Ok(meta) = std::fs::symlink_metadata(root.join(rel)) else {
        return;
    };
    if meta.is_dir() {
        for e in std::fs::read_dir(root.join(rel))
            .into_iter()
            .flatten()
            .flatten()
        {
            if acc.0 > limit {
                return;
            }
            measure(root, &rel.join(e.file_name()), owned, limit, acc);
        }
    } else if meta.is_file() {
        acc.0 += meta.len();
        acc.1 += 1;
    }
}

pub struct Found {
    pub paths: Vec<String>,
    /// Paths left out because they are over AUTO_LIMIT.
    pub skipped: Vec<String>,
}

/// Data folders and files that exist and git ignores (any, when there is no git).
/// `owned` are paths other layers already save, such as the SQLite databases.
pub fn detect(root: &Path, git: bool, owned: &[String]) -> Found {
    let mut cands: Vec<String> = CANDIDATES.iter().map(|s| s.to_string()).collect();
    cands.extend(compose_mounts(root));
    let mut found = Found {
        paths: vec![],
        skipped: vec![],
    };
    for c in cands {
        let Ok(c) = clean(&c) else { continue };
        if c.split('/').any(|p| NOT_DATA.contains(&p))
            || found
                .paths
                .iter()
                .any(|p| under(c.as_bytes(), std::slice::from_ref(p)))
            || owned.contains(&c)
        {
            continue;
        }
        let path = root.join(&c);
        if std::fs::symlink_metadata(&path).is_err() || (git && !ignored(root, &c)) {
            continue;
        }
        let mut acc = (0, 0, false);
        measure(root, Path::new(&c), owned, AUTO_LIMIT, &mut acc);
        let (bytes, files, had_owned) = acc;
        if files == 0 && had_owned {
            continue;
        }
        if bytes > AUTO_LIMIT {
            found.skipped.push(c);
            continue;
        }
        // A folder picked earlier may sit inside this one.
        found
            .paths
            .retain(|p| !under(p.as_bytes(), std::slice::from_ref(&c)));
        found.paths.push(c);
    }
    found.paths.sort();
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(n: usize, seed: u64) -> Vec<u8> {
        let mut x = seed;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    /// Blake3 is slow in debug builds. Any hash does to compare chunks.
    fn quick(c: &[u8]) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        c.hash(&mut h);
        h.finish()
    }

    #[test]
    fn the_stat_cache_is_not_fooled_by_a_reset_mtime() {
        let tmp = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.code.enabled = false;
        config.files.paths = vec!["up".into()];
        let project = Project {
            root: tmp.path().to_path_buf(),
            config,
        };
        let objs = Objects::open(&project).unwrap();
        let f = tmp.path().join("up/a.txt");
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(&f, "one").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&f)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let paths = project.config.files.paths.clone();
        let a = capture(&project, &objs, &paths).unwrap();
        assert_eq!((a.files, a.bytes), (1, 3));
        assert_eq!(capture(&project, &objs, &paths).unwrap().root, a.root);
        // Same size, mtime put back: only ctime tells.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&f, "two").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&f)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let b = capture(&project, &objs, &paths).unwrap();
        assert_ne!(b.root, a.root);
        assert!(objects_of(&objs, &b.root).unwrap().len() >= 2);
    }

    fn hashes(d: &[u8]) -> Vec<u64> {
        let mut out = vec![];
        chunks(d, |c| {
            assert!(c.len() <= MAX_CHUNK);
            out.push(quick(c));
            Ok(())
        })
        .unwrap();
        out
    }

    #[test]
    fn one_byte_inserted_changes_one_or_two_chunks() {
        let a = noise(5 * 1024 * 1024, 42);
        let mut b = a.clone();
        b.insert(a.len() / 2, 7);
        let (ha, hb) = (hashes(&a), hashes(&b));
        assert!(ha.len() >= 2, "{} chunks", ha.len());
        let new = hb.iter().filter(|h| !ha.contains(h)).count();
        assert!(
            (1..=2).contains(&new),
            "{new} of {} chunks changed",
            hb.len()
        );
    }

    #[test]
    fn chunks_do_not_depend_on_read_sizes() {
        struct Trickle<'a>(&'a [u8]);
        impl Read for Trickle<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = buf.len().min(self.0.len()).min(1000);
                buf[..n].copy_from_slice(&self.0[..n]);
                self.0 = &self.0[n..];
                Ok(n)
            }
        }
        let a = noise(3 * 1024 * 1024 + 17, 9);
        let mut slow = vec![];
        let size = chunks(Trickle(&a), |c| {
            slow.push(quick(c));
            Ok(())
        })
        .unwrap();
        assert_eq!(size, a.len() as u64);
        assert_eq!(slow, hashes(&a));
        assert!(hashes(&[]).is_empty());
        assert_eq!(hashes(b"tiny").len(), 1);
    }

    #[test]
    fn entries_round_trip_and_paths_stay_inside() {
        for e in [
            Entry::File {
                mode: 0o644,
                size: 3,
                chunks: vec![crate::objects::hash(b"abc")],
            },
            Entry::Link {
                target: b"../x".to_vec(),
            },
            Entry::Dir { mode: 0o755 },
        ] {
            assert_eq!(decode(&encode(&e)).unwrap(), e);
        }
        assert_eq!(clean("./uploads/").unwrap(), "uploads");
        assert!(clean("../etc").is_err() && clean("/etc").is_err() && clean("a/../b").is_err());
        assert!(!safe_key(b"a/../b") && !safe_key(b"/a") && safe_key(b"a/b"));
        assert!(under(b"uploads/x", &["uploads".into()]));
        assert!(!under(b"uploads2/x", &["uploads".into()]));
    }
}
