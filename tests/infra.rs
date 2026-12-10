//! End to end tests for the infra layer with real Terraform. Only the built in `terraform_data`
//! resource is used, so nothing is downloaded. Skipped when terraform is not on PATH.

#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::process::{Command, Output};

fn undo(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_undo"))
        .args(args)
        .current_dir(dir)
        .env("NO_COLOR", "1")
        .env("UNDOABLE_NO_SCHEDULE", "1")
        .env("UNDOABLE_NO_BACKGROUND", "1")
        .env(
            "UNDOABLE_CONFIG_DIR",
            dir.join(".git").join("undoable-test-config"),
        )
        .env_remove("CLAUDECODE")
        .output()
        .unwrap()
}

fn ok(dir: &Path, args: &[&str]) -> String {
    let out = undo(dir, args);
    assert!(
        out.status.success(),
        "undo {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn tf(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("terraform")
        .args(args)
        .current_dir(dir)
        .env("TF_IN_AUTOMATION", "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "terraform {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn has_terraform() -> bool {
    Command::new("terraform").arg("version").output().is_ok()
}

const MAIN: &str = r#"
resource "terraform_data" "web" {
  input = "web"
}
resource "terraform_data" "db" {
  triggers_replace = ["v1"]
  input            = "s3cr3t-value"
}
"#;

/// A git repo with Terraform in `infra/` (or the root), applied, and `undo init` run.
fn project(sub: &str) -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let git = |args: &[&str]| {
        assert!(
            Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .current_dir(d)
                .status()
                .unwrap()
                .success()
        )
    };
    git(&["init", "-q"]);
    let infra = d.join(sub);
    std::fs::create_dir_all(&infra).unwrap();
    std::fs::write(infra.join("main.tf"), MAIN).unwrap();
    std::fs::write(
        d.join(".gitignore"),
        ".terraform/\n*.tfstate\n*.tfstate.*\n",
    )
    .unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "init"]);
    tf(&infra, &["init", "-input=false", "-no-color"]);
    tf(
        &infra,
        &["apply", "-auto-approve", "-input=false", "-no-color"],
    );
    let out = ok(d, &["init"]);
    assert!(out.contains("infra") && out.contains("terraform"), "{out}");
    (tmp, infra)
}

fn state_list(infra: &Path) -> Vec<String> {
    let mut v: Vec<String> = tf(infra, &["state", "list"])
        .lines()
        .map(String::from)
        .collect();
    v.sort();
    v
}

#[test]
fn state_rm_by_an_agent_is_undone() {
    if !has_terraform() {
        return;
    }
    let (tmp, infra) = project("infra");
    let d = tmp.path();
    let toml = std::fs::read_to_string(d.join("undoable.toml")).unwrap();
    assert!(
        toml.contains("tool = \"terraform\"") && toml.contains("dir = \"infra\""),
        "{toml}"
    );

    // The agent drops a resource from the state.
    tf(&infra, &["state", "rm", "terraform_data.db"]);
    assert_eq!(state_list(&infra), ["terraform_data.web"]);

    let diff = ok(d, &["diff"]);
    assert!(diff.contains("removed terraform_data.db"), "{diff}");
    assert!(
        !diff.contains("s3cr3t"),
        "state values must never be printed: {diff}"
    );

    let out = ok(d, &["to", "last"]);
    assert!(out.contains("state put back"), "{out}");
    assert!(!out.contains("s3cr3t"), "{out}");
    assert_eq!(
        state_list(&infra),
        ["terraform_data.db", "terraform_data.web"]
    );
    // Real resources match the code again: nothing to do.
    let plan = Command::new("terraform")
        .args(["plan", "-detailed-exitcode", "-input=false", "-no-color"])
        .current_dir(&infra)
        .output()
        .unwrap();
    assert_eq!(
        plan.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&plan.stdout)
    );
    assert!(ok(d, &["diff"]).contains("Nothing changed"));

    // Saved state is stored compressed in .undoable, never as plain files elsewhere.
    assert!(ok(d, &["verify"]).contains("state intact"));
}

#[test]
fn destroyed_resources_get_the_plan_step() {
    if !has_terraform() {
        return;
    }
    let (tmp, infra) = project(".");
    let d = tmp.path();
    // The agent edits the code and applies: the db resource is destroyed and replaced.
    std::fs::write(infra.join("main.tf"), MAIN.replace("v1", "v2")).unwrap();
    tf(
        &infra,
        &["apply", "-auto-approve", "-input=false", "-no-color"],
    );

    let diff = ok(d, &["diff"]);
    assert!(
        diff.contains("changed terraform_data.db") && diff.contains("main.tf"),
        "{diff}"
    );

    let out = ok(d, &["to", "last"]);
    assert!(
        out.contains("terraform plan") && out.contains("terraform apply"),
        "{out}"
    );
    assert!(
        !out.contains("state put back"),
        "real changes must never be pushed: {out}"
    );
    assert_eq!(
        std::fs::read_to_string(infra.join("main.tf")).unwrap(),
        MAIN
    );
    // Infrastructure itself was not touched: still the replaced resource until you apply.
    let plan = Command::new("terraform")
        .args(["plan", "-detailed-exitcode", "-input=false", "-no-color"])
        .current_dir(&infra)
        .output()
        .unwrap();
    assert_eq!(plan.status.code(), Some(2), "a plan is needed");
}
