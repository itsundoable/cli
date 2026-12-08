//! Code layer: a git commit of the whole working tree, made with a separate index so the
//! user's branch, staging area and stash are never touched. Kept alive by `refs/undoable/<id>`.

use crate::store::{Layer, Project};
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::Command;

fn git(dir: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("-C").arg(dir);
    c.env("GIT_AUTHOR_NAME", "undoable")
        .env("GIT_AUTHOR_EMAIL", "undo@undoable.dev");
    c.env("GIT_COMMITTER_NAME", "undoable")
        .env("GIT_COMMITTER_EMAIL", "undo@undoable.dev");
    c
}

fn run(mut c: Command) -> Result<String> {
    let out = c.output().context("could not run git. Is it installed?")?;
    if !out.status.success() {
        bail!("git: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

pub fn is_repo(dir: &Path) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn toplevel(project: &Project) -> Result<PathBuf> {
    Ok(PathBuf::from(run({
        let mut c = git(&project.root);
        c.args(["rev-parse", "--show-toplevel"]);
        c
    })?))
}

/// Files that other layers own. Leaving them out keeps `undo to` from fighting itself.
fn owned_paths(project: &Project) -> Vec<String> {
    let mut out = vec![crate::config::DATA_DIR.to_string()];
    out.extend(project.config.env.files.iter().cloned());
    out.extend(project.config.files.paths.iter().cloned());
    for db in &project.config.database {
        if let Some(p) = &db.path {
            for suffix in ["", "-wal", "-shm", "-journal"] {
                out.push(format!("{p}{suffix}"));
            }
        }
    }
    out.extend(crate::infra::owned_paths(&project.config.infra));
    out
}

fn tree_of_worktree(project: &Project, tag: &str) -> Result<String> {
    let index = project.data_dir().join(format!("index-{tag}"));
    let _ = std::fs::remove_file(&index);
    let mut add = git(&project.root);
    add.env("GIT_INDEX_FILE", &index)
        .args(["add", "--all", "--", "."])
        .arg(format!(":(exclude){}", crate::config::DATA_DIR));
    let mut drop = git(&project.root);
    drop.env("GIT_INDEX_FILE", &index)
        .args(["rm", "-r", "-q", "--cached", "--ignore-unmatch", "--"])
        .args(owned_paths(project));
    let result = run(add).and_then(|_| run(drop)).and_then(|_| {
        run({
            let mut c = git(&project.root);
            c.env("GIT_INDEX_FILE", &index).arg("write-tree");
            c
        })
    });
    let _ = std::fs::remove_file(&index);
    result
}

pub fn save(project: &Project, id: &str, message: &str) -> Result<Layer> {
    let tree = tree_of_worktree(project, id)?;
    let head = run({
        let mut c = git(&project.root);
        c.args(["rev-parse", "--verify", "-q", "HEAD"]);
        c
    })
    .ok()
    .filter(|s| !s.is_empty());
    let mut commit = git(&project.root);
    commit.args([
        "commit-tree",
        &tree,
        "-m",
        &format!("undoable {id}: {message}"),
    ]);
    if let Some(h) = &head {
        commit.args(["-p", h]);
    }
    let commit = run(commit)?;
    run({
        let mut c = git(&project.root);
        c.args(["update-ref", &format!("refs/undoable/{id}"), &commit]);
        c
    })?;
    let files = run({
        let mut c = git(&project.root);
        c.args(["ls-tree", "-r", "--name-only", &tree]);
        c
    })?
    .lines()
    .filter(|l| !l.is_empty())
    .count();
    Ok(Layer::Code {
        commit,
        head,
        files,
    })
}

/// Changes from the savepoint to now, as (status letter, path). A = added since, D = deleted since, M = changed.
pub fn diff(project: &Project, commit: &str) -> Result<Vec<(char, String)>> {
    let now = tree_of_worktree(project, "diff")?;
    let out = run({
        let mut c = git(&project.root);
        c.args(["diff", "--name-status", "--no-renames", commit, &now]);
        c
    })?;
    Ok(out
        .lines()
        .filter_map(|l| {
            let (s, p) = l.split_once('\t')?;
            Some((s.chars().next()?, p.to_string()))
        })
        .collect())
}

pub struct CodeRestore {
    pub written: usize,
    pub removed: usize,
}

/// Makes the working tree match `target`. `current` is a commit of the tree as it is now
/// (the automatic savepoint taken just before), used to find files that must be removed.
pub fn restore(project: &Project, target: &str, current: &str) -> Result<CodeRestore> {
    let top = toplevel(project)?;
    let added = run({
        let mut c = git(&top);
        c.args([
            "diff",
            "--name-only",
            "--no-renames",
            "--diff-filter=A",
            target,
            current,
        ]);
        c
    })?;
    let mut removed = 0;
    for rel in added.lines().filter(|l| !l.is_empty()) {
        let path = top.join(rel);
        if std::fs::remove_file(&path).is_ok() {
            removed += 1;
            let mut dir = path.parent();
            while let Some(d) = dir {
                if d == project.root || d == top || std::fs::remove_dir(d).is_err() {
                    break;
                }
                dir = d.parent();
            }
        }
    }
    let index = project.data_dir().join("index-restore");
    let _ = std::fs::remove_file(&index);
    let result = run({
        let mut c = git(&top);
        c.env("GIT_INDEX_FILE", &index).args(["read-tree", target]);
        c
    })
    .and_then(|_| {
        run({
            let mut c = git(&top);
            c.env("GIT_INDEX_FILE", &index)
                .args(["checkout-index", "--all", "--force"]);
            c
        })
    });
    let _ = std::fs::remove_file(&index);
    result?;
    let written = run({
        let mut c = git(&top);
        c.args(["ls-tree", "-r", "--name-only", target]);
        c
    })?
    .lines()
    .filter(|l| !l.is_empty())
    .count();
    Ok(CodeRestore { written, removed })
}
