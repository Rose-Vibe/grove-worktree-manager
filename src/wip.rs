//! WIP commits that leave the worktree, its index and HEAD untouched: `add -A` into a copy of the
//! index, `commit-tree`, then a create-only or compare-and-swap `update-ref`. Git hooks are
//! disabled throughout by pointing `core.hooksPath` at an empty dir. Ignored files are not saved.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result};
use serde::Serialize;

use crate::error::GroveError;
use crate::git::Git;
use crate::{naming, worktree};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WipResult {
    pub branch: String,
    pub commit: String,
}

/// Removes its dir on drop.
struct EmptyDir(PathBuf);

impl EmptyDir {
    fn new() -> Result<EmptyDir> {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("grove-no-hooks-{}-{nanos}", std::process::id()));
        fs_err::create_dir_all(&dir)?;
        Ok(EmptyDir(dir))
    }
}

impl Drop for EmptyDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Removes the file on drop.
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Saves the worktree at `path` to `refs/heads/<wip_branch>`. `head` is its HEAD oid (`None` when
/// unborn) and `label` names it in the commit message.
///
/// When the worktree matches HEAD there is nothing to save and this returns `None`, unless
/// `keep_head` is set: then the branch is made to contain HEAD (used for detached HEADs no branch
/// reaches). An existing WIP branch becomes the new commit's second parent, so its history stays.
pub fn save(
    path: &Path,
    head: Option<&str>,
    wip_branch: &str,
    label: &str,
    keep_head: bool,
) -> Result<Option<WipResult>> {
    let plain = Git::new(path);
    naming::check_branch(&plain, wip_branch)?;
    let no_hooks = EmptyDir::new()?;
    let git = plain.hooks_path(&no_hooks.0);

    let index = git.text(["rev-parse", "--path-format=absolute", "--git-path", "index"])?;
    let index = crate::paths::normalize(Path::new(&index));
    let mut tmp_name = index.as_os_str().to_owned();
    tmp_name.push(".grove-wip");
    let tmp = TempFile(PathBuf::from(tmp_name));
    if index.is_file() {
        fs_err::copy(&index, &tmp.0).context("copying the index")?;
    } else {
        let _ = std::fs::remove_file(&tmp.0);
    }
    let staged = git
        .clone()
        .config(worktree::NO_FSMONITOR)
        .config("core.safecrlf=false")
        .env("GIT_INDEX_FILE", &tmp.0);
    stage_hidden_changes(path, &staged)?;
    // Without `--sparse`, files present outside a sparse checkout's patterns aren't staged, though
    // status reports their edits. Absent skip-worktree files still aren't recorded as deleted.
    staged
        .run(["add", "-A", "--sparse"])
        .context("staging into a temp index")?;
    let tree = staged.text(["write-tree"])?;
    drop(tmp);

    let head_tree = match head {
        Some(h) => git.text(["rev-parse", &format!("{h}^{{tree}}")])?,
        // The empty tree, hashed so sha256 repos work too.
        None => git.text(["hash-object", "-t", "tree", "--stdin"])?,
    };
    // Classification already refuses staged gitlink changes; this also catches a before hook
    // staging one.
    let changed =
        changed_gitlinks(&git.run(["diff-tree", "-r", "-z", "--no-renames", &head_tree, &tree])?);
    if !changed.is_empty() {
        return Err(GroveError::Blocked {
            reasons: vec![gitlink_refusal(&changed)],
        }
        .into());
    }
    if tree == head_tree {
        return match head.filter(|_| keep_head) {
            Some(h) => pin_with(&git, h, wip_branch, label).map(Some),
            None => Ok(None),
        };
    }
    let full_ref = format!("refs/heads/{wip_branch}");
    let old = git.resolve(&full_ref)?;
    let mut parents: Vec<&str> = head.into_iter().collect();
    if let Some(o) = &old {
        parents.push(o);
    }
    let commit = commit_tree(&git, &tree, &parents, label)?;
    update_ref(&git, &full_ref, &commit, old.as_deref())?;
    Ok(Some(WipResult {
        branch: wip_branch.to_string(),
        commit,
    }))
}

/// Stages edits to skip-worktree and assume-unchanged files into the temp index `staged` points
/// at, which `add -A` alone would skip. The real index keeps its flags.
fn stage_hidden_changes(path: &Path, staged: &Git) -> Result<()> {
    let hidden = worktree::hidden_changes(path)?;
    if hidden.is_empty() {
        return Ok(());
    }
    let mut list = Vec::new();
    for h in &hidden {
        list.extend_from_slice(h.path.as_bytes());
        list.push(0);
    }
    staged
        .run_with_input(
            [
                "update-index",
                "--no-skip-worktree",
                "--no-assume-unchanged",
                "-z",
                "--stdin",
            ],
            &list,
        )
        .context("clearing skip-worktree and assume-unchanged in the temp index")?;
    // Explicit entries, so the edit is staged even if the file's stat data still matches the
    // index (`add -A` trusts it).
    let hashable: Vec<&worktree::HiddenChange> =
        hidden.iter().filter(|h| h.worktree_oid.is_some()).collect();
    let names: Vec<&str> = hashable.iter().map(|h| h.path.as_str()).collect();
    let oids = worktree::hash_paths(staged, &names, true)?;
    let mut info = Vec::new();
    for (h, oid) in hashable.iter().zip(&oids) {
        info.extend_from_slice(format!("{} {oid}\t{}", h.mode, h.path).as_bytes());
        info.push(0);
    }
    if !info.is_empty() {
        staged
            .run_with_input(["update-index", "-z", "--index-info"], &info)
            .context("staging skip-worktree and assume-unchanged edits")?;
    }
    Ok(())
}

pub fn gitlink_refusal(paths: &[String]) -> String {
    format!(
        "the WIP commit would change gitlink(s) {}, which record only a commit id, not the submodule's work; commit and push inside the submodule, or pass --force to discard",
        paths.join(", ")
    )
}

/// Gitlinks of the checkout at `path` whose staged commit differs from `head`'s (`None` when
/// unborn): a WIP commit would record them.
pub fn staged_gitlink_changes(path: &Path, head: Option<&str>) -> Result<Vec<String>> {
    let git = Git::new(path).read_only();
    let base = match head {
        Some(h) => h.to_string(),
        None => git.text(["hash-object", "-t", "tree", "--stdin"])?,
    };
    Ok(changed_gitlinks(&git.run([
        "diff-index",
        "--cached",
        "-z",
        "--no-renames",
        "--ignore-submodules=none",
        &base,
    ])?))
}

/// Paths whose gitlink (mode 160000) entry changed in raw `-z` diff output.
fn changed_gitlinks(raw: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut fields = raw.split(|b| *b == 0);
    while let Some(meta) = fields.next() {
        if meta.is_empty() {
            continue;
        }
        let Some(path) = fields.next() else { break };
        let meta = String::from_utf8_lossy(meta);
        let mut modes = meta.trim_start_matches(':').split(' ').take(2);
        if modes.any(|m| m == "160000") {
            out.push(String::from_utf8_lossy(path).into_owned());
        }
    }
    out
}

/// Makes `refs/heads/<wip_branch>` contain `head` without looking at any worktree: creates the
/// branch at `head`, leaves it if it already contains `head`, or else adds a commit of `head`'s
/// tree whose parents are `head` and the old tip. `git` may run in any checkout of the repo.
pub fn pin(git: &Git, head: &str, wip_branch: &str, label: &str) -> Result<WipResult> {
    naming::check_branch(git, wip_branch)?;
    let no_hooks = EmptyDir::new()?;
    pin_with(
        &git.clone().hooks_path(&no_hooks.0),
        head,
        wip_branch,
        label,
    )
}

fn pin_with(git: &Git, head: &str, wip_branch: &str, label: &str) -> Result<WipResult> {
    let full_ref = format!("refs/heads/{wip_branch}");
    let old = git.resolve(&full_ref)?;
    let commit = match &old {
        None => head.to_string(),
        Some(o) if git.test(["merge-base", "--is-ancestor", head, o])? => o.clone(),
        Some(o) => {
            let tree = git.text(["rev-parse", &format!("{head}^{{tree}}")])?;
            commit_tree(git, &tree, &[head, o], label)?
        }
    };
    if old.as_deref() != Some(commit.as_str()) {
        update_ref(git, &full_ref, &commit, old.as_deref())?;
    }
    Ok(WipResult {
        branch: wip_branch.to_string(),
        commit,
    })
}

/// Create-only when `old` is `None`, else compare-and-swap against `old`.
fn update_ref(git: &Git, full_ref: &str, new: &str, old: Option<&str>) -> Result<()> {
    let expected = old.map_or_else(|| "0".repeat(new.len()), String::from);
    git.run(["update-ref", "-m", "grove: wip", full_ref, new, &expected])
        .with_context(|| format!("updating {full_ref}"))?;
    Ok(())
}

fn commit_tree(git: &Git, tree: &str, parents: &[&str], label: &str) -> Result<String> {
    let message = format!("WIP: {label} (grove {})", utc_timestamp(SystemTime::now()));
    let mut args = vec!["commit-tree", tree];
    for p in parents {
        args.extend(["-p", p]);
    }
    args.extend(["-m", &message]);
    git.text(&args).context("writing the WIP commit")
}

/// `YYYY-MM-DDTHH:MM:SSZ`.
pub fn utc_timestamp(t: SystemTime) -> String {
    let secs = i64::try_from(
        t.duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
    )
    .unwrap_or(i64::MAX);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil-from-days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempRepo;
    use std::fs;

    fn files_in(t: &TempRepo, rev: &str) -> Vec<String> {
        let out = t.git(&t.main(), &["ls-tree", "-r", "--name-only", rev]);
        out.lines().map(String::from).collect()
    }

    #[test]
    fn timestamps() {
        let t = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_763_040_000);
        assert_eq!(utc_timestamp(t), "2025-11-13T13:20:00Z");
        assert_eq!(
            utc_timestamp(SystemTime::UNIX_EPOCH),
            "1970-01-01T00:00:00Z"
        );
    }

    #[test]
    fn saves_everything_but_ignored_and_touches_nothing() {
        let t = TempRepo::new();
        let wt = t.add_worktree("w", "feat");
        t.commit(&wt, ".gitignore", "*.log\n", "ignore logs");
        t.commit(&wt, "gone.txt", "bye\n", "to delete");
        let head = t.git(&wt, &["rev-parse", "HEAD"]);
        fs::write(wt.join("staged.txt"), "staged\n").unwrap();
        t.git(&wt, &["add", "staged.txt"]);
        fs::write(wt.join("README.md"), "unstaged\n").unwrap();
        fs::remove_file(wt.join("gone.txt")).unwrap();
        fs::write(wt.join("untracked.txt"), "new\n").unwrap();
        fs::write(wt.join("debug.log"), "ignored\n").unwrap();

        let git_dir =
            PathBuf::from(t.git(&wt, &["rev-parse", "--path-format=absolute", "--git-dir"]));
        let index_before = fs::read(git_dir.join("index")).unwrap();
        let status_before = t.git(&wt, &["status", "--porcelain"]);

        let r = save(&wt, Some(&head), "wip/feat", "feat", false)
            .unwrap()
            .unwrap();
        assert_eq!(r.branch, "wip/feat");

        assert_eq!(fs::read(git_dir.join("index")).unwrap(), index_before);
        assert!(!git_dir.join("index.grove-wip").exists());
        assert_eq!(t.git(&wt, &["status", "--porcelain"]), status_before);
        assert_eq!(t.git(&wt, &["rev-parse", "HEAD"]), head);
        assert_eq!(t.git(&wt, &["symbolic-ref", "HEAD"]), "refs/heads/feat");

        let files = files_in(&t, "wip/feat");
        assert!(files.contains(&"staged.txt".to_string()));
        assert!(files.contains(&"untracked.txt".to_string()));
        assert!(!files.contains(&"gone.txt".to_string()));
        assert!(!files.contains(&"debug.log".to_string()));
        assert_eq!(
            t.git(&t.main(), &["show", "wip/feat:README.md"]),
            "unstaged"
        );
        assert_eq!(t.git(&t.main(), &["rev-parse", "wip/feat^1"]), head);
        let msg = t.git(&t.main(), &["log", "-1", "--format=%s", "wip/feat"]);
        assert!(msg.starts_with("WIP: feat (grove "), "{msg}");

        // A second save keeps the first as its second parent.
        fs::write(wt.join("more.txt"), "more\n").unwrap();
        let r2 = save(&wt, Some(&head), "wip/feat", "feat", false)
            .unwrap()
            .unwrap();
        assert_eq!(t.git(&t.main(), &["rev-parse", "wip/feat^2"]), r.commit);
        assert_eq!(t.git(&t.main(), &["rev-parse", "wip/feat"]), r2.commit);
    }

    #[test]
    fn clean_worktree_saves_nothing_unless_keeping_head() {
        let t = TempRepo::new();
        let wt = t.add_worktree("w", "feat");
        let head = t.git(&wt, &["rev-parse", "HEAD"]);
        assert_eq!(
            save(&wt, Some(&head), "wip/feat", "feat", false).unwrap(),
            None
        );
        assert!(
            t.git(&t.main(), &["branch", "--list", "wip/feat"])
                .is_empty()
        );

        let r = save(&wt, Some(&head), "wip/d", "d", true).unwrap().unwrap();
        assert_eq!(r.commit, head);
        // Already contained: unchanged.
        let again = save(&wt, Some(&head), "wip/d", "d", true).unwrap().unwrap();
        assert_eq!(again.commit, head);
    }

    #[test]
    fn unborn_head() {
        let t = TempRepo::new();
        let wt = t.dir().join("orphan");
        t.git(
            &t.main(),
            &[
                "worktree",
                "add",
                "-q",
                "--orphan",
                "-b",
                "fresh",
                wt.to_str().unwrap(),
            ],
        );
        assert_eq!(save(&wt, None, "wip/fresh", "fresh", false).unwrap(), None);
        fs::write(wt.join("a.txt"), "a\n").unwrap();
        let r = save(&wt, None, "wip/fresh", "fresh", false)
            .unwrap()
            .unwrap();
        assert_eq!(files_in(&t, "wip/fresh"), vec!["a.txt"]);
        let parents = t.git(&t.main(), &["log", "-1", "--format=%P", &r.commit]);
        assert!(parents.is_empty(), "{parents}");
    }

    #[test]
    fn saves_hidden_and_sparse_edits_without_touching_the_real_index() {
        let t = TempRepo::new();
        let wt = t.add_worktree("w", "feat");
        t.commit(&wt, "skip.txt", "a\n", "skip");
        t.commit(&wt, "assume.txt", "a\n", "assume");
        t.commit(&wt, "absent.txt", "a\n", "absent");
        t.git(&wt, &["update-index", "--skip-worktree", "skip.txt"]);
        t.git(&wt, &["update-index", "--assume-unchanged", "assume.txt"]);
        t.git(&wt, &["update-index", "--skip-worktree", "absent.txt"]);
        fs::remove_file(wt.join("absent.txt")).unwrap();
        fs::write(wt.join("skip.txt"), "skip edit\n").unwrap();
        fs::write(wt.join("assume.txt"), "assume edit\n").unwrap();
        let head = t.git(&wt, &["rev-parse", "HEAD"]);
        let git_dir =
            PathBuf::from(t.git(&wt, &["rev-parse", "--path-format=absolute", "--git-dir"]));
        let index_before = fs::read(git_dir.join("index")).unwrap();
        let flags_before = t.git(&wt, &["ls-files", "-v"]);

        save(&wt, Some(&head), "wip/feat", "feat", false)
            .unwrap()
            .unwrap();
        assert_eq!(fs::read(git_dir.join("index")).unwrap(), index_before);
        assert_eq!(t.git(&wt, &["ls-files", "-v"]), flags_before);
        let show = |f: &str| t.git(&t.main(), &["show", &format!("wip/feat:{f}")]);
        assert_eq!(show("skip.txt"), "skip edit");
        assert_eq!(show("assume.txt"), "assume edit");
        assert_eq!(show("absent.txt"), "a");
    }

    #[test]
    fn saves_edits_outside_the_sparse_checkout_patterns() {
        let t = TempRepo::new();
        let wt = t.add_worktree("w", "feat");
        t.commit(&wt, "in/i.txt", "i\n", "in");
        let head = t.commit(&wt, "out/o.txt", "o\n", "out");
        t.git(&wt, &["sparse-checkout", "set", "in"]);
        assert!(!wt.join("out").exists());
        fs::create_dir_all(wt.join("out")).unwrap();
        fs::write(wt.join("out").join("o.txt"), "edited\n").unwrap();

        save(&wt, Some(&head), "wip/feat", "feat", false)
            .unwrap()
            .unwrap();
        assert_eq!(t.git(&t.main(), &["show", "wip/feat:out/o.txt"]), "edited");
        assert_eq!(t.git(&t.main(), &["show", "wip/feat:in/i.txt"]), "i");
    }

    #[test]
    fn rejects_bad_branch_names() {
        let t = TempRepo::new();
        assert!(save(&t.main(), None, "wip/a..b", "x", false).is_err());
    }
}
