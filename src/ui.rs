//! Small helpers for terminal output. Color only when stdout is a terminal and NO_COLOR is unset.

use std::io::IsTerminal;
use std::sync::OnceLock;

fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none())
}

fn paint(code: &str, s: &str) -> String {
    if enabled() {
        format!("\x1b[{code}m{s}\x1b[0m")
    } else {
        s.to_string()
    }
}

pub fn ok(s: &str) -> String {
    paint("32", s)
}
pub fn dim(s: &str) -> String {
    paint("2", s)
}
pub fn warn(s: &str) -> String {
    paint("33", s)
}
pub fn bad(s: &str) -> String {
    paint("31", s)
}
pub fn bold(s: &str) -> String {
    paint("1", s)
}

pub fn seconds(d: std::time::Duration) -> String {
    format!("{:.1}s", d.as_secs_f64())
}
