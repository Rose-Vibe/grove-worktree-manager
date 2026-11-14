//! Shared integration-test harness: a temp dir with isolated git config, helpers to build
//! grove layouts with real git, and a `grove()` command builder.

#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

pub struct TestEnv {
    _tmp: TempDir,
    /// Canonical temp root; every path a test creates lives under it.
    pub dir: PathBuf,
    home: PathBuf,
    gitconfig: PathBuf,
}

impl Default for TestEnv {
    fn default() -> Self {
        Self::new()
    }
}

impl TestEnv {
    pub fn new() -> Self {
        let tmp = tempfile::Builder::new()
            .prefix("grove-test-")
            .tempdir()
            .unwrap();
        // CI temp dirs can be 8.3 short paths, and macOS /var is a symlink to /private/var.
        let dir = dunce::canonicalize(tmp.path()).unwrap();
        let home = dir.join("home");
        fs::create_dir_all(&home).unwrap();
        let gitconfig = home.join("gitconfig");
        fs::write(
            &gitconfig,
            "[init]\n\tdefaultBranch = main\n\
             [core]\n\tautocrlf = false\n\tlongpaths = true\n\
             [user]\n\tname = Grove Test\n\temail = grove@test.invalid\n\
             [advice]\n\tdetachedHead = false\n\
             [protocol \"file\"]\n\tallow = always\n",
        )
        .unwrap();
        fs::create_dir_all(dir.join("work")).unwrap();
        TestEnv {
            _tmp: tmp,
            dir,
            home,
            gitconfig,
        }
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.dir.join(rel)
    }

    /// A dir under the temp root that is not inside any repo or root.
    pub fn outside(&self) -> PathBuf {
        self.dir.join("work")
    }

    fn envs(&self) -> Vec<(&'static str, std::ffi::OsString)> {
        let ceiling = self
            .dir
            .parent()
            .unwrap_or(&self.dir)
            .as_os_str()
            .to_owned();
        vec![
            ("GIT_CONFIG_NOSYSTEM", "1".into()),
            ("GIT_CONFIG_GLOBAL", self.gitconfig.clone().into()),
            ("HOME", self.home.clone().into()),
            ("USERPROFILE", self.home.clone().into()),
            ("XDG_CONFIG_HOME", self.home.join(".config").into()),
            ("XDG_STATE_HOME", self.home.join(".state").into()),
            ("LOCALAPPDATA", self.home.join("AppData").into()),
            ("GIT_AUTHOR_NAME", "Grove Test".into()),
            ("GIT_AUTHOR_EMAIL", "grove@test.invalid".into()),
            ("GIT_COMMITTER_NAME", "Grove Test".into()),
            ("GIT_COMMITTER_EMAIL", "grove@test.invalid".into()),
            // Fixed dates make oids deterministic, so snapshots can show short oids.
            ("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z".into()),
            ("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z".into()),
            ("GIT_TERMINAL_PROMPT", "0".into()),
            ("GIT_CEILING_DIRECTORIES", ceiling),
            ("NO_COLOR", "1".into()),
        ]
    }

    const REMOVED_ENV: &'static [&'static str] = &[
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_NAMESPACE",
        "CLICOLOR_FORCE",
    ];

    fn isolate(&self, cmd: &mut Command) {
        for k in Self::REMOVED_ENV {
            cmd.env_remove(k);
        }
        for (k, _) in std::env::vars_os() {
            if k.to_string_lossy().starts_with("GROVE_") {
                cmd.env_remove(k);
            }
        }
        cmd.envs(self.envs());
    }

    pub fn git_cmd(&self, cwd: &Path) -> Command {
        let mut cmd = Command::new("git");
        cmd.current_dir(cwd);
        self.isolate(&mut cmd);
        cmd
    }

    /// Runs git and returns trimmed stdout, panicking on failure.
    pub fn git(&self, cwd: &Path, args: &[&str]) -> String {
        let out = self.git_cmd(cwd).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "git {args:?} in {} failed:\n{}",
            cwd.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    pub fn grove(&self, cwd: &Path) -> assert_cmd::Command {
        self.command(env!("CARGO_BIN_EXE_grove"), cwd)
    }

    /// [`TestEnv::grove`] as a plain `std::process::Command`, for spawning without waiting.
    pub fn grove_std(&self, cwd: &Path) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_grove"));
        cmd.current_dir(cwd);
        self.isolate(&mut cmd);
        cmd
    }

    /// Any program, with the same isolated environment as [`TestEnv::grove`].
    pub fn command(&self, program: impl AsRef<std::ffi::OsStr>, cwd: &Path) -> assert_cmd::Command {
        let mut std_cmd = Command::new(program);
        std_cmd.current_dir(cwd);
        self.isolate(&mut std_cmd);
        assert_cmd::Command::from_std(std_cmd)
    }

    pub fn write(&self, path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
    }

    pub fn commit_file(&self, checkout: &Path, file: &str, contents: &str, msg: &str) -> String {
        self.write(&checkout.join(file), contents);
        self.git(checkout, &["add", "--", file]);
        self.git(checkout, &["commit", "-q", "-m", msg]);
        self.git(checkout, &["rev-parse", "HEAD"])
    }

    /// Creates a bare repo with one commit on `main`, for use as a remote.
    pub fn bare_remote(&self, name: &str) -> PathBuf {
        let remotes = self.dir.join("remotes");
        let bare = remotes.join(format!("{name}.git"));
        fs::create_dir_all(&remotes).unwrap();
        self.git(
            &remotes,
            &["init", "-q", "--bare", "-b", "main", &format!("{name}.git")],
        );
        let seed = self.dir.join("seed").join(name);
        fs::create_dir_all(&seed).unwrap();
        self.git(&seed, &["init", "-q", "-b", "main"]);
        self.commit_file(&seed, "README.md", "seed\n", "initial");
        self.git(&seed, &["push", "-q", bare.to_str().unwrap(), "main"]);
        bare
    }

    /// Creates `<parent>/<name>/<name>` as a git repo with one commit, plus `<parent>/<name>/grove.repo.toml`.
    /// Returns the repo dir.
    pub fn repo(&self, parent: &Path, name: &str) -> PathBuf {
        self.repo_with_config(parent, name, "")
    }

    pub fn repo_with_config(&self, parent: &Path, name: &str, config: &str) -> PathBuf {
        let repo_dir = parent.join(name);
        let main = repo_dir.join(name);
        fs::create_dir_all(&main).unwrap();
        self.git(&main, &["init", "-q", "-b", "main"]);
        self.commit_file(&main, "README.md", "hello\n", "initial");
        self.write(&repo_dir.join("grove.repo.toml"), config);
        repo_dir
    }

    /// Creates `<dir>/<name>/grove.root.toml` with the given contents. Returns the marker dir.
    pub fn root(&self, name: &str, config: &str) -> PathBuf {
        let root = self.dir.join(name);
        fs::create_dir_all(&root).unwrap();
        self.write(&root.join("grove.root.toml"), config);
        root
    }

    /// `git worktree add -b <branch> <repo>/worktrees/<name>` from the main checkout.
    pub fn add_worktree(&self, repo_dir: &Path, name: &str, branch: &str) -> PathBuf {
        let main = self.main_of(repo_dir);
        let wt = repo_dir.join("worktrees").join(name);
        self.git(
            &main,
            &["worktree", "add", "-q", "-b", branch, wt.to_str().unwrap()],
        );
        wt
    }

    pub fn main_of(&self, repo_dir: &Path) -> PathBuf {
        repo_dir.join(repo_dir.file_name().unwrap())
    }

    /// Clones `remote` into `<parent>/<name>/<name>` and writes `grove.repo.toml`.
    pub fn clone_repo(&self, parent: &Path, name: &str, remote: &Path, config: &str) -> PathBuf {
        let repo_dir = parent.join(name);
        fs::create_dir_all(&repo_dir).unwrap();
        self.git(&repo_dir, &["clone", "-q", remote.to_str().unwrap(), name]);
        self.write(&repo_dir.join("grove.repo.toml"), config);
        repo_dir
    }

    /// Commits in the seed checkout of `bare_remote(name)` and pushes `branch` there.
    pub fn remote_commit(&self, name: &str, branch: &str, file: &str, msg: &str) -> String {
        let seed = self.dir.join("seed").join(name);
        let bare = self.dir.join("remotes").join(format!("{name}.git"));
        let current = self.git(&seed, &["branch", "--show-current"]);
        if current != branch {
            let exists = !self.git(&seed, &["branch", "--list", branch]).is_empty();
            let flag = if exists { "" } else { "-b" };
            let mut args = vec!["checkout", "-q"];
            if !flag.is_empty() {
                args.push(flag);
            }
            args.push(branch);
            self.git(&seed, &args);
        }
        let oid = self.commit_file(&seed, file, msg, msg);
        self.git(&seed, &["push", "-q", bare.to_str().unwrap(), branch]);
        oid
    }

    /// `git worktree list --porcelain` of the repo, for asserting locks.
    pub fn worktree_list(&self, repo_dir: &Path) -> String {
        self.git(
            &self.main_of(repo_dir),
            &["worktree", "list", "--porcelain"],
        )
    }

    /// The admin dir of a linked worktree.
    pub fn admin_dir(&self, wt: &Path) -> PathBuf {
        let raw = self.git(wt, &["rev-parse", "--path-format=absolute", "--git-dir"]);
        dunce::canonicalize(&raw).unwrap_or_else(|_| PathBuf::from(raw))
    }
}

pub fn stdout_of(cmd: &mut assert_cmd::Command) -> String {
    let out = cmd.assert().success().get_output().stdout.clone();
    String::from_utf8(out).unwrap()
}

pub fn stderr_of(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

pub fn same_path(a: &Path, b: &Path) -> bool {
    dunce::canonicalize(a).unwrap() == dunce::canonicalize(b).unwrap()
}

/// Replaces the temp root (in both slash styles) and 40-hex oids so output can be snapshotted.
pub fn redact(env: &TestEnv, s: &str) -> String {
    let native = env.dir.to_string_lossy().to_string();
    let forward = native.replace('\\', "/");
    let json_escaped = native.replace('\\', "\\\\");
    let mut out = s
        .replace(&json_escaped, "[TMP]")
        .replace(&native, "[TMP]")
        .replace(&forward, "[TMP]");
    out = out.replace("\\\\", "/").replace('\\', "/");
    let mut result = String::with_capacity(out.len());
    let chars: Vec<char> = out.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let run = chars[i..]
            .iter()
            .take_while(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
            .count();
        let boundary_before = i == 0 || !chars[i - 1].is_ascii_alphanumeric();
        let boundary_after = chars
            .get(i + run)
            .is_none_or(|c| !c.is_ascii_alphanumeric());
        if run == 40 && boundary_before && boundary_after {
            result.push_str("[OID]");
            i += run;
        } else {
            result.push(chars[i]);
            i += 1;
        }
    }
    result
}
