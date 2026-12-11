//! `undoable.toml`: which layers of the app a savepoint covers.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

pub const CONFIG_FILE: &str = "undoable.toml";
pub const DATA_DIR: &str = ".undoable";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub code: CodeConfig,
    #[serde(default)]
    pub env: EnvConfig,
    #[serde(default)]
    pub database: Vec<DatabaseConfig>,
    #[serde(default)]
    pub cloud: CloudConfig,
    /// Terraform, OpenTofu and Pulumi folders.
    #[serde(default)]
    pub infra: Vec<crate::infra::InfraConfig>,
    /// DNS zones.
    #[serde(default)]
    pub dns: Vec<crate::dns::DnsConfig>,
    #[serde(default)]
    pub files: FilesConfig,
    /// Data undoable has no driver for: how to export it into a folder and import it back.
    #[serde(default)]
    pub custom: Vec<crate::custom::CustomSource>,
}

/// Folders and files git ignores but the app needs, such as uploads. Relative to the root.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FilesConfig {
    #[serde(default)]
    pub paths: Vec<String>,
}

/// Syncing savepoint details to the Undoable dashboard after `undo login`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudConfig {
    /// Project name in the dashboard. `undo init` sets it to the git repo's name.
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default = "yes")]
    pub sync: bool,
    /// Encrypted copies of every savepoint, kept off this machine.
    #[serde(default = "yes")]
    pub offsite: bool,
}

impl Default for CloudConfig {
    fn default() -> Self {
        Self {
            project: None,
            sync: true,
            offsite: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodeConfig {
    #[serde(default = "yes")]
    pub enabled: bool,
}

impl Default for CodeConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EnvConfig {
    #[serde(default)]
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DatabaseKind {
    Sqlite,
    Postgres,
    Mysql,
    Redis,
    Mongodb,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatabaseConfig {
    pub name: String,
    pub kind: DatabaseKind,
    /// SQLite: path to the database file, relative to the project root.
    #[serde(default)]
    pub path: Option<String>,
    /// Postgres, MySQL, Redis and MongoDB: a connection URL, or `env:NAME` to read it from the environment or the env files.
    #[serde(default)]
    pub url: Option<String>,
}

impl Config {
    pub fn load(root: &Path) -> Result<Self> {
        let path = root.join(CONFIG_FILE);
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("could not read {}", path.display()))?;
        let config: Config =
            toml::from_str(&text).with_context(|| format!("{} is not valid", CONFIG_FILE))?;
        for db in &config.database {
            match db.kind {
                DatabaseKind::Sqlite if db.path.is_none() => {
                    anyhow::bail!("database \"{}\" needs a path", db.name)
                }
                DatabaseKind::Postgres
                | DatabaseKind::Mysql
                | DatabaseKind::Redis
                | DatabaseKind::Mongodb
                    if db.url.is_none() =>
                {
                    anyhow::bail!("database \"{}\" needs a url", db.name)
                }
                _ => {}
            }
        }
        // Save copies these and undo overwrites them, so a committed
        // undoable.toml must not point outside the project.
        let clean = |what: &str, p: &str| {
            crate::files::clean(p).with_context(|| format!("{what} in {CONFIG_FILE}"))
        };
        for p in &config.files.paths {
            clean("files.paths", p)?;
        }
        for p in &config.env.files {
            clean("env.files", p)?;
        }
        for db in &config.database {
            if let Some(p) = &db.path {
                clean(&format!("database \"{}\" path", db.name), p)?;
            }
        }
        Ok(config)
    }

    /// The file written by `undo init`, with comments so people can edit it by hand.
    pub fn render(&self) -> String {
        let mut s = String::from(
            "# Undoable config. `undo save` saves every layer listed here and `undo to` puts them back.\n\n",
        );
        s += "[code]\n# Every file git sees (tracked or not, minus .gitignore), saved without touching your branch or index.\n";
        s += &format!("enabled = {}\n\n", self.code.enabled);
        s += "[env]\n# Env files are copied as they are. Undoable never prints their values.\n";
        let files: Vec<String> = self.env.files.iter().map(|f| format!("{f:?}")).collect();
        s += &format!("files = [{}]\n", files.join(", "));
        s += "\n[files]\n# Folders and files git ignores but your app needs, like uploads. Big files only store what changed.\n";
        let paths: Vec<String> = self.files.paths.iter().map(|f| format!("{f:?}")).collect();
        s += &format!("paths = [{}]\n", paths.join(", "));
        for db in &self.database {
            s += "\n[[database]]\n";
            s += &format!(
                "name = {:?}\nkind = {:?}\n",
                db.name,
                match db.kind {
                    DatabaseKind::Sqlite => "sqlite",
                    DatabaseKind::Postgres => "postgres",
                    DatabaseKind::Mysql => "mysql",
                    DatabaseKind::Redis => "redis",
                    DatabaseKind::Mongodb => "mongodb",
                }
            );
            if let Some(p) = &db.path {
                s += &format!("path = {p:?}\n");
            }
            if let Some(u) = &db.url {
                s += &format!("url = {u:?}\n");
            }
        }
        s += &crate::infra::render(&self.infra);
        s += &crate::dns::render(&self.dns);
        s += "\n[cloud]\n# After `undo login`: savepoint details show in the dashboard, and each savepoint is\n# encrypted on this machine and copied offsite.\n";
        if let Some(p) = &self.cloud.project {
            s += &format!("project = {p:?}\n");
        }
        s += &format!(
            "sync = {}\noffsite = {}\n",
            self.cloud.sync, self.cloud.offsite
        );
        for c in &self.custom {
            s += &crate::custom::toml_block(c);
        }
        if self.custom.is_empty() {
            s += "\n# Data undoable has no driver for (Firestore, S3, a search index): export it into\n# {dir} and import it back. Secrets stay in .env; list their names in env.\n# [[custom]]\n# name = \"search\"\n# save = \"elasticdump --input=$ES_URL/items --output={dir}/items.json\"\n# restore = \"elasticdump --input={dir}/items.json --output=$ES_URL/items\"\n# env = [\"ES_URL\"]\n";
        }
        if self.database.is_empty() {
            s += "\n# Add a database:\n# [[database]]\n# name = \"app\"\n# kind = \"sqlite\"      # or \"postgres\" / \"mysql\" / \"redis\" / \"mongodb\" with url = \"env:DATABASE_URL\"\n# path = \"data/app.db\"\n";
        }
        s
    }
}
