//! Env layer: plain copies of env files. Values never reach the terminal, only key names.

use crate::store::{self, EnvFile, Layer, Project};
use anyhow::Result;
use std::collections::BTreeMap;
use std::path::Path;

pub fn parse(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        if let Some((k, v)) = line.split_once('=') {
            let v = v.trim();
            let v = v
                .strip_prefix('"')
                .and_then(|x| x.strip_suffix('"'))
                .or_else(|| v.strip_prefix('\'').and_then(|x| x.strip_suffix('\'')))
                .unwrap_or(v);
            out.insert(k.trim().to_string(), v.to_string());
        }
    }
    out
}

fn stored_name(i: usize, path: &str) -> String {
    let clean: String = path
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("env/{i}{clean}")
}

pub fn save(project: &Project, dir: &Path) -> Result<Layer> {
    let mut files = vec![];
    for (i, rel) in project.config.env.files.iter().enumerate() {
        let src = project.path(rel);
        if src.is_file() {
            let bytes = std::fs::read(&src)?;
            let name = stored_name(i, rel);
            store::write_file(&dir.join(&name), &bytes, 0o600)?;
            files.push(EnvFile {
                path: rel.clone(),
                stored: Some(name),
                keys: parse(&String::from_utf8_lossy(&bytes)).len(),
            });
        } else {
            files.push(EnvFile {
                path: rel.clone(),
                stored: None,
                keys: 0,
            });
        }
    }
    Ok(Layer::Env { files })
}

/// Puts every env file back as it was. A file that did not exist at the savepoint is removed.
pub fn restore(project: &Project, sp_dir: &Path, files: &[EnvFile]) -> Result<Vec<String>> {
    let mut changed = vec![];
    for f in files {
        let dest = project.path(&f.path);
        match &f.stored {
            Some(name) => {
                let bytes = std::fs::read(sp_dir.join(name))?;
                if std::fs::read(&dest).ok().as_deref() != Some(bytes.as_slice()) {
                    store::write_file(&dest, &bytes, 0o600)?;
                    changed.push(f.path.clone());
                }
            }
            None => {
                if dest.exists() {
                    std::fs::remove_file(&dest)?;
                    changed.push(format!("{} (removed)", f.path));
                }
            }
        }
    }
    Ok(changed)
}

pub struct EnvDiff {
    pub path: String,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub changed: Vec<String>,
}

pub fn diff(project: &Project, sp_dir: &Path, files: &[EnvFile]) -> Result<Vec<EnvDiff>> {
    let mut out = vec![];
    for f in files {
        let then = match &f.stored {
            Some(n) => parse(&std::fs::read_to_string(sp_dir.join(n))?),
            None => BTreeMap::new(),
        };
        let now = std::fs::read_to_string(project.path(&f.path))
            .map(|t| parse(&t))
            .unwrap_or_default();
        let added: Vec<String> = now
            .keys()
            .filter(|k| !then.contains_key(*k))
            .cloned()
            .collect();
        let removed: Vec<String> = then
            .keys()
            .filter(|k| !now.contains_key(*k))
            .cloned()
            .collect();
        let changed: Vec<String> = now
            .iter()
            .filter(|(k, v)| then.get(*k).is_some_and(|old| old != *v))
            .map(|(k, _)| k.clone())
            .collect();
        if !(added.is_empty() && removed.is_empty() && changed.is_empty()) {
            out.push(EnvDiff {
                path: f.path.clone(),
                added,
                removed,
                changed,
            });
        }
    }
    Ok(out)
}

/// Looks a variable up in the process environment, then in the configured env files (later files win).
pub fn lookup(project: &Project, name: &str) -> Option<String> {
    if let Ok(v) = std::env::var(name) {
        return Some(v);
    }
    let mut found = None;
    for rel in &project.config.env.files {
        if let Ok(text) = std::fs::read_to_string(project.path(rel))
            && let Some(v) = parse(&text).remove(name)
        {
            found = Some(v);
        }
    }
    found
}
