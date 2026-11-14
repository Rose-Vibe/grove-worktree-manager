//! Choosing the commit a new branch starts from: an optional fetch, then the first of the CLI
//! `--base`, the repo's `branch.base`, `<remote>/HEAD`, other default-branch guesses, and finally
//! the current checkout's branch.

use anyhow::{Result, bail};
use serde::Serialize;

use crate::discover::Repo;
use crate::git::Git;
use crate::ui;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case", tag = "outcome", content = "error")]
pub enum FetchOutcome {
    Fetched,
    /// `--no-fetch` or `branch.fetch = false`.
    Disabled,
    NoRemote,
    /// Warned about; local refs were used.
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BaseStep {
    /// `--base`
    Cli,
    /// `branch.base` in grove.repo.toml
    Config,
    /// `refs/remotes/<remote>/HEAD`
    RemoteHead,
    /// `git ls-remote --symref <remote> HEAD`
    LsRemote,
    /// `init.defaultBranch`
    InitDefaultBranch,
    /// `main` or `master`
    Conventional,
    /// The branch of the checkout grove was run from.
    CurrentBranch,
}

impl BaseStep {
    pub fn describe(self) -> &'static str {
        match self {
            BaseStep::Cli => "--base",
            BaseStep::Config => "branch.base",
            BaseStep::RemoteHead => "remote HEAD",
            BaseStep::LsRemote => "remote HEAD via ls-remote",
            BaseStep::InitDefaultBranch => "init.defaultBranch",
            BaseStep::Conventional => "main/master",
            BaseStep::CurrentBranch => "current branch",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedBase {
    pub oid: String,
    /// What the user would call it, e.g. `origin/main`, `main`, `v1.2`.
    pub label: String,
    /// The plain local branch name recorded as `grove-base`; `None` for a tag or sha.
    pub branch: Option<String>,
    pub step: BaseStep,
}

#[derive(Debug, Clone, Serialize)]
pub struct BaseChoice {
    pub fetch: FetchOutcome,
    pub base: ResolvedBase,
}

pub fn has_remote(git: &Git, remote: &str) -> Result<bool> {
    Ok(git.text(["remote"])?.lines().any(|l| l == remote))
}

/// `git fetch <remote>` unless disabled or there is no such remote. A failed fetch only warns.
pub fn fetch(git: &Git, remote: &str, enabled: bool) -> Result<FetchOutcome> {
    if !enabled {
        return Ok(FetchOutcome::Disabled);
    }
    if !has_remote(git, remote)? {
        ui::debug(format!("no remote `{remote}`; skipping fetch"));
        return Ok(FetchOutcome::NoRemote);
    }
    let mut args = vec!["fetch"];
    if ui::verbosity() < 0 {
        args.push("--quiet");
    }
    args.push(remote);
    match git.forward(&args) {
        Ok(()) => Ok(FetchOutcome::Fetched),
        Err(e) => {
            ui::warn(format!("{e:#}; continuing with local refs"));
            Ok(FetchOutcome::Failed(format!("{e:#}")))
        }
    }
}

/// Fetches (per `no_fetch` and `branch.fetch`) and resolves the base for a new branch in `repo`.
/// `current_branch` is the branch of the checkout grove was run from.
pub fn choose(
    repo: &Repo,
    cli_base: Option<&str>,
    no_fetch: bool,
    current_branch: Option<&str>,
) -> Result<BaseChoice> {
    let git = repo.git();
    let settings = repo.settings();
    let remote = settings.branch.remote.as_str();
    let fetch = fetch(&git, remote, settings.branch.fetch && !no_fetch)?;
    let base = resolve(
        &git,
        remote,
        cli_base,
        settings.branch.base.as_deref(),
        fetch == FetchOutcome::Fetched,
        current_branch,
    )?;
    Ok(BaseChoice { fetch, base })
}

/// The base cascade. `fetched` gates the networked `ls-remote` step.
pub fn resolve(
    git: &Git,
    remote: &str,
    cli: Option<&str>,
    config: Option<&str>,
    fetched: bool,
    current_branch: Option<&str>,
) -> Result<ResolvedBase> {
    let r = Resolver { git, remote };
    if let Some(spec) = cli {
        return match r.spec(spec, BaseStep::Cli)? {
            Some(b) => Ok(b),
            None => bail!("--base `{spec}` does not name a commit"),
        };
    }
    if let Some(spec) = config {
        match r.spec(spec, BaseStep::Config)? {
            Some(b) => return Ok(b),
            None => ui::warn(format!(
                "branch.base `{spec}` does not name a commit; trying the default branch"
            )),
        }
    }
    if let Some(name) = r.remote_head()?
        && let Some(b) = r.branch(&name, BaseStep::RemoteHead)?
    {
        return Ok(b);
    }
    if fetched
        && let Some(name) = r.ls_remote_head()?
        && let Some(b) = r.branch(&name, BaseStep::LsRemote)?
    {
        // So the next resolution finds `<remote>/HEAD` without the network.
        let _ = git.output(["remote", "set-head", remote, "--auto"]);
        return Ok(b);
    }
    if let Some(name) = git.config_get("init.defaultBranch")?
        && let Some(b) = r.branch(&name, BaseStep::InitDefaultBranch)?
    {
        return Ok(b);
    }
    for name in ["main", "master"] {
        if let Some(b) = r.branch(name, BaseStep::Conventional)? {
            return Ok(b);
        }
    }
    if let Some(name) = current_branch
        && let Some(b) = r.branch(name, BaseStep::CurrentBranch)?
    {
        return Ok(b);
    }
    bail!("could not determine a base branch; pass --base <ref> or set branch.base")
}

struct Resolver<'a> {
    git: &'a Git,
    remote: &'a str,
}

impl Resolver<'_> {
    fn commit(&self, rev: &str) -> Result<Option<String>> {
        self.git.resolve(&format!("{rev}^{{commit}}"))
    }

    /// A branch name: `<remote>/<name>` when it exists (freshest after a fetch), else local.
    fn branch(&self, name: &str, step: BaseStep) -> Result<Option<ResolvedBase>> {
        let remote_ref = format!("refs/remotes/{}/{name}", self.remote);
        let local_ref = format!("refs/heads/{name}");
        if let Some(oid) = self.commit(&remote_ref)? {
            if let Some(local) = self.commit(&local_ref)? {
                let ahead = self
                    .git
                    .text(["rev-list", "--count", &format!("{oid}..{local}")])?;
                if ahead != "0" {
                    ui::warn(format!(
                        "local {name} has {ahead} commit(s) not on {}/{name}; starting from {}/{name}",
                        self.remote, self.remote
                    ));
                }
            }
            return Ok(Some(ResolvedBase {
                oid,
                label: format!("{}/{name}", self.remote),
                branch: Some(name.to_string()),
                step,
            }));
        }
        if let Some(oid) = self.commit(&local_ref)? {
            return Ok(Some(ResolvedBase {
                oid,
                label: name.to_string(),
                branch: Some(name.to_string()),
                step,
            }));
        }
        Ok(None)
    }

    /// `origin`, `origin/HEAD`, `origin/x`, a branch name, or any other commit-ish.
    fn spec(&self, spec: &str, step: BaseStep) -> Result<Option<ResolvedBase>> {
        let head_alias = format!("{}/HEAD", self.remote);
        if spec == self.remote || spec == head_alias {
            return match self.remote_head()? {
                Some(name) => self.branch(&name, step),
                None => Ok(None),
            };
        }
        if let Some(name) = spec.strip_prefix(&format!("{}/", self.remote))
            && let Some(oid) = self.commit(&format!("refs/remotes/{spec}"))?
        {
            return Ok(Some(ResolvedBase {
                oid,
                label: spec.to_string(),
                branch: Some(name.to_string()),
                step,
            }));
        }
        let name = spec.strip_prefix("refs/heads/").unwrap_or(spec);
        if let Some(b) = self.branch(name, step)? {
            return Ok(Some(b));
        }
        Ok(self.commit(spec)?.map(|oid| ResolvedBase {
            oid,
            label: spec.to_string(),
            branch: None,
            step,
        }))
    }

    fn remote_head(&self) -> Result<Option<String>> {
        let out = self.git.output([
            "symbolic-ref",
            "-q",
            &format!("refs/remotes/{}/HEAD", self.remote),
        ])?;
        if !out.success() {
            return Ok(None);
        }
        let prefix = format!("refs/remotes/{}/", self.remote);
        Ok(out.stdout_text().strip_prefix(&prefix).map(String::from))
    }

    fn ls_remote_head(&self) -> Result<Option<String>> {
        let out = self
            .git
            .output(["ls-remote", "--symref", self.remote, "HEAD"])?;
        if !out.success() {
            return Ok(None);
        }
        Ok(parse_symref(&out.stdout_text()))
    }
}

/// The branch from `ls-remote --symref` output (`ref: refs/heads/main\tHEAD`).
fn parse_symref(text: &str) -> Option<String> {
    text.lines().find_map(|l| {
        l.strip_prefix("ref: refs/heads/")
            .and_then(|rest| rest.split('\t').next())
            .map(String::from)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempRepo;

    #[test]
    fn parses_symref() {
        assert_eq!(
            parse_symref("ref: refs/heads/trunk\tHEAD\nabc\tHEAD\n").as_deref(),
            Some("trunk")
        );
        assert_eq!(parse_symref("abc\tHEAD"), None);
    }

    #[test]
    fn cascade_without_remote() {
        let t = TempRepo::new();
        let git = Git::new(t.main());
        let main_oid = t.git(&t.main(), &["rev-parse", "main"]);
        t.git(&t.main(), &["branch", "develop"]);
        t.git(&t.main(), &["tag", "v1"]);

        let b = resolve(&git, "origin", None, None, false, None).unwrap();
        assert_eq!(b.step, BaseStep::InitDefaultBranch);
        assert_eq!(
            (b.label.as_str(), b.oid.as_str()),
            ("main", main_oid.as_str())
        );

        let b = resolve(&git, "origin", Some("v1"), None, false, None).unwrap();
        assert_eq!((b.step, b.branch.as_deref()), (BaseStep::Cli, None));
        let b = resolve(&git, "origin", None, Some("develop"), false, None).unwrap();
        assert_eq!(
            (b.step, b.branch.as_deref()),
            (BaseStep::Config, Some("develop"))
        );
        let b = resolve(&git, "origin", None, Some("nope"), false, None).unwrap();
        assert_eq!(b.step, BaseStep::InitDefaultBranch);
        assert!(resolve(&git, "origin", Some("nope"), None, false, None).is_err());

        // Without main/master or init.defaultBranch, the current branch is the last resort.
        t.git(&t.main(), &["branch", "-m", "main", "trunk"]);
        let b = resolve(&git, "origin", None, None, false, Some("trunk")).unwrap();
        assert_eq!(b.step, BaseStep::CurrentBranch);
        assert!(resolve(&git, "origin", None, None, false, None).is_err());
        t.git(&t.main(), &["branch", "master"]);
        assert_eq!(
            resolve(&git, "origin", None, None, false, None)
                .unwrap()
                .step,
            BaseStep::Conventional
        );
    }

    #[test]
    fn remote_refs_are_preferred_and_resolve_to_local_names() {
        let t = TempRepo::new();
        let git = Git::new(t.main());
        let first = t.git(&t.main(), &["rev-parse", "HEAD"]);
        let second = t.commit(&t.main(), "b.txt", "b\n", "local only");
        t.git(
            &t.main(),
            &["update-ref", "refs/remotes/origin/main", &first],
        );
        t.git(
            &t.main(),
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        );

        let b = resolve(&git, "origin", None, None, false, None).unwrap();
        assert_eq!(b.step, BaseStep::RemoteHead);
        assert_eq!(b.label, "origin/main");
        assert_eq!(b.oid, first);
        assert_eq!(b.branch.as_deref(), Some("main"));

        for spec in [
            "origin",
            "origin/HEAD",
            "origin/main",
            "main",
            "refs/heads/main",
        ] {
            let b = resolve(&git, "origin", Some(spec), None, false, None).unwrap();
            assert_eq!(b.branch.as_deref(), Some("main"), "{spec}");
            assert_eq!(b.oid, first, "{spec}");
        }
        let b = resolve(&git, "origin", Some(&second), None, false, None).unwrap();
        assert_eq!(b.branch, None);
    }
}
