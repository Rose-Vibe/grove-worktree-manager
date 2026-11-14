//! `wt new`, `wt checkout`, `wt rm`, `wt merge`, `wt lock`, `wt unlock`.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use serde::Serialize;

use crate::base::{self, BaseChoice};
use crate::cli::GlobalArgs;
use crate::config::MergeMode;
use crate::create::{self, BranchSource, CreateRequest, Created};
use crate::discover::{Context, Repo};
use crate::error::GroveError;
use crate::git::Git;
use crate::merged::{self, BaseSource};
use crate::plan::Disposition;
use crate::remove::{self, Assessment, Outcome, RemoveOptions, Removed, Verdict};
use crate::worktree::{self, LoadOptions, RepoState, Worktree};
use crate::{hooks, lock, naming, paths, ui};

fn selected_repo(ctx: &Context) -> Result<&Repo> {
    let repo = ctx.require_repo()?;
    if let Some(note) = repo.selection_note() {
        ui::info(note);
    }
    Ok(repo)
}

#[derive(Serialize)]
struct CreateOutput<'a> {
    #[serde(flatten)]
    created: &'a Created,
    base: Option<&'a BaseChoice>,
}

fn report_created(global: &GlobalArgs, created: Created, base: Option<&BaseChoice>) -> Result<()> {
    if global.json {
        ui::print_json(&CreateOutput {
            created: &created,
            base,
        })?;
    } else {
        ui::info(format!(
            "created worktree {} (branch {}, slot {})",
            created.name, created.branch, created.slot
        ));
        for inc in &created.included {
            ui::debug(format!("copied {inc}"));
        }
        println!("{}", created.path.display());
    }
    hooks::check_failures(created.hook_failures)
}

pub fn new(
    ctx: &Context,
    global: &GlobalArgs,
    name: &str,
    branch: Option<&str>,
    base_arg: Option<&str>,
    no_fetch: bool,
    no_hooks: bool,
) -> Result<()> {
    let repo = selected_repo(ctx)?;
    let state = RepoState::load(repo, &LoadOptions::default())?;
    let branch = branch
        .map(String::from)
        .unwrap_or_else(|| repo.settings().branch_for(name));
    create::check_available(repo, &state, name, &branch, true)?;

    let current = state
        .containing(&ctx.cwd)
        .unwrap_or(state.main())
        .branch
        .clone();
    let choice = base::choose(repo, base_arg, no_fetch, current.as_deref())?;
    ui::info(format!(
        "base: {} ({}, from {})",
        choice.base.label,
        &choice.base.oid[..choice.base.oid.len().min(10)],
        choice.base.step.describe()
    ));
    let created = create::create(
        repo,
        &CreateRequest {
            name: name.to_string(),
            branch,
            source: BranchSource::NewBranch(choice.base.clone()),
            no_hooks,
            keep_lock: None,
        },
    )?;
    report_created(global, created, Some(&choice))
}

pub fn checkout(
    ctx: &Context,
    global: &GlobalArgs,
    branch_arg: &str,
    name: Option<&str>,
    no_fetch: bool,
    no_hooks: bool,
) -> Result<()> {
    let repo = selected_repo(ctx)?;
    let settings = repo.settings();
    let git = repo.git();
    let remote = settings.branch.remote.as_str();
    base::fetch(&git, remote, settings.branch.fetch && !no_fetch)?;

    let mut branch = branch_arg
        .strip_prefix("refs/heads/")
        .unwrap_or(branch_arg)
        .to_string();
    if let Some(rest) = branch.strip_prefix(&format!("{remote}/"))
        && !git.ref_exists(&format!("refs/heads/{branch}"))?
        && git.ref_exists(&format!("refs/remotes/{branch}"))?
    {
        branch = rest.to_string();
    }

    let state = RepoState::load(repo, &LoadOptions::default())?;
    if let Some(wt) = state
        .worktrees
        .iter()
        .find(|w| w.branch.as_deref() == Some(branch.as_str()))
    {
        if global.json {
            ui::print_json(&serde_json::json!({ "already_checked_out": wt.path }))?;
        } else {
            println!("{}", wt.path.display());
        }
        ui::error(format!(
            "branch `{branch}` is already checked out at {}",
            wt.path.display()
        ));
        return Err(GroveError::Silent(1).into());
    }

    let source = if git.ref_exists(&format!("refs/heads/{branch}"))? {
        BranchSource::Local
    } else if git.ref_exists(&format!("refs/remotes/{remote}/{branch}"))? {
        BranchSource::Remote {
            remote: remote.to_string(),
        }
    } else {
        bail!("no branch `{branch}` locally or on remote `{remote}`");
    };
    let name = name
        .map(String::from)
        .unwrap_or_else(|| naming::name_from_branch(&settings.branch.format, &branch));
    create::check_available(repo, &state, &name, &branch, false)?;
    let created = create::create(
        repo,
        &CreateRequest {
            name,
            branch,
            source,
            no_hooks,
            keep_lock: None,
        },
    )?;
    report_created(global, created, None)
}

/// Names never contain separators or start with `.`, so anything that does is a path.
fn is_path_arg(arg: &str) -> bool {
    arg.contains(['/', '\\']) || arg.starts_with('.') || Path::new(arg).is_absolute()
}

/// The worktree `arg` names (or the one containing cwd). Foreign worktrees are only matched by
/// path; the main checkout is refused.
fn target<'a>(
    ctx: &Context,
    repo: &Repo,
    state: &'a RepoState,
    arg: Option<&str>,
) -> Result<&'a Worktree> {
    let wt = match arg {
        Some(a) if is_path_arg(a) => {
            let p = paths::absolutize(Path::new(a), &ctx.cwd);
            state
                .by_path(&p)
                .with_context(|| format!("{} is not a worktree of {}", p.display(), repo.name))?
        }
        Some(a) => {
            let wt = state
                .worktrees
                .iter()
                .find(|w| paths::name_eq(&w.name, a))
                .with_context(|| format!("no worktree `{a}` in repo {}", repo.name))?;
            if wt.foreign {
                bail!(
                    "`{a}` is a foreign worktree (outside {}); pass its path: {}",
                    repo.worktrees_dir.display(),
                    wt.path.display()
                );
            }
            wt
        }
        None => {
            let wt = state.containing(&ctx.cwd).with_context(|| {
                format!(
                    "{} is not inside a worktree of {}; pass a worktree name",
                    ctx.cwd.display(),
                    repo.name
                )
            })?;
            if wt.foreign {
                bail!(
                    "{} is a foreign worktree; pass its path explicitly",
                    wt.path.display()
                );
            }
            wt
        }
    };
    if wt.is_main {
        return Err(GroveError::Blocked {
            reasons: vec![format!(
                "{} is the main checkout, which grove never removes, locks or merges from",
                wt.path.display()
            )],
        }
        .into());
    }
    Ok(wt)
}

fn print_assessment(name: &str, a: &Assessment) {
    ui::info(format!("{name}: {}", a.verdict.as_str()));
    for r in &a.reasons {
        ui::info(format!("  {r}"));
    }
    if let Some(l) = &a.lock {
        for line in l.lines() {
            ui::info(format!("  {line}"));
        }
    }
}

pub(super) fn blocked(a: &Assessment) -> anyhow::Error {
    GroveError::Blocked {
        reasons: a
            .reasons
            .iter()
            .filter_map(|r| r.strip_prefix("block: ").or(r.strip_prefix("keep: ")))
            .map(String::from)
            .collect(),
    }
    .into()
}

pub fn report_removed(r: &Removed) {
    ui::info(format!(
        "removed worktree {} ({})",
        r.name,
        r.path.display()
    ));
    if let Some(b) = &r.branch_deleted {
        ui::info(format!("deleted branch {b}"));
    }
}

pub fn rm(
    ctx: &Context,
    global: &GlobalArgs,
    arg: Option<&str>,
    disposition: Disposition,
    dry_run: bool,
    no_hooks: bool,
) -> Result<()> {
    let repo = selected_repo(ctx)?;
    let state = RepoState::load(repo, &LoadOptions::default())?;
    let wt = target(ctx, repo, &state, arg)?;
    let opts = RemoveOptions {
        repair: true,
        ..RemoveOptions::single(disposition, no_hooks)
    };

    if dry_run {
        let (wt, a) = remove::assess(repo, &wt.path, &opts)?
            .with_context(|| format!("{} is no longer a worktree", wt.path.display()))?;
        if global.json {
            ui::print_json(&serde_json::json!({ "path": wt.path, "assessment": a }))?;
        } else {
            print_assessment(&wt.name, &a);
        }
        return if a.verdict == Verdict::Remove {
            Ok(())
        } else {
            Err(GroveError::Silent(crate::error::EXIT_BLOCKED).into())
        };
    }

    match remove::remove(repo, &wt.path, &opts, None)? {
        Outcome::Removed(r) => {
            if global.json {
                ui::print_json(&r)?;
            } else {
                report_removed(&r);
            }
            hooks::check_failures(r.hook_failures)
        }
        Outcome::Refused { assessment, .. } => {
            if global.json {
                ui::print_json(&serde_json::json!({ "path": wt.path, "assessment": assessment }))?;
            } else if let Some(l) = &assessment.lock {
                for line in l.lines() {
                    ui::info(format!("  {line}"));
                }
            }
            Err(blocked(&assessment))
        }
        Outcome::Changed { why, .. } => {
            bail!("{} changed while removing: {why}", wt.path.display())
        }
    }
}

pub struct MergeRequest<'a> {
    pub name: Option<&'a str>,
    /// `--merge` / `--ff-only`; `None` uses `merge.mode`.
    pub mode: Option<MergeMode>,
    pub keep: bool,
    pub into: Option<&'a str>,
    pub dry_run: bool,
    pub no_hooks: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum MergeMethod {
    /// B is already in M.
    UpToDate,
    /// `git merge --ff-only` in the checkout that has M.
    FastForward,
    /// `git merge --no-ff --no-edit` in the checkout that has M.
    Merge,
    /// Compare-and-swap `update-ref` of M, which is checked out nowhere.
    UpdateRef,
}

impl MergeMethod {
    fn describe(self) -> &'static str {
        match self {
            MergeMethod::UpToDate => "already up to date",
            MergeMethod::FastForward => "fast-forward",
            MergeMethod::Merge => "merge commit",
            MergeMethod::UpdateRef => "fast-forward (update-ref)",
        }
    }
}

#[derive(Serialize)]
struct MergeOutput {
    worktree: PathBuf,
    branch: String,
    into: String,
    /// Where M came from; `None` for `--into`.
    into_source: Option<BaseSource>,
    method: MergeMethod,
    /// The checkout the merge ran in, if M is checked out.
    checkout: Option<PathBuf>,
    old: String,
    new: String,
    dry_run: bool,
    removed: Option<Removed>,
}

fn blocked_with(reason: String) -> anyhow::Error {
    GroveError::Blocked {
        reasons: vec![reason],
    }
    .into()
}

/// Refuses a checkout that is mid-operation or has uncommitted changes (untracked files count).
fn require_clean(wt: &Worktree, what: &str) -> Result<()> {
    if !wt.exists() || wt.prunable.is_some() {
        bail!("{what} {} is missing or broken", wt.path.display());
    }
    if let Some(op) = wt.in_progress {
        return Err(blocked_with(format!(
            "{what} {} has a {} in progress",
            wt.path.display(),
            op.as_str()
        )));
    }
    let status = worktree::read_status(&wt.path)?;
    if status.dirty > 0 {
        return Err(blocked_with(format!(
            "{what} {} has {} uncommitted change(s){}; commit or stash them first",
            wt.path.display(),
            status.dirty,
            status.hidden_note()
        )));
    }
    Ok(())
}

/// M as a local branch name, from `--into` or the base resolution order.
fn merge_target(
    git: &Git,
    repo: &Repo,
    state: &RepoState,
    branch: &str,
    into: Option<&str>,
) -> Result<(String, Option<BaseSource>)> {
    let remote = repo.settings().branch.remote.as_str();
    if let Some(into) = into {
        let into = into.strip_prefix("refs/heads/").unwrap_or(into);
        if git.ref_exists(&format!("refs/heads/{into}"))? {
            return Ok((into.to_string(), None));
        }
        let remote_ref = into.strip_prefix("refs/remotes/").unwrap_or(into);
        if git.ref_exists(&format!("refs/remotes/{remote_ref}"))? {
            bail!(
                "`{into}` is a remote-tracking ref; grove only merges into local branches (pass a local branch to --into)"
            );
        }
        bail!("no local branch `{into}` to merge into");
    }
    let main = state.main();
    let main_branch = main.branch.as_deref().filter(|_| !main.detached);
    let base = merged::resolve_base(git, Some(branch), main_branch, remote)?
        .with_context(|| format!("no base branch for `{branch}`; pass --into <branch>"))?;
    if base.remote_tracking {
        bail!(
            "the base of `{branch}` is the remote-tracking ref `{}`; grove only merges into local branches (create the local branch or pass --into)",
            base.name
        );
    }
    Ok((base.name, Some(base.source)))
}

pub fn merge(ctx: &Context, global: &GlobalArgs, req: &MergeRequest) -> Result<()> {
    let repo = selected_repo(ctx)?;
    let settings = repo.settings();
    let git = repo.git();
    let state = RepoState::load(repo, &LoadOptions::default())?;
    let wt = target(ctx, repo, &state, req.name)?;

    require_clean(wt, "worktree")?;
    let branch = match (&wt.branch, wt.detached) {
        (Some(b), false) => b.clone(),
        _ => bail!(
            "{} has a detached HEAD; check out a branch in it before merging",
            wt.path.display()
        ),
    };
    let b_oid = git
        .resolve(&format!("refs/heads/{branch}^{{commit}}"))?
        .with_context(|| format!("branch `{branch}` has no commits"))?;

    let (into, into_source) = merge_target(&git, repo, &state, &branch, req.into)?;
    if into == branch {
        bail!("`{branch}` can't be merged into itself; pass --into <branch>");
    }
    let m_oid = git
        .resolve(&format!("refs/heads/{into}^{{commit}}"))?
        .with_context(|| format!("branch `{into}` has no commits"))?;
    let checkout = state
        .worktrees
        .iter()
        .find(|w| w.branch.as_deref() == Some(into.as_str()));
    if let Some(c) = checkout {
        require_clean(c, &format!("`{into}`'s checkout"))?;
    }

    let mode = req.mode.unwrap_or(settings.merge.mode);
    let up_to_date = git.test(["merge-base", "--is-ancestor", &b_oid, &m_oid])?;
    let can_ff = git.test(["merge-base", "--is-ancestor", &m_oid, &b_oid])?;
    let method = match (mode, checkout) {
        _ if up_to_date => MergeMethod::UpToDate,
        (MergeMode::FfOnly, _) if !can_ff => bail!(
            "`{branch}` can't be fast-forwarded onto `{into}` because `{into}` has commits it lacks; pass --merge for a merge commit, or rebase `{branch}` onto `{into}` in {} and retry",
            wt.path.display()
        ),
        (MergeMode::FfOnly, Some(_)) => MergeMethod::FastForward,
        (MergeMode::FfOnly, None) => MergeMethod::UpdateRef,
        (MergeMode::Merge, Some(_)) => MergeMethod::Merge,
        (MergeMode::Merge, None) => bail!(
            "`{into}` isn't checked out anywhere, and merge commits need a checkout; check it out (e.g. in the main checkout) or use --ff-only"
        ),
    };

    let remove_after = !req.keep && settings.merge.remove;
    // `remove` re-classifies (nested-repo walk included) after the merge, so anything the
    // merge's own git hooks left in the worktree is caught.
    let opts = RemoveOptions {
        merged_into: Some(into.clone()),
        ..RemoveOptions::single(Disposition::None, req.no_hooks)
    };
    if remove_after
        && let Some((_, a)) = remove::assess(repo, &wt.path, &opts)?
        && a.verdict != Verdict::Remove
    {
        if !global.json
            && let Some(l) = &a.lock
        {
            for line in l.lines() {
                ui::info(format!("  {line}"));
            }
        }
        let mut err = blocked(&a);
        if let Some(GroveError::Blocked { reasons }) = err.downcast_mut::<GroveError>() {
            reasons.push("nothing was merged; pass --keep to merge without removing".into());
        }
        return Err(err);
    }

    let mut out = MergeOutput {
        worktree: wt.path.clone(),
        branch: branch.clone(),
        into: into.clone(),
        into_source,
        method,
        checkout: checkout.map(|c| c.path.clone()),
        old: m_oid.clone(),
        new: m_oid.clone(),
        dry_run: req.dry_run,
        removed: None,
    };
    let where_ = checkout.map_or(String::new(), |c| format!(" in {}", c.path.display()));
    // A tag with the branch's name would win over a short name.
    let b_ref = format!("refs/heads/{branch}");
    if req.dry_run {
        if global.json {
            ui::print_json(&out)?;
        } else {
            ui::info(format!(
                "would merge {branch} into {into}{where_}: {}",
                method.describe()
            ));
            if remove_after {
                ui::info(format!("would then remove worktree {}", wt.name));
            }
        }
        return Ok(());
    }

    match (method, checkout) {
        (MergeMethod::UpToDate, _) => {}
        (MergeMethod::FastForward, Some(c)) => Git::new(&c.path)
            .forward(["merge", "--ff-only", &b_ref])
            .with_context(|| {
                format!("fast-forwarding {into} to {branch} failed; rebase {branch} onto {into} and retry, or pass --merge")
            })?,
        (MergeMethod::Merge, Some(c)) => {
            if let Err(e) = Git::new(&c.path).forward(["merge", "--no-ff", "--no-edit", &b_ref]) {
                // The checkout was clean, so aborting restores it exactly.
                let aborted = c
                    .git_dir
                    .as_deref()
                    .is_some_and(|d| d.join("MERGE_HEAD").exists())
                    && Git::new(&c.path)
                        .output(["merge", "--abort"])
                        .is_ok_and(|o| o.success());
                let note = if aborted {
                    "; the merge was aborted"
                } else {
                    ""
                };
                return Err(e.context(format!(
                    "merging {branch} into {into} failed{note}; rebase {branch} onto {into} in {} and retry",
                    wt.path.display()
                )));
            }
        }
        (MergeMethod::UpdateRef, None) => {
            git.run([
                "update-ref",
                "-m",
                &format!("grove merge: fast-forward to {branch}"),
                &format!("refs/heads/{into}"),
                &b_oid,
                &m_oid,
            ])
            .with_context(|| format!("`{into}` moved while merging; re-run `grove wt merge`"))?;
        }
        _ => unreachable!("method matches whether M is checked out"),
    }
    out.new = git
        .resolve(&format!("refs/heads/{into}"))?
        .unwrap_or_default();
    if !global.json {
        ui::info(format!(
            "merged {branch} into {into}{where_} ({}, {}..{})",
            method.describe(),
            &out.old[..out.old.len().min(10)],
            &out.new[..out.new.len().min(10)]
        ));
    }

    let mut hook_failures = Vec::new();
    if remove_after {
        match remove::remove(repo, &wt.path, &opts, None)? {
            Outcome::Removed(r) => {
                if !global.json {
                    report_removed(&r);
                }
                hook_failures = r.hook_failures.clone();
                out.removed = Some(*r);
            }
            Outcome::Refused { assessment, .. } => {
                if global.json {
                    ui::print_json(&out)?;
                }
                let mut err = blocked(&assessment);
                if let Some(GroveError::Blocked { reasons }) = err.downcast_mut::<GroveError>() {
                    reasons.insert(0, format!("merged, but kept {}", wt.path.display()));
                }
                return Err(err);
            }
            Outcome::Changed { why, .. } => {
                if global.json {
                    ui::print_json(&out)?;
                }
                bail!(
                    "merged, but {} changed while removing: {why}",
                    wt.path.display()
                )
            }
        }
    }
    if global.json {
        ui::print_json(&out)?;
    }
    hooks::check_failures(hook_failures)
}

pub fn lock(
    ctx: &Context,
    name: Option<&str>,
    reason: Option<&str>,
    pid: Option<u32>,
) -> Result<()> {
    let repo = selected_repo(ctx)?;
    let state = RepoState::load(repo, &LoadOptions::default())?;
    let wt = target(ctx, repo, &state, name)?;
    if let Some(l) = &wt.lock {
        bail!(
            "{} is already locked ({:?}); `grove wt unlock {}` first",
            wt.path.display(),
            l.reason,
            wt.name
        );
    }
    let reason = match (pid, reason) {
        (Some(p), r) => lock::reason_for(p, r.unwrap_or("locked")),
        (None, Some(r)) => r.to_string(),
        (None, None) => lock::MANUAL_REASON.to_string(),
    };
    repo.git().run([
        "worktree",
        "lock",
        "--reason",
        &reason,
        &paths::to_git_string(&wt.path),
    ])?;
    ui::info(format!("locked {} ({reason})", wt.name));
    Ok(())
}

pub fn unlock(ctx: &Context, name: Option<&str>) -> Result<()> {
    let repo = selected_repo(ctx)?;
    let state = RepoState::load(repo, &LoadOptions::default())?;
    let wt = target(ctx, repo, &state, name)?;
    if wt.lock.is_none() {
        bail!("{} is not locked", wt.path.display());
    }
    repo.git()
        .run(["worktree", "unlock", &paths::to_git_string(&wt.path)])?;
    ui::info(format!("unlocked {}", wt.name));
    Ok(())
}
