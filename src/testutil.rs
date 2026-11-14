//! Unit-test helpers: every git command the library runs under `cfg(test)` gets an isolated
//! config, so the developer's global and system git config can't affect results.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

const CONFIG: &[(&str, &str)] = &[
    ("init.defaultBranch", "main"),
    ("core.autocrlf", "false"),
    ("core.longpaths", "true"),
    ("user.name", "Grove Test"),
    ("user.email", "grove@test.invalid"),
    ("advice.detachedHead", "false"),
    ("protocol.file.allow", "always"),
];

pub fn isolate_git(cmd: &mut Command) {
    let tmp = std::env::temp_dir();
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            tmp.join("grove-unit-no-such-gitconfig"),
        )
        .env("HOME", &tmp)
        .env("XDG_CONFIG_HOME", tmp.join("grove-unit-no-such-xdg"))
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_COUNT", CONFIG.len().to_string());
    for (i, (k, v)) in CONFIG.iter().enumerate() {
        cmd.env(format!("GIT_CONFIG_KEY_{i}"), k)
            .env(format!("GIT_CONFIG_VALUE_{i}"), v);
    }
}

/// `<tmp>/alpha/` (repo dir with an empty grove.repo.toml) and `<tmp>/alpha/alpha` (main
/// checkout with one commit on `main`).
pub struct TempRepo {
    _tmp: TempDir,
    dir: PathBuf,
}

impl TempRepo {
    pub fn new() -> TempRepo {
        let tmp = tempfile::Builder::new()
            .prefix("grove-unit-")
            .tempdir()
            .unwrap();
        let dir = dunce::canonicalize(tmp.path()).unwrap();
        let t = TempRepo { _tmp: tmp, dir };
        fs::create_dir_all(t.main()).unwrap();
        fs::write(t.repo_dir().join(crate::config::REPO_FILE), "").unwrap();
        t.git(&t.main(), &["init", "-q", "-b", "main"]);
        t.commit(&t.main(), "README.md", "hello\n", "initial");
        t
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn repo_dir(&self) -> PathBuf {
        self.dir.join("alpha")
    }

    pub fn main(&self) -> PathBuf {
        self.repo_dir().join("alpha")
    }

    pub fn git(&self, cwd: &Path, args: &[&str]) -> String {
        let mut cmd = Command::new("git");
        cmd.current_dir(cwd).args(args);
        isolate_git(&mut cmd);
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    pub fn commit(&self, cwd: &Path, file: &str, contents: &str, msg: &str) -> String {
        let path = cwd.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, contents).unwrap();
        self.git(cwd, &["add", "--", file]);
        self.git(cwd, &["commit", "-q", "-m", msg]);
        self.git(cwd, &["rev-parse", "HEAD"])
    }

    /// `git worktree add -b <branch> <repo>/worktrees/<name>`.
    pub fn add_worktree(&self, name: &str, branch: &str) -> PathBuf {
        let wt = self.repo_dir().join("worktrees").join(name);
        self.git(
            &self.main(),
            &["worktree", "add", "-q", "-b", branch, wt.to_str().unwrap()],
        );
        wt
    }
}
