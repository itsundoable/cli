//! Infra layer: Terraform, OpenTofu and Pulumi state.
//!
//! Saving stores the state exactly as the tool reports it (`terraform state pull`, `pulumi stack
//! export`) in `.undoable/objects`, so identical state is kept once. State often holds secrets: it
//! never leaves `.undoable` except inside encrypted offsite copies, and nothing here prints it.
//!
//! Going back never touches real infrastructure. If only the state changed (`state rm`, `state mv`)
//! and the resources still exist, the saved state is pushed back. Anything else gets the one
//! command to run next: `terraform plan`, then `terraform apply`.

use crate::objects::Objects;
use crate::store::{self, Layer, Project, Savepoint};
use crate::ui;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tool {
    Terraform,
    Tofu,
    Pulumi,
}

impl Tool {
    pub fn bin(self) -> &'static str {
        match self {
            Tool::Terraform => "terraform",
            Tool::Tofu => "tofu",
            Tool::Pulumi => "pulumi",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        match s {
            "terraform" => Some(Tool::Terraform),
            "tofu" => Some(Tool::Tofu),
            "pulumi" => Some(Tool::Pulumi),
            _ => None,
        }
    }
}

/// One `[[infra]]` entry in undoable.toml.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InfraConfig {
    pub tool: Tool,
    /// Folder with the .tf files or Pulumi.yaml, relative to the project root.
    #[serde(default = "dot")]
    pub dir: String,
}

fn dot() -> String {
    ".".into()
}

/// A resource as the savepoint lists it: address and type, never values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resource {
    pub address: String,
    #[serde(rename = "type")]
    pub kind: String,
}

// ---------- running the tools ----------

fn on_path(bin: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| {
        std::env::split_paths(&p).any(|d| {
            d.join(bin).is_file() || (cfg!(windows) && d.join(format!("{bin}.exe")).is_file())
        })
    })
}

fn command(project: &Project, ic: &InfraConfig) -> Command {
    let dir = project.path(&ic.dir);
    let mut c = Command::new(ic.tool.bin());
    c.current_dir(&dir)
        .env("TF_INPUT", "0")
        .env("TF_IN_AUTOMATION", "1")
        .env("PULUMI_SKIP_UPDATE_CHECK", "1")
        .env("NO_COLOR", "1");
    c
}

/// Runs a tool without a terminal and gives up after `secs`, so a hung backend never hangs a save.
fn run(mut cmd: Command, secs: u64) -> Result<Output> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let name = cmd.get_program().to_string_lossy().to_string();
    let mut child = cmd
        .spawn()
        .with_context(|| format!("{name} is not installed"))?;
    let mut out = child.stdout.take().context("no stdout")?;
    let mut err = child.stderr.take().context("no stderr")?;
    let t1 = std::thread::spawn(move || {
        let mut b = vec![];
        let _ = out.read_to_end(&mut b);
        b
    });
    let t2 = std::thread::spawn(move || {
        let mut b = vec![];
        let _ = err.read_to_end(&mut b);
        b
    });
    let deadline = Instant::now() + Duration::from_secs(secs);
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{name} took longer than {secs}s");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    Ok(Output {
        status,
        stdout: t1.join().unwrap_or_default(),
        stderr: t2.join().unwrap_or_default(),
    })
}

/// The first line of a tool's error. Errors name resources, never state values.
fn first_line(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr)
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("failed")
        .trim_start_matches("Error: ")
        .to_string()
}

/// A private file in `.undoable/tmp` that is deleted when dropped. For state handed to a tool.
struct TempFile(PathBuf);

impl TempFile {
    fn new(project: &Project, bytes: &[u8]) -> Result<Self> {
        let dir = project.data_dir().join("tmp");
        store::private_dir(&dir)?;
        let mut r = [0u8; 6];
        getrandom::getrandom(&mut r).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
        let path = dir.join(format!("state-{}.json", crate::offsite::hex(&r)));
        store::write_file(&path, bytes, 0o600)?;
        Ok(Self(path))
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The state as it is now, or None when there is none yet.
fn pull(project: &Project, ic: &InfraConfig) -> Result<Option<Vec<u8>>> {
    if !on_path(ic.tool.bin()) {
        bail!("{} is not installed", ic.tool.bin());
    }
    let mut c = command(project, ic);
    match ic.tool {
        Tool::Terraform | Tool::Tofu => c.args(["state", "pull"]),
        Tool::Pulumi => c.args(["stack", "export", "--non-interactive"]),
    };
    let o = run(c, 90)?;
    if !o.status.success() {
        bail!("{}", first_line(&o));
    }
    Ok(if o.stdout.iter().all(u8::is_ascii_whitespace) {
        None
    } else {
        Some(o.stdout)
    })
}

// ---------- reading state ----------

struct Res {
    kind: String,
    id: Option<String>,
    hash: String,
}

#[derive(Default)]
struct Parsed {
    lineage: Option<String>,
    serial: Option<u64>,
    resources: BTreeMap<String, Res>,
}

fn key_text(k: &Value) -> String {
    match k {
        Value::String(_) => k.to_string(),
        other => other.to_string().trim_matches('"').to_string(),
    }
}

fn parse(tool: Tool, bytes: Option<&[u8]>) -> Result<Parsed> {
    let Some(bytes) = bytes else {
        return Ok(Parsed::default());
    };
    let v: Value = serde_json::from_slice(bytes).context("the state is not valid JSON")?;
    let mut p = Parsed::default();
    match tool {
        Tool::Terraform | Tool::Tofu => {
            p.lineage = v["lineage"].as_str().map(String::from);
            p.serial = v["serial"].as_u64();
            for r in v["resources"].as_array().into_iter().flatten() {
                if r["mode"].as_str() == Some("data") {
                    continue;
                }
                let kind = r["type"].as_str().unwrap_or("").to_string();
                let mut base = format!("{kind}.{}", r["name"].as_str().unwrap_or(""));
                if let Some(m) = r["module"].as_str() {
                    base = format!("{m}.{base}");
                }
                for inst in r["instances"].as_array().into_iter().flatten() {
                    let addr = match inst.get("index_key") {
                        Some(k) if !k.is_null() => format!("{base}[{}]", key_text(k)),
                        _ => base.clone(),
                    };
                    let attrs = &inst["attributes"];
                    p.resources.insert(
                        addr,
                        Res {
                            kind: kind.clone(),
                            id: attrs["id"].as_str().map(String::from),
                            hash: crate::objects::hash(
                                format!("{}{}", inst["schema_version"], attrs).as_bytes(),
                            ),
                        },
                    );
                }
            }
        }
        Tool::Pulumi => {
            let d = &v["deployment"];
            for r in d["resources"].as_array().into_iter().flatten() {
                let kind = r["type"].as_str().unwrap_or("").to_string();
                if kind == "pulumi:pulumi:Stack" || kind.starts_with("pulumi:providers:") {
                    continue;
                }
                let urn = r["urn"].as_str().unwrap_or("");
                let name = urn.rsplit("::").next().unwrap_or(urn);
                p.resources.insert(
                    format!("{kind}::{name}"),
                    Res {
                        kind,
                        id: r["id"].as_str().map(String::from),
                        hash: crate::objects::hash(
                            format!("{}{}", r["inputs"], r["outputs"]).as_bytes(),
                        ),
                    },
                );
            }
        }
    }
    Ok(p)
}

#[derive(Default, Debug)]
pub struct Changes {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub changed: Vec<String>,
    /// Same real resource under a new address (`state mv`): `(from, to)`.
    pub moved: Vec<(String, String)>,
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty()
            && self.removed.is_empty()
            && self.changed.is_empty()
            && self.moved.is_empty()
    }
    fn summary(&self) -> String {
        let mut parts = vec![];
        for (n, what) in [
            (self.added.len(), "new"),
            (self.removed.len(), "removed"),
            (self.changed.len(), "changed"),
            (self.moved.len(), "moved"),
        ] {
            if n > 0 {
                parts.push(format!("{n} {what}"));
            }
        }
        parts.join(", ")
    }
}

/// What is different now compared to the savepoint, by address and a hash of the attributes.
fn compare(then: &Parsed, now: &Parsed) -> Changes {
    let mut c = Changes::default();
    let mut added: Vec<&String> = now
        .resources
        .keys()
        .filter(|a| !then.resources.contains_key(*a))
        .collect();
    for (addr, r) in &then.resources {
        match now.resources.get(addr) {
            Some(n) if n.hash != r.hash => c.changed.push(addr.clone()),
            Some(_) => {}
            None => {
                let moved_to = added.iter().position(|a| {
                    let n = &now.resources[*a];
                    n.kind == r.kind && n.hash == r.hash && r.id.is_some() && n.id == r.id
                });
                match moved_to {
                    Some(i) => c.moved.push((addr.clone(), added.remove(i).clone())),
                    None => c.removed.push(addr.clone()),
                }
            }
        }
    }
    c.added = added.into_iter().cloned().collect();
    c
}

// ---------- the layer ----------

fn label(ic: &InfraConfig) -> String {
    if ic.dir == "." {
        ic.tool.bin().to_string()
    } else {
        format!("{} {}", ic.tool.bin(), ic.dir)
    }
}

/// Saves one infra folder. Returns None (with a one line note) when the state cannot be read,
/// so a missing tool or login never blocks a savepoint of everything else.
pub fn save(project: &Project, objs: &Objects, ic: &InfraConfig) -> Option<Layer> {
    let state = match pull(project, ic) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{} {} state not saved: {e:#}", ui::warn("!"), label(ic));
            return None;
        }
    };
    let result = (|| -> Result<Layer> {
        let parsed = parse(ic.tool, state.as_deref())?;
        let lock_path = project.path(&ic.dir).join(".terraform.lock.hcl");
        let lock = match ic.tool {
            Tool::Pulumi => None,
            _ => std::fs::read(&lock_path)
                .ok()
                .map(|b| objs.put(&b))
                .transpose()?,
        };
        Ok(Layer::Infra {
            tool: ic.tool.bin().into(),
            dir: ic.dir.clone(),
            state: state.as_deref().map(|s| objs.put(s)).transpose()?,
            lock,
            resources: parsed
                .resources
                .iter()
                .map(|(a, r)| Resource {
                    address: a.clone(),
                    kind: r.kind.clone(),
                })
                .collect(),
        })
    })();
    match result {
        Ok(l) => Some(l),
        Err(e) => {
            eprintln!("{} {} state not saved: {e:#}", ui::warn("!"), label(ic));
            None
        }
    }
}

fn config_of(tool: &str, dir: &str) -> Result<InfraConfig> {
    Ok(InfraConfig {
        tool: Tool::parse(tool).with_context(|| format!("unknown infra tool {tool}"))?,
        dir: dir.to_string(),
    })
}

fn stored(objs: &Objects, h: &Option<String>) -> Result<Option<Vec<u8>>> {
    h.as_ref().map(|h| objs.get(h)).transpose()
}

/// Every stored object an infra layer needs, for offsite copies.
pub fn objects_of(layer: &Layer) -> Vec<String> {
    match layer {
        Layer::Infra { state, lock, .. } => state.iter().chain(lock.iter()).cloned().collect(),
        _ => vec![],
    }
}

/// `undo verify`: the stored state is there, intact, and lists the same resources.
pub fn verify(objs: &Objects, layer: &Layer) -> Result<String> {
    let Layer::Infra {
        tool,
        state,
        lock,
        resources,
        ..
    } = layer
    else {
        bail!("not an infra layer");
    };
    let ic = config_of(tool, ".")?;
    let parsed = parse(ic.tool, stored(objs, state)?.as_deref())?;
    stored(objs, lock)?;
    if parsed.resources.len() != resources.len() {
        bail!(
            "{} resources, expected {}",
            parsed.resources.len(),
            resources.len()
        );
    }
    Ok(format!("{} resources, state intact", resources.len()))
}

/// `undo diff`: resources new, removed or changed since the savepoint. Addresses only.
pub fn diff(project: &Project, objs: &Objects, layer: &Layer) -> Result<Option<(String, Changes)>> {
    let Layer::Infra {
        tool, dir, state, ..
    } = layer
    else {
        return Ok(None);
    };
    let ic = config_of(tool, dir)?;
    let then = parse(ic.tool, stored(objs, state)?.as_deref())?;
    let now_bytes = pull(project, &ic).with_context(|| format!("reading {} state", label(&ic)))?;
    let now = parse(ic.tool, now_bytes.as_deref())?;
    let c = compare(&then, &now);
    Ok((!c.is_empty()).then(|| (label(&ic), c)))
}

pub fn changes_text(c: &Changes) -> String {
    let mut out = String::new();
    let mut show = |tag: String, list: &[String]| {
        for a in list.iter().take(40) {
            out += &format!("  {tag} {a}\n");
        }
        if list.len() > 40 {
            out += &format!("  {}\n", ui::dim(&format!("and {} more", list.len() - 40)));
        }
    };
    show(ui::ok("new    "), &c.added);
    show(ui::bad("removed"), &c.removed);
    show(ui::warn("changed"), &c.changed);
    for (from, to) in &c.moved {
        out += &format!("  {} {from} → {to}\n", ui::warn("moved  "));
    }
    out
}

fn tool_cmd(ic: &InfraConfig, what: &str) -> String {
    match (ic.tool, ic.dir.as_str()) {
        (t, ".") => format!("{} {what}", t.bin()),
        (Tool::Pulumi, d) => format!("pulumi -C {d} {what}"),
        (t, d) => format!("{} -chdir={d} {what}", t.bin()),
    }
}

fn next_step(ic: &InfraConfig) -> String {
    match ic.tool {
        Tool::Pulumi => format!(
            "run {}, then {}",
            ui::bold(&tool_cmd(ic, "preview")),
            tool_cmd(ic, "up")
        ),
        _ => format!(
            "run {}, then {}",
            ui::bold(&tool_cmd(ic, "plan")),
            tool_cmd(ic, "apply")
        ),
    }
}

/// Asks Terraform which of `addrs` still exist, by refreshing the saved state (read only, a plan
/// is never applied). None when Terraform cannot answer, for example with a remote backend.
fn still_there(
    project: &Project,
    ic: &InfraConfig,
    saved: &[u8],
    addrs: &[String],
) -> Option<BTreeSet<String>> {
    if ic.tool == Tool::Pulumi {
        return None;
    }
    let tmp = TempFile::new(project, saved).ok()?;
    let mut c = command(project, ic);
    c.args([
        "plan",
        "-refresh-only",
        "-lock=false",
        "-input=false",
        "-json",
    ])
    .arg(format!("-state={}", tmp.0.display()));
    // Only refresh what left the state, so a big state does not mean a slow undo.
    if addrs.len() <= 50 {
        c.args(addrs.iter().map(|a| format!("-target={a}")));
    }
    let o = run(c, 300).ok()?;
    if !o.status.success() {
        return None;
    }
    let mut seen = BTreeSet::new();
    let mut gone = BTreeSet::new();
    for line in String::from_utf8_lossy(&o.stdout).lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match v["type"].as_str() {
            Some("refresh_start") | Some("refresh_complete") => {
                if let Some(a) = v["hook"]["resource"]["addr"].as_str() {
                    seen.insert(a.to_string());
                }
            }
            Some("resource_drift") if v["change"]["action"].as_str() == Some("delete") => {
                if let Some(a) = v["change"]["resource"]["addr"].as_str() {
                    gone.insert(a.to_string());
                }
            }
            _ => {}
        }
    }
    // Terraform refreshed the saved state (not the current one) only if it saw these addresses.
    if !addrs.iter().all(|a| seen.contains(a)) {
        return None;
    }
    Some(
        addrs
            .iter()
            .filter(|a| !gone.contains(*a))
            .cloned()
            .collect(),
    )
}

/// Pushes the saved state back as the newest version: same lineage, next serial, never -force.
fn push(project: &Project, ic: &InfraConfig, saved: &[u8], now: &Parsed) -> Result<()> {
    let mut c = command(project, ic);
    let bytes = match ic.tool {
        Tool::Pulumi => {
            c.args(["stack", "import", "--non-interactive", "--file"]);
            saved.to_vec()
        }
        _ => {
            let mut v: Value = serde_json::from_slice(saved)?;
            if let Some(serial) = now.serial {
                v["serial"] = Value::from(serial + 1);
            }
            c.args(["state", "push"]);
            serde_json::to_vec_pretty(&v)?
        }
    };
    let tmp = TempFile::new(project, &bytes)?;
    c.arg(&tmp.0);
    let o = run(c, 120)?;
    if !o.status.success() {
        bail!("{}", first_line(&o));
    }
    Ok(())
}

/// Puts the saved lock file back if it differs. Plain text, no secrets.
fn restore_lock(project: &Project, objs: &Objects, ic: &InfraConfig, lock: &Option<String>) {
    if let Ok(Some(bytes)) = stored(objs, lock) {
        let path = project.path(&ic.dir).join(".terraform.lock.hcl");
        if std::fs::read(&path).ok().as_deref() != Some(bytes.as_slice()) {
            let _ = store::write_file(&path, &bytes, 0o644);
        }
    }
}

fn names(list: &[String]) -> String {
    let mut s = list.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
    if list.len() > 3 {
        s += &format!(" and {} more", list.len() - 3);
    }
    s
}

/// The state push is safe only when the savepoint has every resource the state has now (nothing
/// created since would be forgotten) and it is the same state (same lineage).
fn state_only(then: &Parsed, now: &Parsed, c: &Changes) -> bool {
    c.added.is_empty()
        && c.changed.is_empty()
        && (!c.removed.is_empty() || !c.moved.is_empty())
        && (now.lineage.is_none() || now.lineage == then.lineage)
}

/// `undo to`: one line for the layer, plus notes. `current` is the layer in the safety savepoint
/// made a moment ago, so the state is not pulled twice.
pub fn restore(
    project: &Project,
    objs: &Objects,
    target: &Savepoint,
    layer: &Layer,
    current: Option<&Layer>,
) -> Result<(String, String, Vec<String>)> {
    let Layer::Infra {
        tool,
        dir,
        state,
        lock,
        ..
    } = layer
    else {
        bail!("not an infra layer");
    };
    let ic = config_of(tool, dir)?;
    let name = format!("infra {}", if dir == "." { tool } else { dir });
    let mut notes = vec![];
    restore_lock(project, objs, &ic, lock);
    let Some(Layer::Infra { state: cur, .. }) = current else {
        notes.push(format!(
            "{}: could not read the current state. Check with {}",
            label(&ic),
            tool_cmd(
                &ic,
                if ic.tool == Tool::Pulumi {
                    "preview"
                } else {
                    "plan"
                }
            )
        ));
        return Ok((name, "not checked".into(), notes));
    };
    if cur == state {
        return Ok((name, "no changes".into(), notes));
    }
    let saved = stored(objs, state)?;
    let then = parse(ic.tool, saved.as_deref())?;
    let now = parse(ic.tool, stored(objs, cur)?.as_deref())?;
    let c = compare(&then, &now);
    let Some(saved) = saved.filter(|_| state_only(&then, &now, &c)) else {
        // Real resources were created, changed or replaced. Terraform has to decide, with the code back.
        let msg = if c.is_empty() {
            "state differs".to_string()
        } else {
            c.summary()
        };
        notes.push(format!(
            "{}: resources changed since the savepoint. The code is back; {}",
            label(&ic),
            next_step(&ic)
        ));
        return Ok((name, msg, notes));
    };
    let mut back: Vec<String> = c.removed.clone();
    back.extend(c.moved.iter().map(|(from, _)| from.clone()));
    match still_there(project, &ic, &saved, &back) {
        Some(alive) if !alive.is_empty() => {
            // stderr: `undo mcp` keeps stdout for protocol messages only.
            eprintln!(
                "  {} putting back into {} state: {}",
                ui::dim("·"),
                ic.tool.bin(),
                names(&alive.iter().cloned().collect::<Vec<_>>())
            );
            push(project, &ic, &saved, &now)
                .with_context(|| format!("pushing {} state", label(&ic)))?;
            let gone: Vec<String> = back.into_iter().filter(|a| !alive.contains(a)).collect();
            if !gone.is_empty() {
                notes.push(format!(
                    "{}: {} no longer {}. {}",
                    label(&ic),
                    names(&gone),
                    if gone.len() == 1 { "exists" } else { "exist" },
                    next_step(&ic)
                ));
            }
            Ok((
                name,
                format!(
                    "state put back, {} back in state",
                    if alive.len() == 1 {
                        "1 resource".to_string()
                    } else {
                        format!("{} resources", alive.len())
                    }
                ),
                notes,
            ))
        }
        Some(_) => {
            notes.push(format!(
                "{}: {} {} destroyed. The code is back; {}",
                label(&ic),
                names(&back),
                if back.len() == 1 { "was" } else { "were" },
                next_step(&ic)
            ));
            Ok((name, c.summary(), notes))
        }
        None => {
            notes.push(format!(
                "{}: {} left the state. Undoable could not check they still exist. If they do: {}. If not: {}",
                label(&ic),
                names(&back),
                ui::bold(&format!("undo infra restore {}", target.id)),
                next_step(&ic)
            ));
            Ok((name, c.summary(), notes))
        }
    }
}

/// `undo infra restore <id>`: pushes a savepoint's state back after showing what comes back and
/// getting a typed yes. Only when the push cannot make the state forget real resources.
pub fn restore_cmd(project: &Project, target: &Savepoint) -> Result<()> {
    if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
        bail!("this asks for a yes, so run it yourself in a terminal");
    }
    let objs = Objects::open(project)?;
    let mut any = false;
    for layer in &target.layers {
        let Layer::Infra {
            tool, dir, state, ..
        } = layer
        else {
            continue;
        };
        any = true;
        let ic = config_of(tool, dir)?;
        let saved = stored(&objs, state)?;
        let then = parse(ic.tool, saved.as_deref())?;
        let now = parse(ic.tool, pull(project, &ic)?.as_deref())?;
        let c = compare(&then, &now);
        if c.is_empty() {
            println!("{} {} no changes", ui::ok("✓"), label(&ic));
            continue;
        }
        println!("{}", ui::bold(&label(&ic)));
        print!("{}", changes_text(&c));
        let Some(saved) = saved.filter(|_| state_only(&then, &now, &c)) else {
            println!(
                "{} not only the state changed, so pushing it could lose track of real resources. {}",
                ui::warn("!"),
                next_step(&ic)
            );
            continue;
        };
        print!("Put the saved state back? Type yes: ");
        std::io::Write::flush(&mut std::io::stdout())?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if answer.trim() != "yes" {
            println!("{}", ui::dim("Left as is."));
            continue;
        }
        let (safety, _) = crate::ops::save(
            project,
            &format!("before infra restore {}", target.id),
            true,
        )?;
        push(project, &ic, &saved, &now)?;
        println!(
            "{} state put back. Check with {}. Changed your mind? undo infra restore {}",
            ui::ok("✓"),
            ui::bold(&tool_cmd(
                &ic,
                if ic.tool == Tool::Pulumi {
                    "preview"
                } else {
                    "plan"
                }
            )),
            safety.id
        );
    }
    if !any {
        println!("{} has no infra state.", target.id);
    }
    Ok(())
}

// ---------- undo init ----------

const SKIP: &[&str] = &[
    ".git",
    ".terraform",
    ".terragrunt-cache",
    "node_modules",
    "modules",
    "target",
    ".undoable",
    "vendor",
    ".venv",
];

fn has_tf(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| {
            let n = e.file_name().to_string_lossy().to_string();
            (n.ends_with(".tf") || n.ends_with(".tf.json")) && e.path().is_file()
        })
}

fn walk(root: &Path, dir: &Path, depth: usize, out: &mut Vec<InfraConfig>) {
    let rel = dir
        .strip_prefix(root)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    let rel = if rel.is_empty() { ".".to_string() } else { rel };
    if has_tf(dir) {
        let tool = if on_path("terraform") || !on_path("tofu") {
            Tool::Terraform
        } else {
            Tool::Tofu
        };
        out.push(InfraConfig {
            tool,
            dir: rel.clone(),
        });
    }
    if dir.join("Pulumi.yaml").is_file() || dir.join("Pulumi.yml").is_file() {
        out.push(InfraConfig {
            tool: Tool::Pulumi,
            dir: rel,
        });
    }
    if depth >= 2 {
        return;
    }
    let mut subs: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter(|e| {
            let n = e.file_name().to_string_lossy().to_string();
            !SKIP.contains(&n.as_str()) && !n.starts_with('.')
        })
        .map(|e| e.path())
        .collect();
    subs.sort();
    for s in subs {
        walk(root, &s, depth + 1, out);
    }
}

/// Folders with .tf files or Pulumi.yaml: the root and up to two levels down.
pub fn detect(root: &Path) -> Vec<InfraConfig> {
    let mut out = vec![];
    walk(root, root, 0, &mut out);
    out
}

/// Named volumes in a docker compose file at the root. They are not saved, init says so.
pub fn compose_volumes(root: &Path) -> Vec<String> {
    let mut out = vec![];
    for f in [
        "compose.yaml",
        "compose.yml",
        "docker-compose.yml",
        "docker-compose.yaml",
    ] {
        let Ok(text) = std::fs::read_to_string(root.join(f)) else {
            continue;
        };
        let mut inside = false;
        for line in text.lines() {
            if line.trim().is_empty() || line.trim_start().starts_with('#') {
                continue;
            }
            if !line.starts_with([' ', '\t']) {
                inside = line.trim_end() == "volumes:";
                continue;
            }
            let indent = line.len() - line.trim_start().len();
            if inside
                && indent == 2
                && let Some(name) = line
                    .trim()
                    .strip_suffix(':')
                    .or(line.trim().split(':').next())
            {
                let name = name.trim().trim_matches(['"', '\'']).to_string();
                if !name.is_empty() && !out.contains(&name) {
                    out.push(name);
                }
            }
        }
    }
    out
}

/// Files the code layer must leave alone: the infra layer owns local state.
pub fn owned_paths(list: &[InfraConfig]) -> Vec<String> {
    let mut out = vec![];
    for ic in list.iter().filter(|i| i.tool != Tool::Pulumi) {
        for f in [
            "terraform.tfstate",
            "terraform.tfstate.backup",
            "terraform.tfstate.d",
            ".terraform",
        ] {
            out.push(if ic.dir == "." {
                f.to_string()
            } else {
                format!("{}/{f}", ic.dir)
            });
        }
    }
    out
}

/// The `[[infra]]` part of undoable.toml.
pub fn render(list: &[InfraConfig]) -> String {
    let mut s = String::new();
    for ic in list {
        s += &format!(
            "\n[[infra]]\n# State is saved with `{}`, kept private, never printed.\ntool = {:?}\ndir = {:?}\n",
            match ic.tool {
                Tool::Pulumi => "pulumi stack export".to_string(),
                t => format!("{} state pull", t.bin()),
            },
            ic.tool.bin(),
            ic.dir
        );
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tf(resources: &[(&str, &str, &str)]) -> Vec<u8> {
        let list: Vec<Value> = resources
            .iter()
            .map(|(name, id, input)| {
                serde_json::json!({
                    "mode": "managed", "type": "terraform_data", "name": name,
                    "instances": [{"schema_version": 0, "attributes": {"id": id, "input": input}}]
                })
            })
            .collect();
        serde_json::to_vec(&serde_json::json!({
            "version": 4, "serial": 3, "lineage": "L", "resources": list
        }))
        .unwrap()
    }

    #[test]
    fn compares_by_address_and_attributes() {
        let then = parse(
            Tool::Terraform,
            Some(&tf(&[("a", "1", "x"), ("b", "2", "y"), ("c", "3", "z")])),
        )
        .unwrap();
        let now = parse(
            Tool::Terraform,
            Some(&tf(&[("a", "1", "x2"), ("d", "4", "w"), ("e", "3", "z")])),
        )
        .unwrap();
        let c = compare(&then, &now);
        assert_eq!(c.changed, ["terraform_data.a"]);
        assert_eq!(c.removed, ["terraform_data.b"]);
        assert_eq!(c.added, ["terraform_data.d"]);
        assert_eq!(
            c.moved,
            [(
                "terraform_data.c".to_string(),
                "terraform_data.e".to_string()
            )]
        );
        assert!(!state_only(&then, &now, &c));

        let rm = parse(Tool::Terraform, Some(&tf(&[("a", "1", "x")]))).unwrap();
        let c = compare(&then, &rm);
        assert!(state_only(&then, &rm, &c));
    }

    #[test]
    fn finds_compose_volumes() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join("compose.yaml"),
            "services:\n  db:\n    volumes:\n      - pg:/var/lib\nvolumes:\n  pg:\n  cache: {}\n",
        )
        .unwrap();
        assert_eq!(compose_volumes(d.path()), ["pg", "cache"]);
    }

    #[test]
    fn finds_terraform_folders() {
        let d = tempfile::tempdir().unwrap();
        for p in [
            "infra/main.tf",
            "infra/.terraform/modules/x/main.tf",
            "modules/vpc/main.tf",
            "a/b/c/deep.tf",
        ] {
            let f = d.path().join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, "").unwrap();
        }
        let dirs: Vec<String> = detect(d.path()).into_iter().map(|i| i.dir).collect();
        assert_eq!(dirs, ["infra"]);
    }
}
