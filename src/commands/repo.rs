//! `repo init`, `init-root`, `clone`, `create`, `rename` and `remove`.

use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow, bail};
use serde::Serialize;

use crate::cli::{ConfirmArgs, GlobalArgs};
use crate::config::{self, AutoTrust, REPO_FILE, ROOT_FILE};
use crate::discover::{self, Context, Repo, Root, Selection};
use crate::error::GroveError;
use crate::git::{self, Git};
use crate::hooks::{self, HookEvent, HookFailure, HookRunner};
use crate::lock::LockKind;
use crate::plan::{self, Disposition, Gate, Plan, PlanAction};
use crate::remove::LockReport;
use crate::worktree::{self, LoadOptions, RepoState};
use crate::{naming, paths, trust, ui};

const REPO_FILE_TEXT: &str = "# grove repo config; `grove config` shows the resolved settings.\n";

fn write_repo_file(repo_dir: &Path) -> Result<()> {
    let path = repo_dir.join(REPO_FILE);
    fs_err::write(&path, REPO_FILE_TEXT)?;
    if discover::repo_auto_trust(repo_dir) == AutoTrust::Never {
        trust::approve_own(&path, REPO_FILE_TEXT)?;
    }
    Ok(())
}

fn dir_name(dir: &Path) -> Result<String> {
    dir.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .with_context(|| format!("{} has no dir name", dir.display()))
}

fn validate_repo_name(name: &str) -> Result<()> {
    naming::validate_name(name)
        .map_err(|e| anyhow!("{}", e.to_string().replace("worktree", "repo")))
}

/// Errors if `parent` already has an entry named `name` (case-insensitively, as on NTFS).
fn ensure_free(parent: &Path, name: &str) -> Result<()> {
    let target = parent.join(name);
    if target.exists() {
        bail!("{} already exists", target.display());
    }
    if parent.is_dir() {
        for entry in fs_err::read_dir(parent)? {
            let entry = entry?;
            if paths::name_eq(&entry.file_name().to_string_lossy(), name) {
                bail!("{} already exists", entry.path().display());
            }
        }
    }
    Ok(())
}

/// The last path segment of a remote URL (`https://h/x/repo.git`, `git@h:x/repo`, `C:\r\repo.git`)
/// without `.git`.
pub fn name_from_url(url: &str) -> Option<String> {
    let trimmed = url.trim().trim_end_matches(['/', '\\']);
    let last = trimmed.rsplit(['/', '\\', ':']).next()?;
    let name = last.strip_suffix(".git").unwrap_or(last);
    (!name.is_empty()).then(|| name.to_string())
}

/// Where repo-level hooks run: the root's repos dir, else the repo dir's parent.
fn outer_dir(repo: &Repo) -> PathBuf {
    match &repo.root {
        Some(r) => r.repos_dir.clone(),
        None => repo
            .dir
            .parent()
            .map_or_else(|| repo.dir.clone(), Path::to_path_buf),
    }
}

fn in_use_error(e: io::Error, from: &Path, to: &Path) -> anyhow::Error {
    if paths::is_in_use(&e) {
        // Windows reports both a held dir and a permissions problem as error 5.
        let what = if e.raw_os_error() == Some(5) {
            "is in use or access is denied"
        } else {
            "is in use"
        };
        anyhow!(
            "{} {what} (a terminal, editor or process may have it or a file inside it open, or as its cwd); close it and retry ({e})",
            from.display()
        )
    } else {
        anyhow!(e).context(format!("renaming {} to {}", from.display(), to.display()))
    }
}

// ---------------------------------------------------------------------------------------------
// init / init-root

#[derive(Serialize)]
struct InitOutput {
    initialized: Vec<PathBuf>,
    already: Vec<PathBuf>,
}

/// The repo dir `dir` names: itself if it holds `<name>\<name>\.git` (or already has the config),
/// or its parent when `dir` is the main checkout.
fn repo_dir_for_init(dir: &Path) -> Result<PathBuf> {
    if dir.join(REPO_FILE).is_file() {
        return Ok(dir.to_path_buf());
    }
    let name = dir_name(dir)?;
    if dir.join(&name).join(".git").exists() {
        return Ok(dir.to_path_buf());
    }
    if dir.join(".git").exists()
        && let Some(parent) = dir.parent()
        && parent
            .file_name()
            .is_some_and(|n| paths::name_eq(&n.to_string_lossy(), &name))
    {
        return Ok(parent.to_path_buf());
    }
    bail!(
        "{} is not a repo dir: its main checkout should be at {}. If it has another name, write {REPO_FILE} with `[repo] main = \"<dir>\"` yourself",
        dir.display(),
        dir.join(&name).display()
    )
}

pub fn init(ctx: &Context, global: &GlobalArgs, path: Option<&Path>, all: bool) -> Result<()> {
    let mut out = InitOutput {
        initialized: Vec::new(),
        already: Vec::new(),
    };
    if all {
        let root = match path {
            Some(p) => {
                let p = paths::absolutize(p, &ctx.cwd);
                discover::find_root(&p)?
                    .with_context(|| format!("no {ROOT_FILE} found at or above {}", p.display()))?
            }
            None => ctx.require_root()?.clone(),
        };
        let mut dirs = Vec::new();
        for entry in fs_err::read_dir(&root.repos_dir)? {
            let entry = entry?;
            let dir = entry.path();
            if entry.file_type()?.is_dir() && dir.join(dir_name(&dir)?).join(".git").exists() {
                dirs.push(dir);
            }
        }
        dirs.sort();
        for dir in dirs {
            if dir.join(REPO_FILE).is_file() {
                out.already.push(dir);
            } else {
                write_repo_file(&dir)?;
                out.initialized.push(dir);
            }
        }
    } else {
        let dir = paths::absolutize(path.unwrap_or(Path::new(".")), &ctx.cwd);
        let dir = repo_dir_for_init(&dir)?;
        if dir.join(REPO_FILE).is_file() {
            out.already.push(dir);
        } else {
            write_repo_file(&dir)?;
            out.initialized.push(dir);
        }
    }
    if global.json {
        return ui::print_json(&out);
    }
    for d in &out.initialized {
        ui::info(format!("initialized {}", d.display()));
    }
    for d in &out.already {
        ui::info(format!("{} already has {REPO_FILE}", d.display()));
    }
    if out.initialized.is_empty() && out.already.is_empty() {
        ui::info("no repo dirs found");
    }
    Ok(())
}

pub fn init_root(
    ctx: &Context,
    global: &GlobalArgs,
    path: Option<&Path>,
    repos: Option<&str>,
) -> Result<()> {
    let dir = paths::absolutize(path.unwrap_or(Path::new(".")), &ctx.cwd);
    if !dir.is_dir() {
        bail!("{} is not a directory", dir.display());
    }
    let file = dir.join(ROOT_FILE);
    let created = !file.is_file();
    if created {
        let mut text = String::from("# grove root config; repo files override these settings.\n");
        if let Some(r) = repos {
            config::validate_relative_dir(r, true).context("--repos")?;
            text.push_str(&format!("repos = {}\n", toml::Value::String(r.into())));
        }
        fs_err::write(&file, text)?;
    }
    let root = Root::load(&dir)?;
    if created {
        fs_err::create_dir_all(&root.repos_dir)?;
    } else if let Some(r) = repos
        && !paths::eq(&root.repos_dir, &paths::absolutize(Path::new(r), &dir))
    {
        ui::warn(format!(
            "{} already exists with repos dir {}; left unchanged",
            file.display(),
            root.repos_dir.display()
        ));
    }
    if global.json {
        return ui::print_json(&serde_json::json!({
            "path": file,
            "repos_dir": root.repos_dir,
            "created": created,
        }));
    }
    if created {
        ui::info(format!(
            "wrote {} (repos dir {})",
            file.display(),
            root.repos_dir.display()
        ));
    } else {
        ui::info(format!("{} already exists", file.display()));
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// clone / create

fn report_new_repo(global: &GlobalArgs, repo_dir: &Path, main: &Path, what: &str) -> Result<()> {
    if global.json {
        return ui::print_json(&serde_json::json!({ "repo_dir": repo_dir, "main": main }));
    }
    ui::info(format!("{what} {}", repo_dir.display()));
    println!("{}", main.display());
    Ok(())
}

pub fn clone(ctx: &Context, global: &GlobalArgs, remote: &str, name: Option<&str>) -> Result<()> {
    let root = ctx.require_root()?;
    let name = match name {
        Some(n) => n.to_string(),
        None => name_from_url(remote)
            .with_context(|| format!("can't derive a repo name from `{remote}`; pass one"))?,
    };
    validate_repo_name(&name)?;
    ensure_free(&root.repos_dir, &name)?;
    let repo_dir = root.repos_dir.join(&name);
    // A relative local path must resolve against the user's cwd, not the new repo dir.
    let local = paths::absolutize(Path::new(remote), &ctx.cwd);
    let source = if local.exists() {
        paths::to_git_string(&local)
    } else {
        remote.to_string()
    };
    fs_err::create_dir_all(&repo_dir)?;
    if let Err(e) = Git::new(&repo_dir).forward(["clone", "--", &source, &name]) {
        let _ = std::fs::remove_dir(&repo_dir);
        return Err(e);
    }
    write_repo_file(&repo_dir)?;
    let main = repo_dir.join(&name);
    // Settle a config the clone brought along now, rather than on the first `wt` command there.
    if main.join(REPO_FILE).is_file() {
        discover::find_repo_dir(&main)?;
    }
    report_new_repo(global, &repo_dir, &main, "cloned into")
}

pub fn create(ctx: &Context, global: &GlobalArgs, name: &str) -> Result<()> {
    let root = ctx.require_root()?;
    validate_repo_name(name)?;
    ensure_free(&root.repos_dir, name)?;
    fs_err::create_dir_all(&root.repos_dir)?;
    let branch = Git::new(&root.repos_dir)
        .config_get("init.defaultBranch")?
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| "main".into());
    let repo_dir = root.repos_dir.join(name);
    let main = repo_dir.join(name);
    fs_err::create_dir_all(&main)?;
    Git::new(&main).run(["init", "-q", "-b", &branch])?;
    write_repo_file(&repo_dir)?;
    report_new_repo(global, &repo_dir, &main, "created")
}

// ---------------------------------------------------------------------------------------------
// rename

pub struct RenameRequest<'a> {
    pub new_name: Option<&'a str>,
    pub all: bool,
    pub confirm: &'a ConfirmArgs,
    pub no_hooks: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Renamed {
    pub old_name: String,
    pub new_name: String,
    pub old_dir: PathBuf,
    pub new_dir: PathBuf,
    pub main: PathBuf,
    pub main_renamed: bool,
    pub relative_paths: bool,
    /// Worktree paths passed to `git worktree repair`.
    pub repaired: Vec<PathBuf>,
    /// Worktrees still broken after the repair.
    pub unrepaired: Vec<PathBuf>,
    #[serde(skip)]
    pub hook_failures: Vec<HookFailure>,
}

/// The name `remote.<remote>.url` implies.
fn remote_name(repo: &Repo) -> Result<String> {
    let remote = &repo.settings().branch.remote;
    let url = repo
        .git()
        .config_get(&format!("remote.{remote}.url"))?
        .filter(|u| !u.trim().is_empty())
        .with_context(|| {
            format!(
                "repo {} has no remote `{remote}` to take a name from; pass a new name",
                repo.name
            )
        })?;
    let name = name_from_url(&url)
        .with_context(|| format!("can't derive a repo name from remote url `{url}`"))?;
    validate_repo_name(&name).with_context(|| format!("from remote url `{url}`"))?;
    Ok(name)
}

fn check_rename(repo: &Repo, new: &str) -> Result<PathBuf> {
    validate_repo_name(new)?;
    if repo.name == new {
        bail!("repo {} is already named `{new}`", repo.dir.display());
    }
    repo.ensure_main_exists()?;
    let parent = repo
        .dir
        .parent()
        .with_context(|| format!("{} has no parent dir", repo.dir.display()))?;
    // A case-only rename targets the same dir on case-insensitive file systems.
    if !paths::name_eq(&repo.name, new) {
        ensure_free(parent, new)?;
        if renames_main(repo)? {
            ensure_free(&repo.dir, new)?;
        }
    }
    Ok(parent.join(new))
}

/// Whether a rename also renames the main checkout dir (it carries the repo's name and isn't
/// set in config).
fn renames_main(repo: &Repo) -> Result<bool> {
    Ok(repo.settings().repo.main.is_none() && paths::name_eq(&dir_name(&repo.main)?, &repo.name))
}

fn relative_mode(git: &Git) -> Result<bool> {
    let out = git.output([
        "config",
        "--type=bool",
        "--get",
        "extensions.relativeWorktrees",
    ])?;
    Ok(out.success() && out.stdout_text() == "true")
}

/// Where `p` lands after renaming `old_dir` to `new_dir` (and, if `main_from` is set, the main
/// checkout from `main_from` to `main_to` inside it).
fn moved_path(
    p: &Path,
    old_dir: &Path,
    new_dir: &Path,
    main_from: Option<(&Path, &Path)>,
) -> PathBuf {
    if let Some((from, to)) = main_from
        && let Some(rest) = paths::strip_prefix(p, from)
    {
        return paths::strip_prefix(to, old_dir)
            .map_or_else(|| to.join(&rest), |r| new_dir.join(r).join(&rest));
    }
    match paths::strip_prefix(p, old_dir) {
        Some(rest) => new_dir.join(rest),
        None => p.to_path_buf(),
    }
}

/// Renames `repo` to `new`: before hooks, the main checkout dir (when it carries the repo's
/// name), the repo dir (rolling the first rename back if this fails), `git worktree repair`, then
/// after hooks. Changes the process cwd to the repo dir's parent.
fn do_rename(repo: &Repo, new: &str, no_hooks: bool) -> Result<Renamed> {
    let new_dir = check_rename(repo, new)?;
    let old_dir = repo.dir.clone();
    let parent = old_dir.parent().unwrap_or(&old_dir).to_path_buf();
    let git = repo.git();
    let relative = relative_mode(&git)?;
    if relative {
        git::ensure_version(
            git::MIN_VERSION_RELATIVE,
            "for repos with extensions.relativeWorktrees",
        )?;
    }
    let linked: Vec<PathBuf> = worktree::list_raw(&git)?
        .into_iter()
        .skip(1)
        .filter(|w| !w.bare)
        .map(|w| w.path)
        .collect();
    let main_name = dir_name(&repo.main)?;
    let rename_main = renames_main(repo)?;
    let main_from = old_dir.join(&main_name);
    let main_mid = old_dir.join(new);
    let new_main = if rename_main {
        new_dir.join(new)
    } else {
        new_dir.join(&main_name)
    };

    let settings = repo.settings();
    let runner = HookRunner::new(&settings.hooks, no_hooks);
    let mut env = repo.hook_env();
    env.old_name = Some(repo.name.clone());
    env.new_name = Some(new.to_string());
    env.old_repo_dir = Some(old_dir.clone());
    env.new_repo_dir = Some(new_dir.clone());
    runner.run_before(HookEvent::BeforeRepoRename, &outer_dir(repo), &env)?;

    std::env::set_current_dir(&parent)
        .with_context(|| format!("changing directory to {}", parent.display()))?;
    if rename_main {
        paths::rename_retry(&main_from, &main_mid)
            .map_err(|e| in_use_error(e, &main_from, &main_mid))?;
    }
    if let Err(e) = paths::rename_retry(&old_dir, &new_dir) {
        let err = in_use_error(e, &old_dir, &new_dir);
        if rename_main && let Err(back) = paths::rename_retry(&main_mid, &main_from) {
            return Err(err.context(format!(
                "rolling back the main checkout rename also failed ({back}); rename {} back to {} by hand",
                main_mid.display(),
                main_from.display()
            )));
        }
        return Err(err);
    }

    let main_move = rename_main.then_some((main_from.as_path(), main_mid.as_path()));
    let moved: Vec<PathBuf> = linked
        .iter()
        .map(|p| moved_path(p, &old_dir, &new_dir, main_move))
        .filter(|p| p.is_dir())
        .collect();
    let new_git = Git::new(&new_main);
    let mut unrepaired = Vec::new();
    if !moved.is_empty() {
        // Absolute links all point at the old paths. Relative links survive moving the repo dir
        // as a whole, but not a renamed main checkout or worktrees outside the repo dir, so
        // relative repos are repaired too, keeping their mode.
        let mut args = vec!["worktree".to_string(), "repair".into()];
        if relative {
            args.push("--relative-paths".into());
        }
        args.extend(moved.iter().map(|p| paths::to_git_string(p)));
        let out = new_git.output(&args)?;
        ui::debug(String::from_utf8_lossy(&out.stderr));
        for w in worktree::list_raw(&new_git)?.iter().skip(1) {
            if w.prunable.is_some() && moved.iter().any(|m| paths::eq(m, &w.path)) {
                ui::warn(format!(
                    "{} is still broken after `git worktree repair`; run `git -C \"{}\" worktree repair \"{}\"`",
                    w.path.display(),
                    new_main.display(),
                    w.path.display()
                ));
                unrepaired.push(w.path.clone());
            }
        }
    }

    env.repo = new.to_string();
    env.repo_dir = new_dir.clone();
    env.main = new_main.clone();
    let hook_failures = runner.run_after(HookEvent::AfterRepoRename, &new_dir, &env);
    Ok(Renamed {
        old_name: repo.name.clone(),
        new_name: new.to_string(),
        old_dir,
        new_dir,
        main: new_main,
        main_renamed: rename_main,
        relative_paths: relative,
        repaired: moved,
        unrepaired,
        hook_failures,
    })
}

fn report_renamed(r: &Renamed) {
    ui::info(format!(
        "renamed {} to {} ({})",
        r.old_name,
        r.new_name,
        r.new_dir.display()
    ));
    if r.main_renamed {
        ui::info(format!("main checkout is now {}", r.main.display()));
    }
    if !r.repaired.is_empty() {
        ui::info(format!("repaired {} worktree link(s)", r.repaired.len()));
    }
}

pub fn rename(ctx: &Context, global: &GlobalArgs, req: &RenameRequest) -> Result<()> {
    if req.all {
        return rename_all(ctx, global, req.confirm, req.no_hooks);
    }
    let repo = ctx.require_repo()?;
    if let Some(note) = repo.selection_note() {
        ui::info(note);
    }
    let new = match req.new_name {
        Some(n) => n.to_string(),
        None => remote_name(repo)?,
    };
    if req.confirm.dry_run {
        let new_dir = check_rename(repo, &new)?;
        if global.json {
            return ui::print_json(&serde_json::json!({
                "old_dir": repo.dir,
                "new_dir": new_dir,
                "dry_run": true,
            }));
        }
        ui::info(format!(
            "would rename {} to {}",
            repo.dir.display(),
            new_dir.display()
        ));
        return Ok(());
    }
    let r = do_rename(repo, &new, req.no_hooks)?;
    if global.json {
        ui::print_json(&r)?;
    } else {
        report_renamed(&r);
        println!("{}", r.new_dir.display());
    }
    let unrepaired = !r.unrepaired.is_empty();
    hooks::check_failures(r.hook_failures)?;
    if unrepaired {
        return Err(GroveError::Silent(crate::error::EXIT_ERROR).into());
    }
    Ok(())
}

#[derive(Debug, Serialize)]
struct RenameTarget {
    repo: String,
    dir: PathBuf,
    new_name: String,
    #[serde(skip)]
    action: PlanAction,
}

#[derive(Debug, Serialize)]
struct Problem {
    repo: PathBuf,
    error: String,
}

#[derive(Serialize)]
struct RenameAllOutput {
    token: String,
    executed: bool,
    targets: Vec<RenameTarget>,
    renamed: Vec<Renamed>,
    skipped: Vec<Problem>,
    errors: Vec<Problem>,
}

/// Repos under the root whose dir name differs from their remote's name. Repos without a
/// usable remote are reported in `skipped`.
fn rename_targets(root: &Root, skipped: &mut Vec<Problem>) -> Result<Vec<(Repo, RenameTarget)>> {
    let mut out = Vec::new();
    for dir in root.repo_dirs()? {
        let result = (|| -> Result<Option<(Repo, RenameTarget)>> {
            let repo = Repo::load(&dir, Some(root.clone()), Selection::Root)?;
            let new = remote_name(&repo)?;
            if new == repo.name {
                return Ok(None);
            }
            check_rename(&repo, &new)?;
            let action = PlanAction {
                target: repo.dir.to_string_lossy().into_owned(),
                head: None,
                status: None,
                action: "rename".into(),
                disposition: Disposition::None,
                reasons: vec![format!("rename to {new}")],
            };
            Ok(Some((
                repo.clone(),
                RenameTarget {
                    repo: repo.name.clone(),
                    dir: repo.dir.clone(),
                    new_name: new,
                    action,
                },
            )))
        })();
        match result {
            Ok(Some(t)) => out.push(t),
            Ok(None) => {}
            Err(e) => skipped.push(Problem {
                repo: dir,
                error: format!("{e:#}"),
            }),
        }
    }
    Ok(out)
}

fn rename_all(
    ctx: &Context,
    global: &GlobalArgs,
    confirm: &ConfirmArgs,
    no_hooks: bool,
) -> Result<()> {
    let root = ctx.require_root()?;
    let mut skipped = Vec::new();
    let targets = rename_targets(root, &mut skipped)?;
    let plan = Plan::new(targets.iter().map(|(_, t)| t.action.clone()).collect());
    let token = plan.token();
    if !global.json {
        for s in &skipped {
            ui::info(format!("skip {}: {}", s.repo.display(), s.error));
        }
        if targets.is_empty() {
            ui::info("every repo dir already matches its remote");
        } else {
            ui::info(format!("rename plan (token {token}):"));
            for (_, t) in &targets {
                ui::info(format!("  {} -> {}", t.repo, t.new_name));
            }
        }
    }
    let (repos, targets): (Vec<Repo>, Vec<RenameTarget>) = targets.into_iter().unzip();
    let mut out = RenameAllOutput {
        token: token.clone(),
        executed: false,
        targets,
        renamed: Vec::new(),
        skipped,
        errors: Vec::new(),
    };
    if plan.is_empty() {
        return if global.json {
            ui::print_json(&out)
        } else {
            Ok(())
        };
    }
    match plan::gate(&confirm.mode(), &token) {
        Err(e) => {
            if global.json {
                ui::print_json(&out)?;
            }
            return Err(e.into());
        }
        Ok(Gate::DryRun) => {
            if global.json {
                return ui::print_json(&out);
            }
            ui::info(plan::proceed_hint(&token));
            return Ok(());
        }
        Ok(Gate::Execute) => {}
    }

    out.executed = true;
    let mut hook_failures = Vec::new();
    for (repo, t) in repos.iter().zip(&out.targets) {
        let now = Repo::load(&repo.dir, Some(root.clone()), Selection::Root)
            .and_then(|r| remote_name(&r).map(|n| (r, n)));
        let result = match now {
            Ok((r, n)) if n == t.new_name => do_rename(&r, &n, no_hooks),
            Ok((_, n)) => Err(anyhow!("its remote now implies `{n}`; skipped")),
            Err(e) => Err(e),
        };
        match result {
            Ok(r) => {
                if !global.json {
                    report_renamed(&r);
                }
                hook_failures.extend(r.hook_failures.iter().cloned());
                out.renamed.push(r);
            }
            Err(e) => {
                ui::error(format!("{}: {e:#}", t.dir.display()));
                out.errors.push(Problem {
                    repo: t.dir.clone(),
                    error: format!("{e:#}"),
                });
            }
        }
    }
    if global.json {
        ui::print_json(&out)?;
    }
    let failed = !out.errors.is_empty() || out.renamed.iter().any(|r| !r.unrepaired.is_empty());
    hooks::check_failures(hook_failures)?;
    if failed {
        return Err(GroveError::Silent(crate::error::EXIT_ERROR).into());
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// remove

#[derive(Debug, Clone, Serialize)]
struct RemovePlan {
    repo: String,
    dir: PathBuf,
    /// `remove` or `block`.
    verdict: String,
    /// Reasons `--force` overrides.
    blocks: Vec<String>,
    /// Lock reasons; `--force` never overrides these.
    lock_blocks: Vec<String>,
    notes: Vec<String>,
    /// Repo-dir content that isn't a checkout or `grove.repo.toml`.
    extra: Vec<PathBuf>,
    locks: Vec<LockReport>,
    /// Informational: ignored files are deleted with the repo.
    ignored: Vec<IgnoredCount>,
    #[serde(skip)]
    action: PlanAction,
}

#[derive(Debug, Clone, Serialize)]
struct IgnoredCount {
    checkout: PathBuf,
    count: usize,
}

/// Collects entries under `dir` that are neither in `allowed` nor an ancestor of something in it.
fn find_extra(dir: &Path, allowed: &[PathBuf], out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs_err::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        if allowed.iter().any(|a| paths::eq(a, &p)) {
            continue;
        }
        let real_dir = entry.file_type()?.is_dir();
        if real_dir && allowed.iter().any(|a| paths::starts_with(a, &p)) {
            find_extra(&p, allowed, out)?;
        } else {
            out.push(p);
        }
    }
    Ok(())
}

fn assess_removal(repo: &Repo, force: bool) -> Result<RemovePlan> {
    let git = repo.git();
    let state = RepoState::load(
        repo,
        &LoadOptions {
            status: true,
            ..Default::default()
        },
    )?;
    let mut blocks = Vec::new();
    let mut lock_blocks = Vec::new();
    let mut notes = Vec::new();
    let mut locks = Vec::new();
    let mut ignored = Vec::new();
    let mut fingerprint = String::new();
    let registered: Vec<PathBuf> = state.worktrees.iter().map(|w| w.path.clone()).collect();

    for wt in &state.worktrees {
        let p = wt.path.display();
        fingerprint.push_str(&format!(
            "{}\t{}\t{}\n",
            wt.path.display(),
            wt.head.as_deref().unwrap_or("-"),
            wt.status_fingerprint().unwrap_or("-")
        ));
        if let Some(l) = &wt.lock {
            match l.kind {
                LockKind::Live => lock_blocks.push(format!(
                    "{p} is locked by running pid {}",
                    l.pid.unwrap_or_default()
                )),
                LockKind::NoPid => lock_blocks.push(format!(
                    "{p} is locked (no pid in grove's `grove pid <N>:` form)"
                )),
                LockKind::Stale => notes.push(format!(
                    "{p} has a stale lock (pid {} is not running)",
                    l.pid.unwrap_or_default()
                )),
            }
            if l.kind != LockKind::Stale {
                locks.push(LockReport::new(repo, wt, l));
            }
        }
        if wt.foreign && !paths::starts_with(&wt.path, &repo.dir) {
            blocks.push(format!(
                "{p} is a worktree outside the repo dir; it would be left without its repository"
            ));
        }
        if !wt.exists() {
            notes.push(format!("{p} is missing"));
            continue;
        }
        if let Some(err) = wt.status_error.as_ref().or(wt.prunable.as_ref()) {
            blocks.push(format!("{p} is broken ({err})"));
        }
        if let Some(op) = wt.in_progress {
            blocks.push(format!("{p} has a {} in progress", op.as_str()));
        }
        if let Some(s) = &wt.status
            && s.dirty > 0
        {
            blocks.push(format!(
                "{p} has {} uncommitted change(s){}",
                s.dirty,
                s.hidden_note()
            ));
        }
        for n in &wt.nested {
            notes.push(format!(
                "{p} contains registered worktree {}; both are removed",
                n.display()
            ));
        }
        if wt.status.is_some() {
            let subs = worktree::initialized_submodules(&wt.path, wt.git_dir.as_deref())?;
            if !subs.is_empty() {
                blocks.push(format!(
                    "{p} has initialized submodule(s) {}, whose commits and changes grove doesn't check",
                    subs.join(", ")
                ));
            }
            let mut skip = registered.clone();
            skip.extend(worktree::submodule_paths(&wt.path)?);
            match worktree::nested_repos(&wt.path, &skip) {
                Ok(found) => {
                    for r in found {
                        let rel = paths::strip_prefix(&r, &wt.path).unwrap_or(r);
                        blocks.push(format!(
                            "{p} contains a nested git repo at {} that isn't a submodule; its history and files would be lost",
                            rel.display()
                        ));
                    }
                }
                Err(e) => blocks.push(format!(
                    "{p} couldn't be searched for nested git repos ({e:#})"
                )),
            }
            ignored.push(IgnoredCount {
                checkout: wt.path.clone(),
                count: count_ignored(&wt.path)?,
            });
        }
    }

    if git.text(["remote"])?.trim().is_empty() {
        blocks.push("no remote: every commit exists only in this repo".into());
    } else {
        let count: usize = git
            .text(["rev-list", "--count", "--all", "--not", "--remotes"])?
            .trim()
            .parse()
            .unwrap_or(0);
        if count > 0 {
            let sample = git.text([
                "log",
                "--all",
                "--not",
                "--remotes",
                "--format=%h %s (%D)",
                "-5",
            ])?;
            blocks.push(format!(
                "{count} commit(s) not on any remote (branches, detached HEADs, stashes or WIP), e.g.:\n    {}",
                sample.lines().collect::<Vec<_>>().join("\n    ")
            ));
        }
    }

    let mut allowed = vec![repo.config_path.clone(), repo.main.clone()];
    allowed.extend(state.worktrees.iter().map(|w| w.path.clone()));
    let mut extra = Vec::new();
    find_extra(&repo.dir, &allowed, &mut extra)?;
    extra.sort();
    if !extra.is_empty() {
        blocks.push(format!(
            "{} item(s) in the repo dir aren't checkouts (listed under `extra`)",
            extra.len()
        ));
    }

    let blocked = !lock_blocks.is_empty() || (!force && !blocks.is_empty());
    let verdict = if blocked { "block" } else { "remove" };
    let mut reasons: Vec<String> = lock_blocks.iter().map(|b| format!("lock: {b}")).collect();
    reasons.extend(blocks.iter().map(|b| format!("block: {b}")));
    reasons.extend(notes.iter().cloned());
    reasons.extend(extra.iter().map(|e| format!("extra: {}", e.display())));
    let action = PlanAction {
        target: repo.dir.to_string_lossy().into_owned(),
        head: state.main().head.clone(),
        status: Some(plan::fingerprint(fingerprint.as_bytes())),
        action: verdict.into(),
        disposition: if force {
            Disposition::Force
        } else {
            Disposition::None
        },
        reasons,
    };
    Ok(RemovePlan {
        repo: repo.name.clone(),
        dir: repo.dir.clone(),
        verdict: verdict.into(),
        blocks,
        lock_blocks,
        notes,
        extra,
        locks,
        ignored,
        action,
    })
}

/// Entries `git status --ignored=matching` reports; an ignored dir counts once.
fn count_ignored(checkout: &Path) -> Result<usize> {
    let raw = Git::new(checkout)
        .read_only()
        .config(worktree::NO_FSMONITOR)
        .run([
            "status",
            "--porcelain=v2",
            "-z",
            "--ignored=matching",
            "--untracked-files=normal",
        ])?;
    Ok(raw
        .split(|b| *b == 0)
        .filter(|f| f.starts_with(b"! "))
        .count())
}

fn print_remove_plan(p: &RemovePlan, token: &str, force: bool) {
    ui::info(format!(
        "remove plan for {} (token {token}): {}",
        p.dir.display(),
        p.verdict
    ));
    for b in &p.lock_blocks {
        ui::info(format!("  block (even with --force): {b}"));
    }
    let label = if force { "overridden" } else { "block" };
    for b in &p.blocks {
        ui::info(format!("  {label}: {b}"));
    }
    for n in &p.notes {
        ui::info(format!("  {n}"));
    }
    for i in p.ignored.iter().filter(|i| i.count > 0) {
        ui::info(format!(
            "  {}: {} ignored item(s), deleted with it",
            i.checkout.display(),
            i.count
        ));
    }
    if !p.extra.is_empty() {
        ui::info("  extra content:");
        for e in &p.extra {
            ui::info(format!("    {}", e.display()));
        }
    }
    for l in &p.locks {
        ui::info(format!("  locked worktree {}:", l.worktree.display()));
        for line in l.lines() {
            ui::info(format!("    {line}"));
        }
    }
}

#[derive(Serialize)]
struct RemoveOutput<'a> {
    token: &'a str,
    executed: bool,
    plan: &'a RemovePlan,
    unlinked: Vec<paths::Link>,
}

pub fn remove(
    ctx: &Context,
    global: &GlobalArgs,
    name: &str,
    force: bool,
    confirm: &ConfirmArgs,
    no_hooks: bool,
) -> Result<()> {
    let repo = ctx.repo_by_name(name)?;
    let p = assess_removal(&repo, force)?;
    let token = Plan::new(vec![p.action.clone()]).token();
    let mut out = RemoveOutput {
        token: &token,
        executed: false,
        plan: &p,
        unlinked: Vec::new(),
    };
    if !global.json {
        print_remove_plan(&p, &token, force);
    }
    if p.verdict != "remove" {
        if global.json {
            ui::print_json(&out)?;
        }
        let mut reasons = p.lock_blocks.clone();
        reasons.extend(
            p.blocks
                .iter()
                .map(|b| b.lines().next().unwrap_or(b).to_string()),
        );
        if p.lock_blocks.is_empty() {
            reasons.push("pass --force to remove anyway".into());
        }
        return Err(GroveError::Blocked { reasons }.into());
    }
    match plan::gate(&confirm.mode(), &token) {
        Err(e) => {
            if global.json {
                ui::print_json(&out)?;
            }
            return Err(e.into());
        }
        Ok(Gate::DryRun) => {
            if global.json {
                return ui::print_json(&out);
            }
            ui::info(plan::proceed_hint(&token));
            return Ok(());
        }
        Ok(Gate::Execute) => {}
    }

    let runner = HookRunner::new(&repo.settings().hooks, no_hooks);
    let env = repo.hook_env();
    let outer = outer_dir(&repo);
    runner.run_before(HookEvent::BeforeRepoRemove, &outer, &env)?;
    let recheck = assess_removal(&repo, force)?;
    if recheck.action != p.action {
        bail!(
            "{} changed after the plan was made; nothing was removed. Re-run to see the new plan",
            repo.dir.display()
        );
    }

    let parent = repo.dir.parent().unwrap_or(&outer).to_path_buf();
    std::env::set_current_dir(&parent)
        .with_context(|| format!("changing directory to {}", parent.display()))?;
    // Renaming first fails cleanly when something holds the tree, instead of deleting half of it.
    let doomed = parent.join(format!(
        ".{}.grove-removing-{}",
        repo.name,
        std::process::id()
    ));
    paths::rename_retry(&repo.dir, &doomed).map_err(|e| in_use_error(e, &repo.dir, &doomed))?;
    out.unlinked = paths::unlink_all(&doomed).with_context(|| {
        format!(
            "removing links inside {} (renamed from {}); delete it by hand",
            doomed.display(),
            repo.dir.display()
        )
    })?;
    std::fs::remove_dir_all(&doomed).with_context(|| {
        format!(
            "deleting {} (renamed from {}); delete the rest by hand",
            doomed.display(),
            repo.dir.display()
        )
    })?;
    out.executed = true;
    let failures = runner.run_after(HookEvent::AfterRepoRemove, &outer, &env);
    if global.json {
        ui::print_json(&out)?;
    } else {
        ui::info(format!("removed {}", repo.dir.display()));
    }
    hooks::check_failures(failures)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_from_urls() {
        for (url, name) in [
            ("https://github.com/me/my-app.git", "my-app"),
            ("https://github.com/me/my-app/", "my-app"),
            ("git@github.com:me/tool.git", "tool"),
            ("git@host:tool", "tool"),
            (r"C:\remotes\alpha.git", "alpha"),
            ("/srv/git/beta.git/", "beta"),
        ] {
            assert_eq!(name_from_url(url).as_deref(), Some(name), "{url}");
        }
        assert_eq!(name_from_url(".git"), None);
        assert_eq!(name_from_url(""), None);
    }

    #[test]
    fn moved_paths() {
        let old = Path::new("/r/old");
        let new = Path::new("/r/new");
        let inner = (Path::new("/r/old/old"), Path::new("/r/old/new"));
        assert_eq!(
            moved_path(Path::new("/r/old/worktrees/a"), old, new, Some(inner)),
            PathBuf::from("/r/new/worktrees/a")
        );
        assert_eq!(
            moved_path(Path::new("/r/old/old/nested"), old, new, Some(inner)),
            PathBuf::from("/r/new/new/nested")
        );
        assert_eq!(
            moved_path(Path::new("/elsewhere/x"), old, new, Some(inner)),
            PathBuf::from("/elsewhere/x")
        );
    }
}
