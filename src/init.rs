//! `undo init`: look around the folder and write undoable.toml.

use crate::config::{
    CONFIG_FILE, CodeConfig, Config, DATA_DIR, DatabaseConfig, DatabaseKind, EnvConfig,
};
use crate::{code, envfiles, ui};
use anyhow::{Result, bail};
use std::path::Path;

const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    DATA_DIR,
    "dist",
    "build",
    ".svelte-kit",
    ".next",
    "vendor",
    ".venv",
];

fn env_files(root: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_file())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| {
            (n == ".env" || n.starts_with(".env."))
                && !["example", "sample", "template", "dist"]
                    .iter()
                    .any(|s| n.ends_with(s))
        })
        .collect();
    out.sort();
    out
}

fn is_sqlite(path: &Path) -> bool {
    let mut header = [0u8; 16];
    std::fs::File::open(path)
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut header))
        .is_ok()
        && &header == b"SQLite format 3\0"
}

fn sqlite_files(root: &Path, dir: &Path, depth: usize, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let path = e.path();
        let name = e.file_name().to_string_lossy().to_string();
        if path.is_dir() {
            if depth < 3 && !SKIP_DIRS.contains(&name.as_str()) {
                sqlite_files(root, &path, depth + 1, out);
            }
        } else if [".db", ".sqlite", ".sqlite3"]
            .iter()
            .any(|ext| name.ends_with(ext))
            && is_sqlite(&path)
            && let Ok(rel) = path.strip_prefix(root)
        {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}

fn db_name(rel: &str, taken: &[DatabaseConfig]) -> String {
    let stem = Path::new(rel)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "db".into());
    let base: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    let mut name = base.clone();
    let mut i = 2;
    while taken.iter().any(|d| d.name == name) {
        name = format!("{base}{i}");
        i += 1;
    }
    name
}

pub fn run(force: bool) -> Result<()> {
    let root = std::env::current_dir()?;
    if root.join(CONFIG_FILE).exists() && !force {
        bail!(
            "{CONFIG_FILE} already exists here. Edit it, or run `undo init --force` to write a fresh one."
        );
    }
    let git = code::is_repo(&root);
    let env = env_files(&root);
    let mut database = vec![];
    let mut found = vec![];
    sqlite_files(&root, &root, 0, &mut found);
    found.sort();
    for rel in found {
        let name = db_name(&rel, &database);
        database.push(DatabaseConfig {
            name,
            kind: DatabaseKind::Sqlite,
            path: Some(rel),
            url: None,
        });
    }
    let mut pg_url = std::env::var("DATABASE_URL").ok();
    for f in &env {
        if let Ok(text) = std::fs::read_to_string(root.join(f))
            && let Some(v) = envfiles::parse(&text).remove("DATABASE_URL")
        {
            pg_url = Some(v);
        }
    }
    let kind = pg_url.as_deref().and_then(|u| {
        let scheme = u.split("://").next()?.to_ascii_lowercase();
        match scheme.as_str() {
            "postgres" | "postgresql" => Some(DatabaseKind::Postgres),
            "mysql" | "mariadb" => Some(DatabaseKind::Mysql),
            "redis" | "rediss" => Some(DatabaseKind::Redis),
            "mongodb" | "mongodb+srv" => Some(DatabaseKind::Mongodb),
            _ => None,
        }
    });
    if let Some(kind) = kind {
        database.push(DatabaseConfig {
            name: "main".into(),
            kind,
            path: None,
            url: Some("env:DATABASE_URL".into()),
        });
    }
    let more_notes = more_databases(&root, &env, &mut database);

    // Data folders git ignores, minus what the database and env layers already save.
    let mut owned: Vec<String> = env.clone();
    for db in &database {
        if let Some(p) = &db.path {
            for suffix in ["", "-wal", "-shm", "-journal"] {
                owned.push(format!("{p}{suffix}"));
            }
        }
    }
    let found = crate::files::detect(&root, git, &owned);

    let config = Config {
        files: crate::config::FilesConfig {
            paths: found.paths.clone(),
        },
        code: CodeConfig { enabled: git },
        env: EnvConfig { files: env },
        cloud: crate::config::CloudConfig {
            project: Some(project_name(&root)),
            ..Default::default()
        },
        database,
        infra: crate::infra::detect(&root),
        // Zones the Cloudflare token in the environment or .env can see; `init --force` keeps the rest.
        dns: {
            let mut d = Config::load(&root).map(|c| c.dns).unwrap_or_default();
            for z in crate::dns::detect(&root) {
                if !d.iter().any(|x| x.zone == z.zone) {
                    d.push(z);
                }
            }
            d
        },
        // Custom sources cannot be detected, so `init --force` keeps the ones already there.
        custom: Config::load(&root).map(|c| c.custom).unwrap_or_default(),
    };
    std::fs::write(root.join(CONFIG_FILE), config.render())?;
    crate::store::private_dir(&root.join(DATA_DIR))?;
    std::fs::create_dir_all(root.join(DATA_DIR).join("savepoints"))?;
    std::fs::write(root.join(DATA_DIR).join(".gitignore"), "*\n")?;

    println!("{} wrote {CONFIG_FILE}", ui::ok("✓"));
    let mark = |on: bool| if on { ui::ok("✓") } else { ui::dim("·") };
    println!(
        "  {} code      {}",
        mark(git),
        if git {
            "git working tree".to_string()
        } else {
            ui::dim("not a git repo, so code is not saved")
        }
    );
    println!(
        "  {} env       {}",
        mark(!config.env.files.is_empty()),
        if config.env.files.is_empty() {
            ui::dim("no .env files found")
        } else {
            config.env.files.join(", ")
        }
    );
    println!(
        "  {} files     {}",
        mark(!config.files.paths.is_empty()),
        if config.files.paths.is_empty() {
            ui::dim("no ignored data folders found")
        } else {
            config.files.paths.join(", ")
        }
    );
    for p in &found.skipped {
        println!(
            "  {} files     {}",
            ui::dim("·"),
            ui::dim(&format!(
                "skipped {p}, over {}. Add it to [files] in undoable.toml to save it.",
                crate::files::size_text(crate::files::AUTO_LIMIT)
            ))
        );
    }
    if config.database.is_empty() {
        println!(
            "  {} database  {}",
            mark(false),
            ui::dim("none found. Add one in undoable.toml.")
        );
    }
    for db in &config.database {
        let what = match db.kind {
            DatabaseKind::Sqlite => format!("sqlite {}", db.path.as_deref().unwrap_or("")),
            DatabaseKind::Postgres => "postgres from DATABASE_URL".into(),
            DatabaseKind::Mysql => "mysql from DATABASE_URL".into(),
            DatabaseKind::Redis | DatabaseKind::Mongodb => format!(
                "{} from {}",
                if db.kind == DatabaseKind::Redis {
                    "redis"
                } else {
                    "mongodb"
                },
                db.url.as_deref().unwrap_or("").trim_start_matches("env:")
            ),
        };
        println!("  {} db {:<6} {what}", mark(true), db.name);
    }
    for i in &config.infra {
        println!("  {} infra     {} {}", mark(true), i.tool.bin(), i.dir);
    }
    let volumes = crate::infra::compose_volumes(&root);
    if !volumes.is_empty() {
        println!(
            "  {} volumes   {}",
            mark(false),
            ui::dim(&format!(
                "docker compose volumes ({}) are not saved yet",
                volumes.join(", ")
            ))
        );
    }
    for n in more_notes {
        println!("  {} {}", ui::warn("!"), ui::dim(&n));
    }
    println!();
    crate::hooks::install(&root)?;
    let project = crate::store::Project {
        root: root.clone(),
        config,
    };
    if std::env::var_os("UNDOABLE_NO_SCHEDULE").is_none() {
        match crate::schedule::on(&project) {
            Ok(at) => println!(
                "  {} daily at {at}: savepoint, offsite copy, restore check",
                ui::ok("✓")
            ),
            Err(e) => println!(
                "  {} daily schedule {}",
                ui::warn("!"),
                ui::dim(&format!("{e:#}"))
            ),
        }
    }
    match crate::ops::save(&project, "undoable turned on", false) {
        Ok((sp, _)) => println!("  {} first savepoint {}", ui::ok("✓"), ui::bold(&sp.id)),
        Err(e) => println!("  {} first savepoint failed: {e:#}", ui::warn("!")),
    }
    println!();
    if crate::cloud::load().is_none() {
        println!(
            "Savepoints stay on this machine. To keep encrypted copies offsite and see them in the dashboard: {}",
            ui::bold("undo login")
        );
    } else {
        crate::offsite::in_background();
        println!(
            "{} savepoints are copied offsite, encrypted on this machine",
            ui::ok("✓")
        );
    }
    println!(
        "{}",
        ui::dim(
            "From now on your agent saves before risky work by itself. To go back, just ask it, or run: undo to last"
        )
    );
    if git {
        println!(
            "{}",
            ui::dim(
                "Commit undoable.toml, AGENTS.md, .mcp.json, .claude and .cursor so teammates and cloud agents are covered too."
            )
        );
    }
    Ok(())
}

/// The name this project has in the dashboard: the git repo's name when it has a remote, so
/// every clone and every teammate lands in the same project, otherwise the folder name.
fn project_name(root: &std::path::Path) -> String {
    let from_remote = std::process::Command::new("git")
        .args(["remote", "get-url", "origin"])
        .current_dir(root)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| {
            let url = String::from_utf8_lossy(&o.stdout).trim().to_string();
            let last = url
                .rsplit(['/', ':'])
                .next()?
                .trim_end_matches(".git")
                .to_string();
            (!last.is_empty()).then_some(last)
        });
    let name = from_remote.unwrap_or_else(|| {
        root.file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "app".into())
    });
    let clean: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "-_.".contains(c) {
                c
            } else {
                '-'
            }
        })
        .collect();
    if clean.trim_matches('-').is_empty() {
        "app".into()
    } else {
        clean
    }
}

/// Redis and MongoDB under the names hosts and frameworks give them. Returns notes to show.
fn more_databases(root: &Path, env: &[String], database: &mut Vec<DatabaseConfig>) -> Vec<String> {
    let value = |name: &str| {
        let mut v = std::env::var(name).ok();
        for f in env {
            if let Ok(text) = std::fs::read_to_string(root.join(f))
                && let Some(x) = envfiles::parse(&text).remove(name)
            {
                v = Some(x);
            }
        }
        v
    };
    let groups: [(DatabaseKind, &str, &[&str], &[&str]); 2] = [
        (
            DatabaseKind::Redis,
            "redis",
            &["redis", "rediss", "valkey", "valkeys"],
            &[
                "REDIS_URL",
                "UPSTASH_REDIS_URL",
                "KV_URL",
                "REDIS_TLS_URL",
                "VALKEY_URL",
            ],
        ),
        (
            DatabaseKind::Mongodb,
            "mongo",
            &["mongodb", "mongodb+srv"],
            &["MONGODB_URI", "MONGODB_URL", "MONGO_URL", "MONGO_URI"],
        ),
    ];
    for (kind, name, schemes, vars) in groups {
        if database.iter().any(|d| d.kind == kind) {
            continue;
        }
        let found = vars.iter().find(|v| {
            value(v).is_some_and(|u| {
                let scheme = u.split("://").next().unwrap_or("").to_ascii_lowercase();
                schemes.contains(&scheme.as_str())
            })
        });
        if let Some(var) = found {
            database.push(DatabaseConfig {
                name: name.into(),
                kind,
                path: None,
                url: Some(format!("env:{var}")),
            });
        }
    }
    let mut notes = vec![];
    if !database.iter().any(|d| d.kind == DatabaseKind::Redis)
        && ["UPSTASH_REDIS_REST_URL", "KV_REST_API_URL"]
            .iter()
            .any(|v| value(v).is_some())
    {
        notes.push(
            "Upstash REST URL found, but saving needs the rediss:// URL. Add it as REDIS_URL from the Upstash console.".into(),
        );
    }
    notes
}
