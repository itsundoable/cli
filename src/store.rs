//! The project folder and its savepoints in `.undoable/savepoints/<id>/`.

use crate::config::{CONFIG_FILE, Config, DATA_DIR};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub struct Project {
    pub root: PathBuf,
    pub config: Config,
}

impl Project {
    /// Finds `undoable.toml` in the current folder or a parent.
    pub fn find() -> Result<Self> {
        let mut dir = std::env::current_dir()?;
        loop {
            if dir.join(CONFIG_FILE).is_file() {
                let config = Config::load(&dir)?;
                return Ok(Self { root: dir, config });
            }
            if !dir.pop() {
                bail!("no {CONFIG_FILE} here or in any parent folder. Run `undo init` first.");
            }
        }
    }

    pub fn data_dir(&self) -> PathBuf {
        self.root.join(DATA_DIR)
    }

    /// Creates `.undoable` (only this user can open it) and makes sure git never picks it up,
    /// also in a fresh clone where `undo init` never ran.
    pub fn ensure_data_dir(&self) -> Result<()> {
        let dir = self.data_dir();
        private_dir(&dir)?;
        let ignore = dir.join(".gitignore");
        if !ignore.exists() {
            fs::write(ignore, "*\n")?;
        }
        Ok(())
    }
    pub fn savepoints_dir(&self) -> PathBuf {
        self.data_dir().join("savepoints")
    }
    pub fn savepoint_dir(&self, id: &str) -> PathBuf {
        self.savepoints_dir().join(id)
    }

    /// Path from the project root as written in the config, always with forward slashes.
    pub fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Savepoint {
    pub id: String,
    pub message: String,
    pub created_at: DateTime<Utc>,
    /// Who asked for it: "you", an agent name, or whatever UNDOABLE_ACTOR says.
    pub by: String,
    /// Made by undoable itself, for example right before `undo to`.
    #[serde(default)]
    pub automatic: bool,
    pub layers: Vec<Layer>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "layer", rename_all = "snake_case")]
pub enum Layer {
    Code {
        commit: String,
        head: Option<String>,
        files: usize,
    },
    Env {
        files: Vec<EnvFile>,
    },
    Sqlite {
        name: String,
        path: String,
        file: String,
        tables: Vec<TableMark>,
    },
    Postgres {
        name: String,
        file: String,
        bytes: u64,
    },
    /// Any database, stored as state trees in `.undoable/objects`.
    Data {
        name: String,
        kind: String,
        schema: String,
        tables: Vec<crate::data::TableState>,
        /// A hash of the database files (SQLite): the same digest means the same data, so the
        /// next save reuses this snapshot without reading a row.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        digest: Option<String>,
    },
    /// Infrastructure as code state (Terraform, OpenTofu, Pulumi), stored in `.undoable/objects`.
    Infra {
        tool: String,
        dir: String,
        /// The state as the tool reported it, or None when there was none yet.
        state: Option<String>,
        /// `.terraform.lock.hcl`.
        lock: Option<String>,
        resources: Vec<crate::infra::Resource>,
    },
    /// DNS records of a zone, stored in `.undoable/objects`. Only the count is listed here.
    Dns {
        provider: String,
        zone: String,
        records: String,
        count: u64,
    },
    /// Files git ignores (uploads, data folders), stored as a state tree in `.undoable/objects`.
    Files {
        paths: Vec<String>,
        root: String,
        files: u64,
        bytes: u64,
    },
    /// A custom source's export folder, stored like the files layer.
    Custom {
        name: String,
        root: String,
        files: u64,
        bytes: u64,
    },
}

impl Layer {
    /// `undo to --only`: `db` picks every database, `db:main` only that one.
    pub fn picked_by(&self, wanted: &str) -> bool {
        let w = wanted.trim().to_lowercase();
        let w = match w.as_str() {
            "database" | "databases" => "db".to_string(),
            ".env" | "envs" => "env".to_string(),
            "file" => "files".to_string(),
            _ => w,
        };
        let label = self.label().to_lowercase();
        label == w || label.split(':').next() == Some(w.as_str())
    }

    pub fn label(&self) -> String {
        match self {
            Layer::Code { .. } => "code".into(),
            Layer::Env { .. } => "env".into(),
            Layer::Sqlite { name, .. }
            | Layer::Postgres { name, .. }
            | Layer::Data { name, .. } => format!("db:{name}"),
            Layer::Infra { tool, dir, .. } => {
                format!("infra:{}", if dir == "." { tool } else { dir })
            }
            Layer::Dns { zone, .. } => format!("dns:{zone}"),
            Layer::Files { .. } => "files".into(),
            Layer::Custom { name, .. } => format!("custom:{name}"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvFile {
    pub path: String,
    /// Stored copy inside the savepoint, or None when the file did not exist then.
    pub stored: Option<String>,
    pub keys: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TableMark {
    pub name: String,
    pub rows: i64,
    /// Highest rowid at save time. Rows above it are "new" when going back. None for WITHOUT ROWID tables.
    pub max_rowid: Option<i64>,
}

static AGENT: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Names the agent behind this process, for example the client of `undo mcp`.
pub fn set_actor(name: &str) {
    let _ = AGENT.set(name.to_string());
}

pub fn actor() -> String {
    if let Ok(a) = std::env::var("UNDOABLE_ACTOR")
        && !a.trim().is_empty()
    {
        return a.trim().to_string();
    }
    if let Some(a) = AGENT.get() {
        return a.clone();
    }
    if std::env::var_os("CLAUDECODE").is_some() {
        return "claude code".into();
    }
    "you".into()
}

/// A short id like `sp_8f2a`, longer only if it collides.
pub fn new_id(project: &Project) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut x = (nanos as u64) ^ ((std::process::id() as u64) << 32);
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    let hex = format!("{x:016x}");
    for len in 4..=16 {
        let id = format!("sp_{}", hex.get(..len).unwrap_or(&hex));
        if !project.savepoint_dir(&id).exists()
            && !project
                .savepoints_dir()
                .join(format!(".{id}.partial"))
                .exists()
        {
            return id;
        }
    }
    format!("sp_{hex}")
}

pub fn write_manifest(dir: &Path, sp: &Savepoint) -> Result<()> {
    fs::write(dir.join("savepoint.json"), serde_json::to_vec_pretty(sp)?)?;
    Ok(())
}

pub fn load(project: &Project, id: &str) -> Result<Savepoint> {
    let path = project.savepoint_dir(id).join("savepoint.json");
    let bytes = fs::read(&path).with_context(|| format!("savepoint {id} not found"))?;
    serde_json::from_slice(&bytes).with_context(|| format!("savepoint {id} is damaged"))
}

pub fn load_from(path: &Path) -> Result<Savepoint> {
    serde_json::from_slice(&fs::read(path)?).context("the savepoint details are damaged")
}

/// All savepoints, oldest first.
pub fn list(project: &Project) -> Result<Vec<Savepoint>> {
    let dir = project.savepoints_dir();
    if !dir.exists() {
        return Ok(vec![]);
    }
    let mut out = vec![];
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        if let Ok(sp) = load(project, &name) {
            out.push(sp);
        }
    }
    out.sort_by_key(|s| s.created_at);
    Ok(out)
}

/// Accepts a full id, a unique prefix (with or without `sp_`), or `last` for the newest one you made.
pub fn resolve(project: &Project, wanted: &str) -> Result<Savepoint> {
    let all = list(project)?;
    if all.is_empty() {
        bail!("there are no savepoints yet. Make one with `undo save`.");
    }
    if wanted == "last" || wanted == "latest" {
        return all
            .iter()
            .rev()
            .find(|s| !s.automatic)
            .or(all.last())
            .cloned()
            .context("no savepoints");
    }
    let key = if wanted.starts_with("sp_") {
        wanted.to_string()
    } else {
        format!("sp_{wanted}")
    };
    let hits: Vec<&Savepoint> = all.iter().filter(|s| s.id.starts_with(&key)).collect();
    match hits.as_slice() {
        [one] => Ok((*one).clone()),
        [] => bail!("no savepoint matches {wanted}. See `undo log`."),
        many => bail!(
            "{wanted} matches {} savepoints. Type more of the id.",
            many.len()
        ),
    }
}

/// Savepoint files are written once. Make them read only so nothing edits them by accident.
pub fn seal(dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            seal(&path)?;
        } else {
            set_mode(&path, 0o400)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
pub fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}

#[cfg(not(unix))]
pub fn set_mode(path: &Path, mode: u32) -> Result<()> {
    let mut perms = fs::metadata(path)?.permissions();
    perms.set_readonly(mode & 0o200 == 0);
    fs::set_permissions(path, perms)?;
    Ok(())
}

/// Creates a folder only this user can open (savepoints hold env files and database copies).
pub fn private_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// Writes a file even if an older copy is read only.
/// Renames `tmp` over `dest`. Windows refuses to replace a read-only file, so on failure a
/// read-only `dest` is made writable and the rename is tried once more.
pub fn replace(tmp: &Path, dest: &Path) -> std::io::Result<()> {
    match fs::rename(tmp, dest) {
        Ok(()) => Ok(()),
        Err(e) => {
            let Ok(meta) = fs::metadata(dest) else {
                return Err(e);
            };
            if !meta.permissions().readonly() {
                return Err(e);
            }
            let mut p = meta.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            p.set_readonly(false);
            fs::set_permissions(dest, p)?;
            fs::rename(tmp, dest)
        }
    }
}

pub fn write_file(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if path.exists() {
        set_mode(path, 0o600)?;
    }
    fs::write(path, bytes).with_context(|| format!("could not write {}", path.display()))?;
    set_mode(path, mode)
}
