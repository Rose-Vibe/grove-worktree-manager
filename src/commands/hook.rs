//! `grove hook worktree-create` / `worktree-remove`: Claude Code's WorktreeCreate and
//! WorktreeRemove hooks. Input is a JSON object on stdin. Create prints only the worktree path on
//! stdout; everything else goes to stderr. Each call appends one line to the hook log.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context as _, Result, bail};
use serde_json::{Map, Value};

use crate::base::{self, BaseStep, ResolvedBase};
use crate::cli::{GlobalArgs, HookCommand};
use crate::create::{self, BranchSource, CreateRequest};
use crate::discover::{self, Context, Repo, Selection};
use crate::error::GroveError;
use crate::git::Git;
use crate::plan::Disposition;
use crate::remove::{self, Outcome, RemoveOptions};
use crate::worktree::{LoadOptions, RepoState};
use crate::{lock, paths, pid, ui, wip};

/// Branch prefix Claude Code uses for its own worktrees; kept for repos without grove config.
const FALLBACK_BRANCH_PREFIX: &str = "worktree-";

/// What one hook call logs.
#[derive(Default)]
struct LogLine {
    session: String,
    cwd: String,
    keys: Vec<String>,
    detail: Vec<String>,
}

pub fn run(cmd: &HookCommand) -> Result<()> {
    let event = match cmd {
        HookCommand::WorktreeCreate => "worktree-create",
        HookCommand::WorktreeRemove => "worktree-remove",
        HookCommand::CleanupDir { path } => return cleanup_dir(path),
    };
    let mut log = LogLine::default();
    let result = (|| -> Result<Option<PathBuf>> {
        let raw = std::io::read_to_string(std::io::stdin()).context("reading stdin")?;
        let input: Map<String, Value> =
            serde_json::from_str(&raw).context("hook input on stdin is not a JSON object")?;
        log.keys = input.keys().cloned().collect();
        log.session = opt_field(&input, "session_id").unwrap_or_default();
        log.cwd = opt_field(&input, "cwd").unwrap_or_default();
        match cmd {
            HookCommand::WorktreeCreate => create(&input, &mut log).map(Some),
            _ => remove(&input, &mut log).map(|()| None),
        }
    })();
    write_log(event, &log, &result);
    if let Some(path) = result? {
        let mut out = std::io::stdout().lock();
        writeln!(out, "{}", path.display())?;
    }
    Ok(())
}

fn opt_field(input: &Map<String, Value>, key: &str) -> Option<String> {
    input.get(key).and_then(Value::as_str).map(String::from)
}

fn field(input: &Map<String, Value>, key: &str) -> Result<String> {
    opt_field(input, key)
        .filter(|s| !s.is_empty())
        .with_context(|| format!("hook input has no `{key}` string"))
}

fn create(input: &Map<String, Value>, log: &mut LogLine) -> Result<PathBuf> {
    let name = field(input, "name")?;
    let cwd = PathBuf::from(field(input, "cwd")?);
    let cwd = paths::canonicalize(&cwd)?;
    let ctx = Context::discover_from(&cwd, &GlobalArgs::default())?;

    let (repo, branch, base) = match ctx.repo {
        Some(repo) => {
            let state = RepoState::load(&repo, &LoadOptions::default())?;
            let branch = repo.settings().branch_for(&name);
            create::check_available(&repo, &state, &name, &branch, true)?;
            let current = state
                .containing(&cwd)
                .unwrap_or(state.main())
                .branch
                .clone();
            let choice = base::choose(&repo, None, false, current.as_deref())?;
            (repo, branch, choice.base)
        }
        None => {
            let Some(main) = discover::main_checkout_of(&cwd)? else {
                bail!(
                    "{} is not inside a grove repo or a git repo; create the worktree with `grove wt new <name>` and give the agent its path",
                    cwd.display()
                );
            };
            log.detail.push("no grove config".into());
            let repo = Repo::unconfigured(&main)?;
            let state = RepoState::load(&repo, &LoadOptions::default())?;
            let branch = format!("{FALLBACK_BRANCH_PREFIX}{name}");
            create::check_available(&repo, &state, &name, &branch, true)?;
            (repo, branch, head_base(&cwd)?)
        }
    };
    ui::info(format!(
        "base: {} ({}, from {})",
        base.label,
        &base.oid[..base.oid.len().min(10)],
        base.step.describe()
    ));
    let created = create::create(
        &repo,
        &CreateRequest {
            name,
            branch,
            source: BranchSource::NewBranch(base),
            no_hooks: false,
        },
    )?;
    // The worktree is usable, and failing here would leave it orphaned with Claude giving up.
    for f in &created.hook_failures {
        log.detail.push(format!("after-hook failed: {f}"));
    }
    lock_for_agent(&repo, &created.path, &opt_field(input, "session_id"), log);
    ui::info(format!(
        "created worktree {} (branch {}, slot {})",
        created.name, created.branch, created.slot
    ));
    paths::canonicalize(&created.path)
}

/// The commit `cwd`'s checkout is on, recorded with its branch (if any) as the base.
fn head_base(cwd: &Path) -> Result<ResolvedBase> {
    let git = Git::new(cwd);
    let oid = git
        .resolve("HEAD^{commit}")?
        .with_context(|| format!("{} has no commits yet", cwd.display()))?;
    let branch = git
        .text(["branch", "--show-current"])
        .ok()
        .filter(|b| !b.is_empty());
    Ok(ResolvedBase {
        oid,
        label: branch.clone().unwrap_or_else(|| "HEAD".into()),
        branch,
        step: BaseStep::CurrentBranch,
    })
}

/// Locks a hook-made worktree for the Claude process that asked for it, since Claude Code
/// doesn't lock worktrees a hook creates. Without the lock, `prune` would remove a live agent's
/// fresh (and therefore "merged") worktree once it passed `prune.min-age`. The lock goes stale
/// when that process exits.
fn lock_for_agent(repo: &Repo, path: &Path, session: &Option<String>, log: &mut LogLine) {
    let Some(holder) = pid::ancestor_named("claude") else {
        return;
    };
    let reason = lock::reason_for(
        holder,
        &format!(
            "claude worktree {}",
            session.as_deref().unwrap_or("(no session)")
        ),
    );
    match repo.git().output([
        "worktree",
        "lock",
        "--reason",
        &reason,
        &paths::to_git_string(path),
    ]) {
        Ok(o) if o.success() => log.detail.push(format!("locked: {reason}")),
        Ok(o) => {
            let e = String::from_utf8_lossy(&o.stderr).trim().to_string();
            ui::warn(format!("could not lock {}: {e}", path.display()));
            log.detail.push(format!("lock failed: {e}"));
        }
        Err(e) => ui::warn(format!("could not lock {}: {e:#}", path.display())),
    }
}

fn remove(input: &Map<String, Value>, log: &mut LogLine) -> Result<()> {
    let raw_path = PathBuf::from(field(input, "worktree_path")?);
    log.detail.push(format!("path={}", raw_path.display()));
    if !raw_path.exists() {
        ui::info(format!("{} is already gone", raw_path.display()));
        log.detail.push("already gone".into());
        return Ok(());
    }
    let path = paths::canonicalize(&raw_path)?;
    let repo = match discover::find_repo_dir(&path)? {
        Some(dir) => Repo::load(&dir, None, Selection::Path)?,
        None => match discover::main_checkout_of(&path)? {
            Some(main) => {
                log.detail.push("no grove config".into());
                Repo::unconfigured(&main)?
            }
            None => bail!("{} is not inside a git repo", path.display()),
        },
    };
    let opts = RemoveOptions {
        stale_pids: pid::ancestors(),
        ..RemoveOptions::single(Disposition::Wip, false)
    };
    if let Ok(state) = RepoState::load(
        &repo,
        &LoadOptions {
            only: Some(path.clone()),
            stale_pids: opts.stale_pids.clone(),
            ..Default::default()
        },
    ) && let Some(l) = state.by_path(&path).and_then(|w| w.lock.as_ref())
    {
        log.detail
            .push(format!("lock seen: {:?} ({})", l.reason, l.flag()));
    }

    match remove::remove(&repo, &path, &opts, None)? {
        Outcome::Removed(r) => {
            super::wt::report_removed(&r);
            if let Some(w) = &r.wip {
                log.detail.push(format!("wip={}", w.branch));
            }
            for f in &r.hook_failures {
                log.detail.push(format!("after-hook failed: {f}"));
            }
            if let Some(dir) = &r.leftover_dir {
                // Unregistered and emptied: removed as far as Claude is concerned.
                log.detail.push(match spawn_cleanup(dir) {
                    Ok(()) => "empty dir in use; deferred its deletion".to_string(),
                    Err(e) => format!("empty dir in use; could not defer its deletion: {e:#}"),
                });
                return Ok(());
            }
        }
        Outcome::Refused { assessment, .. } if path.exists() => {
            if let Some(l) = &assessment.lock {
                for line in l.lines() {
                    ui::info(format!("  {line}"));
                }
            }
            return Err(super::wt::blocked(&assessment));
        }
        Outcome::Changed { why, .. } if path.exists() => {
            bail!("{} changed while removing: {why}", path.display())
        }
        Outcome::Refused { .. } | Outcome::Changed { .. } => {}
    }
    if path.exists() {
        return Err(GroveError::Blocked {
            reasons: vec![format!("{} still exists", path.display())],
        }
        .into());
    }
    Ok(())
}

/// How long a deferred cleanup waits for the dir to be released.
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(600);

/// Starts `grove hook cleanup-dir <dir>` in the background, outliving this process and the
/// shell that holds `dir` as its cwd.
fn spawn_cleanup(dir: &Path) -> Result<()> {
    let exe = std::env::current_exe().context("locating the grove executable")?;
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["hook", "cleanup-dir"])
        .arg(dir)
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        let base = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
        // Breaking away survives a kill-on-close job, but fails if the job forbids it.
        cmd.creation_flags(base | CREATE_BREAKAWAY_FROM_JOB);
        if cmd.spawn().is_ok() {
            return Ok(());
        }
        cmd.creation_flags(base);
    }
    cmd.spawn().context("starting the cleanup process")?;
    Ok(())
}

/// Deletes `dir` once it can be, but only while it stays empty.
fn cleanup_dir(dir: &Path) -> Result<()> {
    let start = Instant::now();
    let outcome = loop {
        if !dir.exists() {
            break "already gone".to_string();
        }
        if !paths::is_empty_dir(dir) {
            break "no longer empty; left alone".to_string();
        }
        match std::fs::remove_dir(dir) {
            Ok(()) => break "deleted".to_string(),
            Err(e) if start.elapsed() > CLEANUP_TIMEOUT => break format!("gave up: {e}"),
            Err(_) => std::thread::sleep(Duration::from_millis(250)),
        }
    };
    let log = LogLine {
        detail: vec![format!("{}: {outcome}", dir.display())],
        ..Default::default()
    };
    write_log("cleanup-dir", &log, &Ok(None));
    Ok(())
}

/// `%LOCALAPPDATA%\grove\hook.log` on Windows; `$XDG_STATE_HOME/grove/hook.log` (default
/// `~/.local/state`) elsewhere.
pub fn log_path() -> Option<PathBuf> {
    let env_dir = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let base = if cfg!(windows) {
        env_dir("LOCALAPPDATA")?
    } else {
        env_dir("XDG_STATE_HOME").or_else(|| env_dir("HOME").map(|h| h.join(".local/state")))?
    };
    Some(base.join("grove").join("hook.log"))
}

fn write_log(event: &str, log: &LogLine, result: &Result<Option<PathBuf>>) {
    let Some(path) = log_path() else { return };
    let outcome = match result {
        Ok(Some(p)) => format!("ok -> {}", p.display()),
        Ok(None) => "ok".into(),
        Err(e) => format!("FAIL: {}", format!("{e:#}").replace(['\r', '\n'], " ")),
    };
    let mut line = format!(
        "[{}] {event} {outcome}",
        wip::utc_timestamp(SystemTime::now())
    );
    if !log.keys.is_empty() {
        line.push_str(&format!(
            " | session={} cwd={} keys={}",
            log.session,
            log.cwd,
            log.keys.join(",")
        ));
    }
    for d in &log.detail {
        line.push_str(" | ");
        line.push_str(d);
    }
    let write = || -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        writeln!(f, "{line}")
    };
    if let Err(e) = write() {
        ui::warn(format!("could not write {}: {e}", path.display()));
    }
}
