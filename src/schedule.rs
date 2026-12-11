//! `undo schedule`: a daily savepoint, offsite copy and restore check, without anyone remembering.
//! Uses the user's crontab on macOS and Linux (one line per project, marked so it can be found
//! again) and Task Scheduler on Windows (one task per project).

use crate::store::Project;
use crate::ui;
use anyhow::{Context, Result, bail};
use std::io::Write;
use std::process::{Command, Stdio};

/// Ends the cron line. `%` is escaped there too: cron turns a bare one into a line break even
/// inside a shell comment.
fn mark(project: &Project) -> String {
    format!(
        "# undoable:{}",
        project.root.display().to_string().replace('%', "\\%")
    )
}

/// Shell quoting, plus `%`, which cron would otherwise turn into a newline.
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''").replace('%', "\\%"))
}

fn read() -> Result<String> {
    let out = Command::new("crontab")
        .arg("-l")
        .output()
        .context("crontab is not available on this machine")?;
    // "no crontab for user" is an empty crontab.
    Ok(if out.status.success() {
        String::from_utf8_lossy(&out.stdout).into()
    } else {
        String::new()
    })
}

fn write(text: &str) -> Result<()> {
    let mut child = Command::new("crontab")
        .arg("-")
        .stdin(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .context("crontab has no stdin")?
        .write_all(text.as_bytes())?;
    if !child.wait()?.success() {
        bail!("crontab refused the new schedule");
    }
    Ok(())
}

fn without(text: &str, mark: &str) -> String {
    text.lines()
        .filter(|l| !l.ends_with(mark))
        .map(|l| format!("{l}\n"))
        .collect()
}

/// Spread projects over the night so they do not all run at once.
fn minute(project: &Project) -> u32 {
    project
        .root
        .to_string_lossy()
        .bytes()
        .fold(7u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32))
        % 60
}

fn hash(project: &Project) -> u32 {
    project
        .root
        .to_string_lossy()
        .bytes()
        .fold(7u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32))
}

/// Windows Task Scheduler name for this project.
fn task_name(project: &Project) -> String {
    let folder = project
        .root
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    format!("Undoable daily {folder} {:08x}", hash(project))
}

fn schtasks(args: &[&str]) -> Result<bool> {
    let out = Command::new("schtasks")
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("schtasks is not available")?;
    Ok(out.success())
}

pub fn is_on(project: &Project) -> bool {
    if cfg!(windows) {
        return schtasks(&["/Query", "/TN", &task_name(project)]).unwrap_or(false);
    }
    read().is_ok_and(|t| t.lines().any(|l| l.ends_with(&mark(project))))
}

pub fn on(project: &Project) -> Result<String> {
    let at = format!("{:02}:{:02}", 3, minute(project));
    if cfg!(windows) {
        let exe = std::env::current_exe()?.to_string_lossy().to_string();
        let run = format!("\"{exe}\" daily --dir \"{}\"", project.root.display());
        if !schtasks(&[
            "/Create",
            "/F",
            "/SC",
            "DAILY",
            "/ST",
            &at,
            "/TN",
            &task_name(project),
            "/TR",
            &run,
        ])? {
            bail!("Task Scheduler refused the daily task");
        }
        return Ok(at);
    }
    let exe = std::env::current_exe()?.to_string_lossy().to_string();
    let root = project.root.to_string_lossy();
    if [&exe, &*root].iter().any(|s| s.contains(['\n', '\r'])) {
        bail!("this folder's path has a line break, so it cannot be scheduled");
    }
    let m = mark(project);
    let line = format!(
        "{} 3 * * * cd {} && {} daily >> .undoable/daily.log 2>&1 {m}\n",
        minute(project),
        quote(&project.root.to_string_lossy()),
        quote(&exe)
    );
    let current = read()?;
    write(&(without(&current, &m) + &line))?;
    Ok(at)
}

pub fn off(project: &Project) -> Result<()> {
    if cfg!(windows) {
        schtasks(&["/Delete", "/F", "/TN", &task_name(project)])?;
    } else {
        let current = read()?;
        write(&without(&current, &mark(project)))?;
    }
    println!("{} daily savepoints are off for this project", ui::ok("✓"));
    Ok(())
}
