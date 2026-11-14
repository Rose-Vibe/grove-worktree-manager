//! `wt new`, `wt checkout`, `wt rm`, `wt lock`, `wt unlock`.

use std::path::Path;

use anyhow::{Context as _, Result, bail};
use serde::Serialize;

use crate::base::{self, BaseChoice};
use crate::cli::GlobalArgs;
use crate::create::{self, BranchSource, CreateRequest, Created};
use crate::discover::{Context, Repo};
use crate::error::GroveError;
use crate::plan::Disposition;
use crate::remove::{self, Assessment, Outcome, RemoveOptions, Removed, Verdict};
use crate::worktree::{LoadOptions, RepoState, Worktree};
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
                "{} is the main checkout, which is never removed or locked by grove",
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

fn blocked(a: &Assessment) -> anyhow::Error {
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
    let opts = RemoveOptions::single(disposition, no_hooks);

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
