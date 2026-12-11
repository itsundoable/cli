//! Custom sources: data undoable has no driver for (Firestore, S3, a search index, an internal API).
//!
//! The project says how to export the data into a folder and how to import it back. The folder is
//! stored like the files layer, so only what changed takes space, and it travels encrypted offsite.
//!
//! The commands come from `undoable.toml`, which anyone can commit to a repo. So they only run once
//! approved on this machine, and approval is kept outside the project where a repo cannot plant it.
//! Their output is never shown: exports often hold customer data and tokens.

use crate::objects::Objects;
use crate::store::{Layer, Project, Savepoint};
use crate::{envfiles, files, ui};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CustomSource {
    pub name: String,
    /// Writes the data into `{dir}`.
    pub save: String,
    /// Reads the data back from `{dir}`.
    pub restore: String,
    /// Optional: exits 0 when `{dir}` holds a good export.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,
    /// Names of variables the commands need. Values come from the environment or the env files,
    /// never from this file.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<String>,
    /// Seconds before a command is stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u64>,
}

impl CustomSource {
    fn fingerprint(&self) -> String {
        let bytes = serde_json::to_vec(self).unwrap_or_default();
        blake3::hash(&bytes).to_hex().to_string()
    }

    fn limit(&self) -> Duration {
        Duration::from_secs(self.timeout.unwrap_or(600).clamp(5, 6 * 3600))
    }
}

// ---------------------------------------------------------------------------------------------
// Approval, per machine

fn approvals_path() -> Result<PathBuf> {
    Ok(crate::cloud::config_dir()?.join("approved-sources.json"))
}

fn project_key(project: &Project) -> String {
    project
        .root
        .canonicalize()
        .unwrap_or_else(|_| project.root.clone())
        .to_string_lossy()
        .into_owned()
}

type Approvals = BTreeMap<String, BTreeMap<String, String>>;

fn load_approvals() -> Approvals {
    approvals_path()
        .ok()
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub fn is_approved(project: &Project, src: &CustomSource) -> bool {
    load_approvals()
        .get(&project_key(project))
        .and_then(|m| m.get(&src.name))
        .is_some_and(|f| *f == src.fingerprint())
}

fn approve(project: &Project, src: &CustomSource) -> Result<()> {
    let path = approvals_path()?;
    let mut all = load_approvals();
    all.entry(project_key(project))
        .or_default()
        .insert(src.name.clone(), src.fingerprint());
    if let Some(dir) = path.parent() {
        crate::store::private_dir(dir)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&all)?)?;
    crate::store::set_mode(&tmp, 0o600)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// `undo approve`: shows each command that is new or changed and asks. Only in a terminal, so an
/// agent cannot approve commands for you.
pub fn approve_cmd(project: &Project) -> Result<i32> {
    use std::io::{IsTerminal, Write};
    let waiting: Vec<&CustomSource> = project
        .config
        .custom
        .iter()
        .filter(|s| !is_approved(project, s))
        .collect();
    if waiting.is_empty() {
        println!("{} every custom source is approved", ui::ok("✓"));
        return Ok(0);
    }
    if !std::io::stdin().is_terminal() {
        bail!(
            "approving runs commands on this machine, so it has to be you, in a terminal: run `undo approve`"
        );
    }
    for src in waiting {
        println!("\n{} {}", ui::bold("custom"), ui::bold(&src.name));
        println!("  save     {}", src.save);
        println!("  restore  {}", src.restore);
        if let Some(c) = &src.check {
            println!("  check    {c}");
        }
        if !src.env.is_empty() {
            println!("  env      {}", src.env.join(", "));
        }
        print!("Run these on every save and undo? Type yes: ");
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if answer.trim().eq_ignore_ascii_case("yes") {
            approve(project, src)?;
            println!("{} {} approved", ui::ok("✓"), src.name);
        } else {
            println!(
                "{}",
                ui::dim("Skipped. It is left out of savepoints until approved.")
            );
        }
    }
    Ok(0)
}

// ---------------------------------------------------------------------------------------------
// Running the commands

fn shell_quote(s: &str) -> String {
    if cfg!(windows) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// Values worth hiding from error messages: the declared variables and everything in the env files.
fn secrets(project: &Project, src: &CustomSource) -> Vec<String> {
    let mut out: Vec<String> = src
        .env
        .iter()
        .filter_map(|n| envfiles::lookup(project, n))
        .collect();
    for rel in &project.config.env.files {
        if let Ok(text) = std::fs::read_to_string(project.path(rel)) {
            out.extend(envfiles::parse(&text).into_values());
        }
    }
    out.retain(|v| v.len() >= 6);
    out.sort_by_key(|v| std::cmp::Reverse(v.len()));
    out
}

fn mask(text: &str, secrets: &[String]) -> String {
    let mut t = text.to_string();
    for s in secrets {
        t = t.replace(s.as_str(), "***");
    }
    t
}

/// Runs one command with `{dir}` filled in. Output is kept, never printed; on failure the error
/// names the last line of it with secret values hidden.
fn run(project: &Project, src: &CustomSource, what: &str, cmd: &str, dir: &Path) -> Result<()> {
    let line = cmd.replace("{dir}", &shell_quote(&dir.to_string_lossy()));
    let mut c = if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.args(["/C", &line]);
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", &line]);
        c
    };
    c.current_dir(&project.root)
        .env("UNDOABLE_DIR", dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for name in &src.env {
        if std::env::var_os(name).is_none()
            && let Some(v) = envfiles::lookup(project, name)
        {
            c.env(name, v);
        }
    }
    let mut child = c
        .spawn()
        .with_context(|| format!("could not start the {what} command"))?;
    // Drain both pipes on threads so a chatty command never blocks on a full pipe.
    let mut out = child.stdout.take();
    let mut err = child.stderr.take();
    let t_out = std::thread::spawn(move || {
        let mut b = vec![];
        if let Some(o) = out.as_mut() {
            let _ = o.read_to_end(&mut b);
        }
        b
    });
    let t_err = std::thread::spawn(move || {
        let mut b = vec![];
        if let Some(e) = err.as_mut() {
            let _ = e.read_to_end(&mut b);
        }
        b
    });
    let start = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break Some(s);
        }
        if start.elapsed() > src.limit() {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let stdout = t_out.join().unwrap_or_default();
    let stderr = t_err.join().unwrap_or_default();
    match status {
        None => bail!(
            "the {what} command took over {}s and was stopped",
            src.limit().as_secs()
        ),
        Some(s) if s.success() => Ok(()),
        Some(s) => {
            let text = String::from_utf8_lossy(if stderr.is_empty() { &stdout } else { &stderr })
                .into_owned();
            let last = text
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("")
                .trim();
            let mut last = mask(last, &secrets(project, src));
            if last.len() > 200 {
                let mut cut = 200;
                while !last.is_char_boundary(cut) {
                    cut -= 1;
                }
                last.truncate(cut);
                last.push('…');
            }
            bail!(
                "the {what} command failed ({}){}",
                s.code()
                    .map_or("stopped".to_string(), |c| format!("exit {c}")),
                if last.is_empty() {
                    String::new()
                } else {
                    format!(": {last}")
                }
            )
        }
    }
}

/// A fresh private folder under `.undoable/tmp`, removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new(project: &Project, name: &str) -> Result<Self> {
        let mut r = [0u8; 6];
        let _ = getrandom::getrandom(&mut r);
        let base = project.data_dir().join("tmp");
        crate::store::private_dir(&base)?;
        let dir = base.join(format!("custom-{name}-{}", crate::offsite::hex(&r)));
        crate::store::private_dir(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = make_writable(&self.0);
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Stored folders come back with their saved modes, which may be read only.
fn make_writable(dir: &Path) -> Result<()> {
    for e in std::fs::read_dir(dir)?.flatten() {
        let p = e.path();
        let ft = e.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        let _ = crate::store::set_mode(&p, if ft.is_dir() { 0o700 } else { 0o600 });
        if ft.is_dir() {
            make_writable(&p)?;
        }
    }
    Ok(())
}

/// Runs the export (and the check) and stores the folder.
fn export(project: &Project, objs: &Objects, src: &CustomSource) -> Result<files::Snapshot> {
    let tmp = TempDir::new(project, &src.name)?;
    run(project, src, "save", &src.save, &tmp.0)?;
    if let Some(check) = &src.check {
        run(project, src, "check", check, &tmp.0)?;
    }
    let snap = files::capture_dir(objs, &tmp.0)?;
    if snap.files == 0 {
        bail!("the save command wrote nothing into {{dir}}");
    }
    Ok(snap)
}

// ---------------------------------------------------------------------------------------------
// Layer

/// Saves each approved source. One that fails or is not approved is left out with a note, so the
/// rest of the savepoint is still made.
pub fn save(project: &Project, objs: &Objects) -> Vec<Layer> {
    let mut out = vec![];
    for src in &project.config.custom {
        if !is_approved(project, src) {
            eprintln!(
                "{} custom {} not saved: approve it first with `undo approve`",
                ui::warn("!"),
                src.name
            );
            continue;
        }
        match export(project, objs, src) {
            Ok(snap) => out.push(Layer::Custom {
                name: src.name.clone(),
                root: snap.root,
                files: snap.files,
                bytes: snap.bytes,
            }),
            Err(e) => eprintln!("{} custom {} not saved: {e:#}", ui::warn("!"), src.name),
        }
    }
    out
}

/// `undo to` for one custom source: writes the stored folder out and runs the restore command.
pub fn go_to(
    project: &Project,
    layer: &Layer,
    safety: &Savepoint,
) -> Result<(String, Vec<String>)> {
    let Layer::Custom {
        name, root, files, ..
    } = layer
    else {
        bail!("not a custom layer");
    };
    let Some(src) = project.config.custom.iter().find(|s| &s.name == name) else {
        return Ok((
            "left as is".into(),
            vec![format!(
                "custom {name} is no longer in undoable.toml, so it was left as is"
            )],
        ));
    };
    if !is_approved(project, src) {
        return Ok((
            "left as is".into(),
            vec![format!(
                "custom {name}: its commands changed and are not approved yet. Run `undo approve`, then go back again"
            )],
        ));
    }
    let now = safety.layers.iter().find_map(|l| match l {
        Layer::Custom { name: n, root, .. } if n == name => Some(root),
        _ => None,
    });
    if now == Some(root) {
        return Ok(("no changes".into(), vec![]));
    }
    let objs = Objects::open(project)?;
    let tmp = TempDir::new(project, name)?;
    files::materialize(&objs, root, &tmp.0)?;
    run(project, src, "restore", &src.restore, &tmp.0)?;
    let mut notes = vec![];
    if now.is_none() {
        notes.push(format!(
            "custom {name}: the current data could not be exported first, so going back cannot be undone for it"
        ));
    }
    Ok((
        format!(
            "put back ({files} {})",
            if *files == 1 { "file" } else { "files" }
        ),
        notes,
    ))
}

pub fn verify(project: &Project, layer: &Layer) -> Result<String> {
    let Layer::Custom {
        root, files, bytes, ..
    } = layer
    else {
        bail!("not a custom layer");
    };
    files::verify_tree(&Objects::open(project)?, root, *files, *bytes)
}

// ---------------------------------------------------------------------------------------------
// Adding one (the `undo_add_source` tool)

fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 40
        && n.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

fn valid_var(n: &str) -> bool {
    let mut c = n.chars();
    c.next().is_some_and(|f| f.is_ascii_uppercase() || f == '_')
        && c.all(|x| x.is_ascii_uppercase() || x.is_ascii_digit() || x == '_')
}

fn toml_str(s: &str) -> String {
    toml::Value::String(s.to_string()).to_string()
}

pub fn toml_block(src: &CustomSource) -> String {
    let mut t = format!(
        "\n[[custom]]\nname = {}\nsave = {}\nrestore = {}\n",
        toml_str(&src.name),
        toml_str(&src.save),
        toml_str(&src.restore)
    );
    if let Some(c) = &src.check {
        t += &format!("check = {}\n", toml_str(c));
    }
    if !src.env.is_empty() {
        let names: Vec<String> = src.env.iter().map(|n| toml_str(n)).collect();
        t += &format!("env = [{}]\n", names.join(", "));
    }
    if let Some(s) = src.timeout {
        t += &format!("timeout = {s}\n");
    }
    t
}

/// Checks a new source, runs its export once, then adds it to `undoable.toml`. It is not
/// approved here: this is how an agent adds a source, and commands that run on every save
/// from now on need the person, in a terminal (`undo approve`).
/// The restore command is not run: that would overwrite live data with itself.
pub fn add(project: &Project, src: CustomSource) -> Result<String> {
    if !valid_name(&src.name) {
        bail!("name must be lowercase letters, digits, - or _ (up to 40)");
    }
    if project.config.custom.iter().any(|s| s.name == src.name) {
        bail!("there is already a custom source named {}", src.name);
    }
    for (what, cmd) in [("save", &src.save), ("restore", &src.restore)] {
        if !cmd.contains("{dir}") {
            bail!(
                "the {what} command must use {{dir}}, the folder the data goes into or comes from"
            );
        }
    }
    if let Some(bad) = src.env.iter().find(|n| !valid_var(n)) {
        bail!("{bad} is not a variable name. env lists names like FIREBASE_TOKEN, never values");
    }
    let all_cmds = format!(
        "{}\n{}\n{}",
        src.save,
        src.restore,
        src.check.as_deref().unwrap_or("")
    );
    if secrets(project, &src)
        .iter()
        .any(|v| v.len() >= 8 && all_cmds.contains(v.as_str()))
    {
        bail!(
            "a command holds a secret value from the env files. Use the variable instead (like $API_KEY) and list its name in env"
        );
    }
    let objs = Objects::open(project)?;
    project.ensure_data_dir()?;
    let snap = export(project, &objs, &src).context("the test export failed, nothing was added")?;

    let path = project.root.join(crate::config::CONFIG_FILE);
    let mut text = std::fs::read_to_string(&path)?;
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text += &toml_block(&src);
    // Make sure the file still loads before writing it.
    toml::from_str::<crate::config::Config>(&text)
        .context("the new entry would break undoable.toml")?;
    std::fs::write(&path, text)?;
    Ok(format!(
        "Added custom source {} to {}. Test export: {} {}, {}. It is not part of savepoints yet: \
         its commands run on every save, so the user has to approve them first. Ask the user to \
         run `undo approve` in their terminal; you cannot do it for them.",
        src.name,
        crate::config::CONFIG_FILE,
        snap.files,
        if snap.files == 1 { "file" } else { "files" },
        files::size_text(snap.bytes)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_quoting() {
        assert!(valid_name("firestore") && valid_name("s3-uploads"));
        assert!(!valid_name("Fire store") && !valid_name("../x") && !valid_name(""));
        assert!(valid_var("FIREBASE_TOKEN") && valid_var("_X1"));
        assert!(!valid_var("sk_live_123") && !valid_var("1A"));
        #[cfg(unix)]
        assert_eq!(shell_quote("/a b/it's"), "'/a b/it'\\''s'");
        assert_eq!(
            mask("token abcdef123 failed", &["abcdef123".into()]),
            "token *** failed"
        );
    }

    #[test]
    fn block_round_trips() {
        let src = CustomSource {
            name: "search".into(),
            save: "elasticdump --input=$ES_URL/items --output={dir}/items.json".into(),
            restore: "elasticdump --input={dir}/items.json --output=$ES_URL/items".into(),
            check: Some("test -s {dir}/items.json".into()),
            env: vec!["ES_URL".into()],
            timeout: None,
        };
        #[derive(Deserialize)]
        struct W {
            custom: Vec<CustomSource>,
        }
        let w: W = toml::from_str(&toml_block(&src)).unwrap();
        assert_eq!(w.custom, vec![src]);
    }
}
