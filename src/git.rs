//! Thin runner over the git CLI. Output is handled as bytes; callers decode where needed.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};

use crate::paths;

/// Env vars that would redirect git away from the `-C` dir. Removed from every invocation
/// (grove may itself run inside a git hook) unless re-set with [`Git::env`].
const SCRUBBED_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_PREFIX",
    "GIT_OBJECT_DIRECTORY",
    "GIT_NAMESPACE",
];

#[derive(Debug, Clone)]
pub struct Git {
    dir: PathBuf,
    configs: Vec<String>,
    envs: Vec<(OsString, OsString)>,
}

#[derive(Debug, Clone)]
pub struct GitOutput {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl GitOutput {
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }

    pub fn stdout_text(&self) -> String {
        trim_newline(&self.stdout)
    }
}

#[derive(Debug, thiserror::Error)]
pub struct GitError {
    pub args: Vec<String>,
    pub dir: PathBuf,
    pub code: Option<i32>,
    pub stderr: String,
}

impl fmt::Display for GitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let code = self
            .code
            .map_or_else(|| "signal".to_string(), |c| c.to_string());
        write!(
            f,
            "`git {}` failed (exit {code}) in {}",
            self.args.join(" "),
            self.dir.display()
        )?;
        let stderr = self.stderr.trim();
        if !stderr.is_empty() {
            write!(f, ": {stderr}")?;
        }
        Ok(())
    }
}

impl Git {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Git {
            dir: dir.into(),
            configs: Vec::new(),
            envs: Vec::new(),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Adds `-c <key=value>` to every invocation.
    pub fn config(mut self, kv: impl Into<String>) -> Self {
        self.configs.push(kv.into());
        self
    }

    /// Points `core.hooksPath` at `dir` (an empty dir disables git hooks such as
    /// `post-index-change` and `reference-transaction`).
    pub fn hooks_path(self, dir: &Path) -> Self {
        let value = paths::to_git_string(dir);
        self.config(format!("core.hooksPath={value}"))
    }

    pub fn env(mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        self.envs
            .push((key.as_ref().to_owned(), value.as_ref().to_owned()));
        self
    }

    /// Avoids index refreshes and other optional lock-taking writes (for status in `ls`).
    pub fn read_only(self) -> Self {
        self.env("GIT_OPTIONAL_LOCKS", "0")
    }

    /// A fixed identity for plumbing that writes commits grove doesn't keep (merged checks).
    pub fn scratch_identity(self) -> Self {
        self.env("GIT_AUTHOR_NAME", "grove")
            .env("GIT_AUTHOR_EMAIL", "grove@localhost")
            .env("GIT_COMMITTER_NAME", "grove")
            .env("GIT_COMMITTER_EMAIL", "grove@localhost")
    }

    pub fn command<I, S>(&self, args: I) -> Command
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut cmd = Command::new("git");
        for key in SCRUBBED_ENV {
            cmd.env_remove(key);
        }
        #[cfg(test)]
        crate::testutil::isolate_git(&mut cmd);
        cmd.arg("-C").arg(&self.dir);
        for c in &self.configs {
            cmd.arg("-c").arg(c);
        }
        cmd.args(args);
        for (k, v) in &self.envs {
            cmd.env(k, v);
        }
        cmd.stdin(Stdio::null());
        cmd
    }

    /// Runs git, capturing stdout and stderr. Only spawn failures are errors.
    pub fn output<I, S>(&self, args: I) -> Result<GitOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.output_with_input(args, None)
    }

    fn output_with_input<I, S>(&self, args: I, input: Option<&[u8]>) -> Result<GitOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<OsString> = args.into_iter().map(|a| a.as_ref().to_owned()).collect();
        let mut cmd = self.command(&args);
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        if input.is_some() {
            cmd.stdin(Stdio::piped());
        }
        let mut child = cmd
            .spawn()
            .context("failed to run git; is it installed and on PATH?")?;
        if let Some(input) = input {
            let mut stdin = child.stdin.take().expect("stdin piped");
            stdin.write_all(input).context("writing to git stdin")?;
        }
        let out = child.wait_with_output().context("waiting for git")?;
        let result = GitOutput {
            code: out.status.code(),
            stdout: out.stdout,
            stderr: out.stderr,
        };
        if crate::ui::verbosity() > 1 {
            crate::ui::debug(format!(
                "git -C {} {} -> {:?}",
                self.dir.display(),
                display_args(&args).join(" "),
                result.code
            ));
        }
        Ok(result)
    }

    fn check(&self, args: &[OsString], out: GitOutput) -> Result<GitOutput> {
        if out.success() {
            Ok(out)
        } else {
            Err(GitError {
                args: display_args(args),
                dir: self.dir.clone(),
                code: out.code,
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            }
            .into())
        }
    }

    /// Runs git and returns stdout bytes; a non-zero exit is a [`GitError`].
    pub fn run<I, S>(&self, args: I) -> Result<Vec<u8>>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<OsString> = args.into_iter().map(|a| a.as_ref().to_owned()).collect();
        let out = self.output(&args)?;
        Ok(self.check(&args, out)?.stdout)
    }

    pub fn run_with_input<I, S>(&self, args: I, input: &[u8]) -> Result<Vec<u8>>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<OsString> = args.into_iter().map(|a| a.as_ref().to_owned()).collect();
        let out = self.output_with_input(&args, Some(input))?;
        Ok(self.check(&args, out)?.stdout)
    }

    /// Runs git and returns stdout as text without the trailing newline.
    pub fn text<I, S>(&self, args: I) -> Result<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        Ok(trim_newline(&self.run(args)?))
    }

    /// Runs git with its stdout and stderr both sent to our stderr, for commands whose progress
    /// the user should see (fetch, worktree add).
    pub fn forward<I, S>(&self, args: I) -> Result<()>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<OsString> = args.into_iter().map(|a| a.as_ref().to_owned()).collect();
        let mut cmd = self.command(&args);
        cmd.stdout(std::io::stderr()).stderr(Stdio::inherit());
        let status = cmd.status().context("failed to run git")?;
        if status.success() {
            Ok(())
        } else {
            Err(GitError {
                args: display_args(&args),
                dir: self.dir.clone(),
                code: status.code(),
                stderr: String::new(),
            }
            .into())
        }
    }

    /// For predicates that exit 0 for yes and 1 for no (`merge-base --is-ancestor`,
    /// `show-ref --verify --quiet`). Any other exit is an error.
    pub fn test<I, S>(&self, args: I) -> Result<bool>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<OsString> = args.into_iter().map(|a| a.as_ref().to_owned()).collect();
        let out = self.output(&args)?;
        match out.code {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(self.check(&args, out).unwrap_err()),
        }
    }

    /// `rev-parse --verify --quiet <rev>^{commit}`-style lookup; `None` if it doesn't resolve.
    pub fn resolve(&self, rev: &str) -> Result<Option<String>> {
        let out = self.output(["rev-parse", "--verify", "--quiet", "--end-of-options", rev])?;
        Ok(match out.code {
            Some(0) => Some(out.stdout_text()),
            _ => None,
        })
    }

    pub fn ref_exists(&self, full_ref: &str) -> Result<bool> {
        self.test(["show-ref", "--verify", "--quiet", full_ref])
    }

    /// `git config --get`; `None` when unset.
    pub fn config_get(&self, key: &str) -> Result<Option<String>> {
        let out = self.output(["config", "--get", key])?;
        Ok(match out.code {
            Some(0) => Some(out.stdout_text()),
            _ => None,
        })
    }

    /// An absolute, normalized path from `rev-parse --path-format=absolute <flag>`.
    pub fn rev_parse_path(&self, flag: &str) -> Result<PathBuf> {
        let s = self.text(["rev-parse", "--path-format=absolute", flag])?;
        Ok(paths::normalize(Path::new(&s)))
    }
}

fn display_args(args: &[OsString]) -> Vec<String> {
    args.iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
}

pub fn trim_newline(bytes: &[u8]) -> String {
    let s = String::from_utf8_lossy(bytes);
    s.trim_end_matches(['\n', '\r']).to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct GitVersion(pub u32, pub u32, pub u32);

impl fmt::Display for GitVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// The first git with `merge-tree --write-tree`, which merged detection needs.
pub const MIN_VERSION: GitVersion = GitVersion(2, 38, 0);
/// Needed to read repos with `extensions.relativeWorktrees`.
pub const MIN_VERSION_RELATIVE: GitVersion = GitVersion(2, 48, 0);

/// Parses `git version 2.56.0.windows.4` and similar.
pub fn parse_version(s: &str) -> Option<GitVersion> {
    let rest = s.trim().strip_prefix("git version ")?;
    let mut nums = rest
        .split(|c: char| !c.is_ascii_digit())
        .take(3)
        .map(|p| p.parse::<u32>().ok());
    let major = nums.next()??;
    let minor = nums.next()??;
    let patch = nums.next().flatten().unwrap_or(0);
    Some(GitVersion(major, minor, patch))
}

static VERSION: OnceLock<GitVersion> = OnceLock::new();

/// The installed git's version, queried at most once per process.
pub fn version() -> Result<GitVersion> {
    if let Some(v) = VERSION.get() {
        return Ok(*v);
    }
    let out = Git::new(".").run(["version"])?;
    let text = trim_newline(&out);
    let v = parse_version(&text)
        .with_context(|| format!("unrecognized `git version` output: {text}"))?;
    Ok(*VERSION.get_or_init(|| v))
}

pub fn ensure_version(min: GitVersion, why: &str) -> Result<()> {
    let v = version()?;
    if v < min {
        bail!("grove needs git >= {min} {why}; found {v}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_versions() {
        assert_eq!(
            parse_version("git version 2.56.0.windows.4"),
            Some(GitVersion(2, 56, 0))
        );
        assert_eq!(
            parse_version("git version 2.39.5 (Apple Git-154)\n"),
            Some(GitVersion(2, 39, 5))
        );
        assert_eq!(
            parse_version("git version 2.48"),
            Some(GitVersion(2, 48, 0))
        );
        assert_eq!(parse_version("nope"), None);
        assert!(GitVersion(2, 45, 1) < MIN_VERSION_RELATIVE);
        assert!(GitVersion(2, 38, 0) >= MIN_VERSION);
    }

    #[test]
    fn installed_git_is_new_enough() {
        ensure_version(MIN_VERSION, "for tests").unwrap();
    }

    #[test]
    fn run_errors_carry_stderr_and_test_distinguishes_exit_codes() {
        let t = crate::testutil::TempRepo::new();
        let git = Git::new(t.main());
        let err = git.run(["rev-parse", "--verify", "nope"]).unwrap_err();
        let ge = err.downcast_ref::<GitError>().unwrap();
        assert_eq!(ge.code, Some(128));
        assert!(err.to_string().contains("rev-parse"));

        assert!(
            git.test(["merge-base", "--is-ancestor", "HEAD", "HEAD"])
                .unwrap()
        );
        assert!(git.resolve("refs/heads/main").unwrap().is_some());
        assert!(git.resolve("refs/heads/nope").unwrap().is_none());
        assert!(git.ref_exists("refs/heads/main").unwrap());
        assert!(!git.ref_exists("refs/heads/nope").unwrap());
        assert!(
            git.test(["merge-base", "--is-ancestor", "nope", "HEAD"])
                .is_err()
        );
    }

    #[test]
    fn stdin_and_bytes_roundtrip() {
        let t = crate::testutil::TempRepo::new();
        let git = Git::new(t.main());
        let data = b"a\r\nb\x00c";
        let oid = git
            .run_with_input(["hash-object", "-w", "--stdin"], data)
            .unwrap();
        let oid = trim_newline(&oid);
        let back = git.run(["cat-file", "blob", &oid]).unwrap();
        assert_eq!(back, data);
    }

    #[test]
    fn hooks_path_disables_hooks() {
        let t = crate::testutil::TempRepo::new();
        let hooks = t.dir().join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let git = Git::new(t.main()).hooks_path(&hooks);
        let value = git.text(["config", "core.hooksPath"]).unwrap();
        assert_eq!(
            paths::normalize(Path::new(&value)),
            paths::normalize(&hooks)
        );
    }
}
