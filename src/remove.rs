//! Removing worktrees: classifying a worktree against the disposition table, and removing one
//! worktree after claiming it with a lock and re-classifying.
//!
//! Every matching row of the table applies; any "block" or "keep" wins over "remove". In prune,
//! a block keeps the worktree instead of failing the command.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::config::{AutoDelete, format_duration};
use crate::discover::Repo;
use crate::git::Git;
use crate::hooks::{HookEvent, HookFailure, HookRunner};
use crate::lock::{self, LockInfo, LockKind};
use crate::merged::{Depth, Merged};
use crate::paths::{self, Link};
use crate::pid;
use crate::plan::{Disposition, PlanAction};
use crate::slot::{self, FileLock};
use crate::ui;
use crate::wip::{self, WipResult};
use crate::worktree::{self, LoadOptions, RepoState, Worktree};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Scope {
    /// `wt rm`, merge, hook mode: one explicit target.
    Single,
    /// `wt prune` / `repo prune`: merged and age rules apply, and blocks become keeps.
    Prune,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Verdict {
    Remove,
    Keep,
    Block,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Remove => "remove",
            Verdict::Keep => "keep",
            Verdict::Block => "block",
        }
    }
}

/// What the user needs to find and release a lock that blocks or keeps a worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LockReport {
    pub worktree: PathBuf,
    pub lock_file: Option<PathBuf>,
    /// Verbatim.
    pub reason: String,
    pub pid: Option<u32>,
    pub pid_alive: Option<bool>,
    pub unlock_commands: Vec<String>,
}

impl LockReport {
    pub fn new(repo: &Repo, wt: &Worktree, lock: &LockInfo) -> LockReport {
        let mut unlock_commands = vec![format!(
            "git -C \"{}\" worktree unlock \"{}\"",
            repo.main.display(),
            wt.path.display()
        )];
        if !wt.foreign {
            unlock_commands.push(format!("grove wt unlock {}", wt.name));
        }
        LockReport {
            worktree: wt.path.clone(),
            lock_file: lock.lock_file.clone(),
            reason: lock.reason.clone(),
            pid: lock.pid,
            pid_alive: lock.pid.map(pid::is_alive),
            unlock_commands,
        }
    }

    pub fn lines(&self) -> Vec<String> {
        let mut out = vec![format!(
            "lock file: {}",
            self.lock_file
                .as_ref()
                .map_or("(unknown)".into(), |p| p.display().to_string())
        )];
        out.push(format!("reason: {:?}", self.reason));
        if let Some(pid) = self.pid {
            let state = if self.pid_alive == Some(true) {
                "alive"
            } else {
                "not running"
            };
            out.push(format!("pid: {pid} ({state})"));
        }
        for c in &self.unlock_commands {
            out.push(format!("unlock: {c}"));
        }
        out
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Assessment {
    pub verdict: Verdict,
    /// Every matching row. Rows that block or keep are prefixed `block:` / `keep:`.
    pub reasons: Vec<String>,
    /// WIP-commit uncommitted work before removing.
    pub wip: bool,
    /// Make the WIP branch contain HEAD even if the tree is clean (detached HEAD on no branch).
    pub keep_head: bool,
    /// The dir is gone; only the registration is removed.
    pub missing: bool,
    /// Its `.git` link is unusable even after `git worktree repair`.
    pub broken: bool,
    /// Its `.git` file is gone; only the removal of an explicit `wt rm` target repairs it.
    pub needs_repair: bool,
    pub lock: Option<LockReport>,
    pub merged: Option<Merged>,
    /// The nested-repo walk's result; `None` when it didn't run.
    #[serde(skip)]
    nested_scan: Option<NestedScan>,
    #[serde(skip)]
    blocked: bool,
    #[serde(skip)]
    kept: bool,
}

impl Assessment {
    fn new() -> Assessment {
        Assessment {
            verdict: Verdict::Remove,
            reasons: Vec::new(),
            wip: false,
            keep_head: false,
            missing: false,
            broken: false,
            needs_repair: false,
            lock: None,
            merged: None,
            nested_scan: None,
            blocked: false,
            kept: false,
        }
    }

    fn block(&mut self, why: impl Into<String>) {
        self.blocked = true;
        self.reasons.push(format!("block: {}", why.into()));
    }

    fn keep(&mut self, why: impl Into<String>) {
        self.kept = true;
        self.reasons.push(format!("keep: {}", why.into()));
    }

    fn note(&mut self, why: impl Into<String>) {
        self.reasons.push(why.into());
    }
}

#[derive(Debug, Clone)]
pub struct RemoveOptions {
    pub scope: Scope,
    pub disposition: Disposition,
    pub no_hooks: bool,
    /// Locks naming these pids count as stale. Hook mode passes grove's ancestor chain; empty
    /// everywhere else.
    pub stale_pids: Vec<u32>,
    /// Prune only.
    pub min_age: Duration,
    /// The branch the worktree was just merged into (`wt merge`). Branch auto-delete checks
    /// against it instead of the branch's recorded base.
    pub merged_into: Option<String>,
    /// Run `git worktree repair` on the target when its `.git` file is gone (explicit `wt rm`
    /// only). Never applies to dry runs, which don't call [`remove`].
    pub repair: bool,
}

/// The nested repos the walk found, or why it couldn't finish.
pub type NestedScan = std::result::Result<Vec<PathBuf>, String>;

impl RemoveOptions {
    pub fn single(disposition: Disposition, no_hooks: bool) -> RemoveOptions {
        RemoveOptions {
            scope: Scope::Single,
            disposition,
            no_hooks,
            stale_pids: Vec::new(),
            min_age: Duration::ZERO,
            merged_into: None,
            repair: false,
        }
    }

    /// What classification needs loaded: status and full merged detection.
    pub fn load_options(&self, only: Option<&Path>) -> LoadOptions {
        LoadOptions {
            status: true,
            merged: Some(Depth::Full),
            stale_pids: self.stale_pids.clone(),
            only: only.map(Path::to_path_buf),
        }
    }
}

fn short(oid: &str) -> &str {
    &oid[..oid.len().min(10)]
}

/// No local branch (including `wip/` ones) contains `oid`.
fn on_no_branch(git: &Git, oid: &str) -> Result<bool> {
    let out = git.text([
        "for-each-ref",
        "--count=1",
        "--format=%(refname)",
        "--contains",
        oid,
        "refs/heads/",
    ])?;
    Ok(out.is_empty())
}

/// Walks `wt` for nested repos, skipping registered worktrees and declared submodules.
fn scan_nested(wt: &Worktree) -> Result<NestedScan> {
    let mut skip = wt.nested.clone();
    skip.extend(worktree::submodule_paths(&wt.path)?);
    Ok(worktree::nested_repos(&wt.path, &skip).map_err(|e| format!("{e:#}")))
}

/// A registered worktree whose dir exists without a `.git` of its own: `git worktree repair`
/// would write one, binding whatever is in the dir now.
fn needs_repair(wt: &Worktree) -> bool {
    wt.prunable.is_some() && wt.exists() && wt.path.join(".git").symlink_metadata().is_err()
}

/// Classifies `wt` against every row of the disposition table.
pub fn classify(
    repo: &Repo,
    wt: &Worktree,
    opts: &RemoveOptions,
    now: SystemTime,
) -> Result<Assessment> {
    classify_with(repo, wt, opts, now, false)
}

/// `repair_tried`: `git worktree repair` already ran on `wt`, so a missing `.git` file makes it
/// broken rather than in need of repair.
fn classify_with(
    repo: &Repo,
    wt: &Worktree,
    opts: &RemoveOptions,
    now: SystemTime,
    repair_tried: bool,
) -> Result<Assessment> {
    let git = repo.git();
    let mut a = Assessment::new();
    let d = opts.disposition;
    let prune = opts.scope == Scope::Prune;
    a.merged = wt.merged.clone();

    if wt.is_main {
        a.block("the main checkout is never removed");
    }
    if prune && wt.foreign {
        a.keep("foreign worktree (outside the worktrees dir)");
    }

    if let Some(l) = &wt.lock {
        match l.kind {
            LockKind::Live => a.block(format!(
                "locked by running pid {}; unlock it manually",
                l.pid.unwrap_or_default()
            )),
            LockKind::NoPid => {
                a.block("locked (no pid in grove's `grove pid <N>:` form); unlock it manually")
            }
            LockKind::Stale => a.note(format!(
                "stale lock (pid {} is not running)",
                l.pid.unwrap_or_default()
            )),
        }
        if l.kind != LockKind::Stale {
            a.lock = Some(LockReport::new(repo, wt, l));
        }
    }

    for n in &wt.nested {
        a.block(format!(
            "contains registered worktree {}; remove it first",
            n.display()
        ));
    }

    if !wt.exists() {
        a.missing = true;
        a.note("dir is missing; unregistering it");
    } else if needs_repair(wt) && !repair_tried {
        a.needs_repair = true;
        a.block(format!(
            "needs repair: its .git file is gone ({}); only `grove wt rm {}` runs `git worktree repair` and re-checks it",
            wt.prunable.as_deref().unwrap_or_default(),
            wt.name
        ));
    } else if wt.prunable.is_some() || wt.status_error.is_some() {
        a.broken = true;
        let why = wt
            .status_error
            .clone()
            .or_else(|| wt.prunable.clone())
            .unwrap_or_default();
        let after = if repair_tried {
            " even after `git worktree repair`"
        } else {
            ""
        };
        if !prune && d == Disposition::Force {
            a.note(format!("broken{after} ({why}); deleting it"));
        } else {
            a.block(format!(
                "broken{after} ({why}); only `grove wt rm --force {}` deletes it",
                wt.name
            ));
        }
    } else {
        if let Some(op) = wt.in_progress {
            match d {
                Disposition::Force => a.note(format!("discarding the in-progress {}", op.as_str())),
                _ => a.block(format!(
                    "{} in progress; pass --force to discard it",
                    op.as_str()
                )),
            }
        }
        let dirty = wt.status.as_ref().map_or(0, |s| s.dirty);
        let hidden = wt
            .status
            .as_ref()
            .map_or(String::new(), |s| s.hidden_note());
        if dirty > 0 {
            match d {
                Disposition::None => a.block(format!(
                    "{dirty} uncommitted change(s){hidden}; pass --wip to save them or --force to discard them"
                )),
                Disposition::Wip => {
                    a.wip = true;
                    a.note(format!(
                        "{dirty} uncommitted change(s){hidden} saved to {} (ignored files are not saved)",
                        repo.settings().wip_branch_for(&wt.wip_key())
                    ));
                }
                Disposition::Force => {
                    a.note(format!("discarding {dirty} uncommitted change(s){hidden}"))
                }
            }
        }
        let subs = worktree::initialized_submodules(&wt.path, wt.git_dir.as_deref())?;
        if !subs.is_empty() {
            let list = subs.join(", ");
            match d {
                Disposition::Force => a.note(format!("discarding initialized submodule(s) {list}")),
                _ => a.block(format!(
                    "has initialized submodule(s) {list}, whose commits and changes grove doesn't check; pass --force to delete them"
                )),
            }
        }
        if d != Disposition::Force {
            let scan = scan_nested(wt)?;
            match &scan {
                Ok(found) => {
                    for r in found {
                        let rel = paths::strip_prefix(r, &wt.path).unwrap_or(r.clone());
                        a.block(format!(
                            "contains a nested git repo at {} that isn't a submodule; its history and files would be lost (a WIP commit saves only its commit id); pass --force to delete it",
                            rel.display()
                        ));
                    }
                }
                Err(e) => a.block(format!(
                    "couldn't search it for nested git repos ({e}); pass --force to delete it anyway"
                )),
            }
            a.nested_scan = Some(scan);
        }
        if d == Disposition::Wip {
            let changed = wip::staged_gitlink_changes(&wt.path, wt.head.as_deref())?;
            if !changed.is_empty() {
                a.block(wip::gitlink_refusal(&changed));
            }
        }
    }

    if wt.detached
        && let Some(head) = &wt.head
        && on_no_branch(&git, head)?
    {
        let wip = repo.settings().wip_branch_for(&wt.wip_key());
        let h = short(head);
        match d {
            Disposition::None => a.block(format!(
                "detached HEAD {h} is on no branch; pass --wip to keep it on {wip}"
            )),
            Disposition::Wip => {
                a.keep_head = true;
                a.note(format!("detached HEAD {h} kept on {wip}"));
            }
            Disposition::Force if !prune => {
                a.note(format!("discarding detached HEAD {h} (on no branch)"))
            }
            Disposition::Force => a.keep(format!(
                "detached HEAD {h} is on no branch; only `grove wt rm --force {}` discards it",
                wt.name
            )),
        }
    }

    if prune && !wt.is_main {
        match (&wt.merged, d) {
            (Some(m), _) => a.note(format!("merged ({} into {})", m.rule.as_str(), m.into)),
            (None, Disposition::Wip) => a.note("not merged; the branch is kept"),
            (None, Disposition::Force) => a.keep(
                "not merged; prune --force never discards unmerged work (use `grove wt rm --force`)",
            ),
            (None, Disposition::None) => a.keep("not merged"),
        }
        if let Some(age) = wt.age_secs(now)
            && age < opts.min_age.as_secs()
        {
            a.keep(format!(
                "younger than the minimum age ({})",
                format_duration(opts.min_age)
            ));
        }
    }

    a.verdict = match (a.blocked, a.kept) {
        (true, _) if !prune => Verdict::Block,
        (true, _) | (_, true) => Verdict::Keep,
        _ => Verdict::Remove,
    };
    Ok(a)
}

/// The plan entry for `wt`. A confirmed removal proceeds only if this is unchanged.
pub fn plan_action(wt: &Worktree, a: &Assessment, disposition: Disposition) -> PlanAction {
    PlanAction {
        target: wt.path.to_string_lossy().into_owned(),
        head: wt.head.clone(),
        status: wt.status_fingerprint().map(String::from),
        action: a.verdict.as_str().into(),
        disposition,
        reasons: a.reasons.clone(),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Removed {
    pub name: String,
    pub path: PathBuf,
    pub branch: Option<String>,
    pub slot: Option<u32>,
    pub wip: Option<WipResult>,
    pub branch_deleted: Option<String>,
    pub unlinked: Vec<Link>,
    /// The worktree's dir, emptied but not deletable because it was in use.
    pub leftover_dir: Option<PathBuf>,
    pub reasons: Vec<String>,
    #[serde(skip)]
    pub hook_failures: Vec<HookFailure>,
}

#[derive(Debug, Clone)]
pub enum Outcome {
    Removed(Box<Removed>),
    /// Classified as not removable; nothing was changed.
    Refused {
        path: PathBuf,
        assessment: Assessment,
    },
    /// The target no longer matches the confirmed plan, couldn't be claimed, or changed during
    /// the before hooks. Nothing was removed (a WIP commit may have been made).
    Changed {
        path: PathBuf,
        why: String,
    },
}

/// Classifies one worktree as it is now, without claiming, repairing or removing it.
pub fn assess(
    repo: &Repo,
    path: &Path,
    opts: &RemoveOptions,
) -> Result<Option<(Worktree, Assessment)>> {
    let state = RepoState::load(repo, &opts.load_options(Some(path)))?;
    let Some(wt) = state.by_path(path) else {
        return Ok(None);
    };
    let a = classify(repo, wt, opts, SystemTime::now())?;
    Ok(Some((wt.clone(), a)))
}

/// Removes the worktree at `path`: claims it with a `grove pid <self>: removing` lock (taking
/// over a stale lock), re-classifies it, and removes it only if the verdict is "remove" and,
/// when `expected` is given (a confirmed plan), the plan entry is unchanged.
///
/// The claim runs under the repo's `grove-claim.lock`, so two grove processes can't both take
/// over the same stale lock. Classification runs after the claim, outside that lock. With
/// `opts.repair`, a target whose `.git` file is gone is repaired first.
///
/// Changes the process cwd to the repo dir if it is inside the worktree.
pub fn remove(
    repo: &Repo,
    path: &Path,
    opts: &RemoveOptions,
    expected: Option<&PlanAction>,
) -> Result<Outcome> {
    let git = repo.git();
    let path_arg = paths::to_git_string(path);
    let common = git.rev_parse_path("--git-common-dir")?;
    let guard = FileLock::acquire(&common.join(slot::CLAIM_LOCK_FILE))?;
    let light = LoadOptions {
        stale_pids: opts.stale_pids.clone(),
        only: Some(path.to_path_buf()),
        ..Default::default()
    };
    let mut state = RepoState::load(repo, &light)?;
    let mut repair_tried = false;
    if opts.repair
        && let Some(wt) = state.by_path(path)
        && needs_repair(wt)
    {
        ui::info(format!("repairing {}", wt.path.display()));
        // Exits 1 even when it works; the reload shows whether it did.
        let out = git.output(["worktree", "repair", &path_arg])?;
        ui::debug(String::from_utf8_lossy(&out.stderr));
        repair_tried = true;
        state = RepoState::load(repo, &light)?;
    }
    let Some(before) = state.by_path(path) else {
        if expected.is_some() {
            return Ok(Outcome::Changed {
                path: path.to_path_buf(),
                why: "no longer a registered worktree".into(),
            });
        }
        bail!("{} is not a worktree of {}", path.display(), repo.name);
    };
    if before.is_main {
        let mut a = Assessment::new();
        a.block("the main checkout is never removed");
        a.verdict = Verdict::Block;
        return Ok(Outcome::Refused {
            path: path.to_path_buf(),
            assessment: a,
        });
    }

    let pre_lock = before.lock.clone();
    let claim_reason = lock::reason_for(std::process::id(), "removing");
    let lock_file = before.git_dir.as_ref().map(|d| d.join("locked"));
    let holds_claim = || {
        lock_file
            .as_ref()
            .and_then(|f| std::fs::read_to_string(f).ok())
            .is_some_and(|r| r.trim_end() == claim_reason)
    };
    let run = |args: &[&str]| -> Result<(), String> {
        match git.output(args) {
            Ok(o) if o.success() => Ok(()),
            Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
            Err(e) => Err(format!("{e:#}")),
        }
    };
    let claim = |unlock_first: bool| -> Result<(), String> {
        if unlock_first {
            run(&["worktree", "unlock", &path_arg])?;
        }
        run(&["worktree", "lock", "--reason", &claim_reason, &path_arg])?;
        if holds_claim() {
            Ok(())
        } else {
            Err("its lock reason isn't grove's after locking; another process holds it".into())
        }
    };
    let claim_result = match pre_lock.as_ref().map(|l| l.kind) {
        None => claim(false),
        Some(LockKind::Stale) => claim(true),
        Some(_) => Err("it is locked".into()),
    };
    // Once claimed, other removals see a live lock; classification (with its tree walk) needs
    // no lock.
    drop(guard);
    let claimed = claim_result.is_ok();
    let release = || {
        if claimed && holds_claim() {
            let _ = git.output(["worktree", "unlock", &path_arg]);
        }
    };

    let state = match RepoState::load(repo, &opts.load_options(Some(path))) {
        Ok(s) => s,
        Err(e) => {
            release();
            return Err(e);
        }
    };
    let Some(wt) = state.by_path(path) else {
        release();
        return Ok(Outcome::Changed {
            path: path.to_path_buf(),
            why: "no longer a registered worktree".into(),
        });
    };
    let mut wt = wt.clone();
    let same_lock = |now: &Option<LockInfo>, then: &Option<LockInfo>| match (now, then) {
        (Some(n), Some(t)) => n.reason == t.reason,
        _ => false,
    };
    if claimed && wt.lock.as_ref().is_some_and(|l| l.reason == claim_reason) {
        wt.lock = pre_lock;
    } else if !claimed && same_lock(&wt.lock, &pre_lock) {
        // Liveness is re-read on every load, and a pid can exit (or be recycled) in between.
        // The claim decision was made on the first reading, so classify with it too.
        wt.lock = pre_lock;
    }
    let a = match classify_with(repo, &wt, opts, SystemTime::now(), repair_tried) {
        Ok(a) => a,
        Err(e) => {
            release();
            return Err(e);
        }
    };

    if let Some(expected) = expected {
        let now = plan_action(&wt, &a, opts.disposition);
        if now != *expected {
            release();
            return Ok(Outcome::Changed {
                path: path.to_path_buf(),
                why: describe_change(expected, &now),
            });
        }
    }
    if a.verdict != Verdict::Remove {
        release();
        return Ok(Outcome::Refused {
            path: path.to_path_buf(),
            assessment: a,
        });
    }
    if let Err(e) = claim_result {
        return Ok(Outcome::Changed {
            path: path.to_path_buf(),
            why: format!("grove could not lock it before removing ({e})"),
        });
    }

    match execute(repo, &state, &wt, &a, opts) {
        Ok(Executed::Removed(r)) => Ok(Outcome::Removed(r)),
        Ok(Executed::Changed(why)) => {
            release();
            Ok(Outcome::Changed {
                path: path.to_path_buf(),
                why,
            })
        }
        Err(e) => {
            if is_registered(&git, path) {
                release();
            }
            Err(e)
        }
    }
}

fn is_registered(git: &Git, path: &Path) -> bool {
    git.output(["worktree", "list", "--porcelain", "-z"])
        .is_ok_and(|o| {
            worktree::parse_porcelain(&o.stdout)
                .iter()
                .any(|w| paths::eq(&w.path, path))
        })
}

fn describe_change(planned: &PlanAction, now: &PlanAction) -> String {
    if planned.head != now.head {
        "HEAD moved".into()
    } else if planned.status != now.status {
        "its uncommitted changes changed".into()
    } else if planned.action != now.action {
        format!("it would now be `{}`", now.action)
    } else {
        format!("its state changed: {}", now.reasons.join("; "))
    }
}

struct Head {
    oid: Option<String>,
    /// Short name; `None` when detached.
    branch: Option<String>,
}

fn read_head(path: &Path) -> Result<Head> {
    let git = Git::new(path).read_only();
    let oid = git.resolve("HEAD")?;
    let sym = git.output(["symbolic-ref", "-q", "HEAD"])?;
    let branch = sym
        .success()
        .then(|| sym.stdout_text())
        .and_then(|r| r.strip_prefix("refs/heads/").map(String::from));
    Ok(Head { oid, branch })
}

/// Why HEAD now differs from when `wt` was classified, if it does. Under `--wip`, new commits on
/// the branch it had checked out are fine: that branch keeps them. A detached HEAD that moved
/// always counts, since nothing would keep the new commits.
fn head_moved(wt: &Worktree, now: &Head, d: Disposition) -> Option<String> {
    let was_branch = wt.branch.as_deref().filter(|_| !wt.detached);
    let was = (wt.head.as_deref(), was_branch);
    let is = (now.oid.as_deref(), now.branch.as_deref());
    if was == is || (d == Disposition::Wip && was_branch.is_some() && is.1 == was_branch) {
        return None;
    }
    let describe = |(oid, branch): (Option<&str>, Option<&str>)| {
        let at = oid.map_or("an unborn HEAD".to_string(), |o| short(o).to_string());
        match branch {
            Some(b) => format!("branch {b} at {at}"),
            None => format!("detached {at}"),
        }
    };
    Some(format!(
        "HEAD moved after it was checked (e.g. a before-worktree-remove hook committed): it was {}, now {}",
        describe(was),
        describe(is)
    ))
}

/// Why `wt` now fails the nested-repo check it passed when classified, if it does.
fn new_nested_repos(wt: &Worktree, a: &Assessment) -> Result<Option<String>> {
    let before: &[PathBuf] = match &a.nested_scan {
        Some(Ok(found)) => found,
        _ => &[],
    };
    Ok(match scan_nested(wt)? {
        Ok(now) => {
            let new: Vec<String> = now
                .iter()
                .filter(|p| !before.iter().any(|b| paths::eq(b, p)))
                .map(|p| {
                    paths::strip_prefix(p, &wt.path)
                        .unwrap_or(p.clone())
                        .display()
                        .to_string()
                })
                .collect();
            (!new.is_empty()).then(|| {
                format!(
                    "a nested git repo appeared after it was checked (e.g. made by a before-worktree-remove hook): {}",
                    new.join(", ")
                )
            })
        }
        Err(e) => Some(format!(
            "couldn't search it for nested git repos after the before-worktree-remove hooks ({e})"
        )),
    })
}

/// Moves the process out of `dir` (to `to`) so the dir can be deleted.
fn leave_dir(dir: &Path, to: &Path) {
    if let Ok(cwd) = std::env::current_dir()
        && paths::starts_with(&paths::absolutize(&cwd, &cwd), dir)
    {
        let _ = std::env::set_current_dir(to);
    }
}

enum Executed {
    Removed(Box<Removed>),
    /// The status or HEAD changed after classification; nothing was removed.
    Changed(String),
}

fn execute(
    repo: &Repo,
    state: &RepoState,
    wt: &Worktree,
    a: &Assessment,
    opts: &RemoveOptions,
) -> Result<Executed> {
    let settings = repo.settings();
    let git = repo.git();
    let runner = HookRunner::new(&settings.hooks, opts.no_hooks);
    let mut env = repo.hook_env();
    env.worktree = Some(wt.path.clone());
    env.worktree_name = Some(wt.name.clone());
    env.branch = wt.branch.clone();
    env.slot = wt.slot;
    env.disposition = Some(opts.disposition);
    let hook_cwd = if wt.exists() { &wt.path } else { &repo.dir };
    let hooks_ran = runner.will_run(HookEvent::BeforeWorktreeRemove);
    runner.run_before(HookEvent::BeforeWorktreeRemove, hook_cwd, &env)?;

    leave_dir(&wt.path, &repo.dir);

    let recheck = opts.disposition != Disposition::Force && wt.exists() && !a.broken;
    let head = if recheck {
        let now = read_head(&wt.path)?;
        if let Some(why) = head_moved(wt, &now, opts.disposition) {
            return Ok(Executed::Changed(why));
        }
        // Status can't see a repo created inside an ignored dir.
        if hooks_ran && let Some(why) = new_nested_repos(wt, a)? {
            return Ok(Executed::Changed(why));
        }
        now.oid
    } else {
        wt.head.clone()
    };
    let mut baseline = wt.status_fingerprint().map(String::from);
    let wip_branch = settings.wip_branch_for(&wt.wip_key());
    let label = wt.wip_key();
    // Under --wip a clean worktree is saved too, in case a before hook changed it.
    let save = a.wip || (opts.disposition == Disposition::Wip && recheck);
    let wip = if save {
        // Read before staging: a change that lands after this read but before `add -A` then
        // aborts the removal instead of being missed by both.
        if recheck {
            baseline = Some(worktree::read_status(&wt.path)?.fingerprint);
        }
        wip::save(&wt.path, head.as_deref(), &wip_branch, &label, a.keep_head)?
    } else if a.keep_head {
        let head = wt
            .head
            .as_deref()
            .context("detached worktree without a HEAD")?;
        Some(wip::pin(&git, head, &wip_branch, &label)?)
    } else {
        None
    };
    if let Some(w) = &wip {
        ui::info(format!(
            "saved {} to {} ({})",
            wt.name,
            w.branch,
            short(&w.commit)
        ));
    }
    env.wip_branch = wip.as_ref().map(|w| w.branch.clone());

    if recheck {
        let saved = wip.as_ref().map_or(String::new(), |w| {
            format!(
                "; {} ({}) has the state before the change",
                w.branch,
                short(&w.commit)
            )
        });
        let now = worktree::read_status(&wt.path)?.fingerprint;
        if Some(&now) != baseline.as_ref() {
            return Ok(Executed::Changed(format!(
                "its uncommitted changes changed after it was checked (e.g. by a before-worktree-remove hook){saved}"
            )));
        }
        if let Some(why) = head_moved(wt, &read_head(&wt.path)?, opts.disposition) {
            return Ok(Executed::Changed(format!("{why}{saved}")));
        }
    }

    let unlinked = if wt.exists() {
        paths::unlink_all(&wt.path)
            .with_context(|| format!("removing links inside {}", wt.path.display()))?
    } else {
        Vec::new()
    };
    let relink_hint = || {
        if unlinked.is_empty() {
            String::new()
        } else {
            let list: Vec<String> = unlinked
                .iter()
                .map(|l| {
                    format!(
                        "\n  {} -> {}",
                        l.path.display(),
                        l.target
                            .as_ref()
                            .map_or("?".into(), |t| t.display().to_string())
                    )
                })
                .collect();
            format!("; these links were already removed:{}", list.concat())
        }
    };

    let path_arg = paths::to_git_string(&wt.path);
    let out = git.output(["worktree", "remove", "-f", "-f", &path_arg])?;
    if !out.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if a.broken {
            ui::warn(format!(
                "git worktree remove failed ({stderr}); deleting it directly"
            ));
            delete_broken(state, wt).with_context(relink_hint)?;
        } else if is_registered(&git, &wt.path) {
            bail!(
                "`git worktree remove` failed for {}: {stderr}{}",
                wt.path.display(),
                relink_hint()
            );
        } else {
            // git unregisters the worktree even when it can't delete the whole dir.
            ui::debug(format!("git worktree remove: {stderr}"));
        }
    }
    let mut leftover_dir = None;
    if wt.path.exists() {
        // git can exit 0 and leave the dir behind (e.g. with links it didn't remove).
        // remove_dir_all doesn't follow links.
        match paths::remove_dir_all_retry(&wt.path) {
            Ok(()) => {}
            // Windows can't delete a process's cwd, e.g. the shell Claude Code runs a hook in.
            Err(e) if paths::is_in_use(&e) && paths::is_empty_dir(&wt.path) => {
                ui::warn(format!(
                    "{} is empty but still in use (probably a process's current directory); delete it once that process exits",
                    wt.path.display()
                ));
                leftover_dir = Some(wt.path.clone());
            }
            Err(e) => {
                return Err(anyhow::Error::from(e).context(format!(
                    "deleting {}{}",
                    wt.path.display(),
                    relink_hint()
                )));
            }
        }
    }

    let branch_deleted = match delete_branch(repo, state, wt, opts.merged_into.as_deref()) {
        Ok(b) => b,
        Err(e) => {
            ui::warn(format!("{e:#}"));
            None
        }
    };
    let hook_failures = runner.run_after(HookEvent::AfterWorktreeRemove, &repo.dir, &env);
    Ok(Executed::Removed(Box::new(Removed {
        name: wt.name.clone(),
        path: wt.path.clone(),
        branch: wt.branch.clone(),
        slot: wt.slot,
        wip,
        branch_deleted,
        unlinked,
        leftover_dir,
        reasons: a.reasons.clone(),
        hook_failures,
    })))
}

/// Deletes a worktree git can't remove: only its own admin dir (never a repo-wide
/// `git worktree prune`), then its dir.
fn delete_broken(state: &RepoState, wt: &Worktree) -> Result<()> {
    let admin = wt
        .git_dir
        .as_deref()
        .with_context(|| format!("no admin dir found for {}", wt.path.display()))?;
    let admins = state.common_dir.join("worktrees");
    if !admin.parent().is_some_and(|p| paths::eq(p, &admins)) {
        bail!(
            "refusing to delete {}: not under {}",
            admin.display(),
            admins.display()
        );
    }
    fs_err::remove_dir_all(admin)?;
    if wt.path.exists() {
        fs_err::remove_dir_all(&wt.path)?;
    }
    Ok(())
}

/// Deletes the worktree's branch when it is merged, grove created it, `auto-delete` allows it,
/// no other worktree has it checked out, and it isn't a WIP branch.
fn delete_branch(
    repo: &Repo,
    state: &RepoState,
    wt: &Worktree,
    merged_into: Option<&str>,
) -> Result<Option<String>> {
    let settings = repo.settings();
    let Some(branch) = wt.branch.as_deref().filter(|_| !wt.detached) else {
        return Ok(None);
    };
    if settings.branch.auto_delete != AutoDelete::Created || is_wip_branch(repo, branch) {
        return Ok(None);
    }
    let git = repo.git();
    let full = format!("refs/heads/{branch}");
    if git
        .config_get(&format!("branch.{branch}.grove-created"))?
        .as_deref()
        != Some("true")
    {
        return Ok(None);
    }
    let Some(oid) = git.resolve(&full)? else {
        return Ok(None);
    };
    let elsewhere = state
        .worktrees
        .iter()
        .any(|o| !paths::eq(&o.path, &wt.path) && o.branch.as_deref() == Some(branch));
    if elsewhere {
        return Ok(None);
    }
    // Checked at `oid`, not the ref, so the delete below can't remove commits nobody checked.
    let merged = match merged_into {
        Some(into) => {
            crate::merged::check(&git, &oid, &[format!("refs/heads/{into}")], Depth::Full)?
        }
        None => {
            let main_branch = state.main().branch.clone();
            worktree::merged_at(&git, wt, &oid, main_branch.as_deref(), repo, Depth::Full)?
        }
    };
    if merged.is_none() {
        ui::info(format!("kept branch {branch} (not merged)"));
        return Ok(None);
    }
    if let Some(why) = delete_branch_at(&git, branch, &oid)? {
        ui::info(format!("kept branch {branch} ({why})"));
        return Ok(None);
    }
    Ok(Some(branch.to_string()))
}

/// Deletes `refs/heads/<branch>` only if it still points at `oid`, plus its `branch.<b>.*`
/// config as `git branch -D` would. Returns why it was kept instead, if it was.
fn delete_branch_at(git: &Git, branch: &str, oid: &str) -> Result<Option<&'static str>> {
    let full = format!("refs/heads/{branch}");
    // `update-ref -d` doesn't refuse a checked-out branch the way `git branch -D` does.
    let checked_out = worktree::list_raw(git)?
        .iter()
        .any(|w| w.branch.as_deref() == Some(full.as_str()));
    if checked_out {
        return Ok(Some("checked out elsewhere"));
    }
    let out = git.output(["update-ref", "-d", &full, oid])?;
    if !out.success() {
        if git.resolve(&full)?.is_some_and(|now| now != oid) {
            return Ok(Some("branch moved after it was checked"));
        }
        bail!(
            "deleting branch {branch}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    // Fails when there is no such section, which leaves nothing to clean up.
    let _ = git.output(["config", "--remove-section", &format!("branch.{branch}")]);
    Ok(None)
}

fn is_wip_branch(repo: &Repo, branch: &str) -> bool {
    let prefix = repo
        .settings()
        .wip
        .branch
        .split("{branch}")
        .next()
        .unwrap_or_default();
    branch.starts_with("wip/") || (!prefix.is_empty() && branch.starts_with(prefix))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempRepo;

    #[test]
    fn branch_delete_keeps_a_branch_that_moved_or_is_checked_out() {
        let t = TempRepo::new();
        let main = t.main();
        let git = Git::new(&main);
        let checked = t.git(&main, &["rev-parse", "HEAD"]);

        t.git(&main, &["branch", "moved"]);
        t.git(&main, &["config", "branch.moved.grove-created", "true"]);
        let wt = t.add_worktree("tmp", "tmp");
        let newer = t.commit(&wt, "n.txt", "n\n", "newer");
        t.git(&main, &["update-ref", "refs/heads/moved", &newer]);
        assert_eq!(
            delete_branch_at(&git, "moved", &checked).unwrap(),
            Some("branch moved after it was checked")
        );
        assert_eq!(t.git(&main, &["rev-parse", "moved"]), newer);

        let elsewhere = t.git(&wt, &["rev-parse", "HEAD"]);
        assert_eq!(
            delete_branch_at(&git, "tmp", &elsewhere).unwrap(),
            Some("checked out elsewhere")
        );

        assert_eq!(delete_branch_at(&git, "moved", &newer).unwrap(), None);
        assert!(!git.ref_exists("refs/heads/moved").unwrap());
        assert_eq!(git.config_get("branch.moved.grove-created").unwrap(), None);
    }
}
