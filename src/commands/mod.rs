mod config;

use anyhow::{Result, bail};

use crate::cli::{Cli, Command, HookCommand, RepoCommand, WorktreeCommand};
use crate::discover::Context;

pub fn run(cli: &Cli) -> Result<()> {
    match &cli.command {
        Command::Config => config::run(&Context::discover(&cli.global)?, &cli.global),
        Command::Ls(_) => not_yet("ls"),
        Command::Path(_) => not_yet("path"),
        Command::Slot(_) => not_yet("slot"),
        Command::Completions { .. } => not_yet("completions"),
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
