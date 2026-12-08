//! `undo scan`: data the project uses that its savepoints do not hold yet.
//!
//! Reads dependency manifests, env variable names (never values) and a few config files, and
//! compares them with `undoable.toml`. Agents see the result in `undo status` and offer to fix it.

use crate::config::DatabaseKind;
use crate::store::Project;
use crate::ui;
use std::collections::BTreeSet;

/// What, dependency names, env variable prefixes, words a custom source covering it would use.
type Rule = (
    &'static str,
    &'static [&'static str],
    &'static [&'static str],
    &'static [&'static str],
);

pub struct Finding {
    /// Short name, like "firestore".
    pub what: &'static str,
    /// Where it was seen, like "firebase-admin in package.json".
    pub seen: String,
    /// What to do about it.
    pub fix: &'static str,
}

struct Facts {
    /// Dependency names, lowercase, from every manifest found.
    deps: BTreeSet<String>,
    /// Which manifest each came from, for the message.
    dep_file: Vec<(String, &'static str)>,
    /// Env variable names in the env files.
    vars: BTreeSet<String>,
    wrangler: String,
}

const MANIFESTS: &[&str] = &[
    "package.json",
    "requirements.txt",
    "pyproject.toml",
    "Pipfile",
    "Gemfile",
    "go.mod",
    "composer.json",
    "Cargo.toml",
];

fn facts(project: &Project) -> Facts {
    let mut deps = BTreeSet::new();
    let mut dep_file = vec![];
    for m in MANIFESTS {
        let Ok(text) = std::fs::read_to_string(project.root.join(m)) else {
            continue;
        };
        let found: Vec<String> = if *m == "package.json" || *m == "composer.json" {
            serde_json::from_str::<serde_json::Value>(&text)
                .ok()
                .map(|v| {
                    ["dependencies", "devDependencies", "require"]
                        .iter()
                        .filter_map(|k| v.get(*k).and_then(|d| d.as_object()))
                        .flat_map(|o| o.keys().map(|k| k.to_lowercase()))
                        .collect()
                })
                .unwrap_or_default()
        } else {
            // Good enough for every other format: the words that look like package names.
            text.to_lowercase()
                .split(|c: char| !(c.is_ascii_alphanumeric() || "-_.".contains(c)))
                .filter(|w| !w.is_empty())
                .map(str::to_string)
                .collect()
        };
        for d in found {
            if deps.insert(d.clone()) {
                dep_file.push((d, *m));
            }
        }
    }
    let mut vars = BTreeSet::new();
    for rel in &project.config.env.files {
        if let Ok(text) = std::fs::read_to_string(project.path(rel)) {
            vars.extend(crate::envfiles::parse(&text).into_keys());
        }
    }
    let wrangler = ["wrangler.toml", "wrangler.json", "wrangler.jsonc"]
        .iter()
        .filter_map(|f| std::fs::read_to_string(project.root.join(f)).ok())
        .collect::<Vec<_>>()
        .join("\n");
    Facts {
        deps,
        dep_file,
        vars,
        wrangler,
    }
}

impl Facts {
    /// The first dependency matching one of `names`, as "name in file".
    fn dep(&self, names: &[&str]) -> Option<String> {
        names.iter().find_map(|n| {
            self.deps.contains(*n).then(|| {
                let file = self
                    .dep_file
                    .iter()
                    .find(|(d, _)| d == n)
                    .map_or("dependencies", |(_, f)| f);
                format!("{n} in {file}")
            })
        })
    }

    /// The first env variable starting with one of `prefixes`.
    fn var(&self, prefixes: &[&str]) -> Option<String> {
        self.vars
            .iter()
            .find(|v| prefixes.iter().any(|p| v.starts_with(p)))
            .map(|v| format!("{v} in the env files"))
    }
}

/// A custom source whose name or save command mentions one of `words`.
fn custom_covers(project: &Project, words: &[&str]) -> bool {
    project.config.custom.iter().any(|s| {
        let t = format!("{} {}", s.name, s.save).to_lowercase();
        words.iter().any(|w| t.contains(w))
    })
}

const CUSTOM: &str = "add a custom source (ask your agent: it has the undo_add_source tool), or a [[custom]] entry in undoable.toml";
const RE_INIT: &str = "add it to undoable.toml: [[database]] with kind and url = \"env:<the variable holding its URL>\"";

pub fn findings(project: &Project) -> Vec<Finding> {
    let f = facts(project);
    let mut out = vec![];
    let has_db = |k: DatabaseKind| project.config.database.iter().any(|d| d.kind == k);

    // Databases undoable has a driver for, used but not configured.
    let drivers: &[(&'static str, DatabaseKind, &[&str], &[&str])] = &[
        (
            "postgres",
            DatabaseKind::Postgres,
            &[
                "pg",
                "postgres",
                "psycopg2",
                "psycopg",
                "psycopg2-binary",
                "asyncpg",
                "@neondatabase/serverless",
                "@vercel/postgres",
                "pgx",
            ],
            &["POSTGRES_URL", "PGHOST", "NEON_DATABASE_URL"],
        ),
        (
            "mysql",
            DatabaseKind::Mysql,
            &[
                "mysql2",
                "mysql",
                "pymysql",
                "mysqlclient",
                "@planetscale/database",
            ],
            &["MYSQL_URL", "MYSQL_HOST", "PLANETSCALE_"],
        ),
        (
            "redis",
            DatabaseKind::Redis,
            &[
                "redis",
                "ioredis",
                "@upstash/redis",
                "@vercel/kv",
                "bullmq",
                "go-redis",
            ],
            &["REDIS_", "UPSTASH_REDIS", "KV_URL", "VALKEY_URL"],
        ),
        (
            "mongodb",
            DatabaseKind::Mongodb,
            &["mongodb", "mongoose", "pymongo", "motor", "mongoid"],
            &["MONGODB_", "MONGO_"],
        ),
    ];
    for (what, kind, deps, vars) in drivers {
        if has_db(*kind) {
            continue;
        }
        if let Some(seen) = f.dep(deps).or_else(|| f.var(vars)) {
            out.push(Finding {
                what,
                seen,
                fix: RE_INIT,
            });
        }
    }

    // Data with no driver: a custom source.
    let external: &[Rule] = &[
        (
            "firestore",
            &[
                "firebase-admin",
                "@google-cloud/firestore",
                "google-cloud-firestore",
                "firebase_admin",
            ],
            &["FIREBASE_", "FIRESTORE_"],
            &["firestore", "firebase"],
        ),
        (
            "s3",
            &[
                "@aws-sdk/client-s3",
                "aws-sdk",
                "boto3",
                "aws-sdk-s3",
                "minio",
            ],
            &["S3_", "AWS_S3_", "AWS_BUCKET"],
            &["s3"],
        ),
        (
            "supabase storage",
            &[],
            &["SUPABASE_STORAGE", "STORAGE_BUCKET"],
            &["storage", "supabase"],
        ),
        (
            "search index",
            &[
                "algoliasearch",
                "meilisearch",
                "typesense",
                "@elastic/elasticsearch",
                "elasticsearch",
                "@opensearch-project/opensearch",
            ],
            &["ALGOLIA_", "MEILI", "TYPESENSE_", "ELASTIC", "OPENSEARCH_"],
            &[
                "algolia",
                "meili",
                "typesense",
                "elastic",
                "opensearch",
                "search",
            ],
        ),
        (
            "vector database",
            &[
                "@pinecone-database/pinecone",
                "pinecone-client",
                "pinecone",
                "@qdrant/js-client-rest",
                "qdrant-client",
                "weaviate-client",
                "chromadb",
            ],
            &["PINECONE_", "QDRANT_", "WEAVIATE_"],
            &["pinecone", "qdrant", "weaviate", "chroma", "vector"],
        ),
    ];
    for (what, deps, vars, words) in external {
        if custom_covers(project, words) {
            continue;
        }
        if let Some(seen) = f.dep(deps).or_else(|| f.var(vars)) {
            out.push(Finding {
                what,
                seen,
                fix: CUSTOM,
            });
        }
    }

    // Cloudflare bindings that live remotely.
    for (key, what) in [
        ("r2_buckets", "cloudflare r2"),
        ("kv_namespaces", "cloudflare kv"),
    ] {
        if f.wrangler.contains(key)
            && !custom_covers(project, &[what.split(' ').nth(1).unwrap_or(what)])
        {
            out.push(Finding {
                what,
                seen: format!("{key} in wrangler config"),
                fix: CUSTOM,
            });
        }
    }

    let volumes = crate::infra::compose_volumes(&project.root);
    if !volumes.is_empty() && project.config.database.is_empty() {
        out.push(Finding {
            what: "docker volumes",
            seen: format!("{} in the compose file", volumes.join(", ")),
            fix: "save the database inside them through its URL: add a [[database]] entry to undoable.toml",
        });
    }
    out
}

pub fn text(project: &Project) -> String {
    let list = findings(project);
    if list.is_empty() {
        return format!("{} nothing unprotected found\n", ui::ok("✓"));
    }
    let mut out = format!("{}\n", ui::bold("Not protected yet"));
    for f in &list {
        out += &format!("  {} {:<16} {}\n", ui::warn("!"), f.what, ui::dim(&f.seen));
        out += &format!("    {:<16} {}\n", "", f.fix);
    }
    out
}
