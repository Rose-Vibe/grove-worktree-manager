use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;

use anyhow::Result;
use serde::Serialize;

use crate::cli::GlobalArgs;
use crate::config::{self, AutoTrust, Settings, Source};
use crate::discover::{Context, Root};
use crate::ui;

#[derive(Serialize)]
struct RepoInfo {
    name: String,
    dir: PathBuf,
    main: PathBuf,
    worktrees_dir: PathBuf,
    config: PathBuf,
}

#[derive(Serialize)]
struct RootInfo {
    config: PathBuf,
    repos_dir: PathBuf,
    trust_repos: AutoTrust,
}

impl RootInfo {
    fn new(root: &Root) -> RootInfo {
        RootInfo {
            config: root.config_path.clone(),
            repos_dir: root.repos_dir.clone(),
            trust_repos: root.file.trust_repos.unwrap_or_default(),
        }
    }
}

#[derive(Serialize)]
struct ConfigOutput {
    repo: Option<RepoInfo>,
    root: Option<RootInfo>,
    settings: Settings,
    sources: BTreeMap<String, Source>,
    warnings: Vec<String>,
}

pub fn run(ctx: &Context, global: &GlobalArgs) -> Result<()> {
    let out = if let Some(repo) = &ctx.repo {
        let mut warnings = repo.warnings.clone();
        warnings.extend(repo.selection_note());
        ConfigOutput {
            repo: Some(RepoInfo {
                name: repo.name.clone(),
                dir: repo.dir.clone(),
                main: repo.main.clone(),
                worktrees_dir: repo.worktrees_dir.clone(),
                config: repo.config_path.clone(),
            }),
            root: repo.root.as_ref().map(RootInfo::new),
            settings: repo.resolved.settings.clone(),
            sources: repo.resolved.sources.clone(),
            warnings,
        }
    } else {
        let root = ctx
            .root
            .as_ref()
            .ok_or_else(|| ctx.require_repo().unwrap_err())?;
        let resolved = config::resolve(None, Some(&root.file))?;
        ConfigOutput {
            repo: None,
            root: Some(RootInfo::new(root)),
            settings: resolved.settings,
            sources: resolved.sources,
            warnings: Vec::new(),
        }
    };

    if global.json {
        return ui::print_json(&out);
    }

    let mut err = anstream::stderr().lock();
    let (bold, dim, warn) = (ui::BOLD, ui::DIM, ui::WARN);
    if let Some(repo) = &out.repo {
        writeln!(
            err,
            "{bold}repo{bold:#}  {} ({})",
            repo.name,
            repo.dir.display()
        )?;
        writeln!(err, "  main       {}", repo.main.display())?;
        writeln!(err, "  worktrees  {}", repo.worktrees_dir.display())?;
        writeln!(err, "  config     {}", repo.config.display())?;
    }
    match &out.root {
        Some(root) => {
            writeln!(err, "{bold}root{bold:#}  {}", root.repos_dir.display())?;
            writeln!(err, "  config     {}", root.config.display())?;
            let trust = serde_json::to_value(root.trust_repos)?;
            writeln!(err, "  trust-repos {trust}")?;
        }
        None => writeln!(err, "{bold}root{bold:#}  (none)")?,
    }
    for w in &out.warnings {
        writeln!(err, "{warn}warning:{warn:#} {w}")?;
    }
    writeln!(err)?;
    let flat = config::flatten(&out.settings);
    let width = flat.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
    for (key, value) in flat {
        let source = out.sources.get(&key).copied().unwrap_or(Source::Default);
        let value = match (&key[..], &value) {
            ("repo.main", serde_json::Value::Null) => "(repo dir name)".to_string(),
            ("branch.base", serde_json::Value::Null) => "(default branch)".to_string(),
            ("hooks.shell", serde_json::Value::Null) => "(platform default)".to_string(),
            _ => value.to_string(),
        };
        writeln!(err, "{key:width$} = {value}  {dim}# {source}{dim:#}")?;
    }
    Ok(())
}
