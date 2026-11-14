use std::io::Write;
use std::path::PathBuf;

use anyhow::Result;
use serde::Serialize;

use crate::cli::{GlobalArgs, LsArgs};
use crate::discover::{Context, Repo, Selection};
use crate::merged::Depth;
use crate::ui;
use crate::worktree::{LoadOptions, RepoState, Worktree};

#[derive(Serialize)]
struct LsRepo {
    name: String,
    dir: PathBuf,
    main: Option<PathBuf>,
    worktrees: Vec<Worktree>,
    warnings: Vec<String>,
    /// Set when the repo couldn't be read; the rest of the listing still succeeds.
    error: Option<String>,
}

#[derive(Serialize)]
struct LsOutput {
    root: Option<PathBuf>,
    repos: Vec<LsRepo>,
}

pub fn run(ctx: &Context, global: &GlobalArgs, args: &LsArgs) -> Result<()> {
    let opts = LoadOptions {
        status: true,
        merged: Some(if args.merged_full {
            Depth::Full
        } else {
            Depth::Cheap
        }),
        stale_pids: Vec::new(),
    };

    let single = global.repo.is_some() || (ctx.repo.is_some() && !ctx.explicit_root);
    let mut repos = Vec::new();
    let root_dir;
    if single || ctx.root.is_none() {
        let repo = ctx.require_repo()?;
        root_dir = repo.root.as_ref().map(|r| r.repos_dir.clone());
        let state = RepoState::load(repo, &opts)?;
        repos.push(entry(repo, Ok(state)));
    } else {
        let root = ctx.require_root()?;
        root_dir = Some(root.repos_dir.clone());
        for dir in root.repo_dirs()? {
            match Repo::load(&dir, Some(root.clone()), Selection::Root) {
                Ok(repo) => {
                    let state = RepoState::load(&repo, &opts);
                    repos.push(entry(&repo, state));
                }
                Err(e) => repos.push(LsRepo {
                    name: dir
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    dir,
                    main: None,
                    worktrees: Vec::new(),
                    warnings: Vec::new(),
                    error: Some(format!("{e:#}")),
                }),
            }
        }
    }

    let out = LsOutput {
        root: root_dir,
        repos,
    };
    if global.json {
        return ui::print_json(&out);
    }
    print_human(&out, !single)
}

fn entry(repo: &Repo, state: Result<RepoState>) -> LsRepo {
    let (worktrees, error) = match state {
        Ok(s) => (s.worktrees, None),
        Err(e) => (Vec::new(), Some(format!("{e:#}"))),
    };
    LsRepo {
        name: repo.name.clone(),
        dir: repo.dir.clone(),
        main: Some(repo.main.clone()),
        worktrees,
        warnings: repo.warnings.clone(),
        error,
    }
}

fn branch_label(wt: &Worktree) -> String {
    match (&wt.branch, wt.detached) {
        (Some(b), false) => b.clone(),
        (Some(b), true) => format!("({b})"),
        (None, _) => match &wt.head {
            Some(h) => format!("(detached {})", &h[..h.len().min(7)]),
            None => "(detached)".into(),
        },
    }
}

fn print_human(out: &LsOutput, multi: bool) -> Result<()> {
    if multi && out.repos.is_empty() {
        if let Some(root) = &out.root {
            ui::info(format!("no repos under {}", root.display()));
        }
        return Ok(());
    }
    let rows: Vec<Vec<(String, String, String, String)>> = out
        .repos
        .iter()
        .map(|r| {
            r.worktrees
                .iter()
                .map(|w| {
                    (
                        w.slot.map_or_else(|| "-".to_string(), |s| s.to_string()),
                        w.name.clone(),
                        branch_label(w),
                        w.flags().join(" "),
                    )
                })
                .collect()
        })
        .collect();
    let all = rows.iter().flatten();
    let w0 = all.clone().map(|r| r.0.len()).max().unwrap_or(1);
    let w1 = all.clone().map(|r| r.1.chars().count()).max().unwrap_or(1);
    let w2 = all.map(|r| r.2.chars().count()).max().unwrap_or(1);

    let mut stdout = anstream::stdout().lock();
    let bold = ui::BOLD;
    for (i, (repo, rows)) in out.repos.iter().zip(&rows).enumerate() {
        for w in &repo.warnings {
            ui::warn(w);
        }
        if multi {
            if i > 0 {
                writeln!(stdout)?;
            }
            writeln!(
                stdout,
                "{bold}{}{bold:#}  {}",
                repo.name,
                repo.dir.display()
            )?;
        }
        if let Some(e) = &repo.error {
            ui::error(format!("{}: {e}", repo.name));
            continue;
        }
        let indent = if multi { "  " } else { "" };
        for (slot, name, branch, flags) in rows {
            let line = format!("{indent}{slot:>w0$}  {name:w1$}  {branch:w2$}  {flags}");
            writeln!(stdout, "{}", line.trim_end())?;
        }
    }
    Ok(())
}
