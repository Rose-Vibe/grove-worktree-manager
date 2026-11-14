//! User hooks from `[hooks]`.
//!
//! Before-hooks run in order and the first failure aborts the operation. After-hooks all run;
//! failures are collected for the caller to report (grove then exits 1 without undoing anything).
//! Hook stdin is null and both its stdout and stderr go to grove's stderr.

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use serde::Serialize;

use crate::config::{Hook, HookSettings};
use crate::error::GroveError;
use crate::plan::Disposition;
use crate::ui;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum HookEvent {
    BeforeWorktreeCreate,
    AfterWorktreeCreate,
    BeforeWorktreeRemove,
    AfterWorktreeRemove,
    BeforeRepoRename,
    AfterRepoRename,
    BeforeRepoRemove,
    AfterRepoRemove,
}

impl HookEvent {
    pub const ALL: [HookEvent; 8] = [
        HookEvent::BeforeWorktreeCreate,
        HookEvent::AfterWorktreeCreate,
        HookEvent::BeforeWorktreeRemove,
        HookEvent::AfterWorktreeRemove,
        HookEvent::BeforeRepoRename,
        HookEvent::AfterRepoRename,
        HookEvent::BeforeRepoRemove,
        HookEvent::AfterRepoRemove,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            HookEvent::BeforeWorktreeCreate => "before-worktree-create",
            HookEvent::AfterWorktreeCreate => "after-worktree-create",
            HookEvent::BeforeWorktreeRemove => "before-worktree-remove",
            HookEvent::AfterWorktreeRemove => "after-worktree-remove",
            HookEvent::BeforeRepoRename => "before-repo-rename",
            HookEvent::AfterRepoRename => "after-repo-rename",
            HookEvent::BeforeRepoRemove => "before-repo-remove",
            HookEvent::AfterRepoRemove => "after-repo-remove",
        }
    }

    pub fn is_before(self) -> bool {
        matches!(
            self,
            HookEvent::BeforeWorktreeCreate
                | HookEvent::BeforeWorktreeRemove
                | HookEvent::BeforeRepoRename
                | HookEvent::BeforeRepoRemove
        )
    }
}

impl fmt::Display for HookEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

const ALL_VARS: &[&str] = &[
    "GROVE_EVENT",
    "GROVE_ROOT",
    "GROVE_REPO",
    "GROVE_REPO_DIR",
    "GROVE_MAIN",
    "GROVE_WORKTREE",
    "GROVE_WORKTREE_NAME",
    "GROVE_BRANCH",
    "GROVE_SLOT",
    "GROVE_DISPOSITION",
    "GROVE_WIP_BRANCH",
    "GROVE_OLD_NAME",
    "GROVE_NEW_NAME",
    "GROVE_OLD_REPO_DIR",
    "GROVE_NEW_REPO_DIR",
];

/// Values exported to hooks as `GROVE_*` env vars. Unset optional values are removed from the
/// hook's env rather than inherited, so a nested grove never leaks its parent's values.
#[derive(Debug, Clone, Default)]
pub struct HookEnv {
    pub root: Option<PathBuf>,
    pub repo: String,
    pub repo_dir: PathBuf,
    pub main: PathBuf,
    pub worktree: Option<PathBuf>,
    pub worktree_name: Option<String>,
    pub branch: Option<String>,
    pub slot: Option<u32>,
    pub disposition: Option<Disposition>,
    pub wip_branch: Option<String>,
    pub old_name: Option<String>,
    pub new_name: Option<String>,
    pub old_repo_dir: Option<PathBuf>,
    pub new_repo_dir: Option<PathBuf>,
}

impl HookEnv {
    pub fn vars(&self, event: HookEvent) -> Vec<(&'static str, OsString)> {
        let mut v: Vec<(&'static str, OsString)> = vec![
            ("GROVE_EVENT", event.as_str().into()),
            (
                "GROVE_ROOT",
                self.root.clone().map(Into::into).unwrap_or_default(),
            ),
            ("GROVE_REPO", self.repo.clone().into()),
            ("GROVE_REPO_DIR", self.repo_dir.clone().into()),
            ("GROVE_MAIN", self.main.clone().into()),
        ];
        let mut opt = |k: &'static str, val: Option<OsString>| {
            if let Some(val) = val {
                v.push((k, val));
            }
        };
        opt("GROVE_WORKTREE", self.worktree.clone().map(Into::into));
        opt(
            "GROVE_WORKTREE_NAME",
            self.worktree_name.clone().map(Into::into),
        );
        opt("GROVE_BRANCH", self.branch.clone().map(Into::into));
        opt("GROVE_SLOT", self.slot.map(|s| s.to_string().into()));
        opt(
            "GROVE_DISPOSITION",
            self.disposition.map(|d| d.as_str().into()),
        );
        opt("GROVE_WIP_BRANCH", self.wip_branch.clone().map(Into::into));
        opt("GROVE_OLD_NAME", self.old_name.clone().map(Into::into));
        opt("GROVE_NEW_NAME", self.new_name.clone().map(Into::into));
        opt(
            "GROVE_OLD_REPO_DIR",
            self.old_repo_dir.clone().map(Into::into),
        );
        opt(
            "GROVE_NEW_REPO_DIR",
            self.new_repo_dir.clone().map(Into::into),
        );
        v
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HookFailure {
    pub event: HookEvent,
    pub hook: String,
    pub reason: String,
}

impl fmt::Display for HookFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} hook `{}`: {}", self.event, self.hook, self.reason)
    }
}

/// How string hooks are run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellSpec {
    pub argv: Vec<String>,
    /// Prepended to PATH so Git's `sh` finds its coreutils.
    pub path_prepend: Option<PathBuf>,
}

/// Git's `usr\bin\sh.exe` on Windows (found from `git --exec-path`), else `sh -c`.
pub fn default_shell() -> ShellSpec {
    static SHELL: OnceLock<ShellSpec> = OnceLock::new();
    SHELL.get_or_init(find_default_shell).clone()
}

#[cfg(windows)]
fn find_default_shell() -> ShellSpec {
    let exec_path = crate::git::Git::new(".")
        .text(["--exec-path"])
        .ok()
        .map(|p| crate::paths::normalize(Path::new(&p)));
    if let Some(exec_path) = exec_path {
        for dir in exec_path.ancestors() {
            let usr_bin = dir.join("usr").join("bin");
            let sh = usr_bin.join("sh.exe");
            if sh.is_file() {
                return ShellSpec {
                    argv: vec![sh.to_string_lossy().into_owned(), "-c".into()],
                    path_prepend: Some(usr_bin),
                };
            }
        }
    }
    let sh = which::which("sh")
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "sh".into());
    ShellSpec {
        argv: vec![sh, "-c".into()],
        path_prepend: None,
    }
}

#[cfg(not(windows))]
fn find_default_shell() -> ShellSpec {
    ShellSpec {
        argv: vec!["sh".into(), "-c".into()],
        path_prepend: None,
    }
}

pub struct HookRunner<'a> {
    settings: &'a HookSettings,
    enabled: bool,
}

impl<'a> HookRunner<'a> {
    pub fn new(settings: &'a HookSettings, no_hooks: bool) -> Self {
        HookRunner {
            settings,
            enabled: !no_hooks,
        }
    }

    fn shell(&self) -> ShellSpec {
        match &self.settings.shell {
            Some(argv) => ShellSpec {
                argv: argv.clone(),
                path_prepend: None,
            },
            None => default_shell(),
        }
    }

    /// Whether [`HookRunner::run_before`] or [`HookRunner::run_after`] would run anything.
    pub fn will_run(&self, event: HookEvent) -> bool {
        self.enabled && !self.settings.list(event).is_empty()
    }

    /// Runs before-hooks in order, stopping at the first failure, which is returned as
    /// [`GroveError::HooksFailed`].
    pub fn run_before(&self, event: HookEvent, cwd: &Path, env: &HookEnv) -> anyhow::Result<()> {
        debug_assert!(event.is_before());
        if !self.enabled {
            return Ok(());
        }
        let vars = env.vars(event);
        let hooks = self.settings.list(event);
        let shell = (!hooks.is_empty()).then(|| self.shell());
        for hook in hooks {
            if let Err(reason) = run_one(hook, shell.as_ref().unwrap(), cwd, &vars, event) {
                return Err(GroveError::HooksFailed {
                    failures: vec![HookFailure {
                        event,
                        hook: hook.to_string(),
                        reason,
                    }],
                }
                .into());
            }
        }
        Ok(())
    }

    /// Runs every after-hook and returns the failures.
    pub fn run_after(&self, event: HookEvent, cwd: &Path, env: &HookEnv) -> Vec<HookFailure> {
        debug_assert!(!event.is_before());
        if !self.enabled {
            return Vec::new();
        }
        let vars = env.vars(event);
        let hooks = self.settings.list(event);
        let shell = (!hooks.is_empty()).then(|| self.shell());
        let mut failures = Vec::new();
        for hook in hooks {
            if let Err(reason) = run_one(hook, shell.as_ref().unwrap(), cwd, &vars, event) {
                ui::warn(format!("{event} hook `{hook}` failed: {reason}"));
                failures.push(HookFailure {
                    event,
                    hook: hook.to_string(),
                    reason,
                });
            }
        }
        failures
    }
}

/// Turns collected after-hook failures into the exit-1 error, if there were any.
pub fn check_failures(failures: Vec<HookFailure>) -> anyhow::Result<()> {
    if failures.is_empty() {
        Ok(())
    } else {
        Err(GroveError::HooksFailed { failures }.into())
    }
}

fn build_command(hook: &Hook, shell: &ShellSpec, cwd: &Path) -> Result<Command, String> {
    let mut cmd = match hook {
        Hook::Shell(script) => {
            let (program, args) = shell
                .argv
                .split_first()
                .ok_or_else(|| "hooks.shell is empty".to_string())?;
            let mut cmd = Command::new(resolve_program(program, cwd)?);
            cmd.args(args).arg(script);
            if let Some(dir) = &shell.path_prepend {
                let mut parts = vec![dir.clone()];
                if let Some(path) = std::env::var_os("PATH") {
                    parts.extend(std::env::split_paths(&path));
                }
                if let Ok(joined) = std::env::join_paths(parts) {
                    cmd.env("PATH", joined);
                }
            }
            cmd
        }
        Hook::Argv(argv) => {
            let (program, args) = argv
                .split_first()
                .ok_or_else(|| "empty argv hook".to_string())?;
            let mut cmd = Command::new(resolve_program(program, cwd)?);
            cmd.args(args);
            cmd
        }
    };
    cmd.current_dir(cwd);
    Ok(cmd)
}

/// Bare names go through `which` so Windows PATHEXT applies (`npm` finds `npm.cmd`); names with a
/// separator are taken relative to the hook's cwd.
fn resolve_program(program: &str, cwd: &Path) -> Result<PathBuf, String> {
    let p = Path::new(program);
    if p.is_absolute() {
        return Ok(p.to_path_buf());
    }
    if program.contains('/') || program.contains('\\') {
        return Ok(cwd.join(p));
    }
    which::which(program).map_err(|e| format!("`{program}` not found on PATH ({e})"))
}

fn run_one(
    hook: &Hook,
    shell: &ShellSpec,
    cwd: &Path,
    vars: &[(&'static str, OsString)],
    event: HookEvent,
) -> Result<(), String> {
    ui::debug(format!("running {event} hook: {hook}"));
    let mut cmd = build_command(hook, shell, cwd)?;
    for key in ALL_VARS {
        cmd.env_remove(key);
    }
    for (k, v) in vars {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::null())
        .stdout(std::io::stderr())
        .stderr(Stdio::inherit());
    let status = cmd.status().map_err(|e| format!("failed to start: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(match status.code() {
            Some(code) => format!("exited with {code}"),
            None => "terminated by a signal".into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{RepoFile, resolve};

    fn settings(toml_text: &str) -> HookSettings {
        let f: RepoFile = toml::from_str(toml_text).unwrap();
        resolve(Some(&f), None).unwrap().settings.hooks
    }

    fn env() -> HookEnv {
        HookEnv {
            repo: "alpha".into(),
            repo_dir: PathBuf::from("/r/alpha"),
            main: PathBuf::from("/r/alpha/alpha"),
            slot: Some(3),
            ..Default::default()
        }
    }

    #[test]
    fn vars_cover_optional_fields() {
        let vars = env().vars(HookEvent::AfterWorktreeCreate);
        let get = |k: &str| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| v.clone());
        assert_eq!(get("GROVE_EVENT").unwrap(), "after-worktree-create");
        assert_eq!(get("GROVE_ROOT").unwrap(), "");
        assert_eq!(get("GROVE_SLOT").unwrap(), "3");
        assert!(get("GROVE_WIP_BRANCH").is_none());
        assert!(vars.iter().all(|(k, _)| ALL_VARS.contains(k)));
    }

    #[test]
    fn string_hooks_run_in_cwd_with_env() {
        let tmp = tempfile::tempdir().unwrap();
        let s = settings(
            r#"[hooks]
            after-worktree-create = ['echo "$GROVE_EVENT:$GROVE_REPO:$GROVE_SLOT:${GROVE_WIP_BRANCH-unset}" > out.txt']"#,
        );
        let failures = HookRunner::new(&s, false).run_after(
            HookEvent::AfterWorktreeCreate,
            tmp.path(),
            &env(),
        );
        assert!(failures.is_empty(), "{failures:?}");
        let out = std::fs::read_to_string(tmp.path().join("out.txt")).unwrap();
        assert_eq!(out.trim(), "after-worktree-create:alpha:3:unset");
    }

    #[test]
    fn before_hooks_stop_at_first_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let s = settings(
            r#"[hooks]
            before-worktree-remove = ["echo one > one.txt", "exit 3", "echo two > two.txt"]"#,
        );
        let err = HookRunner::new(&s, false)
            .run_before(HookEvent::BeforeWorktreeRemove, tmp.path(), &env())
            .unwrap_err();
        match err.downcast_ref::<GroveError>() {
            Some(GroveError::HooksFailed { failures }) => {
                assert_eq!(failures.len(), 1);
                assert_eq!(failures[0].hook, "exit 3");
                assert_eq!(failures[0].reason, "exited with 3");
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(tmp.path().join("one.txt").exists());
        assert!(!tmp.path().join("two.txt").exists());
    }

    #[test]
    fn after_hooks_all_run_and_collect_failures() {
        let tmp = tempfile::tempdir().unwrap();
        let s = settings(
            r#"[hooks]
            after-worktree-remove = [
                "exit 1",
                ["git", "--version"],
                ["git", "definitely-not-a-git-command"],
                ["grove-no-such-program-xyz"],
                "echo done > done.txt",
            ]"#,
        );
        let failures = HookRunner::new(&s, false).run_after(
            HookEvent::AfterWorktreeRemove,
            tmp.path(),
            &env(),
        );
        assert_eq!(failures.len(), 3, "{failures:?}");
        assert!(failures[2].reason.contains("not found"));
        assert!(tmp.path().join("done.txt").exists());
        assert!(check_failures(failures).is_err());
        assert!(check_failures(Vec::new()).is_ok());
    }

    #[test]
    fn no_hooks_skips_everything() {
        let tmp = tempfile::tempdir().unwrap();
        let s = settings(
            r#"[hooks]
            before-worktree-create = ["exit 1"]
            after-worktree-create = ["echo x > x.txt"]"#,
        );
        let runner = HookRunner::new(&s, true);
        runner
            .run_before(HookEvent::BeforeWorktreeCreate, tmp.path(), &env())
            .unwrap();
        assert!(
            runner
                .run_after(HookEvent::AfterWorktreeCreate, tmp.path(), &env())
                .is_empty()
        );
        assert!(!tmp.path().join("x.txt").exists());
    }

    #[test]
    fn custom_shell_is_used() {
        let tmp = tempfile::tempdir().unwrap();
        // Runs `git --no-pager --version`, which only succeeds if the configured argv is used.
        let s = settings(
            r#"[hooks]
            shell = ["git", "--no-pager"]
            after-repo-remove = ["--version"]"#,
        );
        let failures =
            HookRunner::new(&s, false).run_after(HookEvent::AfterRepoRemove, tmp.path(), &env());
        assert!(failures.is_empty(), "{failures:?}");
    }

    #[test]
    fn default_shell_exists() {
        let shell = default_shell();
        assert_eq!(shell.argv.last().unwrap(), "-c");
        if cfg!(windows) {
            assert!(Path::new(&shell.argv[0]).is_file(), "{shell:?}");
        }
    }
}
