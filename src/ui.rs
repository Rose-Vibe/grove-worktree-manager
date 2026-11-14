//! Human output. Everything here goes to stderr so stdout stays clean for `--json`, `ls`, `path`
//! and hook mode.

use std::io::Write;
use std::sync::atomic::{AtomicI8, Ordering};

use anstyle::{AnsiColor, Style};

static VERBOSITY: AtomicI8 = AtomicI8::new(0);

/// -1 = quiet, 0 = normal, >0 = verbose.
pub fn set_verbosity(level: i8) {
    VERBOSITY.store(level, Ordering::Relaxed);
}

pub fn verbosity() -> i8 {
    VERBOSITY.load(Ordering::Relaxed)
}

pub const WARN: Style = AnsiColor::Yellow.on_default().bold();
pub const ERROR: Style = AnsiColor::Red.on_default().bold();
pub const DIM: Style = Style::new().dimmed();
pub const BOLD: Style = Style::new().bold();
pub const GOOD: Style = AnsiColor::Green.on_default();

pub fn info(msg: impl std::fmt::Display) {
    if verbosity() >= 0 {
        let _ = writeln!(anstream::stderr(), "{msg}");
    }
}

pub fn debug(msg: impl std::fmt::Display) {
    if verbosity() > 0 {
        let _ = writeln!(anstream::stderr(), "{DIM}{msg}{DIM:#}");
    }
}

pub fn warn(msg: impl std::fmt::Display) {
    if verbosity() >= 0 {
        let _ = writeln!(anstream::stderr(), "{WARN}warning:{WARN:#} {msg}");
    }
}

pub fn error(msg: impl std::fmt::Display) {
    let _ = writeln!(anstream::stderr(), "{ERROR}error:{ERROR:#} {msg}");
}

/// Prints one JSON document to stdout.
pub fn print_json<T: serde::Serialize>(value: &T) -> anyhow::Result<()> {
    let mut out = std::io::stdout().lock();
    serde_json::to_writer_pretty(&mut out, value)?;
    writeln!(out)?;
    Ok(())
}
