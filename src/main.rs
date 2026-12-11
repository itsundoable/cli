//! `undo`: savepoints and undo for your whole app.

mod cloud;
mod code;
mod config;
mod custom;
mod data;
mod dns;
mod envfiles;
mod files;
mod guard;
mod hooks;
mod infra;
mod init;
mod mcp;
mod objects;
mod offsite;
mod ops;
mod pgdump;
mod scan;
mod schedule;
mod sqlite;
mod store;
mod tree;
mod ui;
mod verify;

use anyhow::Result;
use clap::{Parser, Subcommand};
use store::{Layer, Project};

#[derive(Parser)]
#[command(
    name = "undo",
    version,
    about = "Savepoints and undo for your whole app: code, database and env files."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Set up undoable in this folder
    Init {
        /// Write a fresh undoable.toml even if one exists
        #[arg(long)]
        force: bool,
    },
    /// Save the whole app as a savepoint
    Save {
        /// What you are about to do
        message: Vec<String>,
    },
    /// List savepoints, newest first
    Log {
        /// How many to show
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
        /// Print JSON, for scripts and agents
        #[arg(long)]
        json: bool,
    },
    /// Show what changed since a savepoint (default: the last one)
    Diff { savepoint: Option<String> },
    /// Go back to a savepoint. Rows created since are kept unless you pass --exact
    To {
        /// A savepoint id, a short prefix of one, or `last`
        savepoint: String,
        /// Restore the database exactly, dropping rows created after the savepoint
        #[arg(long)]
        exact: bool,
        /// Put back only these layers: code, env, db, files, infra, dns, custom, or one by name
        /// like db:main or dns:example.com. Repeat or separate with commas
        #[arg(long, value_delimiter = ',')]
        only: Vec<String>,
    },
    /// Save first, then run a command
    Run {
        #[arg(trailing_var_arg = true, required = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Show what undoable protects in this folder
    Status,
    /// Sign in to the Undoable dashboard with your GitHub account
    Login {
        /// Print the link instead of opening a browser
        #[arg(long)]
        no_browser: bool,
    },
    /// Sign this machine out of the dashboard
    Logout,
    /// Show which account this machine is signed in as
    Whoami,
    /// Send savepoints to the dashboard (all of them, or one)
    Push { savepoint: Option<String> },
    /// Copy every savepoint offsite, encrypted on this machine first. Runs by itself after each save
    Backup {
        #[arg(long)]
        quiet: bool,
    },
    /// Bring offsite savepoints back to this machine (all missing ones, or one)
    Pull { savepoint: Option<String> },
    /// Prove a savepoint can be restored: checks every layer and the offsite copy
    Verify {
        /// A savepoint id (default: the newest)
        savepoint: Option<String>,
        /// Check every savepoint
        #[arg(long)]
        all: bool,
        /// Only print problems
        #[arg(long)]
        quiet: bool,
    },
    /// Daily savepoint, offsite copy and restore check: on, off or status
    Schedule {
        #[arg(value_parser = ["on", "off", "status"], default_value = "status")]
        action: String,
    },
    /// What the daily schedule runs: save, copy offsite, verify
    Daily {
        /// The project folder (Task Scheduler cannot change folder first)
        #[arg(long, hide = true)]
        dir: Option<std::path::PathBuf>,
    },
    /// The key that encrypts offsite copies: show it, or import it on a new machine
    Key {
        #[arg(value_parser = ["show", "import"], default_value = "show")]
        action: String,
    },
    /// Set up the agents again: hooks, MCP server and instructions
    Hooks,
    /// Approve the commands of custom sources in undoable.toml, so they run on this machine
    Approve,
    /// Find data this project uses that savepoints do not hold yet
    Scan,
    /// MCP server for coding agents, over stdin and stdout
    Mcp {
        /// The project folder (default: the current one)
        #[arg(long)]
        dir: Option<std::path::PathBuf>,
    },
    /// Called by coding agents before each command. Saves before risky ones
    #[command(hide = true)]
    Guard {
        #[arg(long, default_value = "claude")]
        agent: String,
        #[arg(long)]
        session_start: bool,
    },
    /// Put a savepoint's Terraform or Pulumi state back, after you type yes
    Infra {
        #[arg(value_parser = ["restore"])]
        action: String,
        /// A savepoint id, a short prefix of one, or `last`
        savepoint: String,
    },
}

fn main() {
    let cli = Cli::parse();
    let code = match run(cli.command) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("{} {e:#}", ui::bad("error:"));
            1
        }
    };
    std::process::exit(code);
}

fn run(command: Command) -> Result<i32> {
    match command {
        Command::Init { force } => init::run(force).map(|_| 0),
        Command::Save { message } => {
            let project = Project::find()?;
            let message = if message.is_empty() {
                "savepoint".to_string()
            } else {
                message.join(" ")
            };
            let (sp, took) = ops::save(&project, &message, false)?;
            print_saved(&sp, took);
            cloud::sync_quietly(&project, &sp);
            Ok(0)
        }
        Command::Log { limit, json } => log(limit, json).map(|_| 0),
        Command::Diff { savepoint } => {
            print!(
                "{}",
                diff_text(&Project::find()?, savepoint.as_deref().unwrap_or("last"))?
            );
            Ok(0)
        }
        Command::To {
            savepoint,
            exact,
            only,
        } => {
            let r = go_back(&Project::find()?, &savepoint, exact, &only, &mut |line| {
                println!("{line}")
            })?;
            // Scripts and agents must not read a partial undo as a success.
            Ok(if r.problems > 0 { EXIT_INCOMPLETE } else { 0 })
        }
        Command::Run { command } => {
            let project = Project::find()?;
            let line = command.join(" ");
            let (sp, took) = ops::save(&project, &format!("before: {line}"), false)?;
            print_saved(&sp, took);
            cloud::sync_quietly(&project, &sp);
            let status = std::process::Command::new(&command[0])
                .args(&command[1..])
                .status()
                .map_err(|e| anyhow::anyhow!("could not start {}: {e}", command[0]))?;
            let code = status.code().unwrap_or(1);
            if !status.success() {
                eprintln!(
                    "{} the command failed (exit {code}). To go back: {}",
                    ui::bad("!"),
                    ui::bold(&format!("undo to {}", sp.id))
                );
            }
            Ok(code)
        }
        Command::Status => {
            print!("{}", status_text()?);
            Ok(0)
        }
        Command::Login { no_browser } => cloud::login(!no_browser).map(|_| 0),
        Command::Logout => cloud::logout().map(|_| 0),
        Command::Whoami => cloud::whoami().map(|_| 0),
        Command::Push { savepoint } => {
            let project = Project::find()?;
            let one = savepoint
                .map(|s| store::resolve(&project, &s))
                .transpose()?;
            cloud::push(&project, one.as_ref()).map(|_| 0)
        }
        Command::Backup { quiet } => offsite::backup(&Project::find()?, quiet).map(|_| 0),
        Command::Pull { savepoint } => {
            offsite::pull(&Project::find()?, savepoint.as_deref(), false).map(|_| 0)
        }
        Command::Verify {
            savepoint,
            all,
            quiet,
        } => {
            let ok = verify::run(&Project::find()?, savepoint.as_deref(), all, quiet)?;
            Ok(if ok { 0 } else { 2 })
        }
        Command::Schedule { action } => {
            let project = Project::find()?;
            match action.as_str() {
                "on" => {
                    let at = schedule::on(&project)?;
                    println!(
                        "{} every day at {at}: savepoint, offsite copy, restore check",
                        ui::ok("✓")
                    );
                }
                "off" => schedule::off(&project)?,
                _ => println!(
                    "Daily savepoints: {}",
                    if schedule::is_on(&project) {
                        ui::ok("on")
                    } else {
                        ui::dim("off. Turn on with undo schedule on")
                    }
                ),
            }
            Ok(0)
        }
        Command::Daily { dir } => {
            if let Some(dir) = dir {
                std::env::set_current_dir(dir)?;
            }
            let project = Project::find()?;
            let (sp, took) = ops::save(&project, "daily savepoint", false)?;
            print_saved(&sp, took);
            if project.config.cloud.sync
                && let Some(creds) = cloud::load()
                && let Err(e) = cloud::send(&creds, &cloud::project_name(&project), &sp)
            {
                eprintln!("{} not synced: {e:#}", ui::warn("!"));
            }
            if let Err(e) = offsite::backup(&project, true) {
                eprintln!("{} offsite copy failed: {e:#}", ui::bad("!"));
            }
            let ok = verify::run(&project, Some(&sp.id), false, false)?;
            Ok(if ok { 0 } else { 2 })
        }
        Command::Key { action } => match action.as_str() {
            "import" => offsite::key_import().map(|_| 0),
            _ => offsite::key_show().map(|_| 0),
        },
        Command::Hooks => hooks::install(&Project::find()?.root).map(|_| 0),
        Command::Approve => custom::approve_cmd(&Project::find()?),
        Command::Scan => {
            print!("{}", scan::text(&Project::find()?));
            Ok(0)
        }
        Command::Mcp { dir } => mcp::run(dir),
        Command::Guard {
            agent,
            session_start,
        } => guard::run(&agent, session_start),
        Command::Infra { savepoint, .. } => {
            let project = Project::find()?;
            let target = store::resolve(&project, &savepoint)?;
            infra::restore_cmd(&project, &target).map(|_| 0)
        }
    }
}

/// `undo to`: finds the savepoint (here or offsite), goes back, and tells each step to `say`.
/// Exit code of `undo to` when it finished but some of the savepoint could not come back.
const EXIT_INCOMPLETE: i32 = 3;

fn go_back(
    project: &Project,
    wanted: &str,
    exact: bool,
    only: &[String],
    say: &mut dyn FnMut(String),
) -> Result<ops::Restored> {
    let mut target = match store::resolve(project, wanted) {
        Ok(t) => t,
        // Not on this machine: maybe it is offsite.
        Err(e) if wanted != "last" && cloud::load().is_some() => {
            if offsite::pull(project, Some(wanted), true).unwrap_or(0) == 0 {
                return Err(e);
            }
            say(format!(
                "{} brought {wanted} back from offsite",
                ui::ok("↓")
            ));
            store::resolve(project, wanted)?
        }
        Err(e) => return Err(e),
    };
    if !only.is_empty() {
        let all: Vec<String> = target.layers.iter().map(|l| l.label()).collect();
        target
            .layers
            .retain(|l| only.iter().any(|w| l.picked_by(w)));
        if target.layers.is_empty() {
            anyhow::bail!(
                "{} has no layer matching {}. It has: {}",
                target.id,
                only.join(", "),
                all.join(", ")
            );
        }
    }
    say(format!(
        "{} going back to {} {}",
        ui::warn("◀◀"),
        ui::bold(&target.id),
        ui::dim(&format!("({})", target.message))
    ));
    let r = ops::go_to(project, &target, !exact)?;
    cloud::sync_quietly(project, &r.safety);
    cloud::report_undo(project, &target.id, &r.safety.id, exact);
    for (layer, msg) in &r.lines {
        say(format!("{} {:<9} {msg}", ui::ok("✓"), layer));
    }
    if !only.is_empty() {
        say(ui::dim("  Every other layer was left as it is."));
    }
    for note in &r.notes {
        match note.strip_prefix(data::INFO) {
            Some(info) => say(format!("  {}", ui::dim(info))),
            None => say(format!("{} {note}", ui::warn("!"))),
        }
    }
    if r.problems > 0 {
        say(format!(
            "{} not everything came back, see above. Everything from before is in {}",
            ui::bad("!"),
            ui::bold(&r.safety.id)
        ));
    } else {
        say(format!("{} back in {}", ui::ok("✓"), ui::seconds(r.took)));
    }
    say(ui::dim(&format!(
        "  Changed your mind? undo to {}",
        r.safety.id
    )));
    Ok(r)
}

/// Adds a line to a String, the way println! writes one to stdout.
macro_rules! say {
    ($out:expr, $($arg:tt)*) => {{
        use std::fmt::Write as _;
        let _ = writeln!($out, $($arg)*);
    }};
}

fn print_saved(sp: &store::Savepoint, took: std::time::Duration) {
    let labels: Vec<String> = sp.layers.iter().map(Layer::label).collect();
    println!(
        "{} {}  {}  {}",
        ui::ok("✓"),
        ui::bold(&sp.id),
        labels.join(" "),
        ui::dim(&ui::seconds(took))
    );
    println!("  {}", sp.message);
}

fn log(limit: usize, json: bool) -> Result<()> {
    let project = Project::find()?;
    let all = store::list(&project)?;
    let newest: Vec<_> = all.iter().rev().take(limit).collect();
    if json {
        println!("{}", serde_json::to_string_pretty(&newest)?);
        return Ok(());
    }
    if newest.is_empty() {
        println!(
            "No savepoints yet. Make one with {}",
            ui::bold("undo save \"what you will do\"")
        );
        return Ok(());
    }
    for sp in newest {
        let when = sp
            .created_at
            .with_timezone(&chrono::Local)
            .format("%b %e %H:%M");
        let labels: Vec<String> = sp.layers.iter().map(Layer::label).collect();
        let msg = if sp.automatic {
            ui::dim(&sp.message)
        } else {
            sp.message.clone()
        };
        println!(
            "{}  {}  {:<12} {}  {}",
            ui::dim(&when.to_string()),
            ui::bold(&sp.id),
            sp.by,
            msg,
            ui::dim(&labels.join(" "))
        );
    }
    Ok(())
}

fn diff_text(project: &Project, wanted: &str) -> Result<String> {
    let mut out = String::new();
    let sp = store::resolve(project, wanted)?;
    let dir = project.savepoint_dir(&sp.id);
    say!(
        out,
        "Since {} {}",
        ui::bold(&sp.id),
        ui::dim(&format!("({})", sp.message))
    );
    let mut any = false;
    for layer in &sp.layers {
        match layer {
            Layer::Code { commit, .. } => {
                let changes = code::diff(project, commit)?;
                if changes.is_empty() {
                    continue;
                }
                any = true;
                say!(out, "\n{}", ui::bold("code"));
                for (s, path) in changes.iter().take(40) {
                    let tag = match s {
                        'A' => ui::ok("added  "),
                        'D' => ui::bad("deleted"),
                        _ => ui::warn("changed"),
                    };
                    say!(out, "  {tag} {path}");
                }
                if changes.len() > 40 {
                    say!(
                        out,
                        "  {}",
                        ui::dim(&format!("and {} more", changes.len() - 40))
                    );
                }
            }
            Layer::Env { files } => {
                for d in envfiles::diff(project, &dir, files)? {
                    any = true;
                    say!(out, "\n{} {}", ui::bold("env"), d.path);
                    for k in &d.added {
                        say!(out, "  {} {k}", ui::ok("added  "));
                    }
                    for k in &d.removed {
                        say!(out, "  {} {k}", ui::bad("removed"));
                    }
                    for k in &d.changed {
                        say!(out, "  {} {k}", ui::warn("changed"));
                    }
                }
            }
            Layer::Sqlite {
                name, path, tables, ..
            } => {
                let changes = sqlite::diff(project, path, tables)?;
                if changes.is_empty() {
                    continue;
                }
                any = true;
                say!(out, "\n{} {name}", ui::bold("db"));
                for t in changes {
                    match (t.then, t.now) {
                        (None, Some(n)) => {
                            say!(out, "  {} table {} ({n} rows)", ui::ok("added  "), t.name)
                        }
                        (Some(_), None) => say!(out, "  {} table {}", ui::bad("dropped"), t.name),
                        (Some(a), Some(b)) => {
                            let extra = if t.new_rows > 0 {
                                format!(", {} new", t.new_rows)
                            } else {
                                String::new()
                            };
                            say!(
                                out,
                                "  {} {}  {a} → {b} rows{extra}",
                                ui::warn("changed"),
                                t.name
                            );
                        }
                        (None, None) => {}
                    }
                }
            }
            Layer::Data {
                name,
                schema,
                tables,
                ..
            } => {
                let objs = objects::Objects::open(project)?;
                let then = data::load_schema(&objs, schema)?;
                let now = ops::snapshot_now(project, &objs, name)?;
                let changes = data::compare(&objs, (&then, tables), (&now.0, &now.1))?;
                let schema = data::schema_changes(&then, &now.0);
                if changes.is_empty() && schema.is_empty() {
                    continue;
                }
                any = true;
                say!(out, "\n{} {name}", ui::bold("db"));
                for line in schema.iter().take(40) {
                    say!(out, "  {} {line}", ui::warn("schema "));
                }
                for t in changes {
                    match (t.then, t.now) {
                        (None, Some(n)) => {
                            say!(out, "  {} table {} ({n} rows)", ui::ok("added  "), t.name)
                        }
                        (Some(_), None) => say!(out, "  {} table {}", ui::bad("dropped"), t.name),
                        (Some(a), Some(b)) => {
                            let mut parts = vec![];
                            if t.reshaped {
                                parts.push("columns changed".to_string());
                            }
                            if t.added > 0 {
                                parts.push(format!("{} new", t.added));
                            }
                            if t.changed > 0 {
                                parts.push(format!("{} changed", t.changed));
                            }
                            if t.removed > 0 {
                                parts.push(format!("{} deleted", t.removed));
                            }
                            say!(
                                out,
                                "  {} {}  {a} → {b} rows, {}",
                                ui::warn("changed"),
                                t.name,
                                parts.join(", ")
                            );
                        }
                        (None, None) => {}
                    }
                }
            }
            Layer::Infra { .. } => {
                let objs = objects::Objects::open(project)?;
                if let Some((label, changes)) = infra::diff(project, &objs, layer)? {
                    any = true;
                    say!(out, "\n{} {label}", ui::bold("infra"));
                    out.push_str(&infra::changes_text(&changes));
                }
            }
            Layer::Dns { .. } => {
                let objs = objects::Objects::open(project)?;
                if let Some((zone, plan)) = dns::diff(project, &objs, layer)? {
                    any = true;
                    say!(out, "\n{} {zone}", ui::bold("dns"));
                    out.push_str(&dns::changes_text(&plan));
                }
            }
            Layer::Custom { name, .. } => {
                say!(
                    out,
                    "\n{} {name} {}",
                    ui::bold("custom"),
                    ui::dim("(compared when going back)")
                );
            }
            Layer::Files { .. } => {
                let changes = files::diff(project, layer)?;
                if changes.is_empty() {
                    continue;
                }
                any = true;
                say!(out, "\n{}", ui::bold("files"));
                for (s, path) in changes.iter().take(40) {
                    let tag = match s {
                        'A' => ui::ok("added  "),
                        'D' => ui::bad("deleted"),
                        _ => ui::warn("changed"),
                    };
                    say!(out, "  {tag} {path}");
                }
                if changes.len() > 40 {
                    say!(
                        out,
                        "  {}",
                        ui::dim(&format!("and {} more", changes.len() - 40))
                    );
                }
            }
            Layer::Postgres { name, .. } => {
                any = true;
                say!(
                    out,
                    "\n{} {name} {}",
                    ui::bold("db"),
                    ui::dim("(postgres changes are not compared yet)")
                );
            }
        }
    }
    if !any {
        say!(out, "{}", ui::dim("Nothing changed."));
    }
    Ok(out)
}

fn status_text() -> Result<String> {
    let mut out = String::new();
    let project = Project::find()?;
    let c = &project.config;
    say!(out, "{}", ui::bold(&project.root.display().to_string()));
    say!(
        out,
        "  code      {}",
        if c.code.enabled {
            "git working tree".into()
        } else {
            ui::dim("off")
        }
    );
    say!(
        out,
        "  env       {}",
        if c.env.files.is_empty() {
            ui::dim("none")
        } else {
            c.env.files.join(", ")
        }
    );
    if !c.files.paths.is_empty() {
        say!(out, "  files     {}", c.files.paths.join(", "));
    }
    for db in &c.database {
        let what = match db.kind {
            config::DatabaseKind::Sqlite => format!("sqlite {}", db.path.as_deref().unwrap_or("")),
            config::DatabaseKind::Postgres | config::DatabaseKind::Mysql => format!(
                "{} {}",
                if db.kind == config::DatabaseKind::Mysql {
                    "mysql"
                } else {
                    "postgres"
                },
                db.url
                    .as_deref()
                    .filter(|u| u.starts_with("env:"))
                    .unwrap_or("(url in config)")
            ),
            config::DatabaseKind::Redis | config::DatabaseKind::Mongodb => format!(
                "{} {}",
                if db.kind == config::DatabaseKind::Redis {
                    "redis"
                } else {
                    "mongodb"
                },
                db.url
                    .as_deref()
                    .filter(|u| u.starts_with("env:"))
                    .unwrap_or("(url in config)")
            ),
        };
        say!(out, "  db {:<6} {what}", db.name);
    }
    for i in &c.infra {
        say!(out, "  infra     {} {}", i.tool.bin(), i.dir);
    }
    for src in &c.custom {
        say!(
            out,
            "  custom    {}{}",
            src.name,
            if custom::is_approved(&project, src) {
                String::new()
            } else {
                ui::warn(" (not approved yet: run `undo approve`)")
            }
        );
    }
    let missing = scan::findings(&project);
    if !missing.is_empty() {
        say!(out, "\n{}", scan::text(&project).trim_end());
    }
    let all = store::list(&project)?;
    match all.iter().rev().find(|s| !s.automatic) {
        Some(sp) => say!(
            out,
            "\n{} savepoints. Last: {} {}",
            all.len(),
            ui::bold(&sp.id),
            sp.message
        ),
        None => say!(out, "\nNo savepoints yet."),
    }
    let offsite = all
        .iter()
        .filter(|s| offsite::is_offsite(&project, &s.id))
        .count();
    match cloud::load() {
        Some(creds) => say!(
            out,
            "Signed in as {} · project {} · {offsite} of {} offsite · daily {}",
            creds.login,
            cloud::project_name(&project),
            all.len(),
            if schedule::is_on(&project) {
                "on"
            } else {
                "off"
            }
        ),
        None => say!(
            out,
            "{}",
            ui::dim("Not signed in, so savepoints stay on this machine. Run undo login.")
        ),
    }
    Ok(out)
}
