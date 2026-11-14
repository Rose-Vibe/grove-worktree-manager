//! `git worktree lock` reasons and their classification.

use std::path::PathBuf;

use serde::Serialize;

use crate::pid;

/// Reason used by `grove wt lock` without `--pid`. It names no pid, so it never goes stale.
pub const MANUAL_REASON: &str = "grove: locked";

/// `grove pid <pid>: <what>`, the format grove writes for locks it holds.
pub fn reason_for(pid: u32, what: &str) -> String {
    format!("grove pid {pid}: {what}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum LockKind {
    /// The reason names a pid that is alive.
    Live,
    /// The reason names a pid that has exited (or one the caller treats as stale).
    Stale,
    /// No pid in the reason; only an explicit unlock releases it.
    NoPid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LockInfo {
    /// Verbatim, possibly empty.
    pub reason: String,
    pub pid: Option<u32>,
    pub kind: LockKind,
    /// `<admin dir>/locked`, when the admin dir is known.
    pub lock_file: Option<PathBuf>,
}

impl LockInfo {
    /// `treat_as_stale` lists pids whose locks count as stale even if alive (hook mode passes
    /// grove's ancestor chain).
    pub fn classify(reason: &str, lock_file: Option<PathBuf>, treat_as_stale: &[u32]) -> LockInfo {
        let pid = parse_pid(reason);
        let kind = match pid {
            None => LockKind::NoPid,
            Some(p) if treat_as_stale.contains(&p) => LockKind::Stale,
            Some(p) if pid::is_alive(p) => LockKind::Live,
            Some(_) => LockKind::Stale,
        };
        LockInfo {
            reason: reason.to_string(),
            pid,
            kind,
            lock_file,
        }
    }

    pub fn flag(&self) -> &'static str {
        match self.kind {
            LockKind::Live => "locked(live)",
            LockKind::Stale => "locked(stale)",
            LockKind::NoPid => "locked",
        }
    }
}

/// Finds `pid <N>` (also `pid:N`, `pid=N`, any case) as a standalone word in a lock reason.
pub fn parse_pid(reason: &str) -> Option<u32> {
    let lower = reason.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut start = 0;
    while let Some(off) = lower[start..].find("pid") {
        let at = start + off;
        start = at + 3;
        if at > 0 && bytes[at - 1].is_ascii_alphanumeric() {
            continue;
        }
        let rest = &lower[at + 3..];
        let rest = rest.strip_prefix([':', '=']).unwrap_or(rest);
        let rest = rest.trim_start_matches(' ');
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty()
            || rest[digits.len()..].starts_with(|c: char| c.is_ascii_alphanumeric())
        {
            continue;
        }
        if let Ok(pid) = digits.parse() {
            return Some(pid);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pids() {
        assert_eq!(parse_pid("grove pid 1234: creating"), Some(1234));
        assert_eq!(parse_pid("claude agent (PID 42)"), Some(42));
        assert_eq!(parse_pid("pid:7"), Some(7));
        assert_eq!(parse_pid("pid=8 x"), Some(8));
        assert_eq!(parse_pid("grove: locked"), None);
        assert_eq!(parse_pid(""), None);
        assert_eq!(parse_pid("rapid 12"), None);
        assert_eq!(parse_pid("pid 12abc"), None);
        assert_eq!(parse_pid("pid x pid 5"), Some(5));
        assert_eq!(parse_pid(&reason_for(99, "removing")), Some(99));
        assert_eq!(parse_pid(MANUAL_REASON), None);
    }

    #[test]
    fn classifies() {
        let me = std::process::id();
        assert_eq!(
            LockInfo::classify(&reason_for(me, "x"), None, &[]).kind,
            LockKind::Live
        );
        assert_eq!(
            LockInfo::classify(&reason_for(me, "x"), None, &[me]).kind,
            LockKind::Stale
        );
        assert_eq!(LockInfo::classify("pid 0", None, &[]).kind, LockKind::Stale);
        assert_eq!(LockInfo::classify("", None, &[]).kind, LockKind::NoPid);
        assert_eq!(LockInfo::classify("", None, &[]).flag(), "locked");
    }
}
