//! Worktree name rules and branch-name checks.

use anyhow::{Result, bail};

use crate::git::Git;

const RESERVED: &[&str] = &["con", "prn", "aux", "nul"];

/// A single path component `^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$`, without `..`, a trailing `.` or
/// `.lock`, or a Windows device name (with or without an extension).
pub fn validate_name(name: &str) -> Result<()> {
    let bad = |why: &str| -> Result<()> { bail!("invalid worktree name `{name}`: {why}") };
    let mut chars = name.chars();
    match chars.next() {
        None => return bad("it is empty"),
        Some(c) if !c.is_ascii_alphanumeric() => {
            return bad("it must start with a letter or digit");
        }
        _ => {}
    }
    if name.len() > 64 {
        return bad("it is longer than 64 characters");
    }
    if let Some(c) = chars.find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))) {
        return bad(&format!(
            "`{c}` is not allowed (use letters, digits, `.`, `_` and `-`)"
        ));
    }
    if name.contains("..") {
        return bad("it contains `..`");
    }
    if name.ends_with('.') || name.to_ascii_lowercase().ends_with(".lock") {
        return bad("it ends with `.` or `.lock`");
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let device = RESERVED.contains(&stem.as_str())
        || ((stem.starts_with("com") || stem.starts_with("lpt"))
            && stem.len() == 4
            && matches!(stem.as_bytes()[3], b'1'..=b'9'));
    if device {
        return bad("it is a reserved Windows device name");
    }
    Ok(())
}

/// Errors unless `git check-ref-format --branch` accepts `branch`.
pub fn check_branch(git: &Git, branch: &str) -> Result<()> {
    let out = git.output(["check-ref-format", "--branch", branch])?;
    // `--branch` also expands `@` and `@{-N}`; those aren't names.
    if !out.success() || out.stdout_text() != branch || branch.starts_with('-') {
        bail!("`{branch}` is not a valid branch name");
    }
    Ok(())
}

/// The default `wt checkout` name: the branch with `branch.format`'s affixes stripped (when
/// both match) and `/` replaced by `-`.
pub fn name_from_branch(format: &str, branch: &str) -> String {
    let stripped = match format.split_once("{name}") {
        Some((prefix, suffix)) => branch
            .strip_prefix(prefix)
            .and_then(|b| b.strip_suffix(suffix))
            .filter(|b| !b.is_empty())
            .unwrap_or(branch),
        None => branch,
    };
    stripped.replace('/', "-")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        for ok in [
            "a",
            "feat-1",
            "A.b_c",
            "9",
            "x".repeat(64).as_str(),
            "conx",
            "com0",
        ] {
            validate_name(ok).unwrap_or_else(|e| panic!("{ok}: {e}"));
        }
        for bad in [
            "",
            "-a",
            ".a",
            "a/b",
            "a\\b",
            "a b",
            "a..b",
            "a.",
            "a.lock",
            "A.LOCK",
            "con",
            "CON.txt",
            "nul.x.y",
            "com1",
            "LPT9.md",
            "é",
            "x".repeat(65).as_str(),
        ] {
            assert!(validate_name(bad).is_err(), "accepted `{bad}`");
        }
    }

    #[test]
    fn branch_check() {
        let t = crate::testutil::TempRepo::new();
        let git = Git::new(t.main());
        check_branch(&git, "me/feat").unwrap();
        for bad in ["a..b", "a b", "-x", "x.lock", "a/", "@{-1}"] {
            assert!(check_branch(&git, bad).is_err(), "accepted {bad}");
        }
    }

    #[test]
    fn checkout_names() {
        assert_eq!(name_from_branch("me/{name}", "me/feat"), "feat");
        assert_eq!(name_from_branch("me/{name}", "other/x/y"), "other-x-y");
        assert_eq!(name_from_branch("{name}", "a/b"), "a-b");
        assert_eq!(name_from_branch("wt-{name}-x", "wt-a-x"), "a");
        assert_eq!(name_from_branch("me/{name}", "me/"), "me-");
    }
}
