//! grove: manage repos laid out as a repo dir holding a main checkout plus git worktrees.

pub mod base;
pub mod cli;
pub mod commands;
pub mod config;
pub mod create;
pub mod discover;
pub mod error;
pub mod git;
pub mod hooks;
pub mod lock;
pub mod merged;
pub mod naming;
pub mod paths;
pub mod pid;
pub mod plan;
pub mod remove;
pub mod slot;
pub mod trust;
pub mod ui;
pub mod wip;
pub mod worktree;

#[cfg(test)]
mod testutil;

use std::process::ExitCode;

use clap::Parser;

use crate::error::{GroveError, exit_code_for};

pub fn main() -> ExitCode {
    let cli = match cli::Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => {
            let _ = e.print();
            return ExitCode::from(if e.use_stderr() {
                error::EXIT_USAGE
            } else {
                error::EXIT_OK
            });
        }
    };
    ui::set_verbosity(if cli.global.quiet {
        -1
    } else {
        i8::try_from(cli.global.verbose).unwrap_or(i8::MAX)
    });
    match commands::run(&cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            if !matches!(
                err.downcast_ref::<GroveError>(),
                Some(GroveError::Silent(_))
            ) {
                ui::error(format!("{err:#}"));
            }
            ExitCode::from(exit_code_for(&err))
        }
    }
}
