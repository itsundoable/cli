//! End to end tests: run the real `undo` binary against throwaway projects.

#![allow(clippy::unwrap_used)]

use rusqlite::Connection;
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
        .env_remove("CLAUDECODE")
        .output()
        .unwrap()
}

fn ok(dir: &Path, args: &[&str]) -> String {
    let out = undo(dir, args);
    assert!(
        out.status.success(),
        "undo {args:?} failed ({:?}): {}\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn sh(dir: &Path, cmd: &str, args: &[&str]) {
    assert!(
        Command::new(cmd)
            .args(args)
            .current_dir(dir)
            .status()
            .unwrap()
            .success()
    );
}

fn emails(dir: &Path) -> Vec<String> {
    let c = Connection::open(dir.join("data/app.db")).unwrap();
    let mut s = c.prepare("SELECT email FROM users ORDER BY id").unwrap();
    s.query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn columns(dir: &Path) -> Vec<String> {
    let c = Connection::open(dir.join("data/app.db")).unwrap();
    let mut s = c
        .prepare("SELECT name FROM pragma_table_info('users')")
        .unwrap();
    s.query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// A small app: git repo with one commit, an ignored .env and an ignored SQLite database.
fn app() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    sh(d, "git", &["init", "-q"]);
    std::fs::create_dir_all(d.join("src")).unwrap();
    std::fs::create_dir_all(d.join("data")).unwrap();
    std::fs::write(d.join("src/app.py"), "print('v1')\n").unwrap();
    std::fs::write(d.join(".gitignore"), ".env\ndata/\n").unwrap();
    std::fs::write(d.join(".env"), "STRIPE_KEY=sk_old\n").unwrap();
    let c = Connection::open(d.join("data/app.db")).unwrap();
    c.execute_batch(
        "CREATE TABLE users(id INTEGER PRIMARY KEY, email TEXT, phone TEXT);
        INSERT INTO users(email, phone) VALUES ('a@x', '1'), ('b@x', '2');
        CREATE TABLE events(name TEXT);
        INSERT INTO events VALUES ('boot');",
    )
    .unwrap();
    sh(
        d,
        "git",
        &["-c", "user.name=t", "-c", "user.email=t@t", "add", "."],
    );
    sh(
        d,
        "git",
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "init",
        ],
    );
    tmp
}

/// What an agent might do: break the code, add a file, rotate a key, drop a column, keep getting signups.
fn break_it(d: &Path) {
    std::fs::write(d.join("src/app.py"), "print('broken')\n").unwrap();
    std::fs::write(d.join("src/new.py"), "x = 1\n").unwrap();
    std::fs::write(d.join(".env"), "STRIPE_KEY=sk_new\nEXTRA=1\n").unwrap();
    let c = Connection::open(d.join("data/app.db")).unwrap();
    c.execute_batch(
        "ALTER TABLE users DROP COLUMN phone;
        INSERT INTO users(email) VALUES ('c@x'), ('d@x');
        DELETE FROM users WHERE id = 1;
        INSERT INTO events VALUES ('signup');",
    )
    .unwrap();
}

#[test]
fn init_finds_every_layer() {
    let tmp = app();
    let out = ok(tmp.path(), &["init"]);
    assert!(
        out.contains("git working tree") && out.contains(".env") && out.contains("data/app.db"),
        "{out}"
    );
    let toml = std::fs::read_to_string(tmp.path().join("undoable.toml")).unwrap();
    assert!(
        toml.contains("kind = \"sqlite\"") && toml.contains("path = \"data/app.db\""),
        "{toml}"
    );
    assert!(
        !undo(tmp.path(), &["init"]).status.success(),
        "second init must refuse without --force"
    );
}

#[test]
fn going_back_restores_everything_and_keeps_new_rows() {
    let tmp = app();
    let d = tmp.path();
    ok(d, &["init"]);
    ok(d, &["save", "add", "discount", "codes"]);
    break_it(d);

    let diff = ok(d, &["diff"]);
    assert!(
        diff.contains("src/new.py") && diff.contains("STRIPE_KEY") && diff.contains("users"),
        "{diff}"
    );
    assert!(
        !diff.contains("sk_new") && !diff.contains("sk_old"),
        "env values must never be printed: {diff}"
    );

    let out = ok(d, &["to", "last"]);
    assert!(out.contains("3 new kept"), "{out}");
    assert_eq!(
        std::fs::read_to_string(d.join("src/app.py")).unwrap(),
        "print('v1')\n"
    );
    assert!(!d.join("src/new.py").exists());
    assert_eq!(
        std::fs::read_to_string(d.join(".env")).unwrap(),
        "STRIPE_KEY=sk_old\n"
    );
    assert_eq!(
        columns(d),
        ["id", "email", "phone"],
        "the dropped column is back"
    );
    assert_eq!(
        emails(d),
        ["a@x", "b@x", "c@x", "d@x"],
        "deleted row is back and new signups are kept"
    );

    // git history and the user's index are untouched
    let status = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(d)
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&status.stdout).trim(),
        "?? .claude/\n?? .cursor/\n?? .mcp.json\n?? AGENTS.md\n?? undoable.toml"
    );
}

#[test]
fn exact_drops_new_rows() {
    let tmp = app();
    let d = tmp.path();
    ok(d, &["init"]);
    ok(d, &["save"]);
    break_it(d);
    ok(d, &["to", "last", "--exact"]);
    assert_eq!(emails(d), ["a@x", "b@x"]);
}

#[test]
fn a_deleted_database_file_comes_back() {
    let tmp = app();
    let d = tmp.path();
    ok(d, &["init"]);
    ok(d, &["save"]);
    std::fs::remove_file(d.join("data/app.db")).unwrap();
    ok(d, &["to", "last"]);
    assert_eq!(emails(d), ["a@x", "b@x"]);
    assert_eq!(columns(d), ["id", "email", "phone"]);
}

#[test]
fn going_back_can_be_undone() {
    let tmp = app();
    let d = tmp.path();
    ok(d, &["init"]);
    ok(d, &["save", "before"]);
    break_it(d);
    let out = ok(d, &["to", "last"]);
    let safety = out
        .lines()
        .find_map(|l| l.trim().strip_prefix("Changed your mind? undo to "))
        .unwrap()
        .to_string();
    ok(d, &["to", &safety]);
    assert_eq!(
        std::fs::read_to_string(d.join("src/app.py")).unwrap(),
        "print('broken')\n"
    );
    assert!(d.join("src/new.py").exists());
    assert_eq!(
        std::fs::read_to_string(d.join(".env")).unwrap(),
        "STRIPE_KEY=sk_new\nEXTRA=1\n"
    );
    assert_eq!(columns(d), ["id", "email"]);
    assert_eq!(emails(d), ["b@x", "c@x", "d@x"]);
}

#[test]
fn run_saves_first_and_passes_the_exit_code() {
    let tmp = app();
    let d = tmp.path();
    ok(d, &["init"]);
    let out = undo(d, &["run", "sh", "-c", "exit 3"]);
    assert_eq!(out.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&out.stderr).contains("To go back: undo to sp_"));
    let log = ok(d, &["log", "--json"]);
    let list: serde_json::Value = serde_json::from_str(&log).unwrap();
    assert_eq!(list[0]["message"], "before: sh -c exit 3");
}

#[test]
fn savepoints_are_read_only_and_partial_saves_leave_nothing() {
    let tmp = app();
    let d = tmp.path();
    ok(d, &["init"]);
    let out = ok(d, &["save"]);
    let id = out.split_whitespace().nth(1).unwrap().to_string();
    let manifest = d
        .join(".undoable/savepoints")
        .join(&id)
        .join("savepoint.json");
    assert!(
        std::fs::metadata(&manifest)
            .unwrap()
            .permissions()
            .readonly()
    );

    std::fs::write(d.join("data/app.db"), "not a database").unwrap();
    assert!(!undo(d, &["save"]).status.success());
    let entries = std::fs::read_dir(d.join(".undoable/savepoints"))
        .unwrap()
        .count();
    assert_eq!(
        entries, 2,
        "a failed save must not leave a savepoint behind (init made the first one)"
    );
}

#[test]
fn unknown_savepoint_is_a_clear_error() {
    let tmp = app();
    let d = tmp.path();
    ok(d, &["init"]);
    let out = undo(d, &["to", "nope"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("no savepoint matches nope"));
}

fn guard(dir: &Path, agent: &str, event: serde_json::Value) -> String {
    use std::io::Write;
    let mut child = Command::new(env!("CARGO_BIN_EXE_undo"))
        .args(["guard", "--agent", agent])
        .current_dir(dir)
        .env("NO_COLOR", "1")
        .env("UNDOABLE_NO_BACKGROUND", "1")
        .env(
            "UNDOABLE_CONFIG_DIR",
            dir.join(".git").join("undoable-test-config"),
        )
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(event.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn count(d: &Path) -> usize {
    std::fs::read_dir(d.join(".undoable/savepoints"))
        .unwrap()
        .count()
}

#[test]
fn init_installs_agent_hooks_and_the_guard_saves_before_risky_commands() {
    let tmp = app();
    let d = tmp.path();
    ok(d, &["init"]);
    let settings = std::fs::read_to_string(d.join(".claude/settings.json")).unwrap();
    assert!(settings.contains("guard --agent claude"));
    assert!(
        std::fs::read_to_string(d.join(".cursor/hooks.json"))
            .unwrap()
            .contains("beforeShellExecution")
    );
    assert!(
        std::fs::read_to_string(d.join("AGENTS.md"))
            .unwrap()
            .contains("undo to last")
    );
    // Running it twice does not add the hooks twice.
    ok(d, &["hooks"]);
    let again = std::fs::read_to_string(d.join(".claude/settings.json")).unwrap();
    assert_eq!(again.matches("guard --agent claude\"").count(), 1);

    let before = count(d);
    let quiet = guard(
        d,
        "claude",
        serde_json::json!({"cwd": d, "tool_name": "Bash", "tool_input": {"command": "ls -la"}}),
    );
    assert!(quiet.is_empty());
    assert_eq!(count(d), before, "harmless commands make no savepoint");

    let out = guard(
        d,
        "claude",
        serde_json::json!({"cwd": d, "tool_name": "Bash", "tool_input": {"command": "sqlite3 data/app.db 'DELETE FROM users'"}}),
    );
    assert!(out.contains("undo to sp_"), "{out}");
    assert_eq!(count(d), before + 1);

    let out = guard(
        d,
        "claude",
        serde_json::json!({"cwd": d, "tool_name": "Bash", "tool_input": {"command": "git push --force origin main"}}),
    );
    assert!(out.contains("\"permissionDecision\":\"ask\""), "{out}");

    let out = guard(
        d,
        "cursor",
        serde_json::json!({"cwd": d, "command": "rm -rf src"}),
    );
    assert!(out.contains("\"permission\":\"allow\""), "{out}");

    // Outside a project the guard stays out of the way.
    let elsewhere = tempfile::tempdir().unwrap();
    assert!(
        guard(
            elsewhere.path(),
            "claude",
            serde_json::json!({"tool_input": {"command": "rm -rf build"}})
        )
        .is_empty()
    );
}

#[test]
fn verify_checks_every_layer() {
    let tmp = app();
    let d = tmp.path();
    ok(d, &["init"]);
    let out = ok(d, &["verify"]);
    assert!(out.contains("every block intact"), "{out}");
    assert!(out.contains("files readable"), "{out}");
}

/// Needs a disposable Postgres: UNDOABLE_TEST_PG=postgres://user@host:port/ (a database is created and dropped).
#[test]
fn postgres_goes_back_and_keeps_new_rows() {
    let Ok(base) = std::env::var("UNDOABLE_TEST_PG") else {
        return;
    };
    let name = format!("undoable_test_{}", std::process::id());
    let psql = |db: &str, sql: &str| -> String {
        let out = Command::new("psql")
            .args([
                "-X",
                "-At",
                "-v",
                "ON_ERROR_STOP=1",
                "--dbname",
                &format!("{base}{db}"),
                "-c",
                sql,
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    psql("postgres", &format!("DROP DATABASE IF EXISTS {name}"));
    psql("postgres", &format!("CREATE DATABASE {name}"));
    let url = format!("{base}{name}");
    psql(&name, "CREATE TABLE users (id serial PRIMARY KEY, email text UNIQUE NOT NULL);
        CREATE TABLE orders (id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY, user_id int NOT NULL REFERENCES users(id), total int);
        INSERT INTO users (email) VALUES ('a@x'), ('b@x');
        INSERT INTO orders (user_id, total) VALUES (1, 10);");

    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    std::fs::write(d.join(".env"), format!("DATABASE_URL={url}\n")).unwrap();
    ok(d, &["init"]);
    assert!(
        std::fs::read_to_string(d.join("undoable.toml"))
            .unwrap()
            .contains("postgres")
    );
    let out = ok(d, &["save", "before cleanup"]);
    let id = out.split_whitespace().nth(1).unwrap().to_string();

    // The agent's mistake, and a customer who signs up after it.
    psql(
        &name,
        "DELETE FROM orders; DELETE FROM users WHERE email = 'a@x';
        INSERT INTO users (email) VALUES ('c@x');
        INSERT INTO orders (user_id, total) SELECT id, 99 FROM users WHERE email = 'c@x';",
    );

    let out = ok(d, &["to", &id]);
    assert!(out.contains("2 new kept"), "{out}");
    assert_eq!(
        psql(
            &name,
            "SELECT string_agg(email, ',' ORDER BY email) FROM users"
        ),
        "a@x,b@x,c@x"
    );
    assert_eq!(
        psql(
            &name,
            "SELECT string_agg(total::text, ',' ORDER BY total) FROM orders"
        ),
        "10,99"
    );
    // Sequences moved past the rows that came back, so the app keeps working.
    psql(
        &name,
        "INSERT INTO users (email) VALUES ('d@x'); INSERT INTO orders (user_id, total) VALUES (1, 5);",
    );
    assert_eq!(
        psql(
            &name,
            "SELECT count(*) FROM information_schema.schemata WHERE schema_name = 'undoable_keep'"
        ),
        "0"
    );

    let out = ok(d, &["to", &id, "--exact"]);
    assert!(
        out.contains("rows back") && !out.contains("new kept"),
        "{out}"
    );
    assert_eq!(
        psql(
            &name,
            "SELECT string_agg(email, ',' ORDER BY email) FROM users"
        ),
        "a@x,b@x"
    );
    ok(d, &["verify"]);
    psql("postgres", &format!("DROP DATABASE {name}"));
}

/// The MySQL tests share one database, and an undo puts all of it back.
static MYSQL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Needs a disposable MySQL database: UNDOABLE_TEST_MYSQL=mysql://user:pass@host:port/db (its tables are replaced).
#[test]
fn mysql_goes_back_and_keeps_new_rows() {
    use mysql::prelude::Queryable;
    let Ok(url) = std::env::var("UNDOABLE_TEST_MYSQL") else {
        return;
    };
    let _one = MYSQL.lock().unwrap_or_else(|e| e.into_inner());
    let mut c = mysql::Conn::new(mysql::Opts::from_url(&url).unwrap()).unwrap();
    let mut sql = |q: &str| -> Vec<String> {
        c.query::<Option<String>, _>(q)
            .unwrap()
            .into_iter()
            .map(|v| v.unwrap_or_default())
            .collect()
    };
    sql("SET FOREIGN_KEY_CHECKS = 0");
    sql("DROP TABLE IF EXISTS orders, users, notes");
    sql("SET FOREIGN_KEY_CHECKS = 1");
    sql(
        "CREATE TABLE users (id INT AUTO_INCREMENT PRIMARY KEY, email VARCHAR(50) UNIQUE NOT NULL, phone VARCHAR(20))",
    );
    sql(
        "CREATE TABLE orders (id INT AUTO_INCREMENT PRIMARY KEY, user_id INT NOT NULL, total INT, FOREIGN KEY (user_id) REFERENCES users(id))",
    );
    sql("CREATE TABLE notes (body TEXT)");
    sql("INSERT INTO users (email, phone) VALUES ('a@x', '1'), ('b@x', '2')");
    sql("INSERT INTO orders (user_id, total) VALUES (1, 10)");
    sql("INSERT INTO notes VALUES ('keep'), ('keep')");

    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    std::fs::write(d.join(".env"), format!("DATABASE_URL={url}\n")).unwrap();
    ok(d, &["init"]);
    assert!(
        std::fs::read_to_string(d.join("undoable.toml"))
            .unwrap()
            .contains("mysql")
    );
    ok(d, &["save", "before cleanup"]);

    sql("ALTER TABLE users DROP COLUMN phone");
    sql("SET FOREIGN_KEY_CHECKS = 0");
    sql("DROP TABLE orders");
    sql("SET FOREIGN_KEY_CHECKS = 1");
    sql("DELETE FROM users WHERE email = 'a@x'");
    sql("INSERT INTO users (email) VALUES ('c@x')");
    sql("DELETE FROM notes");

    let out = ok(d, &["to", "last"]);
    assert!(out.contains("1 new kept"), "{out}");
    assert_eq!(
        sql("SELECT CONCAT(email, ':', IFNULL(phone, '-')) FROM users ORDER BY email"),
        ["a@x:1", "b@x:2", "c@x:-"]
    );
    assert_eq!(sql("SELECT CAST(total AS CHAR) FROM orders"), ["10"]);
    assert_eq!(sql("SELECT body FROM notes"), ["keep", "keep"]);
    sql("INSERT INTO orders (user_id, total) VALUES (1, 5)");
    ok(d, &["verify"]);
}

/// The small app plus an ignored uploads folder: nested folders, a binary file, an empty folder.
fn app_with_uploads() -> tempfile::TempDir {
    let tmp = app();
    let d = tmp.path();
    std::fs::write(d.join(".gitignore"), ".env\ndata/\nuploads/\n").unwrap();
    std::fs::create_dir_all(d.join("uploads/avatars/2024")).unwrap();
    std::fs::create_dir_all(d.join("uploads/empty")).unwrap();
    std::fs::write(d.join("uploads/avatars/2024/me.png"), png()).unwrap();
    std::fs::write(d.join("uploads/notes.txt"), "hello\n").unwrap();
    tmp
}

fn png() -> Vec<u8> {
    let mut x: u32 = 7;
    let mut out = b"\x89PNG\r\n\x1a\n\0\0\xff".to_vec();
    out.extend((0..300_000).map(|_| {
        x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        (x >> 16) as u8
    }));
    out
}

#[test]
fn init_finds_ignored_upload_folders() {
    let tmp = app_with_uploads();
    let d = tmp.path();
    std::fs::create_dir_all(d.join("node_modules/x")).unwrap();
    let out = ok(d, &["init"]);
    assert!(out.contains("files     uploads"), "{out}");
    let toml = std::fs::read_to_string(d.join("undoable.toml")).unwrap();
    assert!(toml.contains("paths = [\"uploads\"]"), "{toml}");
    assert!(ok(d, &["log"]).contains("files"));
}

#[test]
fn deleted_uploads_come_back_and_new_ones_go_until_undone() {
    let tmp = app_with_uploads();
    let d = tmp.path();
    ok(d, &["init"]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            d.join("uploads/notes.txt"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        std::os::unix::fs::symlink("avatars/2024/me.png", d.join("uploads/latest.png")).unwrap();
    }
    ok(d, &["save", "before cleanup"]);

    // The agent wipes the folder, then a user uploads something new.
    std::fs::remove_dir_all(d.join("uploads")).unwrap();
    std::fs::create_dir_all(d.join("uploads/new")).unwrap();
    std::fs::write(d.join("uploads/new/after.jpg"), b"\xff\xd8 new").unwrap();

    let diff = ok(d, &["diff"]);
    assert!(
        diff.contains("deleted uploads/avatars/2024/me.png")
            && diff.contains("added   uploads/new/after.jpg"),
        "{diff}"
    );
    assert!(
        !diff.contains("src/"),
        "the code layer must not see uploads: {diff}"
    );

    let out = ok(d, &["to", "last"]);
    assert!(out.contains("files"), "{out}");
    assert_eq!(
        std::fs::read(d.join("uploads/avatars/2024/me.png")).unwrap(),
        png()
    );
    assert_eq!(
        std::fs::read_to_string(d.join("uploads/notes.txt")).unwrap(),
        "hello\n"
    );
    assert!(d.join("uploads/empty").is_dir());
    assert!(
        !d.join("uploads/new").exists(),
        "uploads made since are removed"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(d.join("uploads/notes.txt"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let link = std::fs::read_link(d.join("uploads/latest.png")).unwrap();
        assert_eq!(link, std::path::Path::new("avatars/2024/me.png"));
    }

    // Undoing the undo brings the new upload back and the old ones go again.
    let safety = out
        .lines()
        .find_map(|l| l.trim().strip_prefix("Changed your mind? undo to "))
        .unwrap()
        .to_string();
    ok(d, &["to", &safety]);
    assert_eq!(
        std::fs::read(d.join("uploads/new/after.jpg")).unwrap(),
        b"\xff\xd8 new"
    );
    assert!(!d.join("uploads/avatars").exists());

    let out = ok(d, &["verify", "--all"]);
    assert!(
        out.contains("every chunk intact") && !out.contains("FAILED"),
        "{out}"
    );
}

#[test]
fn files_paths_outside_the_project_are_refused() {
    let tmp = app_with_uploads();
    let d = tmp.path();
    ok(d, &["init"]);
    let toml = std::fs::read_to_string(d.join("undoable.toml")).unwrap();
    std::fs::write(
        d.join("undoable.toml"),
        toml.replace("paths = [\"uploads\"]", "paths = [\"../elsewhere\"]"),
    )
    .unwrap();
    let out = undo(d, &["save"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("inside the project"));
}

/// Runs `undo mcp`, sends each message as one line, and returns every line it wrote to stdout.
fn mcp(dir: &Path, messages: &[serde_json::Value]) -> Vec<serde_json::Value> {
    use std::io::Write;
    let mut child = Command::new(env!("CARGO_BIN_EXE_undo"))
        .arg("mcp")
        .current_dir(dir)
        .env("NO_COLOR", "1")
        .env("UNDOABLE_NO_BACKGROUND", "1")
        .env(
            "UNDOABLE_CONFIG_DIR",
            dir.join(".git").join("undoable-test-config"),
        )
        .env_remove("UNDOABLE_ACTOR")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for m in messages {
        writeln!(stdin, "{m}").unwrap();
    }
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|_| panic!("not JSON on stdout: {l}")))
        .collect()
}

fn call(id: u64, name: &str, args: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": name, "arguments": args}})
}

fn text(reply: &serde_json::Value) -> String {
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn mcp_server_saves_lists_and_goes_back() {
    use serde_json::json;
    let tmp = app();
    let d = tmp.path();
    ok(d, &["init"]);
    let replies = mcp(
        d,
        &[
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "claude-code", "version": "2"}}}),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            call(3, "undo_save", json!({"message": "before dropping phone"})),
            call(4, "undo_list", json!({})),
            json!({"jsonrpc": "2.0", "id": 5, "method": "ping"}),
            json!({"jsonrpc": "2.0", "id": 6, "method": "nope"}),
        ],
    );
    // The notification gets no reply; everything else gets exactly one, in order.
    let ids: Vec<u64> = replies.iter().map(|r| r["id"].as_u64().unwrap()).collect();
    assert_eq!(ids, [1, 2, 3, 4, 5, 6]);
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-06-18");
    assert!(
        replies[0]["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("undo to last")
    );
    let names: Vec<&str> = replies[1]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "undo_save",
            "undo_list",
            "undo_diff",
            "undo_to",
            "undo_status",
            "undo_add_source"
        ]
    );
    let saved = text(&replies[2]);
    assert!(saved.starts_with("Saved sp_"), "{saved}");
    let listed = text(&replies[3]);
    assert!(listed.contains("before dropping phone"), "{listed}");
    assert!(listed.contains("claude code"), "{listed}");
    assert_eq!(replies[4]["result"], json!({}));
    assert_eq!(replies[5]["error"]["code"], -32601);

    // Break things, look at the damage, go back.
    break_it(d);
    let replies = mcp(
        d,
        &[
            call(1, "undo_diff", json!({})),
            call(2, "undo_to", json!({"savepoint": "last"})),
            call(3, "undo_to", json!({"savepoint": "sp_nothere"})),
            call(4, "undo_status", json!({})),
        ],
    );
    let diff = text(&replies[0]);
    assert!(diff.contains("src/app.py"), "{diff}");
    let back = text(&replies[1]);
    assert!(back.contains("call undo_to with savepoint \"sp_"), "{back}");
    assert_eq!(
        std::fs::read_to_string(d.join("src/app.py")).unwrap(),
        "print('v1')\n"
    );
    assert_eq!(replies[2]["result"]["isError"], true);
    assert!(text(&replies[3]).contains("db app"));
}

#[test]
fn init_tells_every_agent_how_to_go_back() {
    let tmp = app();
    let d = tmp.path();
    std::fs::create_dir_all(d.join(".github")).unwrap();
    std::fs::write(d.join("GEMINI.md"), "# My notes\n").unwrap();
    std::fs::write(
        d.join(".mcp.json"),
        r#"{"mcpServers":{"db":{"command":"x"}}}"#,
    )
    .unwrap();
    ok(d, &["init"]);
    ok(d, &["hooks"]);

    let mcp_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(d.join(".mcp.json")).unwrap()).unwrap();
    assert_eq!(mcp_json["mcpServers"]["db"]["command"], "x", "kept");
    assert_eq!(mcp_json["mcpServers"]["undoable"]["args"][0], "mcp");
    let cursor: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(d.join(".cursor/mcp.json")).unwrap())
            .unwrap();
    assert_eq!(cursor["mcpServers"]["undoable"]["args"][0], "mcp");

    let skill = std::fs::read_to_string(d.join(".claude/skills/undo/SKILL.md")).unwrap();
    assert!(skill.starts_with("---\nname: undo\ndescription: "));
    assert!(skill.contains("undo to last"));
    assert!(
        std::fs::read_to_string(d.join(".cursor/rules/undoable.mdc"))
            .unwrap()
            .contains("alwaysApply: true")
    );
    for f in ["AGENTS.md", "GEMINI.md", ".github/copilot-instructions.md"] {
        let t = std::fs::read_to_string(d.join(f)).unwrap();
        assert_eq!(t.matches("<!-- undoable:start -->").count(), 1, "{f}");
        assert!(t.contains("balikin"), "{f}");
    }
    assert!(
        std::fs::read_to_string(d.join("GEMINI.md"))
            .unwrap()
            .starts_with("# My notes\n")
    );
    // Agents this project does not use get nothing.
    assert!(!d.join(".windsurf").exists());
    assert!(!d.join(".clinerules").exists());

    let settings = std::fs::read_to_string(d.join(".claude/settings.json")).unwrap();
    // `undo`, or the full path to it when it is not on PATH, but never a bare `guard`.
    assert!(
        settings.contains("undo guard --agent claude")
            || settings.contains("undo\\\" guard --agent claude"),
        "{settings}"
    );
    assert!(!settings.contains("\"guard --agent"), "{settings}");
    assert!(settings.contains("mcp__undoable__undo_save"));
}

#[test]
fn guard_saves_before_big_file_edits_only() {
    use serde_json::json;
    let tmp = app();
    let d = tmp.path();
    ok(d, &["init"]);
    let before = count(d);
    let edit = |tool: &str, input: serde_json::Value| {
        guard(
            d,
            "claude",
            json!({"cwd": d, "tool_name": tool, "tool_input": input}),
        )
    };
    // Small edits, new files, code that mentions SQL, and undo itself pass without a savepoint.
    assert!(
        edit(
            "Edit",
            json!({"file_path": d.join("src/app.py"), "old_string": "v1", "new_string": "v2"})
        )
        .is_empty()
    );
    assert!(
        edit(
            "Write",
            json!({"file_path": d.join("src/db.py"), "content": "DROP TABLE users; migrate"})
        )
        .is_empty()
    );
    assert!(edit("mcp__undoable__undo_to", json!({"savepoint": "last"})).is_empty());
    assert!(
        edit(
            "Bash",
            json!({"command": "undo save \"before drop table users\""})
        )
        .is_empty()
    );
    assert_eq!(count(d), before);

    let out = edit(
        "Write",
        json!({"file_path": d.join(".env"), "content": "X=1\n"}),
    );
    assert!(out.contains("undo to sp_"), "{out}");
    let big = "line\n".repeat(40);
    let out = edit(
        "Edit",
        json!({"file_path": d.join("src/app.py"), "old_string": big, "new_string": ""}),
    );
    assert!(out.contains("undo to sp_"), "{out}");
    assert_eq!(count(d), before + 2);
}

fn safety_of(out: &str) -> String {
    out.lines()
        .find_map(|l| l.trim().strip_prefix("Changed your mind? undo to "))
        .unwrap()
        .to_string()
}

/// Needs a disposable Redis database and redis-cli: UNDOABLE_TEST_REDIS=redis://:pass@host:port/db
/// (the database is emptied).
#[test]
fn redis_goes_back_and_keeps_new_keys() {
    let Ok(url) = std::env::var("UNDOABLE_TEST_REDIS") else {
        return;
    };
    let cli = |args: &[&str]| -> String {
        let out = Command::new("redis-cli")
            .args(["-u", &url, "--no-auth-warning"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    cli(&["FLUSHDB"]);
    cli(&["SET", "a", "1"]);
    cli(&["HSET", "user:1", "email", "a@x", "plan", "pro"]);
    cli(&["RPUSH", "queue", "j1", "j2"]);
    cli(&["SADD", "tags", "x", "y"]);
    cli(&["SET", "session", "s1", "EX", "1000"]);
    cli(&["SET", "old", "gone soon"]);
    cli(&["SET", "cart:42", "old cart"]);

    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    std::fs::write(d.join(".env"), format!("REDIS_URL={url}\n")).unwrap();
    let out = ok(d, &["init"]);
    assert!(out.contains("redis from REDIS_URL"), "{out}");
    cli(&["DEL", "old", "cart:42"]);
    let out = ok(d, &["save", "before cleanup"]);
    let id = out.split_whitespace().nth(1).unwrap().to_string();

    // The agent empties the cache, a user signs up after it, an old key comes back exactly as
    // it was before the savepoint, and a deleted cart id is used again for a new cart.
    cli(&["FLUSHDB"]);
    cli(&["SET", "a", "999"]);
    cli(&["HSET", "user:2", "email", "b@x"]);
    cli(&["SET", "old", "gone soon"]);
    cli(&["SET", "cart:42", "new cart"]);

    let out = ok(d, &["to", &id]);
    assert!(out.contains("2 new kept"), "{out}");
    assert_eq!(cli(&["GET", "a"]), "1");
    assert_eq!(cli(&["HGET", "user:1", "plan"]), "pro");
    assert_eq!(cli(&["LRANGE", "queue", "0", "-1"]), "j1\nj2");
    assert_eq!(cli(&["SCARD", "tags"]), "2");
    let ttl: i64 = cli(&["TTL", "session"]).parse().unwrap();
    assert!((900..=1000).contains(&ttl), "{ttl}");
    assert_eq!(cli(&["HGET", "user:2", "email"]), "b@x");
    // Back exactly as it was before the savepoint: not new, so it goes again.
    assert_eq!(cli(&["EXISTS", "old"]), "0");
    // A key used again with other data is new, and stays.
    assert_eq!(cli(&["GET", "cart:42"]), "new cart");

    // Changed my mind: back to the broken state.
    let out = ok(d, &["to", &safety_of(&out)]);
    assert!(out.contains("keys back"), "{out}");
    assert_eq!(cli(&["GET", "a"]), "999");
    assert_eq!(cli(&["EXISTS", "user:1"]), "0");
    assert_eq!(cli(&["GET", "old"]), "gone soon");

    let out = ok(d, &["to", &id, "--exact"]);
    assert!(!out.contains("new kept"), "{out}");
    assert_eq!(cli(&["DBSIZE"]), "5");
    assert_eq!(cli(&["EXISTS", "user:2"]), "0");
    ok(d, &["verify"]);
    cli(&["FLUSHDB"]);
}

/// Needs a disposable MongoDB and mongosh: UNDOABLE_TEST_MONGO=mongodb://user:pass@host:port/
/// (a database is created and dropped).
#[test]
fn mongodb_goes_back_and_keeps_new_documents() {
    let Ok(base) = std::env::var("UNDOABLE_TEST_MONGO") else {
        return;
    };
    let url = format!(
        "{base}undoable_test_{}?authSource=admin",
        std::process::id()
    );
    let js = |code: &str| -> String {
        let out = Command::new("mongosh")
            .args(["--quiet", &url, "--eval", code])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    js("db.dropDatabase();
        db.createCollection('users', {validator: {email: {$type: 'string'}}});
        db.users.createIndex({email: 1}, {unique: true});
        db.users.insertMany([
            {_id: 1, email: 'a@x', joined: new Date(0), score: NumberDecimal('1.5')},
            {_id: 2, email: 'b@x', tags: ['x', {deep: true}]},
            {_id: 'old', email: 'old@x'}]);
        db.orders.insertMany([{user: 1, total: 10}, {user: 2, total: 20}]);
        db.orders.createIndex({user: 1, total: -1}, {name: 'by_user'});");

    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    std::fs::write(d.join(".env"), format!("MONGODB_URI={url}\n")).unwrap();
    let out = ok(d, &["init"]);
    assert!(out.contains("mongodb from MONGODB_URI"), "{out}");
    js("db.users.deleteOne({_id: 'old'})");
    let out = ok(d, &["save", "before cleanup"]);
    let id = out.split_whitespace().nth(1).unwrap().to_string();
    let users = || js("db.users.find().sort({email: 1}).toArray().map(u => u.email).join(',')");
    let before = js("EJSON.stringify(db.users.find().sort({_id: 1}).toArray())");

    // The agent drops a collection and edits users. A new user signs up, an old one is back.
    js("db.orders.drop();
        db.users.deleteOne({_id: 1});
        db.users.updateOne({_id: 2}, {$set: {email: 'B@x'}, $unset: {tags: 1}});
        db.users.insertOne({_id: 3, email: 'c@x'});
        db.users.insertOne({_id: 'old', email: 'old@x'});");

    let out = ok(d, &["to", &id]);
    assert!(out.contains("1 new kept"), "{out}");
    assert_eq!(users(), "a@x,b@x,c@x");
    assert_eq!(
        js("EJSON.stringify(db.users.find({_id: {$ne: 3}}).sort({_id: 1}).toArray())"),
        before
    );
    assert_eq!(js("db.orders.countDocuments()"), "2");
    assert_eq!(
        js("db.orders.getIndexes().map(i => i.name).sort().join(',')"),
        "_id_,by_user"
    );

    // Changed my mind: back to the broken state.
    let out = ok(d, &["to", &safety_of(&out)]);
    assert!(out.contains("documents back"), "{out}");
    assert_eq!(users(), "B@x,c@x,old@x");

    let out = ok(d, &["to", &id, "--exact"]);
    assert!(!out.contains("new kept"), "{out}");
    assert_eq!(users(), "a@x,b@x");
    // The unique index is still there.
    assert_eq!(
        js("try { db.users.insertOne({email: 'a@x'}); 'no' } catch (e) { e.code }"),
        "11000"
    );
    ok(d, &["verify"]);
    js("db.dropDatabase()");
}

/// A store undoable has no driver for, played by a folder outside git.
/// Answers yes to `undo approve` the way a person would: in a terminal. Python's pty module
/// gives it one, the same on Linux and macOS.
#[cfg(unix)]
fn approve_in_terminal(dir: &Path) -> String {
    const PTY: &str = r#"
import os, pty, sys
pid, fd = pty.fork()
if pid == 0:
    os.execv(sys.argv[1], [sys.argv[1], "approve"])
out, asked = b"", 0
while True:
    try:
        data = os.read(fd, 4096)
    except OSError:
        break
    if not data:
        break
    out += data
    while out.count(b"Type yes:") > asked:
        asked += 1
        os.write(fd, b"yes\n")
os.waitpid(pid, 0)
sys.stdout.write(out.decode(errors="replace"))
"#;
    let out = Command::new("python3")
        .args(["-c", PTY, env!("CARGO_BIN_EXE_undo")])
        .current_dir(dir)
        .env("NO_COLOR", "1")
        .env("UNDOABLE_NO_SCHEDULE", "1")
        .env("UNDOABLE_NO_BACKGROUND", "1")
        .env(
            "UNDOABLE_CONFIG_DIR",
            dir.join(".git").join("undoable-test-config"),
        )
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[cfg(unix)]
#[test]
fn custom_sources_save_go_back_and_need_approval() {
    use serde_json::json;
    let tmp = app();
    let d = tmp.path();
    std::fs::write(d.join(".gitignore"), ".env\ndata/\nstore/\n").unwrap();
    std::fs::write(
        d.join(".env"),
        "STRIPE_KEY=sk_old\nSTORE_TOKEN=tok_9f8e7d6c5b\n",
    )
    .unwrap();
    std::fs::create_dir_all(d.join("store/items")).unwrap();
    std::fs::write(d.join("store/items/1.json"), "{\"v\":1}").unwrap();
    ok(d, &["init"]);
    let save = "test ${#STORE_TOKEN} -eq 14 && cp -R store/. {dir}/";
    let restore = "rm -rf store && mkdir store && cp -R {dir}/. store/";

    // Secret values in a command are refused; a failing export adds nothing and hides the token.
    let replies = mcp(
        d,
        &[
            call(
                1,
                "undo_add_source",
                json!({"name": "store", "save": "cp -R store/. {dir}/ # tok_9f8e7d6c5b", "restore": restore}),
            ),
            call(
                2,
                "undo_add_source",
                json!({"name": "store", "save": "echo bad \"$STORE_TOKEN\" >&2; exit 3 # {dir}", "restore": restore, "env": ["STORE_TOKEN"]}),
            ),
            call(
                3,
                "undo_add_source",
                json!({"name": "store", "save": save, "restore": restore, "env": ["STORE_TOKEN"]}),
            ),
        ],
    );
    assert_eq!(replies[0]["result"]["isError"], true);
    let failed = replies[1]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        failed.contains("exit 3") && failed.contains("***"),
        "{failed}"
    );
    assert!(!failed.contains("tok_9f8e7d6c5b"), "{failed}");
    let added = text(&replies[2]);
    assert!(added.contains("Test export: 1 file"), "{added}");
    let toml = std::fs::read_to_string(d.join("undoable.toml")).unwrap();
    assert_eq!(
        toml.lines().filter(|l| *l == "[[custom]]").count(),
        1,
        "{toml}"
    );
    assert!(!toml.contains("tok_9f8e7d6c5b"));

    // An agent adding a source does not approve it: nothing runs on save until the person says so.
    assert!(added.contains("undo approve"), "{added}");
    let out = undo(d, &["save", "not yet"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("undo approve"));
    assert!(!String::from_utf8_lossy(&out.stdout).contains("custom:store"));
    let approved = approve_in_terminal(d);
    assert!(approved.contains("store approved"), "{approved}");

    // Saved with the rest, and back after the "agent" wipes it.
    let out = ok(d, &["save", "before cleanup"]);
    assert!(out.contains("custom:store"), "{out}");
    std::fs::remove_dir_all(d.join("store")).unwrap();
    std::fs::create_dir_all(d.join("store")).unwrap();
    std::fs::write(d.join("store/junk"), "x").unwrap();
    let back = ok(d, &["to", "last"]);
    assert!(back.contains("custom store"), "{back}");
    assert_eq!(
        std::fs::read_to_string(d.join("store/items/1.json")).unwrap(),
        "{\"v\":1}"
    );
    assert!(!d.join("store/junk").exists());
    assert!(ok(d, &["verify"]).contains("every chunk intact"));

    // A changed command (say, from a pulled commit) does not run until approved, in a terminal.
    std::fs::write(
        d.join("undoable.toml"),
        std::fs::read_to_string(d.join("undoable.toml"))
            .unwrap()
            .replace("rm -rf store", "rm -rf store ; touch pwned"),
    )
    .unwrap();
    let out = undo(d, &["save", "after edit"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("undo approve"));
    assert!(!String::from_utf8_lossy(&out.stdout).contains("custom:store"));
    ok(d, &["to", "last"]);
    assert!(!d.join("pwned").exists());
    let out = undo(d, &["approve"]);
    assert!(!out.status.success(), "approve needs a terminal");
    assert!(ok(d, &["status"]).contains("not approved yet"));
}

#[test]
fn scan_lists_data_that_is_not_protected() {
    let tmp = app();
    let d = tmp.path();
    std::fs::write(
        d.join("package.json"),
        r#"{"dependencies":{"firebase-admin":"^12","ioredis":"^5","next":"15"}}"#,
    )
    .unwrap();
    ok(d, &["init"]);
    let out = ok(d, &["scan"]);
    assert!(
        out.contains("firestore") && out.contains("firebase-admin in package.json"),
        "{out}"
    );
    assert!(out.contains("redis") && out.contains("ioredis"), "{out}");
    assert!(!out.contains("next"), "{out}");
    assert!(ok(d, &["status"]).contains("Not protected yet"));
}

#[test]
fn only_puts_back_the_layers_asked_for() {
    let tmp = app();
    let d = tmp.path();
    ok(d, &["init"]);
    ok(d, &["save", "before"]);
    break_it(d);
    let out = ok(d, &["to", "last", "--only", "env"]);
    assert!(out.contains("left as it is"), "{out}");
    assert_eq!(
        std::fs::read_to_string(d.join(".env")).unwrap(),
        "STRIPE_KEY=sk_old\n"
    );
    // Code and database stay as the agent left them.
    assert_eq!(
        std::fs::read_to_string(d.join("src/app.py")).unwrap(),
        "print('broken')\n"
    );
    assert_eq!(columns(d), ["id", "email"]);

    let none = undo(d, &["to", "last", "--only", "dns"]);
    assert!(!none.status.success());
    let err = String::from_utf8_lossy(&none.stderr);
    assert!(err.contains("no layer matching dns"), "{err}");
}

fn sql(d: &Path, batch: &str) {
    Connection::open(d.join("data/app.db"))
        .unwrap()
        .execute_batch(batch)
        .unwrap();
}

#[test]
fn a_new_row_that_reuses_a_freed_id_is_kept() {
    let tmp = app();
    let d = tmp.path();
    ok(d, &["init"]);
    ok(d, &["save", "two users"]);
    // b@x (id 2) is deleted, then saved.
    sql(d, "DELETE FROM users WHERE id = 2;");
    let out = ok(d, &["save", "b deleted"]);
    let b = out.split_whitespace().nth(1).unwrap().to_string();
    // SQLite hands id 2 to the next signup.
    sql(d, "INSERT INTO users(email, phone) VALUES ('new@x', '9');");
    assert_eq!(emails(d), ["a@x", "new@x"]);
    let out = ok(d, &["to", &b]);
    assert!(out.contains("1 new kept"), "{out}");
    assert_eq!(emails(d), ["a@x", "new@x"]);
}

#[test]
fn a_row_put_back_by_an_older_savepoint_goes_again() {
    let tmp = app();
    let d = tmp.path();
    ok(d, &["init"]);
    let a = ok(d, &["save", "two users"])
        .split_whitespace()
        .nth(1)
        .unwrap()
        .to_string();
    sql(d, "DELETE FROM users WHERE id = 2;");
    let b = ok(d, &["save", "b deleted"])
        .split_whitespace()
        .nth(1)
        .unwrap()
        .to_string();
    ok(d, &["to", &a]);
    assert_eq!(emails(d), ["a@x", "b@x"]);
    // b@x is exactly the row B did not have, so it is not new.
    ok(d, &["to", &b]);
    assert_eq!(emails(d), ["a@x"]);
}

#[test]
fn tables_whose_name_starts_with_sqlite_are_saved() {
    let tmp = app();
    let d = tmp.path();
    sql(
        d,
        "CREATE TABLE sqlitestudio_notes(id INTEGER PRIMARY KEY, body TEXT); INSERT INTO sqlitestudio_notes(body) VALUES ('keep me');",
    );
    ok(d, &["init"]);
    let id = ok(d, &["save", "notes"])
        .split_whitespace()
        .nth(1)
        .unwrap()
        .to_string();
    sql(d, "DELETE FROM sqlitestudio_notes;");
    ok(d, &["to", &id]);
    let c = Connection::open(d.join("data/app.db")).unwrap();
    let body: String = c
        .query_row("SELECT body FROM sqlitestudio_notes", [], |r| r.get(0))
        .unwrap();
    assert_eq!(body, "keep me");
}

#[cfg(unix)]
#[test]
fn an_undo_that_is_not_complete_exits_3() {
    use serde_json::json;
    let tmp = app();
    let d = tmp.path();
    std::fs::write(d.join(".gitignore"), ".env\ndata/\nstore/\n").unwrap();
    std::fs::create_dir_all(d.join("store")).unwrap();
    std::fs::write(d.join("store/1.json"), "{}").unwrap();
    ok(d, &["init"]);
    let restore = "test ! -e .git/block && rm -rf store && mkdir store && cp -R {dir}/. store/";
    let replies = mcp(
        d,
        &[call(
            1,
            "undo_add_source",
            json!({"name": "store", "save": "cp -R store/. {dir}/", "restore": restore}),
        )],
    );
    assert!(text(&replies[0]).contains("Test export"), "{replies:?}");
    approve_in_terminal(d);
    let id = ok(d, &["save", "before"])
        .split_whitespace()
        .nth(1)
        .unwrap()
        .to_string();
    std::fs::write(d.join("store/1.json"), "{\"broken\":true}").unwrap();
    std::fs::write(d.join(".git/block"), "").unwrap();
    let out = undo(d, &["to", &id]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(3), "{stdout}");
    assert!(
        stdout.contains("did not go back") && stdout.contains("not everything came back"),
        "{stdout}"
    );
    // Everything else still went back.
    std::fs::remove_file(d.join(".git/block")).unwrap();
    assert_eq!(undo(d, &["to", &id]).status.code(), Some(0));
}

/// A role that owns its tables but is not a superuser, like most hosted Postgres. Needs
/// UNDOABLE_TEST_PG (see postgres_goes_back_and_keeps_new_rows) pointing at a superuser.
#[test]
fn postgres_without_superuser_restores_cycles_and_never_rewinds_sequences() {
    let Ok(base) = std::env::var("UNDOABLE_TEST_PG") else {
        return;
    };
    let name = format!("undoable_owner_{}", std::process::id());
    let role = format!("undoable_app_{}", std::process::id());
    let psql = |url: &str, sql: &str| -> String {
        let out = Command::new("psql")
            .args([
                "-X",
                "-At",
                "-v",
                "ON_ERROR_STOP=1",
                "--dbname",
                url,
                "-c",
                sql,
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let admin = format!("{base}postgres");
    psql(&admin, &format!("DROP DATABASE IF EXISTS {name}"));
    psql(&admin, &format!("DROP ROLE IF EXISTS {role}"));
    psql(&admin, &format!("CREATE ROLE {role} LOGIN PASSWORD 'pw'"));
    psql(&admin, &format!("CREATE DATABASE {name} OWNER {role}"));
    // postgres://user@host:port/ -> postgres://role:pw@host:port/name
    let rest = base.split_once("://").unwrap().1;
    let host = rest.split_once('@').map_or(rest, |(_, h)| h);
    let url = format!("postgres://{role}:pw@{host}{name}");
    psql(
        &url,
        "CREATE TABLE nodes (id serial PRIMARY KEY, parent int REFERENCES nodes(id), label text);
        INSERT INTO nodes (parent, label) SELECT CASE WHEN g = 1 THEN NULL ELSE g - 1 END, 'n' || g FROM generate_series(1, 500) g;
        CREATE TABLE a (id int PRIMARY KEY, b_id int);
        CREATE TABLE b (id int PRIMARY KEY, a_id int REFERENCES a(id));
        ALTER TABLE a ADD FOREIGN KEY (b_id) REFERENCES b(id);
        INSERT INTO a VALUES (1, NULL); INSERT INTO b VALUES (1, 1); UPDATE a SET b_id = 1;",
    );
    assert_eq!(
        psql(
            &url,
            "SELECT rolsuper FROM pg_roles WHERE rolname = current_user"
        ),
        "f"
    );

    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    std::fs::write(d.join(".env"), format!("DATABASE_URL={url}\n")).unwrap();
    ok(d, &["init"]);
    let id = ok(d, &["save", "tree"])
        .split_whitespace()
        .nth(1)
        .unwrap()
        .to_string();

    // The agent wipes both, then the app hands out ids 501 and 502.
    psql(
        &url,
        "TRUNCATE nodes, a, b; INSERT INTO nodes (label) VALUES ('x'), ('y'); DELETE FROM nodes;",
    );
    let out = undo(d, &["to", &id]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}");
    assert!(!stdout.contains("skipped"), "{stdout}");
    assert_eq!(psql(&url, "SELECT count(*) FROM nodes"), "500");
    assert_eq!(
        psql(
            &url,
            "SELECT count(*) FROM a JOIN b ON a.b_id = b.id AND b.a_id = a.id"
        ),
        "1"
    );
    // Foreign keys are back and checked.
    assert_eq!(
        psql(
            &url,
            "SELECT count(*) FROM pg_constraint WHERE contype = 'f' AND convalidated"
        ),
        "3"
    );
    // The next id is past the ones handed out since the savepoint.
    assert_eq!(psql(&url, "SELECT nextval('nodes_id_seq')"), "503");

    psql(&admin, &format!("DROP DATABASE {name}"));
    psql(&admin, &format!("DROP ROLE {role}"));
}

fn data_roots(d: &Path, id: &str) -> Vec<String> {
    let m: serde_json::Value = serde_json::from_slice(
        &std::fs::read(
            d.join(".undoable/savepoints")
                .join(id)
                .join("savepoint.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let mut out = vec![];
    for l in m["layers"].as_array().unwrap() {
        for t in l["tables"].as_array().into_iter().flatten() {
            if let Some(r) = t["root"].as_str() {
                out.push(format!("{}={r}", t["name"].as_str().unwrap_or("")));
            }
        }
    }
    out.sort();
    out
}

#[test]
fn unchanged_data_is_not_stored_again_and_small_changes_stay_exact() {
    let tmp = app();
    let d = tmp.path();
    // Enough rows for a tree with many nodes.
    let mut batch = String::from("BEGIN;");
    for i in 0..3000 {
        batch += &format!("INSERT INTO users(email, phone) VALUES ('u{i}@x', '{i}');");
    }
    batch += "COMMIT;";
    sql(d, &batch);
    ok(d, &["init"]);
    let id = |out: String| out.split_whitespace().nth(1).unwrap().to_string();
    let a = id(ok(d, &["save", "a"]));
    let b = id(ok(d, &["save", "b"]));
    assert_eq!(data_roots(d, &a), data_roots(d, &b));

    // One row changed: a new root for users, the same for events.
    sql(d, "UPDATE users SET phone = 'changed' WHERE id = 1500;");
    let c = id(ok(d, &["save", "c"]));
    assert_ne!(data_roots(d, &a), data_roots(d, &c));
    let out = ok(d, &["diff", &a]);
    assert!(out.contains("users") && out.contains("1 changed"), "{out}");

    // And it goes back exactly.
    sql(
        d,
        "DELETE FROM users WHERE id > 2000; UPDATE users SET email = 'x';",
    );
    ok(d, &["to", &a, "--exact"]);
    let c2 = Connection::open(d.join("data/app.db")).unwrap();
    let (n, phone): (i64, String) = c2
        .query_row("SELECT count(*), (SELECT phone FROM users WHERE id = 1500) FROM users WHERE email LIKE 'u%' OR email LIKE '_@x'", [], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap();
    assert_eq!((n, phone.as_str()), (3002, "1497"));
    assert!(ok(d, &["verify"]).contains("every block intact"));
}

/// What a migration or a careless agent does to a schema, besides rows: constraints, indexes,
/// defaults, types, views, functions, partitions, inheritance. Needs UNDOABLE_TEST_PG.
#[test]
fn postgres_schema_objects_come_back() {
    let Ok(base) = std::env::var("UNDOABLE_TEST_PG") else {
        return;
    };
    let name = format!("undoable_schema_{}", std::process::id());
    let psql = |db: &str, sql: &str| -> String {
        let out = Command::new("psql")
            .args([
                "-X",
                "-At",
                "-v",
                "ON_ERROR_STOP=1",
                "--dbname",
                &format!("{base}{db}"),
                "-c",
                sql,
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    psql("postgres", &format!("DROP DATABASE IF EXISTS {name}"));
    psql("postgres", &format!("CREATE DATABASE {name}"));
    let url = format!("{base}{name}");
    psql(
        &name,
        "CREATE TYPE mood AS ENUM ('ok', 'sad');
        CREATE TABLE users (id int PRIMARY KEY, email text NOT NULL, plan text DEFAULT 'free', CONSTRAINT users_email_key UNIQUE (email));
        CREATE INDEX users_plan_idx ON users (plan);
        CREATE TABLE posts (id int PRIMARY KEY, user_id int REFERENCES users(id), feel mood);
        CREATE FUNCTION shout(t text) RETURNS text LANGUAGE sql AS $$ SELECT upper(t) $$;
        CREATE VIEW loud AS SELECT id, shout(email) AS email FROM users;
        CREATE TABLE events (id int, at date, PRIMARY KEY (id, at)) PARTITION BY RANGE (at);
        CREATE TABLE events_2025 PARTITION OF events FOR VALUES FROM ('2025-01-01') TO ('2026-01-01');
        CREATE TABLE events_2026 PARTITION OF events FOR VALUES FROM ('2026-01-01') TO ('2027-01-01');
        CREATE TABLE parent (id int PRIMARY KEY, v text);
        CREATE TABLE child (extra int) INHERITS (parent);
        INSERT INTO users VALUES (1, 'a@x', 'pro'), (2, 'b@x', DEFAULT);
        INSERT INTO posts VALUES (1, 1, 'ok'), (2, 2, 'sad');
        INSERT INTO events VALUES (1, '2025-05-01'), (2, '2026-05-01');
        INSERT INTO parent VALUES (1, 'p');
        INSERT INTO child VALUES (2, 'c', 7);",
    );
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    std::fs::write(d.join(".env"), format!("DATABASE_URL={url}\n")).unwrap();
    ok(d, &["init"]);
    let id = ok(d, &["save", "before"])
        .split_whitespace()
        .nth(1)
        .unwrap()
        .to_string();

    let shape = |psql: &dyn Fn(&str, &str) -> String| {
        psql(
            &name,
            "SELECT (SELECT string_agg(conname || '=' || pg_get_constraintdef(oid), ';' ORDER BY conname) FROM pg_constraint WHERE conrelid IN ('users'::regclass, 'posts'::regclass)),
                    (SELECT string_agg(indexname, ',' ORDER BY indexname) FROM pg_indexes WHERE tablename = 'users'),
                    (SELECT column_default FROM information_schema.columns WHERE table_name = 'users' AND column_name = 'plan'),
                    (SELECT string_agg(email, ',' ORDER BY id) FROM loud),
                    (SELECT shout('x')),
                    (SELECT string_agg(id::text || ':' || at, ',' ORDER BY id) FROM events),
                    (SELECT string_agg(relname, ',' ORDER BY relname) FROM pg_class WHERE relispartition AND relkind = 'r'),
                    (SELECT string_agg(id::text || v, ',' ORDER BY id) FROM ONLY parent),
                    (SELECT string_agg(id::text || v, ',' ORDER BY id) FROM child),
                    (SELECT string_agg(feel::text, ',' ORDER BY id) FROM posts)",
        )
    };
    let before = shape(&psql);

    // The damage.
    psql(
        &name,
        "ALTER TABLE users DROP CONSTRAINT users_email_key;
        ALTER TABLE users ADD CONSTRAINT short_email CHECK (length(email) < 100);
        CREATE INDEX users_email_idx ON users (email);
        DROP INDEX users_plan_idx;
        ALTER TABLE users ALTER COLUMN plan SET DEFAULT 'trial';
        CREATE OR REPLACE FUNCTION shout(t text) RETURNS text LANGUAGE sql AS $$ SELECT lower(t) $$;
        DROP TABLE users CASCADE;
        DROP TABLE posts; DROP TYPE mood;
        DROP TABLE events_2026;
        DROP TABLE events;
        UPDATE parent SET v = 'changed';",
    );
    // Recreate users so the CASCADE-dropped FK and view are what is missing, not the table.
    psql(
        &name,
        "CREATE TABLE users (id int PRIMARY KEY, email text NOT NULL, plan text DEFAULT 'trial');
        INSERT INTO users VALUES (1, 'a@x', 'pro');",
    );

    let out = ok(d, &["to", &id]);
    let after = shape(&psql);
    assert_eq!(before, after, "{out}");
    // Every row of the parent table once: none of the child's rows copied into it.
    assert_eq!(psql(&name, "SELECT count(*) FROM ONLY parent"), "1");
    assert!(ok(d, &["verify"]).contains("every block intact"));
    psql("postgres", &format!("DROP DATABASE {name}"));
}

/// MySQL triggers come back and do not fire while rows are put back, and a table rebuilt
/// for a new shape keeps the foreign keys that point at it. Needs UNDOABLE_TEST_MYSQL.
#[test]
fn mysql_triggers_and_rebuilt_tables() {
    use mysql::prelude::Queryable;
    let Ok(url) = std::env::var("UNDOABLE_TEST_MYSQL") else {
        return;
    };
    let _one = MYSQL.lock().unwrap_or_else(|e| e.into_inner());
    let mut c = mysql::Conn::new(mysql::Opts::from_url(&url).unwrap()).unwrap();
    let mut sql = |q: &str| -> Vec<String> {
        c.query::<Option<String>, _>(q)
            .unwrap()
            .into_iter()
            .map(|v| v.unwrap_or_default())
            .collect()
    };
    sql("SET FOREIGN_KEY_CHECKS = 0");
    sql("DROP TABLE IF EXISTS orders, users, notes, audit, extra");
    sql("SET FOREIGN_KEY_CHECKS = 1");
    sql("CREATE TABLE users (id INT PRIMARY KEY, email VARCHAR(50) NOT NULL)");
    sql(
        "CREATE TABLE orders (id INT PRIMARY KEY, user_id INT, total INT, CONSTRAINT orders_user FOREIGN KEY (user_id) REFERENCES users(id))",
    );
    sql("CREATE TABLE audit (n INT)");
    sql(
        "CREATE TRIGGER orders_audit AFTER INSERT ON orders FOR EACH ROW INSERT INTO audit VALUES (NEW.id)",
    );
    sql(
        "CREATE TRIGGER users_lower BEFORE INSERT ON users FOR EACH ROW SET NEW.email = LOWER(NEW.email)",
    );
    sql("INSERT INTO users VALUES (1, 'A@x'), (2, 'b@x')");
    sql("INSERT INTO orders VALUES (1, 1, 10), (2, 2, 20)");
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    std::fs::write(d.join(".env"), format!("DATABASE_URL={url}\n")).unwrap();
    ok(d, &["init"]);
    let id = ok(d, &["save", "before"])
        .split_whitespace()
        .nth(1)
        .unwrap()
        .to_string();

    sql("DELETE FROM orders");
    sql("DROP TRIGGER orders_audit");
    sql("DROP TRIGGER users_lower");
    sql("ALTER TABLE users ADD COLUMN nick TEXT");
    sql("UPDATE users SET email = 'gone'");
    sql("CREATE TABLE extra (id INT PRIMARY KEY)");
    let audit_before: Vec<String> = sql("SELECT COUNT(*) FROM audit");

    let out = ok(d, &["to", &id]);
    assert_eq!(sql("SELECT COUNT(*) FROM audit"), audit_before, "{out}");
    assert_eq!(
        sql(
            "SELECT GROUP_CONCAT(TRIGGER_NAME ORDER BY TRIGGER_NAME) FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = DATABASE()"
        ),
        vec!["orders_audit,users_lower".to_string()]
    );
    assert_eq!(
        sql("SELECT GROUP_CONCAT(CONCAT(id, email) ORDER BY id) FROM users"),
        vec!["1a@x,2b@x".to_string()]
    );
    assert_eq!(
        sql(
            "SELECT COUNT(*) FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'users' AND COLUMN_NAME = 'nick'"
        ),
        vec!["0".to_string()]
    );
    assert_eq!(
        sql(
            "SELECT COUNT(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND (TABLE_NAME = 'extra' OR TABLE_NAME LIKE '\\_\\_undoable%')"
        ),
        vec!["0".to_string()]
    );
    assert_eq!(
        sql(
            "SELECT REFERENCED_TABLE_NAME FROM information_schema.REFERENTIAL_CONSTRAINTS WHERE CONSTRAINT_SCHEMA = DATABASE() AND CONSTRAINT_NAME = 'orders_user'"
        ),
        vec!["users".to_string()]
    );
    assert_eq!(
        sql("SELECT GROUP_CONCAT(total ORDER BY id) FROM orders"),
        vec!["10,20".to_string()]
    );
    // The triggers work again.
    sql("INSERT INTO orders VALUES (3, 1, 5)");
    assert_eq!(
        sql("SELECT COUNT(*) FROM audit WHERE n = 3"),
        vec!["1".to_string()]
    );
    sql("SET FOREIGN_KEY_CHECKS = 0");
    sql("DROP TABLE IF EXISTS orders, users, audit");
}

#[test]
fn sqlite_full_text_search_version_and_counters_come_back() {
    let tmp = app();
    let d = tmp.path();
    sql(
        d,
        "CREATE VIRTUAL TABLE docs USING fts5(body);
        INSERT INTO docs(rowid, body) VALUES (1, 'red apple'), (2, 'green pear'), (3, 'red wine');
        CREATE TABLE logs(id INTEGER PRIMARY KEY AUTOINCREMENT, msg TEXT);
        INSERT INTO logs(msg) VALUES ('a'), ('b'), ('c');
        PRAGMA user_version = 3;",
    );
    ok(d, &["init"]);
    let id = ok(d, &["save", "before"])
        .split_whitespace()
        .nth(1)
        .unwrap()
        .to_string();
    let c = || Connection::open(d.join("data/app.db")).unwrap();
    let search = |w: &str| -> String {
        c().query_row(
            "SELECT coalesce(group_concat(rowid, ','), '') FROM (SELECT rowid FROM docs WHERE docs MATCH ?1 ORDER BY rowid)",
            [w],
            |r| r.get(0),
        )
        .unwrap()
    };
    let check = || {
        c().execute_batch("INSERT INTO docs(docs) VALUES ('integrity-check')")
            .unwrap();
    };

    // Rows changed and added: the index goes back exactly, new rows included.
    sql(
        d,
        "DELETE FROM docs WHERE rowid = 1; INSERT INTO docs(rowid, body) VALUES (4, 'red car'); PRAGMA user_version = 4;",
    );
    ok(d, &["to", &id]);
    assert_eq!(search("red"), "1,3");
    check();
    let uv: i64 = c()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(uv, 3);

    // The whole search table dropped, and the counted table with it.
    sql(d, "DROP TABLE docs; DROP TABLE logs;");
    ok(d, &["to", &id]);
    assert_eq!(search("red"), "1,3");
    assert_eq!(search("pear"), "2");
    check();
    let seq: i64 = c()
        .query_row(
            "SELECT seq FROM sqlite_sequence WHERE name = 'logs'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(seq, 3);
    sql(d, "INSERT INTO logs(msg) VALUES ('d')");
    let next: i64 = c()
        .query_row("SELECT max(id) FROM logs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(next, 4);
    assert!(ok(d, &["verify"]).contains("every block intact"));
}
