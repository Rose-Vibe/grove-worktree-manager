use std::path::PathBuf;

use anyhow::{Context as _, Result};
use serde::Serialize;

use crate::cli::{GlobalArgs, SlotArgs};
use crate::discover::Context;
use crate::slot;
use crate::ui;
use crate::worktree::{LoadOptions, RepoState};

#[derive(Serialize)]
struct SlotOutput {
    slot: u32,
    name: String,
    path: PathBuf,
}

pub fn run(ctx: &Context, global: &GlobalArgs, args: &SlotArgs) -> Result<()> {
    let repo = ctx.require_repo()?;
    let state = RepoState::load(repo, &LoadOptions::default())?;
    let wt = match args.name.as_deref() {
        Some(name) => state
            .find(name)
            .with_context(|| format!("no worktree `{name}` in repo {}", repo.name))?,
        None => state.containing(&ctx.cwd).with_context(|| {
            format!(
                "{} is not inside a checkout of {}; pass a worktree name",
                ctx.cwd.display(),
                repo.name
            )
        })?,
    };
    let slot = if wt.is_main {
        0
    } else {
        let admin = wt
            .git_dir
            .as_deref()
            .with_context(|| format!("no admin dir found for {}", wt.path.display()))?;
        slot::ensure(&state.common_dir, admin)?
    };
    if global.json {
        ui::print_json(&SlotOutput {
            slot,
            name: wt.name.clone(),
            path: wt.path.clone(),
        })
    } else {
        println!("{slot}");
        Ok(())
    }
}
