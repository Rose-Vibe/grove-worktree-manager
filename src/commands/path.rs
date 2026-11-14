use std::path::PathBuf;

use anyhow::{Context as _, Result};
use serde::Serialize;

use crate::cli::{GlobalArgs, PathArgs};
use crate::discover::Context;
use crate::ui;
use crate::worktree::{LoadOptions, RepoState};

#[derive(Serialize)]
struct PathOutput {
    path: PathBuf,
}

pub fn run(ctx: &Context, global: &GlobalArgs, args: &PathArgs) -> Result<()> {
    let path = match args.target.as_deref() {
        None => {
            let repo = ctx.require_repo()?;
            let state = RepoState::load(repo, &LoadOptions::default())?;
            state
                .containing(&ctx.cwd)
                .map(|w| w.path.clone())
                .with_context(|| {
                    format!(
                        "{} is not inside a checkout of {}; name one as <repo>/<worktree>",
                        ctx.cwd.display(),
                        repo.name
                    )
                })?
        }
        Some(target) => resolve(ctx, target)?,
    };
    if global.json {
        ui::print_json(&PathOutput { path })
    } else {
        println!("{}", path.display());
        Ok(())
    }
}

/// `<repo>` is the repo dir, `<repo>/` and `<repo>/0` the main checkout, `<repo>/<wt>` a
/// worktree by name or slot.
fn resolve(ctx: &Context, target: &str) -> Result<PathBuf> {
    let (repo_name, rest) = match target.split_once('/') {
        Some((r, w)) => (r, Some(w)),
        None => (target, None),
    };
    let repo = ctx.repo_by_name(repo_name).map_err(|e| match rest {
        None => anyhow::anyhow!(
            "{e:#}\nhint: to name a worktree of the current repo, use <repo>/{target}"
        ),
        Some(_) => e,
    })?;
    match rest {
        None => Ok(repo.dir.clone()),
        Some("") | Some("0") => {
            repo.ensure_main_exists()?;
            Ok(repo.main.clone())
        }
        Some(wt) => {
            let state = RepoState::load(&repo, &LoadOptions::default())?;
            state
                .find(wt)
                .map(|w| w.path.clone())
                .with_context(|| format!("no worktree `{wt}` in repo {}", repo.name))
        }
    }
}
