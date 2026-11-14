mod config;
mod ls;
mod path;
mod slot;

use anyhow::{Result, bail};
use clap::CommandFactory;

use crate::cli::{Cli, Command, HookCommand, RepoCommand, WorktreeCommand};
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
        Command::Worktree(cmd) => not_yet(match cmd {
            WorktreeCommand::New { .. } => "wt new",
            WorktreeCommand::Checkout { .. } => "wt checkout",
            WorktreeCommand::Rm { .. } => "wt rm",
            WorktreeCommand::Merge { .. } => "wt merge",
            WorktreeCommand::Prune { .. } => "wt prune",
            WorktreeCommand::Lock { .. } => "wt lock",
            WorktreeCommand::Unlock { .. } => "wt unlock",
        }),
        Command::Repo(cmd) => not_yet(match cmd {
            RepoCommand::Init { .. } => "repo init",
            RepoCommand::InitRoot { .. } => "repo init-root",
            RepoCommand::Clone { .. } => "repo clone",
            RepoCommand::Create { .. } => "repo create",
            RepoCommand::Rename { .. } => "repo rename",
            RepoCommand::Remove { .. } => "repo remove",
            RepoCommand::Prune { .. } => "repo prune",
        }),
        Command::Hook(cmd) => not_yet(match cmd {
            HookCommand::WorktreeCreate => "hook worktree-create",
            HookCommand::WorktreeRemove => "hook worktree-remove",
        }),
    }
}

fn not_yet(what: &str) -> Result<()> {
    bail!("`grove {what}` is not implemented yet")
}
