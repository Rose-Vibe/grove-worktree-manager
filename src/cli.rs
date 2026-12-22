use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use clap_complete::Shell;

use crate::plan::{ConfirmMode, Disposition};
use crate::trust::Level;

#[derive(Debug, Parser)]
#[command(
    name = "grove",
    version,
    about = "Manage repos laid out as a main checkout plus git worktrees"
)]
pub struct Cli {
    #[command(flatten)]
    pub global: GlobalArgs,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Clone, Default, Args)]
pub struct GlobalArgs {
    /// Print a single JSON document to stdout
    #[arg(long, global = true)]
    pub json: bool,

    /// Use this repos root instead of discovering one from the current directory
    #[arg(long, global = true, value_name = "PATH")]
    pub root: Option<PathBuf>,

    /// Select a repo by name (under the root) or by path
    #[arg(long, global = true, value_name = "NAME|PATH")]
    pub repo: Option<String>,

    /// Only print errors
    #[arg(short, long, global = true, conflicts_with = "verbose")]
    pub quiet: bool,

    /// Print more detail (repeatable)
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    pub verbose: u8,

    /// How to treat untrusted grove config files, for this run only (`grove trust` saves it)
    #[arg(long, global = true, value_name = "LEVEL")]
    pub trust: Option<Level>,

    /// Never ask; ignore untrusted grove config files with a warning
    #[arg(long, global = true)]
    pub non_interactive: bool,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// List repos and their worktrees
    Ls(LsArgs),
    /// Print the absolute path of a checkout
    Path(PathArgs),
    /// Print the slot of a worktree, assigning one if it has none
    Slot(SlotArgs),
    /// Print the resolved settings and where each value came from
    Config,
    /// Print a shell completion script
    Completions {
        #[arg(value_enum)]
        shell: Shell,
    },
    /// Manage worktrees of a repo
    #[command(visible_alias = "wt", subcommand)]
    Worktree(WorktreeCommand),
    /// Manage repo dirs
    #[command(subcommand)]
    Repo(RepoCommand),
    /// Trust or deny a grove config file, and remember it (asks unless --trust is given)
    Trust {
        /// A config file, or a dir holding one
        #[arg(default_value = ".")]
        path: PathBuf,
    },
    /// Claude Code hook entry points
    #[command(subcommand)]
    Hook(HookCommand),
}

#[derive(Debug, Args)]
pub struct LsArgs {
    /// Use every merged-detection rule (slower)
    #[arg(long)]
    pub merged_full: bool,
}

#[derive(Debug, Args)]
pub struct PathArgs {
    /// `<repo>` (repo dir), `<repo>/` or `<repo>/0` (main checkout), or `<repo>/<worktree>`
    pub target: Option<String>,
}

#[derive(Debug, Args)]
pub struct SlotArgs {
    /// Worktree name; defaults to the checkout containing the current directory
    pub name: Option<String>,
}

#[derive(Debug, Args)]
pub struct DispositionArgs {
    /// WIP-commit uncommitted work to a wip/ branch before removing
    #[arg(long, conflicts_with = "force")]
    pub wip: bool,
    /// Discard uncommitted work
    #[arg(long)]
    pub force: bool,
}

impl DispositionArgs {
    pub fn disposition(&self) -> Disposition {
        match (self.wip, self.force) {
            (true, _) => Disposition::Wip,
            (_, true) => Disposition::Force,
            _ => Disposition::None,
        }
    }
}

#[derive(Debug, Args)]
pub struct ConfirmArgs {
    /// Print the plan and its confirm token, then exit
    #[arg(long, conflicts_with_all = ["confirm", "yes"])]
    pub dry_run: bool,
    /// Execute only if the plan still hashes to this token
    #[arg(long, value_name = "TOKEN", conflicts_with = "yes")]
    pub confirm: Option<String>,
    /// Execute without confirmation
    #[arg(long)]
    pub yes: bool,
}

impl ConfirmArgs {
    pub fn mode(&self) -> ConfirmMode {
        if self.dry_run {
            ConfirmMode::DryRun
        } else if let Some(token) = &self.confirm {
            ConfirmMode::Token(token.clone())
        } else if self.yes {
            ConfirmMode::Yes
        } else {
            ConfirmMode::Unconfirmed
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum WorktreeCommand {
    /// Create a new branch and a worktree for it
    New {
        name: String,
        /// Full branch name, bypassing branch.format
        #[arg(long)]
        branch: Option<String>,
        /// Base ref for the new branch
        #[arg(long)]
        base: Option<String>,
        #[arg(long)]
        no_fetch: bool,
        #[arg(long)]
        no_hooks: bool,
    },
    /// Check out an existing local or remote branch into a worktree
    Checkout {
        branch: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        no_fetch: bool,
        #[arg(long)]
        no_hooks: bool,
    },
    /// Remove one worktree
    Rm {
        /// Worktree name or path; defaults to the worktree containing the current directory
        target: Option<String>,
        #[command(flatten)]
        disposition: DispositionArgs,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        no_hooks: bool,
    },
    /// Merge a worktree's branch into its base
    Merge {
        name: Option<String>,
        /// Create a merge commit
        #[arg(long, conflicts_with = "ff_only")]
        merge: bool,
        /// Fast-forward only
        #[arg(long)]
        ff_only: bool,
        /// Keep the worktree and branch after merging
        #[arg(long)]
        keep: bool,
        /// Branch to merge into
        #[arg(long)]
        into: Option<String>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        no_hooks: bool,
    },
    /// Remove merged worktrees
    Prune {
        #[command(flatten)]
        disposition: DispositionArgs,
        /// Skip worktrees younger than this (e.g. 10m, 2h, 1d)
        #[arg(long)]
        min_age: Option<String>,
        #[command(flatten)]
        confirm: ConfirmArgs,
        #[arg(long)]
        no_hooks: bool,
    },
    /// Lock a worktree so prune and rm skip it
    Lock {
        name: Option<String>,
        #[arg(long)]
        reason: Option<String>,
        /// Record a holder pid whose exit releases the lock
        #[arg(long)]
        pid: Option<u32>,
    },
    /// Unlock a worktree
    Unlock { name: Option<String> },
}

#[derive(Debug, Subcommand)]
pub enum RepoCommand {
    /// Write grove.repo.toml into an existing repo dir
    Init {
        path: Option<PathBuf>,
        /// Initialize every repo dir under the root
        #[arg(long)]
        all: bool,
    },
    /// Write grove.root.toml
    InitRoot {
        path: Option<PathBuf>,
        #[arg(long)]
        repos: Option<String>,
    },
    /// Clone a remote into a new repo dir under the root
    Clone {
        remote: String,
        name: Option<String>,
    },
    /// Create a new repo dir with an empty git repo
    Create { name: String },
    /// Rename a repo dir (and its main checkout)
    Rename {
        new_name: Option<String>,
        /// Use the basename of remote.origin.url
        #[arg(long, conflicts_with = "new_name")]
        match_remote: bool,
        /// Rename every repo whose dir doesn't match its remote
        #[arg(long, conflicts_with = "new_name")]
        all: bool,
        #[command(flatten)]
        confirm: ConfirmArgs,
        #[arg(long)]
        no_hooks: bool,
    },
    /// Delete a whole repo dir
    Remove {
        name: String,
        #[arg(long)]
        force: bool,
        #[command(flatten)]
        confirm: ConfirmArgs,
        #[arg(long)]
        no_hooks: bool,
    },
    /// Prune merged worktrees in every repo under the root
    Prune {
        #[command(flatten)]
        disposition: DispositionArgs,
        #[command(flatten)]
        confirm: ConfirmArgs,
        #[arg(long)]
        no_hooks: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum HookCommand {
    /// Claude Code WorktreeCreate hook
    WorktreeCreate,
    /// Claude Code WorktreeRemove hook
    WorktreeRemove,
    /// Deletes an empty dir once no process holds it (spawned by worktree-remove)
    #[command(hide = true)]
    CleanupDir { path: PathBuf },
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn wt_alias_and_global_flags_parse() {
        let cli = Cli::try_parse_from(["grove", "wt", "rm", "x", "--wip", "--json", "--repo", "r"])
            .unwrap();
        assert!(cli.global.json);
        assert_eq!(cli.global.repo.as_deref(), Some("r"));
        match cli.command {
            Command::Worktree(WorktreeCommand::Rm { disposition, .. }) => {
                assert_eq!(disposition.disposition(), Disposition::Wip)
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn wip_conflicts_with_force() {
        assert!(Cli::try_parse_from(["grove", "wt", "rm", "x", "--wip", "--force"]).is_err());
    }

    #[test]
    fn confirm_modes() {
        let parse = |args: &[&str]| {
            let mut v = vec!["grove", "wt", "prune"];
            v.extend_from_slice(args);
            match Cli::try_parse_from(v).unwrap().command {
                Command::Worktree(WorktreeCommand::Prune { confirm, .. }) => confirm.mode(),
                _ => unreachable!(),
            }
        };
        assert_eq!(parse(&[]), ConfirmMode::Unconfirmed);
        assert_eq!(parse(&["--dry-run"]), ConfirmMode::DryRun);
        assert_eq!(parse(&["--yes"]), ConfirmMode::Yes);
        assert_eq!(
            parse(&["--confirm", "abc"]),
            ConfirmMode::Token("abc".into())
        );
        assert!(Cli::try_parse_from(["grove", "wt", "prune", "--yes", "--dry-run"]).is_err());
    }
}
