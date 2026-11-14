mod config;
mod ls;
mod path;
mod prune;
mod repo;
mod slot;
mod wt;

use anyhow::{Result, bail};
use clap::CommandFactory;

use crate::cli::{Cli, Command, HookCommand, RepoCommand, WorktreeCommand};
use crate::config::MergeMode;
use crate::discover::Context;

pub fn run(cli: &Cli) -> Result<()> {
    let g = &cli.global;
    match &cli.command {
        Command::Config => config::run(&Context::discover(g)?, g),
        Command::Ls(args) => ls::run(&Context::discover(g)?, g, args),
        Command::Path(args) => path::run(&Context::discover(g)?, g, args),
        Command::Slot(args) => slot::run(&Context::discover(g)?, g, args),
        Command::Completions { shell } => {
            clap_complete::generate(*shell, &mut Cli::command(), "grove", &mut std::io::stdout());
            Ok(())
        }
        Command::Worktree(cmd) => {
            let ctx = Context::discover(g)?;
            match cmd {
                WorktreeCommand::New {
                    name,
                    branch,
                    base,
                    no_fetch,
                    no_hooks,
                } => wt::new(
                    &ctx,
                    g,
                    name,
                    branch.as_deref(),
                    base.as_deref(),
                    *no_fetch,
                    *no_hooks,
                ),
                WorktreeCommand::Checkout {
                    branch,
                    name,
                    no_fetch,
                    no_hooks,
                } => wt::checkout(&ctx, g, branch, name.as_deref(), *no_fetch, *no_hooks),
                WorktreeCommand::Rm {
                    target,
                    disposition,
                    dry_run,
                    no_hooks,
                } => wt::rm(
                    &ctx,
                    g,
                    target.as_deref(),
                    disposition.disposition(),
                    *dry_run,
                    *no_hooks,
                ),
                WorktreeCommand::Merge {
                    name,
                    merge,
                    ff_only,
                    keep,
                    into,
                    dry_run,
                    no_hooks,
                } => wt::merge(
                    &ctx,
                    g,
                    &wt::MergeRequest {
                        name: name.as_deref(),
                        mode: match (*merge, *ff_only) {
                            (true, _) => Some(MergeMode::Merge),
                            (_, true) => Some(MergeMode::FfOnly),
                            _ => None,
                        },
                        keep: *keep,
                        into: into.as_deref(),
                        dry_run: *dry_run,
                        no_hooks: *no_hooks,
                    },
                ),
                WorktreeCommand::Prune {
                    disposition,
                    min_age,
                    confirm,
                    no_hooks,
                } => prune::wt(
                    &ctx,
                    g,
                    disposition.disposition(),
                    min_age.as_deref(),
                    confirm,
                    *no_hooks,
                ),
                WorktreeCommand::Lock { name, reason, pid } => {
                    wt::lock(&ctx, name.as_deref(), reason.as_deref(), *pid)
                }
                WorktreeCommand::Unlock { name } => wt::unlock(&ctx, name.as_deref()),
            }
        }
        Command::Repo(RepoCommand::Prune {
            disposition,
            confirm,
            no_hooks,
        }) => prune::repo(
            &Context::discover(g)?,
            g,
            disposition.disposition(),
            confirm,
            *no_hooks,
        ),
        Command::Repo(cmd) => {
            let ctx = Context::discover(g)?;
            match cmd {
                RepoCommand::Init { path, all } => repo::init(&ctx, g, path.as_deref(), *all),
                RepoCommand::InitRoot { path, repos } => {
                    repo::init_root(&ctx, g, path.as_deref(), repos.as_deref())
                }
                RepoCommand::Clone { remote, name } => {
                    repo::clone(&ctx, g, remote, name.as_deref())
                }
                RepoCommand::Create { name } => repo::create(&ctx, g, name),
                RepoCommand::Rename {
                    new_name,
                    match_remote: _,
                    all,
                    confirm,
                    no_hooks,
                } => repo::rename(
                    &ctx,
                    g,
                    &repo::RenameRequest {
                        new_name: new_name.as_deref(),
                        all: *all,
                        confirm,
                        no_hooks: *no_hooks,
                    },
                ),
                RepoCommand::Remove {
                    name,
                    force,
                    confirm,
                    no_hooks,
                } => repo::remove(&ctx, g, name, *force, confirm, *no_hooks),
                RepoCommand::Prune { .. } => unreachable!("handled above"),
            }
        }
        Command::Hook(cmd) => not_yet(match cmd {
            HookCommand::WorktreeCreate => "hook worktree-create",
            HookCommand::WorktreeRemove => "hook worktree-remove",
        }),
    }
}

fn not_yet(what: &str) -> Result<()> {
    bail!("`grove {what}` is not implemented yet")
}
