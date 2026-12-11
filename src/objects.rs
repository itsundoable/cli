//! Content addressed storage in `.undoable/objects/`. Every object is named by the hash of its
//! bytes, so the same content is stored once no matter how many savepoints use it.

use crate::store::{self, Project};
use anyhow::{Context, Result, bail};
use std::io::{Read, Write};
use std::path::PathBuf;

pub struct Objects {
    dir: PathBuf,
}

pub fn hash(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

fn valid(h: &str) -> bool {
    h.len() == 64
        && h.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

impl Objects {
    pub fn open(project: &Project) -> Result<Self> {
        project.ensure_data_dir()?;
        Self::at(project.data_dir().join("objects"))
    }

    pub fn at(dir: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&dir)?;
        Ok(Self { dir })
    }

    fn path(&self, h: &str) -> PathBuf {
        match h.split_at_checked(2) {
            Some((dir, file)) => self.dir.join(dir).join(file),
            None => self.dir.join(h),
        }
    }

    pub fn has(&self, h: &str) -> bool {
        valid(h) && self.path(h).is_file()
    }

    /// Stores `bytes` (compressed) and returns their hash. Already stored content is not written again.
    pub fn put(&self, bytes: &[u8]) -> Result<String> {
        let h = hash(bytes);
        if self.path(&h).is_file() {
            return Ok(h);
        }
        let mut z = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
        z.write_all(bytes)?;
        self.put_raw(&h, &z.finish()?)?;
        Ok(h)
    }

    /// Writes an already compressed object, for example one that came from an offsite copy.
    pub fn put_raw(&self, h: &str, compressed: &[u8]) -> Result<()> {
        if !valid(h) {
            bail!("bad object name");
        }
        let dest = self.path(h);
        if dest.is_file() {
            return Ok(());
        }
        std::fs::create_dir_all(dest.parent().expect("objects live in a folder"))?;
        let mut r = [0u8; 6];
        getrandom::getrandom(&mut r).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
        let tmp = dest.with_extension(format!("tmp{}", crate::offsite::hex(&r)));
        std::fs::write(&tmp, compressed)?;
        store::set_mode(&tmp, 0o400)?;
        if let Err(e) = std::fs::rename(&tmp, &dest) {
            let _ = std::fs::remove_file(&tmp);
            // Another save wrote the same object first (Windows will not rename over a
            // read-only file). Same name, same bytes.
            if !dest.is_file() {
                return Err(e.into());
            }
        }
        Ok(())
    }

    pub fn get_raw(&self, h: &str) -> Result<Vec<u8>> {
        if !valid(h) {
            bail!("bad object name");
        }
        std::fs::read(self.path(h))
            .with_context(|| format!("object {} is missing", h.get(..12).unwrap_or(h)))
    }

    /// Reads an object back and checks it still matches its hash.
    pub fn get(&self, h: &str) -> Result<Vec<u8>> {
        let raw = self.get_raw(h)?;
        let mut out = Vec::new();
        flate2::read::DeflateDecoder::new(&raw[..])
            .take(1 << 30)
            .read_to_end(&mut out)
            .with_context(|| format!("object {} is damaged", h.get(..12).unwrap_or(h)))?;
        if hash(&out) != h {
            bail!("object {} is damaged", h.get(..12).unwrap_or(h));
        }
        Ok(out)
    }
}
