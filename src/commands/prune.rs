//! `wt prune` and `repo prune`: plan, confirm, then remove each target after a recheck.

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use anyhow::Result;
use serde::Serialize;

use crate::cli::{ConfirmArgs, GlobalArgs};
use crate::commands::wt::report_removed;
use crate::config::parse_duration;
use crate::discover::{Context, Repo, Selection};
use crate::error::GroveError;
use crate::hooks::{self, HookFailure};
use crate::plan::{self, Disposition, Gate, Plan, PlanAction};
use crate::remove::{self, LockReport, Outcome, RemoveOptions, Removed, Scope, Verdict};
use crate::ui;
use crate::worktree::RepoState;

#[derive(Debug, Clone, Serialize)]
struct Target {
    repo: String,
    name: String,
    path: PathBuf,
    branch: Option<String>,
    verdict: Verdict,
    reasons: Vec<String>,
    lock: Option<LockReport>,
    #[serde(skip)]
    repo_index: usize,
    #[serde(skip)]
    action: PlanAction,
}

#[derive(Debug, Serialize)]
struct Skipped {
    path: PathBuf,
    reason: String,
}

#[derive(Debug, Serialize)]
struct RepoError {
    repo: PathBuf,
    error: String,
}

#[derive(Debug, Serialize)]
struct PruneOutput {
    token: String,
    executed: bool,
    targets: Vec<Target>,
    removed: Vec<Removed>,
    skipped: Vec<Skipped>,
    errors: Vec<RepoError>,
}

struct PruneRepo {
    repo: Repo,
    opts: RemoveOptions,
}

pub fn wt(
    ctx: &Context,
    global: &GlobalArgs,
    disposition: Disposition,
    min_age: Option<&str>,
    confirm: &ConfirmArgs,
    no_hooks: bool,
) -> Result<()> {
    let repo = ctx.require_repo()?.clone();
    if let Some(note) = repo.selection_note() {
        ui::info(note);
    }
    let min_age = match min_age {
        Some(s) => parse_duration(s)?,
        None => repo.settings().prune.min_age.0,
    };
    let repos = vec![PruneRepo {
        opts: options(disposition, no_hooks, min_age),
        repo,
    }];
    run(global, repos, Vec::new(), confirm)
}

pub fn repo(
    ctx: &Context,
    global: &GlobalArgs,
    disposition: Disposition,
    confirm: &ConfirmArgs,
    no_hooks: bool,
) -> Result<()> {
    let root = ctx.require_root()?;
    let mut repos = Vec::new();
    let mut errors = Vec::new();
    for dir in root.repo_dirs()? {
        match Repo::load(&dir, Some(root.clone()), Selection::Root) {
            Ok(repo) => repos.push(PruneRepo {
                opts: options(disposition, no_hooks, repo.settings().prune.min_age.0),
                repo,
            }),
            Err(e) => errors.push(RepoError {
                repo: dir,
                error: format!("{e:#}"),
            }),
        }
    }
    run(global, repos, errors, confirm)
}

fn options(disposition: Disposition, no_hooks: bool, min_age: Duration) -> RemoveOptions {
    RemoveOptions {
        scope: Scope::Prune,
        disposition,
        no_hooks,
        stale_pids: Vec::new(),
        min_age,
        merged_into: None,
        repair: false,
        nested_scan: None,
    }
}

fn plan_targets(repos: &[PruneRepo], errors: &mut Vec<RepoError>) -> Vec<Target> {
    let now = SystemTime::now();
    let mut targets = Vec::new();
    for (i, pr) in repos.iter().enumerate() {
        let result = (|| -> Result<Vec<Target>> {
            let state = RepoState::load(&pr.repo, &pr.opts.load_options(None))?;
            let mut out = Vec::new();
            for wt in state.worktrees.iter().filter(|w| !w.is_main && !w.foreign) {
                let a = remove::classify(&pr.repo, wt, &pr.opts, now)?;
                out.push(Target {
                    repo: pr.repo.name.clone(),
                    name: wt.name.clone(),
                    path: wt.path.clone(),
                    branch: wt.branch.clone(),
                    verdict: a.verdict,
                    lock: a.lock.clone(),
                    action: remove::plan_action(wt, &a, pr.opts.disposition),
                    reasons: a.reasons,
                    repo_index: i,
                });
            }
            Ok(out)
        })();
        match result {
            Ok(t) => targets.extend(t),
            Err(e) => errors.push(RepoError {
                repo: pr.repo.dir.clone(),
                error: format!("{e:#}"),
            }),
        }
    }
    targets.sort_by(|a, b| a.path.cmp(&b.path));
    targets
}

fn print_plan(targets: &[Target], token: &str) {
    if targets.is_empty() {
        ui::info("no worktrees to consider");
        return;
    }
    ui::info(format!("prune plan (token {token}):"));
    for t in targets {
        ui::info(format!(
            "  {:<6}  {}/{}  {}",
            t.verdict.as_str(),
            t.repo,
            t.name,
            t.branch.as_deref().unwrap_or("(detached)")
        ));
        for r in &t.reasons {
            ui::info(format!("            {r}"));
        }
        if let Some(l) = &t.lock {
            for line in l.lines() {
                ui::info(format!("            {line}"));
            }
        }
    }
}

fn run(
    global: &GlobalArgs,
    repos: Vec<PruneRepo>,
    mut errors: Vec<RepoError>,
    confirm: &ConfirmArgs,
) -> Result<()> {
    let targets = plan_targets(&repos, &mut errors);
    // Only removals are hashed: kept worktrees (often busy agent worktrees) changing state
    // shouldn't invalidate the token.
    let plan = Plan::new(
        targets
            .iter()
            .filter(|t| t.verdict == Verdict::Remove)
            .map(|t| t.action.clone())
            .collect(),
    );
    let token = plan.token();
    for e in &errors {
        ui::error(format!("{}: {}", e.repo.display(), e.error));
    }
    if !global.json {
        print_plan(&targets, &token);
    }
    let mut out = PruneOutput {
        token: token.clone(),
        executed: false,
        targets,
        removed: Vec::new(),
        skipped: Vec::new(),
        errors,
    };

    let finish = |out: &PruneOutput, hook_failures: Vec<HookFailure>| -> Result<()> {
        if global.json {
            ui::print_json(out)?;
        }
        if !out.errors.is_empty() || !out.skipped.is_empty() {
            hooks::check_failures(hook_failures)?;
            return Err(GroveError::Silent(crate::error::EXIT_ERROR).into());
        }
        hooks::check_failures(hook_failures)
    };

    if plan.is_empty() {
        ui::info("nothing to prune");
        return finish(&out, Vec::new());
    }
    match plan::gate(&confirm.mode(), &token) {
        Err(e) => {
            if global.json {
                ui::print_json(&out)?;
            }
            return Err(e.into());
        }
        Ok(Gate::DryRun) => {
            ui::info(plan::proceed_hint(&token));
            return finish(&out, Vec::new());
        }
        Ok(Gate::Execute) => {}
    }

    out.executed = true;
    let mut hook_failures = Vec::new();
    let removals: Vec<Target> = out
        .targets
        .iter()
        .filter(|t| t.verdict == Verdict::Remove)
        .cloned()
        .collect();
    for t in removals {
        let pr = &repos[t.repo_index];
        match remove::remove(&pr.repo, &t.path, &pr.opts, Some(&t.action)) {
            Ok(Outcome::Removed(r)) => {
                if !global.json {
                    report_removed(&r);
                }
                hook_failures.extend(r.hook_failures.iter().cloned());
                out.removed.push(*r);
            }
            Ok(Outcome::Changed { path, why }) => {
                ui::warn(format!("skipped {}: {why}", path.display()));
                out.skipped.push(Skipped { path, reason: why });
            }
            Ok(Outcome::Refused { path, assessment }) => {
                let why = assessment.reasons.join("; ");
                ui::warn(format!("skipped {}: {why}", path.display()));
                out.skipped.push(Skipped { path, reason: why });
            }
            Err(e) => {
                ui::error(format!("{}: {e:#}", t.path.display()));
                out.skipped.push(Skipped {
                    path: t.path.clone(),
                    reason: format!("{e:#}"),
                });
            }
        }
    }
    finish(&out, hook_failures)
}
