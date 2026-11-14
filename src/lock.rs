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
    /// The reason isn't in `grove pid <N>:` form; only an explicit unlock releases it.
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

/// The pid of a reason in grove's own format (`grove pid <N>: ...`). Any other reason names no
/// pid, even one that mentions a pid, so it never goes stale.
pub fn parse_pid(reason: &str) -> Option<u32> {
    let (digits, _) = reason.strip_prefix("grove pid ")?.split_once(':')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pids() {
        assert_eq!(parse_pid("grove pid 1234: creating"), Some(1234));
        assert_eq!(parse_pid("grove pid 7:"), Some(7));
        assert_eq!(parse_pid(&reason_for(99, "removing")), Some(99));
        // Manual reasons that merely mention a pid name none.
        assert_eq!(parse_pid("claude agent (PID 42)"), None);
        assert_eq!(parse_pid("pid 12"), None);
        assert_eq!(parse_pid("pid:7"), None);
        assert_eq!(parse_pid("agent grove pid 5: x"), None);
        assert_eq!(parse_pid("grove pid 5"), None);
        assert_eq!(parse_pid("grove pid 12abc: x"), None);
        assert_eq!(parse_pid("grove pid : x"), None);
        assert_eq!(parse_pid("grove: locked"), None);
        assert_eq!(parse_pid(""), None);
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
        assert_eq!(
            LockInfo::classify(&reason_for(0, "x"), None, &[]).kind,
            LockKind::Stale
        );
        assert_eq!(LockInfo::classify("pid 0", None, &[]).kind, LockKind::NoPid);
        assert_eq!(LockInfo::classify("", None, &[]).kind, LockKind::NoPid);
        assert_eq!(LockInfo::classify("", None, &[]).flag(), "locked");
    }
}
