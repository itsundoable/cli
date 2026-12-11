<p align="center">
  <a href="https://undoable.dev"><img src=".github/banner.png" alt="undo: savepoints for your whole app. An agent runs DROP TABLE users, then undo to last brings code, database and .env back in 0.1s."></a>
</p>

<h1 align="center">undo</h1>

<p align="center">
  <b>An undo button for your whole app.</b><br>
  Code, databases, files and env go back together, in one command.
</p>

<p align="center">
  <a href="https://github.com/itsundoable/undo-cli/releases/latest"><img src="https://img.shields.io/github/v/release/itsundoable/undo-cli?color=1f3fc4&label=release" alt="Latest release"></a>
  <a href="https://www.npmjs.com/package/undo-cli"><img src="https://img.shields.io/npm/v/undo-cli?color=1f3fc4" alt="npm"></a>
  <a href="https://github.com/itsundoable/undo-cli/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/itsundoable/undo-cli/ci.yml?branch=main&label=tests" alt="Tests"></a>
</p>

<p align="center">
  <a href="https://undoable.dev">Website</a> ·
  <a href="https://undoable.dev/docs">Docs</a> ·
  <a href="https://undoable.dev/dashboard">Dashboard</a>
</p>

---

AI agents are fast, and sometimes they drop a table, run the wrong migration or wipe your `.env`. Git can bring the code back. It cannot bring the data back.

`undo` saves your app before an agent does something risky. If it goes wrong, you go back.

```bash
undo init       # once per project
undo to last    # something broke? go back
```

That is all you need to know.

## Install

```bash
curl -fsSL https://undoable.dev/install.sh | sh
```

<details>
<summary>Windows, Homebrew, npm</summary>

```powershell
irm https://undoable.dev/install.ps1 | iex
```

```bash
brew install itsundoable/tap/undo
```

```bash
npx undo-cli init
```

Builds for macOS, Linux and Windows. From source: `cargo install --path .`

</details>

## How it works

1. **`undo init`** finds your git repo, `.env` files, databases, upload folders and Terraform, and sets up your agents: hooks, an MCP server and a short note on the rules.
2. **Before a risky command**, like `DROP TABLE`, a migration, `FLUSHALL` or `rm -rf`, a savepoint is made automatically. Commands that cannot be undone, like a force push, wait for you.
3. **To go back, just ask your agent**: "undo that", "go back to before it broke", in any language. It runs `undo to last`, which puts everything back to that moment. Rows your users created since are kept.

Going back is itself undoable. Your branches and commits are never touched.

## What it saves

| | |
|---|---|
| **Code** | every file in the folder, except what `.gitignore` skips |
| **Databases** | Postgres, MySQL, SQLite, Redis and MongoDB, including Supabase, Neon and PlanetScale. Rows, plus constraints, indexes, triggers, views, functions and types |
| **Files** | folders git ignores, like `uploads/` and `storage/` |
| **Env files** | `.env` and friends, values never printed |
| **Infra** | Terraform, OpenTofu and Pulumi state. Never applies anything: if real resources changed, `undo to` tells you to run `terraform plan` |
| **DNS** | every record of a Cloudflare zone. `undo to` puts records back, removes ones added since and sets changed ones back. Add `[[dns]] zone = "example.com"` and a `CLOUDFLARE_API_TOKEN` with Zone, DNS, Edit |
| **Anything else** | Firestore, S3, a search index: give a command to export it and one to import it |

`undo scan` lists data your app uses that is not protected yet.

Hosted databases are reached over TLS, and a certificate that fails its check stops the connection: it never falls back to plain text. For a private certificate authority, add `sslrootcert=/path/ca.pem` (Postgres) or `ssl-ca=/path/ca.pem` (MySQL) to the URL.

### Anything else

```toml
[[custom]]
name = "search"
save = "elasticdump --input=$ES_URL/items --output={dir}/items.json"
restore = "elasticdump --input={dir}/items.json --output=$ES_URL/items"
env = ["ES_URL"]
```

Or ask your agent to add it. Secrets stay in `.env`. Commands only run after you approve them with `undo approve` in your terminal, whether your agent added them or they arrived in a pulled commit, so nothing can plant a command that runs on every save.

## Commands

```bash
undo save "add discounts"   # save by hand
undo log                    # list savepoints
undo diff                   # what changed since the last one
undo to <id>                # go back to any savepoint
undo to <id> --only dns     # put back one layer, leave the rest
undo run <command>          # save, then run
undo status                 # what is protected here
undo scan                   # what is not protected yet
```

Run `undo --help` for the rest.

`undo to` exits 0 when everything came back, and 3 when it finished but something could not (rows skipped, a custom import that failed). The lines marked `!` say what, and the present is always in the safety savepoint it prints first.

## Offsite copies (optional)

Savepoints live on your machine and work offline, no account needed. If the machine itself is lost, so are they.

```bash
undo login
```

Signs in with GitHub. Savepoints are then encrypted on your machine, copied offsite, and test restored every night. See them at [undoable.dev/dashboard](https://undoable.dev/dashboard). Free up to 2 GB.

## FAQ

**Does it change my git history?**
No. It never commits, switches branch or moves `HEAD`. A restore shows up as normal uncommitted changes.

**Does it work with any agent?**
Yes. Claude Code and Cursor get hooks and the `undo mcp` server. Codex, Copilot, Gemini, Windsurf and Cline get a short note (`AGENTS.md` and their own rule files).

**Does saving often fill my disk?**
No. Each savepoint only stores what changed since the last one, so a hundred savepoints of a big database cost little more than one.

**Does every save read the whole database?**
No. Postgres and MySQL tell undo which parts changed, and only those are read. A SQLite file that did not change is not read at all. Unchanged parts of the saved tree are reused as they are.

**Can I leave?**
Any time. Savepoints live in `.undoable/` in your project, and the CLI is open source.

## Development

```bash
cargo test
```

## License

[Apache-2.0](LICENSE). Use it, change it, ship it in your company's tools.
