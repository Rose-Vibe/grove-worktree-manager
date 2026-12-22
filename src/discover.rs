//! Finding the root, the repo and the current checkout from cwd and `--root`/`--repo`.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use serde::Serialize;

use crate::cli::GlobalArgs;
use crate::config::{
    self, AutoTrust, REPO_FILE, ROOT_FILE, RepoFile, Resolved, RootFile, Settings,
};
use crate::git::Git;
use crate::hooks::HookEnv;
use crate::paths;
use crate::trust::{self, Kind};

#[derive(Debug, Clone)]
pub struct Root {
    /// The dir containing `grove.root.toml`.
    pub config_dir: PathBuf,
    pub config_path: PathBuf,
    /// The dir holding repo dirs (`repos`, relative to `config_dir`).
    pub repos_dir: PathBuf,
    pub file: RootFile,
}

impl Root {
    /// Loads `<config_dir>/grove.root.toml`; an error if it isn't trusted.
    pub fn load(config_dir: &Path) -> Result<Root> {
        Root::load_trusted(config_dir)?.ok_or_else(|| untrusted_error(&config_dir.join(ROOT_FILE)))
    }

    /// `None` if the file isn't trusted. What a root file says can't change its own trust.
    fn load_trusted(config_dir: &Path) -> Result<Option<Root>> {
        let config_path = config_dir.join(ROOT_FILE);
        let Some(text) = trust::read(&config_path, Kind::Root, AutoTrust::Untracked)? else {
            return Ok(None);
        };
        let file = config::parse_root_file(&config_path, &text)?;
        let repos_dir = match file.repos.as_deref() {
            Some(rel) => paths::absolutize(Path::new(rel), config_dir),
            None => config_dir.to_path_buf(),
        };
        Ok(Some(Root {
            config_dir: config_dir.to_path_buf(),
            config_path,
            repos_dir,
            file,
        }))
    }

    /// Immediate children of the repos dir with a trusted `grove.repo.toml`, sorted by name.
    pub fn repo_dirs(&self) -> Result<Vec<PathBuf>> {
        let mut out = Vec::new();
        for dir in self.marked_dirs()? {
            if read_repo_file(&dir)?.is_some() {
                out.push(dir);
            }
        }
        Ok(out)
    }

    /// [`Root::repo_dirs`] before the trust check.
    fn marked_dirs(&self) -> Result<Vec<PathBuf>> {
        let mut out = Vec::new();
        let entries = fs_err::read_dir(&self.repos_dir)?;
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() && path.join(REPO_FILE).is_file() {
                out.push(path);
            }
        }
        out.sort_by_key(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()));
        Ok(out)
    }

    /// A repo belongs to this root only if its dir is an immediate child of the repos dir.
    pub fn contains_repo(&self, repo_dir: &Path) -> bool {
        repo_dir
            .parent()
            .is_some_and(|parent| paths::eq(parent, &self.repos_dir))
    }

    /// The repo dir named `name` (case-insensitively), if it has a trusted `grove.repo.toml`.
    pub fn find_repo(&self, name: &str) -> Result<Option<PathBuf>> {
        if !self.repos_dir.is_dir() {
            return Ok(None);
        }
        let dir = self.marked_dirs()?.into_iter().find(|d| {
            d.file_name()
                .is_some_and(|n| paths::name_eq(&n.to_string_lossy(), name))
        });
        match dir {
            Some(d) if read_repo_file(&d)?.is_some() => Ok(Some(d)),
            _ => Ok(None),
        }
    }
}

/// How the repo was chosen, for error messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Selection {
    /// `--repo <path>`
    Path,
    /// `--repo <name>` under the root
    Name,
    /// The repo containing cwd
    Cwd,
    /// Enumerated from the root (e.g. `ls` across repos)
    Root,
}

#[derive(Debug, Clone)]
pub struct Repo {
    pub name: String,
    pub dir: PathBuf,
    pub config_path: PathBuf,
    pub file: RepoFile,
    /// Only set when the repo dir is an immediate child of the root's repos dir.
    pub root: Option<Root>,
    pub resolved: Resolved,
    pub main: PathBuf,
    pub worktrees_dir: PathBuf,
    pub warnings: Vec<String>,
    pub selection: Selection,
    /// The repo containing cwd, when it differs from the selected one.
    pub cwd_repo: Option<PathBuf>,
}

impl Repo {
    /// Loads `<dir>/grove.repo.toml` and resolves settings against `root` (found by walking up
    /// from `dir` when `None`). An error if the repo file isn't trusted.
    pub fn load(dir: &Path, root: Option<Root>, selection: Selection) -> Result<Repo> {
        let dir = paths::absolutize(dir, Path::new("."));
        let config_path = dir.join(REPO_FILE);
        let text = read_repo_file(&dir)?.ok_or_else(|| untrusted_error(&config_path))?;
        let file = config::parse_repo_file(&config_path, &text)?;
        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .with_context(|| format!("{} has no dir name", dir.display()))?;

        let mut warnings = Vec::new();
        let root = match root {
            Some(r) => Some(r),
            None => find_root(&dir)?,
        };
        let root = match root {
            Some(r) if r.contains_repo(&dir) => Some(r),
            Some(r) => {
                warnings.push(format!(
                    "ignoring root {}: {} is not an immediate child of its repos dir {}",
                    r.config_path.display(),
                    dir.display(),
                    r.repos_dir.display()
                ));
                None
            }
            None => None,
        };

        let resolved = config::resolve(Some(&file), root.as_ref().map(|r| &r.file))?;
        let main_name = resolved
            .settings
            .repo
            .main
            .clone()
            .unwrap_or_else(|| name.clone());
        let main = dir.join(main_name);
        let worktrees_dir = dir.join(&resolved.settings.repo.worktrees_dir);
        Ok(Repo {
            name,
            dir,
            config_path,
            file,
            root,
            resolved,
            main,
            worktrees_dir,
            warnings,
            selection,
            cwd_repo: None,
        })
    }

    /// A plain git repo with no grove config, for hook mode: the main checkout doubles as the
    /// repo dir, built-in defaults apply, and worktrees live in `.claude/worktrees` like Claude
    /// Code's own.
    pub fn unconfigured(main: &Path) -> Result<Repo> {
        let main = paths::normalize(main);
        let name = main
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .with_context(|| format!("{} has no dir name", main.display()))?;
        Ok(Repo {
            name,
            dir: main.clone(),
            config_path: main.join(REPO_FILE),
            file: RepoFile::default(),
            root: None,
            resolved: config::resolve(None, None)?,
            worktrees_dir: main.join(".claude").join("worktrees"),
            main,
            warnings: Vec::new(),
            selection: Selection::Path,
            cwd_repo: None,
        })
    }

    pub fn settings(&self) -> &Settings {
        &self.resolved.settings
    }

    /// Git runner in the main checkout.
    pub fn git(&self) -> Git {
        Git::new(&self.main)
    }

    pub fn ensure_main_exists(&self) -> Result<()> {
        if !self.main.join(".git").exists() {
            bail!(
                "main checkout {} is missing or not a git checkout (set `repo.main` in {} if it lives elsewhere)",
                self.main.display(),
                self.config_path.display()
            );
        }
        Ok(())
    }

    /// Explains the choice of repo when cwd is inside a different one.
    pub fn selection_note(&self) -> Option<String> {
        let cwd_repo = self.cwd_repo.as_ref()?;
        let how = match self.selection {
            Selection::Path => "--repo <path>",
            Selection::Name => "--repo <name>",
            Selection::Cwd | Selection::Root => return None,
        };
        Some(format!(
            "using repo {} (from {how}); the current directory is in repo {}",
            self.dir.display(),
            cwd_repo.display()
        ))
    }

    /// The `GROVE_*` values shared by every event for this repo.
    pub fn hook_env(&self) -> HookEnv {
        HookEnv {
            root: self.root.as_ref().map(|r| r.repos_dir.clone()),
            repo: self.name.clone(),
            repo_dir: self.dir.clone(),
            main: self.main.clone(),
            ..Default::default()
        }
    }
}

fn untrusted_error(path: &Path) -> anyhow::Error {
    anyhow::anyhow!("{} is not trusted (see `grove trust`)", path.display())
}

/// Ancestors of `start` (inclusive) containing `marker`, nearest first.
fn find_up<'a>(start: &'a Path, marker: &'a str) -> impl Iterator<Item = &'a Path> {
    start
        .ancestors()
        .filter(move |dir| dir.join(marker).is_file())
}

/// The nearest trusted root at or above `start`.
pub fn find_root(start: &Path) -> Result<Option<Root>> {
    for dir in find_up(start, ROOT_FILE) {
        if let Some(root) = Root::load_trusted(dir)? {
            return Ok(Some(root));
        }
    }
    Ok(None)
}

/// Which rule covers `<dir>/grove.repo.toml`: its root's `trust-repos`. A root speaks only for
/// its own repos, so `always` doesn't reach configs inside their checkouts.
pub fn repo_auto_trust(dir: &Path) -> AutoTrust {
    match find_root(dir) {
        Ok(Some(root)) if root.contains_repo(dir) => root.file.trust_repos.unwrap_or_default(),
        Ok(_) => AutoTrust::default(),
        // The rule is unknown, so assume the strictest.
        Err(_) => AutoTrust::Never,
    }
}

/// The text of `<dir>/grove.repo.toml`, or `None` if it isn't trusted.
fn read_repo_file(dir: &Path) -> Result<Option<String>> {
    trust::read(&dir.join(REPO_FILE), Kind::Repo, repo_auto_trust(dir))
}

/// The nearest ancestor of `start` (inclusive) with a trusted `grove.repo.toml`.
fn find_repo_up(start: &Path) -> Result<Option<PathBuf>> {
    for dir in find_up(start, REPO_FILE) {
        if read_repo_file(dir)?.is_some() {
            return Ok(Some(dir.to_path_buf()));
        }
    }
    Ok(None)
}

/// The repo dir for `start`: the nearest ancestor with a trusted `grove.repo.toml`, else (for worktrees
/// outside the repo dir) the one above the main checkout of the git repo containing `start`.
pub fn find_repo_dir(start: &Path) -> Result<Option<PathBuf>> {
    if let Some(dir) = find_repo_up(start)? {
        return Ok(Some(dir));
    }
    match main_checkout_of(start)? {
        Some(main) => find_repo_up(&main),
        None => Ok(None),
    }
}

/// The main checkout of the (non-bare) git repo containing `dir`, if any.
pub fn main_checkout_of(dir: &Path) -> Result<Option<PathBuf>> {
    if !dir.is_dir() {
        return Ok(None);
    }
    let out = Git::new(dir).output(["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
    if !out.success() {
        return Ok(None);
    }
    let common = paths::normalize(Path::new(&out.stdout_text()));
    if common.file_name().is_some_and(|n| n == ".git") {
        Ok(common.parent().map(Path::to_path_buf))
    } else {
        Ok(None)
    }
}

/// Everything discovered for one invocation.
#[derive(Debug)]
pub struct Context {
    pub cwd: PathBuf,
    /// From `--root`, else the selected repo's root, else walking up from cwd.
    pub root: Option<Root>,
    pub repo: Option<Repo>,
    /// True when `--root` was passed.
    pub explicit_root: bool,
}

impl Context {
    pub fn discover(global: &GlobalArgs) -> Result<Context> {
        let cwd = std::env::current_dir().context("reading the current directory")?;
        let cwd = paths::canonicalize(&cwd).unwrap_or(cwd);
        Context::discover_from(&cwd, global)
    }

    pub fn discover_from(cwd: &Path, global: &GlobalArgs) -> Result<Context> {
        let flag_root =
            match &global.root {
                Some(p) => {
                    let p = paths::absolutize(p, cwd);
                    Some(find_root(&p)?.with_context(|| {
                        format!("no {ROOT_FILE} found at or above {}", p.display())
                    })?)
                }
                None => None,
            };
        let cwd_repo_dir = find_repo_dir(cwd)?;
        let lookup_root = match &flag_root {
            Some(r) => Some(r.clone()),
            None => find_root(cwd)?,
        };

        let (repo_dir, selection) = match global.repo.as_deref() {
            Some(spec) => {
                let as_path = paths::absolutize(Path::new(spec), cwd);
                if as_path.exists() {
                    let dir = find_repo_dir(&as_path)?.with_context(|| {
                        format!("no {REPO_FILE} found at or above {}", as_path.display())
                    })?;
                    (Some(dir), Selection::Path)
                } else if let Some(root) = &lookup_root {
                    let dir = root.find_repo(spec)?.with_context(|| {
                        format!(
                            "no repo named `{spec}` under root {}",
                            root.repos_dir.display()
                        )
                    })?;
                    (Some(dir), Selection::Name)
                } else {
                    bail!(
                        "`--repo {spec}` is not an existing path, and no root ({ROOT_FILE}) was found to look the name up in"
                    );
                }
            }
            None => (cwd_repo_dir.clone(), Selection::Cwd),
        };

        let repo = match repo_dir {
            Some(dir) => {
                let mut repo = Repo::load(&dir, flag_root.clone(), selection)?;
                if selection != Selection::Cwd
                    && let Some(cwd_dir) = &cwd_repo_dir
                    && !paths::eq(cwd_dir, &repo.dir)
                {
                    repo.cwd_repo = Some(cwd_dir.clone());
                }
                Some(repo)
            }
            None => None,
        };

        let root = match (&flag_root, &repo) {
            (Some(r), _) => Some(r.clone()),
            (None, Some(repo)) if repo.root.is_some() => repo.root.clone(),
            _ => lookup_root,
        };

        Ok(Context {
            cwd: cwd.to_path_buf(),
            root,
            repo,
            explicit_root: global.root.is_some(),
        })
    }

    pub fn require_repo(&self) -> Result<&Repo> {
        self.repo.as_ref().with_context(|| {
            format!(
                "no repo selected; either:\n  - run inside a repo dir (one containing {REPO_FILE}) or one of its checkouts\n  - pass --repo <path>\n  - pass --repo <name> under a root ({ROOT_FILE})"
            )
        })
    }

    pub fn require_root(&self) -> Result<&Root> {
        self.root.as_ref().with_context(|| {
            format!("no root found; run inside a dir under a {ROOT_FILE}, or pass --root <path>")
        })
    }

    /// A repo by name: under the root if there is one, else the selected repo if its name matches.
    pub fn repo_by_name(&self, name: &str) -> Result<Repo> {
        if let Some(root) = &self.root
            && let Some(dir) = root.find_repo(name)?
        {
            return Repo::load(&dir, Some(root.clone()), Selection::Name);
        }
        if let Some(repo) = &self.repo
            && paths::name_eq(&repo.name, name)
        {
            return Ok(repo.clone());
        }
        match &self.root {
            Some(root) => bail!("no repo named `{name}` under {}", root.repos_dir.display()),
            None => bail!("no repo named `{name}` (no root found to look it up in)"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempRepo;

    fn global(repo: Option<&str>, root: Option<&Path>) -> GlobalArgs {
        GlobalArgs {
            repo: repo.map(String::from),
            root: root.map(Path::to_path_buf),
            ..Default::default()
        }
    }

    #[test]
    fn finds_repo_from_main_worktree_and_repo_dir() {
        let t = TempRepo::new();
        let wt = t.add_worktree("feat", "feat");
        std::fs::create_dir_all(wt.join("src")).unwrap();
        for start in [t.repo_dir(), t.main(), wt.join("src")] {
            let ctx = Context::discover_from(&start, &global(None, None)).unwrap();
            let repo = ctx.require_repo().unwrap();
            assert!(paths::eq(&repo.dir, &t.repo_dir()), "{start:?}");
            assert_eq!(repo.name, "alpha");
            assert!(paths::eq(&repo.main, &t.main()));
            assert!(paths::eq(
                &repo.worktrees_dir,
                &t.repo_dir().join("worktrees")
            ));
            assert!(ctx.root.is_none());
        }
    }

    #[test]
    fn foreign_worktree_resolves_through_git_common_dir() {
        let t = TempRepo::new();
        let foreign = t.dir().join("elsewhere").join("x");
        t.git(
            &t.main(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "x",
                foreign.to_str().unwrap(),
            ],
        );
        let ctx = Context::discover_from(&foreign, &global(None, None)).unwrap();
        assert!(paths::eq(&ctx.require_repo().unwrap().dir, &t.repo_dir()));
    }

    #[test]
    fn nothing_found_outside() {
        let t = TempRepo::new();
        let outside = t.dir().join("out");
        std::fs::create_dir_all(&outside).unwrap();
        let ctx = Context::discover_from(&outside, &global(None, None)).unwrap();
        assert!(ctx.repo.is_none());
        let err = ctx.require_repo().unwrap_err().to_string();
        assert!(err.contains("--repo <name>"), "{err}");
        assert!(ctx.require_root().is_err());
    }

    #[test]
    fn root_with_repos_subdir_and_membership() {
        let t = TempRepo::new();
        // <tmp>/grove.root.toml with repos = "." makes <tmp> the repos dir, so alpha is a member.
        std::fs::write(
            t.dir().join(ROOT_FILE),
            "[branch]\nformat = \"me/{name}\"\n",
        )
        .unwrap();
        let ctx = Context::discover_from(&t.main(), &global(None, None)).unwrap();
        let repo = ctx.require_repo().unwrap();
        assert!(repo.root.is_some());
        assert_eq!(repo.settings().branch.format, "me/{name}");
        assert!(repo.warnings.is_empty());

        // With repos = "repos", alpha is not a member: root ignored with a warning.
        std::fs::write(t.dir().join(ROOT_FILE), "repos = \"repos\"\n").unwrap();
        let ctx = Context::discover_from(&t.main(), &global(None, None)).unwrap();
        let repo = ctx.require_repo().unwrap();
        assert!(repo.root.is_none());
        assert_eq!(repo.warnings.len(), 1);
        assert_eq!(repo.settings().branch.format, "{name}");
        assert!(paths::eq(
            &ctx.root.as_ref().unwrap().repos_dir,
            &t.dir().join("repos")
        ));
    }

    #[test]
    fn repo_flag_by_name_and_path() {
        let t = TempRepo::new();
        std::fs::write(t.dir().join(ROOT_FILE), "").unwrap();
        let other = t.dir().join("beta");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join(REPO_FILE), "").unwrap();

        // From inside alpha, --repo beta (a name) wins and the note explains it.
        let ctx = Context::discover_from(&t.main(), &global(Some("beta"), None)).unwrap();
        let repo = ctx.require_repo().unwrap();
        assert_eq!(repo.name, "beta");
        assert_eq!(repo.selection, Selection::Name);
        assert!(repo.selection_note().unwrap().contains("alpha"));

        // A path is walked up from.
        let ctx = Context::discover_from(t.dir(), &global(Some("alpha/alpha"), None)).unwrap();
        let repo = ctx.require_repo().unwrap();
        assert_eq!(repo.name, "alpha");
        assert_eq!(repo.selection, Selection::Path);
        assert!(repo.selection_note().is_none());

        let err = Context::discover_from(t.dir(), &global(Some("nope"), None)).unwrap_err();
        assert!(err.to_string().contains("no repo named `nope`"), "{err}");
    }

    #[test]
    fn explicit_root_flag() {
        let t = TempRepo::new();
        let elsewhere = t.dir().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        assert!(Context::discover_from(&elsewhere, &global(None, Some(&elsewhere))).is_err());
        std::fs::write(t.dir().join(ROOT_FILE), "").unwrap();
        let ctx =
            Context::discover_from(&elsewhere, &global(Some("alpha"), Some(t.dir()))).unwrap();
        assert_eq!(ctx.require_repo().unwrap().name, "alpha");
        assert!(ctx.explicit_root);
        let by_name = ctx.repo_by_name("ALPHA").unwrap();
        assert_eq!(by_name.name, "alpha");
    }

    #[test]
    fn custom_main_and_worktrees_dir() {
        let t = TempRepo::new();
        std::fs::write(
            t.repo_dir().join(REPO_FILE),
            "[repo]\nmain = \"alpha\"\nworktrees-dir = \"wts\"\n",
        )
        .unwrap();
        let repo = Repo::load(&t.repo_dir(), None, Selection::Cwd).unwrap();
        assert!(paths::eq(&repo.worktrees_dir, &t.repo_dir().join("wts")));
        repo.ensure_main_exists().unwrap();
        std::fs::write(t.repo_dir().join(REPO_FILE), "[repo]\nmain = \"gone\"\n").unwrap();
        let repo = Repo::load(&t.repo_dir(), None, Selection::Cwd).unwrap();
        assert!(repo.ensure_main_exists().is_err());
    }
}
