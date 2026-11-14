//! Creating a worktree: collision checks, `git worktree add --lock` under the slot lock, branch
//! metadata, includes and hooks.

use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::base::ResolvedBase;
use crate::config::Source;
use crate::discover::Repo;
use crate::git::Git;
use crate::hooks::{HookEvent, HookFailure, HookRunner};
use crate::slot::{self, SlotLock};
use crate::worktree::RepoState;
use crate::{lock, naming, paths, ui};

/// The pre-`[worktree].include` list file read from the repo dir.
pub const LEGACY_INCLUDE_FILE: &str = "worktree-include";

#[derive(Debug, Clone)]
pub enum BranchSource {
    /// `git worktree add --no-track -b <branch> <path> <base>`
    NewBranch(ResolvedBase),
    /// An existing local branch.
    Local,
    /// `--track -b <branch> <path> <remote>/<branch>`.
    Remote { remote: String },
}

#[derive(Debug, Clone)]
pub struct CreateRequest {
    pub name: String,
    pub branch: String,
    pub source: BranchSource,
    pub no_hooks: bool,
    /// Create the worktree locked with this reason and leave it locked, instead of the
    /// transient `creating` lock (hook mode, so there's no unlocked moment).
    pub keep_lock: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Created {
    pub name: String,
    pub path: PathBuf,
    pub branch: String,
    pub slot: u32,
    /// Include entries that were copied from the main checkout.
    pub included: Vec<String>,
    #[serde(skip)]
    pub hook_failures: Vec<HookFailure>,
}

/// Errors when `name` or the branch can't be used for a new worktree in `state`.
/// `new_branch` adds the "branch already exists" check.
pub fn check_available(
    repo: &Repo,
    state: &RepoState,
    name: &str,
    branch: &str,
    new_branch: bool,
) -> Result<()> {
    naming::validate_name(name)?;
    let git = repo.git();
    naming::check_branch(&git, branch)?;
    if new_branch && state.branches.contains(branch) {
        bail!("branch `{branch}` already exists; use `grove wt checkout {branch}` to check it out");
    }
    let path = repo.worktrees_dir.join(name);
    if let Some(wt) = state
        .worktrees
        .iter()
        .find(|w| paths::name_eq(&w.name, name))
    {
        bail!(
            "a worktree named `{}` already exists at {}",
            wt.name,
            wt.path.display()
        );
    }
    if let Ok(entries) = std::fs::read_dir(&repo.worktrees_dir) {
        for entry in entries.flatten() {
            let existing = entry.file_name().to_string_lossy().into_owned();
            // Left behind by a removal that couldn't delete the dir while it was in use.
            if paths::name_eq(&existing, name)
                && paths::is_empty_dir(&entry.path())
                && std::fs::remove_dir(entry.path()).is_ok()
            {
                continue;
            }
            if paths::name_eq(&existing, name) {
                bail!(
                    "{} already exists (not a registered worktree); remove or rename it first",
                    repo.worktrees_dir.join(existing).display()
                );
            }
        }
    }
    if path.exists() {
        bail!("{} already exists", path.display());
    }
    Ok(())
}

/// Runs the creation flow. The caller has already run [`check_available`].
pub fn create(repo: &Repo, req: &CreateRequest) -> Result<Created> {
    let settings = repo.settings();
    let git = repo.git();
    let path = repo.worktrees_dir.join(&req.name);
    let runner = HookRunner::new(&settings.hooks, req.no_hooks);
    let mut env = repo.hook_env();
    env.worktree = Some(path.clone());
    env.worktree_name = Some(req.name.clone());
    env.branch = Some(req.branch.clone());
    runner.run_before(HookEvent::BeforeWorktreeCreate, &repo.dir, &env)?;

    fs_err::create_dir_all(&repo.worktrees_dir)?;
    let common = git.rev_parse_path("--git-common-dir")?;
    let path_arg = paths::to_git_string(&path);
    let reason = req
        .keep_lock
        .clone()
        .unwrap_or_else(|| lock::reason_for(std::process::id(), "creating"));
    let slot = {
        let slot_lock = SlotLock::acquire(&common)?;
        let slot = slot::allocate(&common, &slot_lock)?;
        let mut args: Vec<String> = vec!["worktree".into(), "add".into()];
        if ui::verbosity() < 0 {
            args.push("--quiet".into());
        }
        args.extend(["--lock".into(), "--reason".into(), reason]);
        match &req.source {
            BranchSource::NewBranch(base) => args.extend([
                "--no-track".into(),
                "-b".into(),
                req.branch.clone(),
                path_arg.clone(),
                base.oid.clone(),
            ]),
            BranchSource::Local => args.extend([path_arg.clone(), req.branch.clone()]),
            BranchSource::Remote { remote } => args.extend([
                "--track".into(),
                "-b".into(),
                req.branch.clone(),
                path_arg.clone(),
                format!("refs/remotes/{remote}/{}", req.branch),
            ]),
        }
        git.forward(&args)
            .with_context(|| format!("creating worktree {}", path.display()))?;
        let admin = Git::new(&path).rev_parse_path("--git-dir")?;
        slot::write_slot(&admin, slot)?;
        slot::write_created_at(&admin, SystemTime::now())?;
        slot
    };

    let mut finish = || -> Result<Created> {
        if let BranchSource::NewBranch(base) = &req.source {
            git.run([
                "config",
                &format!("branch.{}.grove-created", req.branch),
                "true",
            ])?;
            if let Some(b) = &base.branch {
                git.run(["config", &format!("branch.{}.grove-base", req.branch), b])?;
            }
        }
        let included = copy_includes(repo, &path);
        env.slot = Some(slot);
        let hook_failures = runner.run_after(HookEvent::AfterWorktreeCreate, &path, &env);
        Ok(Created {
            name: req.name.clone(),
            path: path.clone(),
            branch: req.branch.clone(),
            slot,
            included,
            hook_failures,
        })
    };
    let result = finish();
    if req.keep_lock.is_none()
        && let Err(e) = git.run(["worktree", "unlock", &path_arg])
    {
        ui::warn(format!(
            "could not unlock {}: {e:#}; run `grove wt unlock {}`",
            path.display(),
            req.name
        ));
    }
    result
}

/// The include list: `[worktree].include` when set in either file, else the legacy
/// `worktree-include` file in the repo dir, else the built-in default.
pub fn include_list(repo: &Repo) -> Vec<String> {
    let configured = repo
        .resolved
        .sources
        .get("worktree.include")
        .is_some_and(|s| *s != Source::Default);
    if !configured && let Ok(text) = std::fs::read_to_string(repo.dir.join(LEGACY_INCLUDE_FILE)) {
        return text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(String::from)
            .collect();
    }
    repo.settings().worktree.include.clone()
}

/// Copies each include entry from the main checkout into `dest` when it exists in main and not
/// yet in `dest`. Failures warn; they never fail the creation.
pub fn copy_includes(repo: &Repo, dest: &Path) -> Vec<String> {
    let mut copied = Vec::new();
    for entry in include_list(repo) {
        let rel = PathBuf::from(entry.replace('\\', "/"));
        if rel.components().any(|c| !matches!(c, Component::Normal(_))) {
            ui::warn(format!(
                "include `{entry}` must be a relative path without `..`; skipped"
            ));
            continue;
        }
        let src = repo.main.join(&rel);
        let dst = dest.join(&rel);
        let Ok(meta) = std::fs::symlink_metadata(&src) else {
            continue;
        };
        if dst.exists() {
            ui::debug(format!("include {entry}: already in the worktree"));
            continue;
        }
        let result = if meta.is_dir() {
            copy_tree(&src, &dst)
        } else if meta.is_file() {
            copy_file(&src, &dst)
        } else {
            ui::warn(format!("include `{entry}` is a link; skipped"));
            continue;
        };
        match result {
            Ok(()) => copied.push(entry),
            Err(e) => ui::warn(format!("copying include `{entry}`: {e:#}")),
        }
    }
    copied
}

fn copy_file(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        fs_err::create_dir_all(parent)?;
    }
    fs_err::copy(src, dst)?;
    Ok(())
}

/// Copies a directory without following links; links inside it are skipped.
fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    for entry in walkdir::WalkDir::new(src).follow_links(false) {
        let entry = entry?;
        let rel = entry.path().strip_prefix(src)?;
        let target = dst.join(rel);
        let ft = entry.file_type();
        if ft.is_dir() {
            fs_err::create_dir_all(&target)?;
        } else if ft.is_file() {
            copy_file(entry.path(), &target)?;
        } else {
            ui::warn(format!("skipping link {}", entry.path().display()));
        }
    }
    Ok(())
}
