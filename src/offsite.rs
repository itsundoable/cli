//! Offsite copies of savepoints, so a savepoint survives the machine (or the agent) that made it.
//!
//! Each savepoint is packed, compressed, encrypted on this machine with a key that never leaves
//! it, and uploaded. Only encrypted data leaves the machine.

use crate::cloud::{self, Credentials};
use crate::store::{self, Layer, Project};
use crate::ui;
use anyhow::{Context, Result, bail};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use serde::Deserialize;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// v1: encrypted pack. v2: compressed, then encrypted, with the version bound to the ciphertext.
const MAGIC_V1: &[u8] = b"UNDOENC1";
const MAGIC: &[u8] = b"UNDOENC2";
/// A backup never unpacks to more than this, whatever its header claims.
const MAX_PLAIN: u64 = 4 << 30;
const BUNDLE: &str = "_code.bundle";
/// Blocks of databases stored as state trees, kept compressed as they are on disk.
const OBJECTS: &str = "_objects/";
/// Largest offsite copy accepted.
const MAX_BYTES: usize = 95 * 1024 * 1024;

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Hex back to bytes. None for an odd length or anything that is not a hex digit, so a damaged
/// key file or hash is an error instead of a panic.
pub fn unhex(s: &str) -> Option<Vec<u8>> {
    let digit = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let s = s.trim().as_bytes();
    if !s.len().is_multiple_of(2) {
        return None;
    }
    s.chunks(2)
        .map(|p| Some(digit(p[0])? << 4 | digit(p[1])?))
        .collect()
}

fn key_path() -> Result<PathBuf> {
    Ok(cloud::config_dir()?.join("key"))
}

/// The encryption key, made on first use. Lose it and the offsite copies cannot be read, so it
/// is only ever made when there is no key file at all: a file that cannot be read is an error,
/// never a reason to write a new key over it, and two processes making it at once agree on one.
pub fn key() -> Result<[u8; 32]> {
    key_at(&key_path()?)
}

fn key_at(path: &Path) -> Result<[u8; 32]> {
    let parse = |text: &str| {
        unhex(text)
            .and_then(|b| <[u8; 32]>::try_from(b).ok())
            .with_context(|| format!("the key file {} is damaged", path.display()))
    };
    match fs::read_to_string(path) {
        Ok(text) => return parse(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(e)
                .with_context(|| format!("could not read the key file {}", path.display()));
        }
    }
    let mut k = [0u8; 32];
    getrandom::getrandom(&mut k).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
    store::private_dir(path.parent().context("no config folder")?)?;
    // Written whole under another name, then linked in place: linking fails if a key appeared
    // meanwhile, and nobody ever sees a half written key.
    let mut r = [0u8; 8];
    getrandom::getrandom(&mut r).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
    let tmp = path.with_extension(format!("tmp{}", hex(&r)));
    store::write_file(&tmp, hex(&k).as_bytes(), 0o600)?;
    let linked = fs::hard_link(&tmp, path);
    let _ = fs::remove_file(&tmp);
    match linked {
        Ok(()) => Ok(k),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            parse(&fs::read_to_string(path)?)
        }
        // No hard links on this file system: create it only if it is still missing.
        Err(_) => match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
        {
            Ok(mut f) => {
                f.write_all(hex(&k).as_bytes())?;
                store::set_mode(path, 0o600)?;
                Ok(k)
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                parse(&fs::read_to_string(path)?)
            }
            Err(e) => {
                Err(e).with_context(|| format!("could not save the key to {}", path.display()))
            }
        },
    }
}

pub fn key_show() -> Result<()> {
    let k = key()?;
    println!("{}", hex(&k));
    eprintln!(
        "{}",
        ui::dim(
            "Keep this somewhere safe, like a password manager. On a new machine run: undo key import"
        )
    );
    Ok(())
}

pub fn key_import() -> Result<()> {
    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text)?;
    let bytes = unhex(&text)
        .filter(|b| b.len() == 32)
        .context("that is not an Undoable key (64 hex characters)")?;
    let path = key_path()?;
    if path.exists()
        && fs::read_to_string(&path).ok().and_then(|t| unhex(&t)) != Some(bytes.clone())
    {
        let old = path.with_file_name(format!("key.old.{}", chrono::Utc::now().timestamp()));
        fs::rename(&path, &old)?;
        eprintln!(
            "{} the previous key was kept at {}",
            ui::warn("!"),
            old.display()
        );
    }
    store::write_file(&path, hex(&bytes).as_bytes(), 0o600)?;
    println!("{} key imported", ui::ok("✓"));
    Ok(())
}

fn aad(magic: &[u8], id: &str) -> Vec<u8> {
    if magic == MAGIC_V1 {
        id.as_bytes().to_vec()
    } else {
        [magic, id.as_bytes()].concat()
    }
}

fn compress(plain: &[u8]) -> Result<Vec<u8>> {
    let mut z = flate2::write::DeflateEncoder::new(
        Vec::with_capacity(plain.len() / 2),
        flate2::Compression::default(),
    );
    z.write_all(plain)?;
    Ok(z.finish()?)
}

fn decompress(data: &[u8]) -> Result<Vec<u8>> {
    let mut out = vec![];
    flate2::read::DeflateDecoder::new(data)
        .take(MAX_PLAIN + 1)
        .read_to_end(&mut out)
        .context("the backup is damaged")?;
    if out.len() as u64 > MAX_PLAIN {
        bail!("the backup is too large to unpack");
    }
    Ok(out)
}

fn encrypt(key: &[u8; 32], id: &str, plain: &[u8]) -> Result<Vec<u8>> {
    let packed = compress(plain)?;
    let mut nonce = [0u8; 24];
    getrandom::getrandom(&mut nonce).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
    let cipher = XChaCha20Poly1305::new(key.into());
    let sealed = cipher
        .encrypt(
            XNonce::from_slice(&nonce),
            Payload {
                msg: &packed,
                aad: &aad(MAGIC, id),
            },
        )
        .map_err(|_| anyhow::anyhow!("encryption failed"))?;
    Ok([MAGIC, &nonce, &sealed].concat())
}

pub fn decrypt(key: &[u8; 32], id: &str, data: &[u8]) -> Result<Vec<u8>> {
    let magic = match data.get(..MAGIC.len()) {
        Some(m) if m == MAGIC || m == MAGIC_V1 => m,
        _ => bail!("{id}: not an Undoable backup"),
    };
    if data.len() < magic.len() + 24 {
        bail!("{id}: not an Undoable backup");
    }
    let (nonce, sealed) = data[magic.len()..].split_at(24);
    let opened = XChaCha20Poly1305::new(key.into())
        .decrypt(
            XNonce::from_slice(nonce),
            Payload {
                msg: sealed,
                aad: &aad(magic, id),
            },
        )
        .map_err(|_| {
            anyhow::anyhow!(
                "{id}: could not decrypt. Was it made with another key? See undo key import."
            )
        })?;
    if magic == MAGIC_V1 {
        Ok(opened)
    } else {
        decompress(&opened)
    }
}

/// A flat list of (path, bytes).
fn pack(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut out = vec![];
    for (path, bytes) in entries {
        out.extend((path.len() as u32).to_le_bytes());
        out.extend(path.as_bytes());
        out.extend((bytes.len() as u64).to_le_bytes());
        out.extend(bytes);
    }
    out
}

pub fn unpack(mut data: &[u8]) -> Result<Vec<(String, Vec<u8>)>> {
    let mut out = vec![];
    let take = |n: usize, data: &mut &[u8]| -> Result<Vec<u8>> {
        if data.len() < n {
            bail!("the backup is cut short");
        }
        let (a, b) = data.split_at(n);
        *data = b;
        Ok(a.to_vec())
    };
    while !data.is_empty() {
        let n = u32::from_le_bytes(
            take(4, &mut data)?
                .try_into()
                .expect("take(4) gives 4 bytes"),
        ) as usize;
        let path = String::from_utf8(take(n, &mut data)?)?;
        if path.starts_with('/')
            || path.contains(['\\', ':', '\0'])
            || path
                .split('/')
                .any(|p| p == ".." || p == "." || p.is_empty())
        {
            bail!("the backup has an unsafe path: {path}");
        }
        let n = u64::from_le_bytes(
            take(8, &mut data)?
                .try_into()
                .expect("take(8) gives 8 bytes"),
        );
        let n = usize::try_from(n).context("the backup is damaged")?;
        out.push((path, take(n, &mut data)?));
    }
    Ok(out)
}

fn files(base: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            files(base, &path, out)?;
        } else {
            let rel = path
                .strip_prefix(base)?
                .to_string_lossy()
                .replace('\\', "/");
            out.push((rel, fs::read(&path)?));
        }
    }
    Ok(())
}

fn git(project: &Project) -> Command {
    let mut c = Command::new("git");
    c.current_dir(&project.root);
    c
}

/// The savepoint, packed and encrypted, ready to upload.
pub fn seal_savepoint(project: &Project, id: &str) -> Result<Vec<u8>> {
    encrypt(&key()?, id, &pack(&entries_of(project, id)?))
}

/// Every file a savepoint needs to be put back on another machine.
fn entries_of(project: &Project, id: &str) -> Result<Vec<(String, Vec<u8>)>> {
    let sp = store::load(project, id)?;
    let mut entries = vec![];
    files(
        &project.savepoint_dir(id),
        &project.savepoint_dir(id),
        &mut entries,
    )?;
    let mut needed = std::collections::HashSet::new();
    for l in &sp.layers {
        if let Layer::Data { schema, tables, .. } = l {
            let objs = crate::objects::Objects::open(project)?;
            for h in crate::data::objects_of(&objs, schema, tables)? {
                if needed.insert(h.clone()) {
                    entries.push((format!("{OBJECTS}{h}"), objs.get_raw(&h)?));
                }
            }
        }
    }
    // Infra state travels like database blocks: only inside the encrypted copy.
    for l in &sp.layers {
        for h in crate::infra::objects_of(l)
            .into_iter()
            .chain(crate::dns::objects_of(l))
        {
            if needed.insert(h.clone()) {
                let objs = crate::objects::Objects::open(project)?;
                entries.push((format!("{OBJECTS}{h}"), objs.get_raw(&h)?));
            }
        }
    }
    for l in &sp.layers {
        if let Layer::Files { root, .. } | Layer::Custom { root, .. } = l {
            let objs = crate::objects::Objects::open(project)?;
            for h in crate::files::objects_of(&objs, root)? {
                if needed.insert(h.clone()) {
                    entries.push((format!("{OBJECTS}{h}"), objs.get_raw(&h)?));
                }
            }
        }
    }
    if sp.layers.iter().any(|l| matches!(l, Layer::Code { .. })) {
        let tmp = project.data_dir().join(format!(".{id}.bundle"));
        // Only what the remotes do not have already. Without remotes, the whole history.
        let out = git(project)
            .args(["bundle", "create", "-q"])
            .arg(&tmp)
            .args([&format!("refs/undoable/{id}"), "--not", "--remotes"])
            .output()?;
        if out.status.success() {
            entries.push((BUNDLE.into(), fs::read(&tmp)?));
        }
        let _ = fs::remove_file(&tmp);
    }
    Ok(entries)
}

fn marker(project: &Project, id: &str) -> PathBuf {
    project.data_dir().join("offsite").join(id)
}

pub fn is_offsite(project: &Project, id: &str) -> bool {
    marker(project, id).exists()
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(600))
        .user_agent(concat!("undo/", env!("CARGO_PKG_VERSION")))
        .build()
}

fn upload(creds: &Credentials, project: &Project, id: &str) -> Result<usize> {
    // The details first, so the dashboard has a row to mark as offsite.
    if project.config.cloud.sync {
        cloud::send(
            creds,
            &cloud::project_name(project),
            &store::load(project, id)?,
        )?;
    }
    let body = seal_savepoint(project, id)?;
    if body.len() > MAX_BYTES {
        bail!(
            "{id} is {} MB, too big to copy offsite for now",
            body.len() / 1_048_576
        );
    }
    let res = agent()
        .put(&format!("{}/api/cli/backups", creds.api))
        .query("project", &cloud::project_name(project))
        .query("id", id)
        .set("authorization", &format!("Bearer {}", creds.token))
        .set("content-type", "application/octet-stream")
        .send_bytes(&body);
    match res {
        Ok(_) | Err(ureq::Error::Status(409, _)) => {}
        Err(ureq::Error::Status(401, _)) => bail!("this login was revoked. Run undo login again."),
        Err(ureq::Error::Status(code, r)) => bail!(
            "the dashboard answered {code}: {}",
            r.into_string().unwrap_or_default()
        ),
        Err(e) => return Err(e.into()),
    }
    store::write_file(
        &marker(project, id),
        chrono::Utc::now().to_rfc3339().as_bytes(),
        0o600,
    )?;
    Ok(body.len())
}

/// Uploads every savepoint that is not offsite yet. One run at a time per project.
pub fn backup(project: &Project, quiet: bool) -> Result<usize> {
    if !project.config.cloud.offsite {
        if !quiet {
            println!("Offsite copies are off in undoable.toml ([cloud] offsite = false).");
        }
        return Ok(0);
    }
    let Some(creds) = cloud::load() else {
        if !quiet {
            println!(
                "Not logged in, so savepoints stay on this machine only. Run {}",
                ui::bold("undo login")
            );
        }
        return Ok(0);
    };
    let lock = project.data_dir().join("offsite").join(".lock");
    fs::create_dir_all(lock.parent().expect("the lock is in a folder"))?;
    if !take_lock(&lock)? {
        return Ok(0);
    }
    let result = (|| -> Result<usize> {
        let mut sent = 0;
        let mut failed = vec![];
        // One savepoint that cannot go (too big, a network error) must not hold back the rest.
        for sp in store::list(project)? {
            if is_offsite(project, &sp.id) {
                continue;
            }
            match upload(&creds, project, &sp.id) {
                Ok(bytes) => {
                    sent += 1;
                    if !quiet {
                        println!(
                            "{} {} offsite {}",
                            ui::ok("↑"),
                            ui::bold(&sp.id),
                            ui::dim(&format!("{} KB, compressed and encrypted", bytes / 1024))
                        );
                    }
                }
                Err(e) => {
                    if !quiet {
                        eprintln!(
                            "{} {} stays on this machine: {e:#}",
                            ui::warn("!"),
                            ui::bold(&sp.id)
                        );
                    }
                    failed.push(sp.id);
                }
            }
        }
        if !failed.is_empty() {
            bail!(
                "{} {} not copied offsite: {}",
                failed.len(),
                if failed.len() == 1 {
                    "savepoint was"
                } else {
                    "savepoints were"
                },
                failed.join(", ")
            );
        }
        Ok(sent)
    })();
    let _ = fs::remove_file(&lock);
    let sent = result?;
    if !quiet && sent == 0 {
        println!("{} every savepoint is already offsite", ui::ok("✓"));
    }
    Ok(sent)
}

/// One upload run per project. The lock file is created only if missing, so two runs that start
/// together cannot both take it. A lock older than 30 minutes is from a run that died.
fn take_lock(lock: &Path) -> Result<bool> {
    for _ in 0..2 {
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(lock)
        {
            Ok(mut f) => {
                let _ = write!(f, "{}", std::process::id());
                return Ok(true);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let stale = fs::metadata(lock)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|m| m.elapsed().ok())
                    .is_some_and(|age| age >= Duration::from_secs(1800));
                if !stale {
                    return Ok(false);
                }
                let _ = fs::remove_file(lock);
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(false)
}

/// After a save: upload without making anyone wait.
pub fn in_background() {
    if cloud::load().is_none() || std::env::var_os("UNDOABLE_NO_BACKGROUND").is_some() {
        return;
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut c = Command::new(exe);
        c.args(["backup", "--quiet"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            c.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // DETACHED_PROCESS | CREATE_NO_WINDOW: no console window flashes up.
            c.creation_flags(0x0000_0008 | 0x0800_0000);
        }
        let _ = c.spawn();
    }
}

#[derive(Deserialize)]
pub struct Remote {
    pub id: String,
    pub bytes: u64,
}

pub fn remote_list(creds: &Credentials, project: &Project) -> Result<Vec<Remote>> {
    #[derive(Deserialize)]
    struct List {
        backups: Vec<Remote>,
    }
    let list: List = agent()
        .get(&format!("{}/api/cli/backups", creds.api))
        .query("project", &cloud::project_name(project))
        .set("authorization", &format!("Bearer {}", creds.token))
        .call()?
        .into_json()?;
    Ok(list.backups)
}

pub fn download(creds: &Credentials, project: &Project, id: &str) -> Result<Vec<u8>> {
    let res = agent()
        .get(&format!("{}/api/cli/backups/download", creds.api))
        .query("project", &cloud::project_name(project))
        .query("id", id)
        .set("authorization", &format!("Bearer {}", creds.token))
        .call()?;
    let mut data = vec![];
    res.into_reader()
        .take(MAX_BYTES as u64 + 1024)
        .read_to_end(&mut data)?;
    decrypt(&key()?, id, &data)
}

fn install(project: &Project, id: &str, plain: &[u8]) -> Result<()> {
    let entries = unpack(plain)?;
    let partial = project.savepoints_dir().join(format!(".{id}.pull"));
    let _ = fs::remove_dir_all(&partial);
    fs::create_dir_all(&partial)?;
    for (path, bytes) in &entries {
        if let Some(h) = path.strip_prefix(OBJECTS) {
            crate::objects::Objects::open(project)?.put_raw(h, bytes)?;
            continue;
        }
        if path == BUNDLE {
            let tmp = project.data_dir().join(format!(".{id}.bundle"));
            fs::write(&tmp, bytes)?;
            let out = git(project)
                .arg("fetch")
                .arg("-q")
                .arg(&tmp)
                .arg(format!("refs/undoable/{id}:refs/undoable/{id}"))
                .output()?;
            let _ = fs::remove_file(&tmp);
            if !out.status.success() {
                bail!(
                    "{id}: could not bring back its code: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            continue;
        }
        let dest = partial.join(path);
        fs::create_dir_all(dest.parent().context("unsafe path in the backup")?)?;
        fs::write(&dest, bytes)?;
    }
    let sp = store::load_from(&partial.join("savepoint.json"))?;
    if sp.id != id {
        bail!("{id}: the backup holds {} instead", sp.id);
    }
    store::seal(&partial)?;
    fs::rename(&partial, project.savepoint_dir(id))?;
    store::write_file(
        &marker(project, id),
        chrono::Utc::now().to_rfc3339().as_bytes(),
        0o600,
    )?;
    Ok(())
}

/// Brings offsite savepoints back to this machine: all that are missing, or the ones matching `only`.
pub fn pull(project: &Project, only: Option<&str>, quiet: bool) -> Result<usize> {
    let creds = cloud::load().context("not logged in. Run undo login.")?;
    let key = only.map(|w| {
        if w.starts_with("sp_") {
            w.to_string()
        } else {
            format!("sp_{w}")
        }
    });
    let mut got = 0;
    let mut skipped = 0;
    for r in remote_list(&creds, project)? {
        if project.savepoint_dir(&r.id).exists()
            || key.as_deref().is_some_and(|k| !r.id.starts_with(k))
        {
            continue;
        }
        let fetched = download(&creds, project, &r.id).and_then(|p| install(project, &r.id, &p));
        if let Err(e) = fetched {
            // One copy made with another key, or damaged, must not block the rest.
            if key.is_some() {
                return Err(e);
            }
            eprintln!("{} skipped: {e:#}", ui::warn("!"));
            skipped += 1;
            continue;
        }
        got += 1;
        if !quiet {
            println!(
                "{} {} back from offsite {}",
                ui::ok("↓"),
                ui::bold(&r.id),
                ui::dim(&format!("{} KB", r.bytes / 1024))
            );
        }
    }
    if !quiet && got == 0 && skipped == 0 {
        println!("{} nothing to bring back", ui::ok("✓"));
    }
    if skipped > 0 {
        eprintln!(
            "{}",
            ui::dim(
                "Copies made on another machine need its key: run undo key there, then undo key import here."
            )
        );
    }
    Ok(got)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_is_made_once_and_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");
        // Many processes asking at once on first use agree on one key.
        let keys: Vec<[u8; 32]> = std::thread::scope(|s| {
            let hs: Vec<_> = (0..8).map(|_| s.spawn(|| key_at(&path).unwrap())).collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert!(keys.iter().all(|k| *k == keys[0]));
        assert_eq!(key_at(&path).unwrap(), keys[0]);

        // A damaged key file is an error and stays as it is.
        fs::write(&path, "not a key é").unwrap();
        assert!(key_at(&path).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "not a key é");

        // So is one that cannot be read.
        let unreadable = dir.path().join("folder");
        fs::create_dir(&unreadable).unwrap();
        assert!(key_at(&unreadable).is_err());
        assert!(unreadable.is_dir());
    }

    #[test]
    fn only_one_upload_run_holds_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join(".lock");
        assert!(take_lock(&lock).unwrap());
        assert!(!take_lock(&lock).unwrap());
        fs::remove_file(&lock).unwrap();
        assert!(take_lock(&lock).unwrap());
    }

    #[test]
    fn unhex_rejects_bad_input_without_panicking() {
        assert_eq!(unhex("0aff"), Some(vec![0x0a, 0xff]));
        assert_eq!(unhex(" 0A\n"), Some(vec![0x0a]));
        assert_eq!(unhex("abc"), None);
        assert_eq!(unhex("aébb"), None);
        assert_eq!(unhex("zz"), None);
    }

    #[test]
    fn seals_and_opens() {
        let key = [7u8; 32];
        let plain = pack(&[
            ("savepoint.json".into(), b"{}".to_vec()),
            ("db/app.sqlite".into(), vec![1, 2, 3]),
        ]);
        let sealed = encrypt(&key, "sp_1234", &plain).unwrap();
        assert_eq!(decrypt(&key, "sp_1234", &sealed).unwrap(), plain);
        assert!(
            decrypt(&key, "sp_9999", &sealed).is_err(),
            "bound to its id"
        );
        assert!(
            decrypt(&[8u8; 32], "sp_1234", &sealed).is_err(),
            "needs the key"
        );
        let entries = unpack(&plain).unwrap();
        assert_eq!(entries[1].0, "db/app.sqlite");
        assert!(unpack(&pack(&[("../x".into(), vec![])])).is_err());
        assert!(unpack(&pack(&[("a\\..\\x".into(), vec![])])).is_err());
        assert!(unpack(&pack(&[("C:/x".into(), vec![])])).is_err());
    }

    #[test]
    fn database_blocks_travel_with_the_copy() {
        use crate::config::{Config, DatabaseConfig, DatabaseKind};
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let db = rusqlite::Connection::open(root.join("app.db")).unwrap();
        db.execute_batch(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT); INSERT INTO t (v) VALUES ('a'), ('b');",
        )
        .unwrap();
        let mut config = Config::default();
        config.code.enabled = false;
        config.database.push(DatabaseConfig {
            name: "app".into(),
            kind: DatabaseKind::Sqlite,
            path: Some("app.db".into()),
            url: None,
        });
        let project = Project { root, config };
        let (sp, _) = crate::ops::save(&project, "x", false).unwrap();
        let entries = entries_of(&project, &sp.id).unwrap();
        assert!(entries.iter().any(|(p, _)| p.starts_with(OBJECTS)));

        // A new machine: nothing of .undoable is there.
        std::fs::remove_dir_all(project.data_dir()).unwrap();
        install(&project, &sp.id, &pack(&entries)).unwrap();
        db.execute_batch("DELETE FROM t").unwrap();
        let back = store::load(&project, &sp.id).unwrap();
        crate::ops::go_to(&project, &back, false).unwrap();
        let n: i64 = db
            .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2);
    }

    #[test]
    fn compresses_and_reads_old_copies() {
        let key = [7u8; 32];
        let plain = pack(&[("db/app.sqlite".into(), vec![0u8; 200_000])]);
        let sealed = encrypt(&key, "sp_1", &plain).unwrap();
        assert!(sealed.len() < 5_000, "compressed before encrypting");
        assert_eq!(decrypt(&key, "sp_1", &sealed).unwrap(), plain);
        // A copy made by 0.0.2 and earlier: no compression, the id alone as associated data.
        let nonce = [1u8; 24];
        let old = XChaCha20Poly1305::new(&key.into())
            .encrypt(
                XNonce::from_slice(&nonce),
                Payload {
                    msg: &plain,
                    aad: b"sp_1",
                },
            )
            .unwrap();
        let old = [MAGIC_V1, &nonce, &old].concat();
        assert_eq!(decrypt(&key, "sp_1", &old).unwrap(), plain);
        // The version is bound: relabelling a v2 copy as v1 does not open it.
        let mut relabelled = sealed.clone();
        relabelled[..8].copy_from_slice(MAGIC_V1);
        assert!(decrypt(&key, "sp_1", &relabelled).is_err());
    }

    #[test]
    fn saved_files_travel_with_the_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        std::fs::create_dir_all(root.join("uploads")).unwrap();
        std::fs::write(root.join("uploads/a.bin"), [1u8, 2, 3]).unwrap();
        let mut config = crate::config::Config::default();
        config.code.enabled = false;
        config.files.paths = vec!["uploads".into()];
        let project = Project { root, config };
        let (sp, _) = crate::ops::save(&project, "x", false).unwrap();
        let entries = entries_of(&project, &sp.id).unwrap();

        // A new machine: nothing of .undoable is there.
        std::fs::remove_dir_all(project.data_dir()).unwrap();
        std::fs::remove_dir_all(project.root.join("uploads")).unwrap();
        install(&project, &sp.id, &pack(&entries)).unwrap();
        let back = store::load(&project, &sp.id).unwrap();
        crate::ops::go_to(&project, &back, false).unwrap();
        assert_eq!(
            std::fs::read(project.root.join("uploads/a.bin")).unwrap(),
            [1, 2, 3]
        );
    }
}
