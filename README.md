# undo

Savepoints for your whole app. Before an AI agent drops a table, runs a migration or deletes files, `undo` saves your code, database and env files together. If it goes wrong, one command puts all three back to the same moment, and the rows your users created since are kept.

```bash
undo init                      # once per project. From here on it is automatic
undo to last                   # something broke: go back
```

That is all most people need. The rest:

```bash
undo save "add discount codes" # save by hand
undo diff                      # what changed since the last savepoint
undo log                       # list savepoints
undo login                     # optional: dashboard and encrypted offsite copies
```

- Works offline with no account. Nothing leaves your machine unless you run `undo login`.
- One small binary. Savepoints are plain files: git objects, env copies, SQLite and `pg_dump` files.
- Hooks for Claude Code and Cursor, and an `AGENTS.md` note for every other agent.

## Install

macOS and Linux:

```bash
curl -fsSL https://undoable.pages.dev/install.sh | sh
```

Windows (PowerShell):

```powershell
irm https://undoable.pages.dev/install.ps1 | iex
```

Homebrew:

```bash
brew install itsundoable/tap/undo
```

npm, without installing anything:

```bash
npx undo-cli init
```

Builds: macOS (Apple Silicon and Intel), Linux (x86_64 and ARM64, static), Windows (x86_64). Every download is checked against its SHA-256. From source: `cargo install --path .` with Rust 1.88 or newer.

## What a savepoint holds

| Layer | How it is saved | How it goes back |
|---|---|---|
| Code | a git commit of the whole working tree (tracked and untracked files, minus .gitignore), made with its own index | files are written back and files created since are removed. Your branch, index, stash and history are never touched. |
| Env files | a copy of each file in `[env] files` | each file is written back. A file that did not exist then is removed. Values are never printed. |
| SQLite | SQLite online backup, safe while the app runs | the backup is restored, then rows created after the savepoint are copied in, so new signups are kept. Pass `--exact` to drop them. |
| Postgres | `pg_dump` in custom format | tables with a primary key are copied aside, the dump is restored with `pg_restore --clean` in one transaction, then rows created since are put back (`ON CONFLICT DO NOTHING`, foreign keys retried in any order, sequences moved forward). Pass `--exact` to drop them. Needs `psql`. |
| DNS, infra | not yet | coming soon |

Every `undo to` first saves the present as an automatic savepoint, so going back can itself be undone. The last line tells you how.

## Automatic

`undo init` sets up everything, so nobody has to remember anything:

1. **A savepoint before every risky agent command.** It installs a hook into Claude Code (`.claude/settings.json`, PreToolUse on shell and MCP tools, plus a savepoint when a session starts) and Cursor (`.cursor/hooks.json`, before shell and MCP calls), and a short block in `AGENTS.md` for Codex and other agents. `undo guard` reads each command: SQL that drops, truncates, deletes or alters, migrations, `rm -rf`, `git reset --hard`, writes to `.env` get a savepoint first and then run. Things a savepoint cannot take back (force push, `terraform destroy`, `DROP DATABASE`, `kubectl delete`, deleting cloud resources) also get a savepoint, then the agent has to ask you. Everything else runs untouched, and outside an Undoable project the hook does nothing.
2. **Offsite copies.** After `undo login`, each savepoint is compressed, encrypted on your machine and copied offsite in the background. `undo pull` brings them back on any machine, and `undo to <id>` fetches a missing savepoint by itself. Back up your key with `undo key` and restore it with `undo key import`.
3. **Daily savepoint with a tested restore.** A crontab line runs `undo daily` every night: a fresh savepoint, its offsite copy, and `undo verify`, which checks that every layer can really be restored. Results show in the dashboard.
4. **New rows survive going back**, for SQLite and Postgres.

Set `UNDOABLE_NO_SCHEDULE=1` before `undo init` to skip the crontab, or `undo schedule off` later.

## Commands

| Command | What it does |
|---|---|
| `undo init` | detects git, `.env*` files, SQLite files and a Postgres `DATABASE_URL`, then writes `undoable.toml` |
| `undo save [message]` | saves every layer. Prints the id, like `sp_8f2a`. |
| `undo log [--json]` | lists savepoints, newest first |
| `undo diff [savepoint]` | files added, changed and deleted, env keys added, removed and changed, and row counts per table |
| `undo to <savepoint> [--exact]` | goes back. Accepts a full id, a short prefix, or `last` (your newest savepoint) |
| `undo run <command>` | saves, runs the command, and tells you how to go back if it fails. Passes the exit code through. |
| `undo status` | what is protected here and the latest savepoint |
| `undo login` | signs this machine in to the dashboard with your GitHub account (opens a page to approve a code) |
| `undo push [savepoint]` | sends savepoints made before login to the dashboard |
| `undo whoami`, `undo logout` | which account this machine uses, and signing it out |
| `undo backup` | copies every savepoint not yet offsite. Runs by itself after each save |
| `undo pull [savepoint]` | brings offsite savepoints back to this machine |
| `undo verify [savepoint] [--all]` | proves savepoints can be restored. Exit code 2 if one cannot |
| `undo schedule on\|off\|status` | the nightly savepoint, offsite copy and restore check |
| `undo key [show\|import]` | the key that encrypts offsite copies |
| `undo hooks` | installs the agent hooks again |

## Dashboard

After `undo login`, every savepoint also appears at https://undoable.pages.dev/dashboard. On the Team plan, projects shared with your team appear for everyone in it, and `undo to` is recorded in the team audit log. Full docs: https://undoable.pages.dev/docs. Only details are sent: id, message, who made it, time, layer names, file and row counts, table names and env file names. Never file contents, database rows or env values. Turn it off per project with `[cloud] sync = false` in undoable.toml, and set the dashboard project name with `[cloud] project = "name"`.

## For agents

`undo init` already writes the hooks and the AGENTS.md block. Savepoints record who made them. Set `UNDOABLE_ACTOR` to name your agent (Claude Code is detected on its own).

## Storage

Savepoints live in `.undoable/savepoints/<id>/` with a `savepoint.json` manifest. The folder ignores itself in git. Files are written once, made read only and kept in a folder only you can open. Database copies are compressed. There is no delete command. Code snapshots are git objects kept alive by `refs/undoable/<id>`.

Without `undo login`, savepoints sit on the same machine as the app, so they protect against mistakes, not against losing the machine. With it, the encrypted offsite copies cover that too. Plans and limits: https://undoable.pages.dev/#pricing.

## Development

```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

The tests run the real binary against throwaway git repos with an `.env` file and a SQLite database.

## Releasing

Bump `version` in `Cargo.toml` (run `cargo build` so `Cargo.lock` follows), commit and push to main. That is the whole release.

`.github/workflows/release.yml` notices a version without a tag, builds all five targets, creates the tag and a GitHub Release with them, and, when the secrets exist, updates the Homebrew tap (`HOMEBREW_TAP_TOKEN`, write access to `itsundoable/homebrew-tap`) and publishes `undo-cli` to npm (Trusted Publishing with the repository variable `NPM_PUBLISH=true`, or `NPM_TOKEN` for the first publish). The install scripts always take the latest release.
