//! `grove.repo.toml` / `grove.root.toml` parsing and resolution into [`Settings`].
//!
//! Values merge repo file -> root file -> built-in defaults. Lists replace, except hook lists,
//! which concatenate root then repo when `hooks.inherit` is true.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Component, Path};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::hooks::HookEvent;

pub const REPO_FILE: &str = "grove.repo.toml";
pub const ROOT_FILE: &str = "grove.root.toml";

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct RepoFile {
    pub repo: Option<RepoSection>,
    pub branch: Option<BranchSection>,
    pub worktree: Option<WorktreeSection>,
    pub wip: Option<WipSection>,
    pub prune: Option<PruneSection>,
    pub merge: Option<MergeSection>,
    pub hooks: Option<HooksSection>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct RootFile {
    /// Repos dir, relative to the root file's dir.
    pub repos: Option<String>,
    /// Which of this root's repo files to use without asking.
    pub trust_repos: Option<AutoTrust>,
    pub repo: Option<RepoSection>,
    pub branch: Option<BranchSection>,
    pub worktree: Option<WorktreeSection>,
    pub wip: Option<WipSection>,
    pub prune: Option<PruneSection>,
    pub merge: Option<MergeSection>,
    pub hooks: Option<HooksSection>,
}

/// When a config file is trusted without asking (see [`crate::trust`]).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AutoTrust {
    Always,
    /// When git doesn't track it.
    #[default]
    Untracked,
    Never,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct RepoSection {
    /// Repo file only.
    pub main: Option<String>,
    pub worktrees_dir: Option<String>,
    pub relative_paths: Option<bool>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct BranchSection {
    pub format: Option<String>,
    /// Repo file only.
    pub base: Option<String>,
    pub fetch: Option<bool>,
    pub remote: Option<String>,
    pub auto_delete: Option<AutoDelete>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct WorktreeSection {
    pub include: Option<Vec<String>>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct WipSection {
    pub branch: Option<String>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct PruneSection {
    pub min_age: Option<String>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct MergeSection {
    pub mode: Option<MergeMode>,
    pub remove: Option<bool>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct HooksSection {
    pub inherit: Option<bool>,
    pub before_worktree_create: Option<Vec<Hook>>,
    pub after_worktree_create: Option<Vec<Hook>>,
    pub before_worktree_remove: Option<Vec<Hook>>,
    pub after_worktree_remove: Option<Vec<Hook>>,
    pub before_repo_rename: Option<Vec<Hook>>,
    pub after_repo_rename: Option<Vec<Hook>>,
    pub before_repo_remove: Option<Vec<Hook>>,
    pub after_repo_remove: Option<Vec<Hook>>,
    pub shell: Option<Vec<String>>,
}

impl HooksSection {
    pub fn list(&self, event: HookEvent) -> Option<&Vec<Hook>> {
        match event {
            HookEvent::BeforeWorktreeCreate => self.before_worktree_create.as_ref(),
            HookEvent::AfterWorktreeCreate => self.after_worktree_create.as_ref(),
            HookEvent::BeforeWorktreeRemove => self.before_worktree_remove.as_ref(),
            HookEvent::AfterWorktreeRemove => self.after_worktree_remove.as_ref(),
            HookEvent::BeforeRepoRename => self.before_repo_rename.as_ref(),
            HookEvent::AfterRepoRename => self.after_repo_rename.as_ref(),
            HookEvent::BeforeRepoRemove => self.before_repo_remove.as_ref(),
            HookEvent::AfterRepoRemove => self.after_repo_remove.as_ref(),
        }
    }
}

/// A hook entry: a string runs through `hooks.shell`; an array runs as argv with no shell.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Hook {
    Shell(String),
    Argv(Vec<String>),
}

impl fmt::Display for Hook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Hook::Shell(s) => f.write_str(s),
            Hook::Argv(v) => write!(f, "{}", serde_json::to_string(v).unwrap_or_default()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AutoDelete {
    /// Only branches grove created (`branch.<b>.grove-created`).
    Created,
    Never,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum MergeMode {
    FfOnly,
    Merge,
}

fn parse_toml<T: serde::de::DeserializeOwned>(path: &Path, text: &str) -> Result<T> {
    toml::from_str(text).map_err(|e| anyhow::anyhow!("invalid {}:\n{e}", path.display()))
}

/// Parses text from [`crate::trust::read`]; `path` is for error messages.
pub fn parse_repo_file(path: &Path, text: &str) -> Result<RepoFile> {
    let file: RepoFile = parse_toml(path, text)?;
    if let Some(main) = file.repo.as_ref().and_then(|r| r.main.as_deref()) {
        validate_dir_name(main).with_context(|| format!("repo.main in {}", path.display()))?;
    }
    validate_sections(
        path,
        file.repo.as_ref(),
        file.hooks.as_ref(),
        file.prune.as_ref(),
    )?;
    Ok(file)
}

/// Parses text from [`crate::trust::read`]; `path` is for error messages.
pub fn parse_root_file(path: &Path, text: &str) -> Result<RootFile> {
    let file: RootFile = parse_toml(path, text)?;
    if file.repo.as_ref().is_some_and(|r| r.main.is_some()) {
        bail!(
            "`repo.main` is only valid in {REPO_FILE} (found in {})",
            path.display()
        );
    }
    if file.branch.as_ref().is_some_and(|b| b.base.is_some()) {
        bail!(
            "`branch.base` is only valid in {REPO_FILE}, since one base rarely suits every repo (found in {})",
            path.display()
        );
    }
    if let Some(repos) = &file.repos {
        validate_relative_dir(repos, true)
            .with_context(|| format!("repos in {}", path.display()))?;
    }
    validate_sections(
        path,
        file.repo.as_ref(),
        file.hooks.as_ref(),
        file.prune.as_ref(),
    )?;
    Ok(file)
}

fn validate_sections(
    path: &Path,
    repo: Option<&RepoSection>,
    hooks: Option<&HooksSection>,
    prune: Option<&PruneSection>,
) -> Result<()> {
    let ctx = || format!("in {}", path.display());
    if let Some(dir) = repo.and_then(|r| r.worktrees_dir.as_deref()) {
        validate_relative_dir(dir, false)
            .with_context(|| format!("repo.worktrees-dir {}", ctx()))?;
    }
    if let Some(age) = prune.and_then(|p| p.min_age.as_deref()) {
        parse_duration(age).with_context(|| format!("prune.min-age {}", ctx()))?;
    }
    if let Some(hooks) = hooks {
        if hooks.shell.as_ref().is_some_and(std::vec::Vec::is_empty) {
            bail!("hooks.shell must not be empty {}", ctx());
        }
        for event in HookEvent::ALL {
            for hook in hooks.list(event).into_iter().flatten() {
                if let Hook::Argv(argv) = hook
                    && argv.first().is_none_or(std::string::String::is_empty)
                {
                    bail!(
                        "hooks.{}: an argv hook needs a program as its first element {}",
                        event.as_str(),
                        ctx()
                    );
                }
            }
        }
    }
    Ok(())
}

fn validate_dir_name(name: &str) -> Result<()> {
    let p = Path::new(name);
    let mut comps = p.components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => bail!("`{name}` must be a single directory name"),
    }
}

pub fn validate_relative_dir(dir: &str, allow_dot: bool) -> Result<()> {
    let p = Path::new(dir);
    if dir.is_empty() || p.is_absolute() || p.has_root() {
        bail!("`{dir}` must be a relative path");
    }
    for c in p.components() {
        match c {
            Component::Normal(_) => {}
            Component::CurDir if allow_dot => {}
            _ => bail!("`{dir}` must not contain `..` or `.`"),
        }
    }
    Ok(())
}

/// Parses `90s`, `10m`, `1h30m`, `2d`, `1w`, or `0`.
pub fn parse_duration(s: &str) -> Result<Duration> {
    let s = s.trim();
    if s == "0" {
        return Ok(Duration::ZERO);
    }
    if s.is_empty() {
        bail!("empty duration");
    }
    let mut total: u64 = 0;
    let mut num = String::new();
    for c in s.chars() {
        if c.is_ascii_digit() {
            num.push(c);
            continue;
        }
        let unit = match c {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86_400,
            'w' => 604_800,
            _ => bail!("invalid duration `{s}`: unknown unit `{c}` (use s, m, h, d or w)"),
        };
        let n: u64 = num
            .parse()
            .with_context(|| format!("invalid duration `{s}`: expected a number before `{c}`"))?;
        total = n
            .checked_mul(unit)
            .and_then(|v| total.checked_add(v))
            .with_context(|| format!("duration `{s}` is too large"))?;
        num.clear();
    }
    if !num.is_empty() {
        bail!("invalid duration `{s}`: `{num}` needs a unit (s, m, h, d or w)");
    }
    Ok(Duration::from_secs(total))
}

pub fn format_duration(d: Duration) -> String {
    let mut secs = d.as_secs();
    if secs == 0 {
        return "0".into();
    }
    let mut out = String::new();
    for (unit, size) in [
        ("w", 604_800),
        ("d", 86_400),
        ("h", 3600),
        ("m", 60),
        ("s", 1),
    ] {
        if secs >= size {
            out.push_str(&format!("{}{unit}", secs / size));
            secs %= size;
        }
    }
    out
}

/// A duration that serializes as text like `10m`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Age(pub Duration);

impl Serialize for Age {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&format_duration(self.0))
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct Settings {
    pub repo: RepoSettings,
    pub branch: BranchSettings,
    pub worktree: WorktreeSettings,
    pub wip: WipSettings,
    pub prune: PruneSettings,
    pub merge: MergeSettings,
    pub hooks: HookSettings,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct RepoSettings {
    /// `None` means the main checkout dir is named after the repo dir.
    pub main: Option<String>,
    pub worktrees_dir: String,
    pub relative_paths: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct BranchSettings {
    pub format: String,
    /// `None` means the default-branch cascade.
    pub base: Option<String>,
    pub fetch: bool,
    pub remote: String,
    pub auto_delete: AutoDelete,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct WorktreeSettings {
    pub include: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct WipSettings {
    pub branch: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct PruneSettings {
    pub min_age: Age,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct MergeSettings {
    pub mode: MergeMode,
    pub remove: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct HookSettings {
    pub inherit: bool,
    pub before_worktree_create: Vec<Hook>,
    pub after_worktree_create: Vec<Hook>,
    pub before_worktree_remove: Vec<Hook>,
    pub after_worktree_remove: Vec<Hook>,
    pub before_repo_rename: Vec<Hook>,
    pub after_repo_rename: Vec<Hook>,
    pub before_repo_remove: Vec<Hook>,
    pub after_repo_remove: Vec<Hook>,
    /// `None` means the platform default (Git's `sh` on Windows, `sh -c` elsewhere).
    pub shell: Option<Vec<String>>,
}

impl HookSettings {
    pub fn list(&self, event: HookEvent) -> &[Hook] {
        match event {
            HookEvent::BeforeWorktreeCreate => &self.before_worktree_create,
            HookEvent::AfterWorktreeCreate => &self.after_worktree_create,
            HookEvent::BeforeWorktreeRemove => &self.before_worktree_remove,
            HookEvent::AfterWorktreeRemove => &self.after_worktree_remove,
            HookEvent::BeforeRepoRename => &self.before_repo_rename,
            HookEvent::AfterRepoRename => &self.after_repo_rename,
            HookEvent::BeforeRepoRemove => &self.before_repo_remove,
            HookEvent::AfterRepoRemove => &self.after_repo_remove,
        }
    }

    fn list_mut(&mut self, event: HookEvent) -> &mut Vec<Hook> {
        match event {
            HookEvent::BeforeWorktreeCreate => &mut self.before_worktree_create,
            HookEvent::AfterWorktreeCreate => &mut self.after_worktree_create,
            HookEvent::BeforeWorktreeRemove => &mut self.before_worktree_remove,
            HookEvent::AfterWorktreeRemove => &mut self.after_worktree_remove,
            HookEvent::BeforeRepoRename => &mut self.before_repo_rename,
            HookEvent::AfterRepoRename => &mut self.after_repo_rename,
            HookEvent::BeforeRepoRemove => &mut self.before_repo_remove,
            HookEvent::AfterRepoRemove => &mut self.after_repo_remove,
        }
    }
}

/// Where a resolved value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Source {
    Default,
    Root,
    Repo,
    /// A hook list concatenated from both files.
    RootAndRepo,
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Source::Default => "default",
            Source::Root => "root",
            Source::Repo => "repo",
            Source::RootAndRepo => "root+repo",
        })
    }
}

#[derive(Debug, Clone)]
pub struct Resolved {
    pub settings: Settings,
    /// Keyed by dotted setting name, e.g. `branch.format`.
    pub sources: BTreeMap<String, Source>,
}

pub const DEFAULT_WORKTREES_DIR: &str = "worktrees";
pub const DEFAULT_INCLUDE: &[&str] = &["CLAUDE.local.md", ".claude/settings.local.json"];

/// Merges repo -> root -> defaults. `repo` is `None` when resolving for a root on its own.
pub fn resolve(repo: Option<&RepoFile>, root: Option<&RootFile>) -> Result<Resolved> {
    let mut sources = BTreeMap::new();

    macro_rules! pick {
        ($key:literal, $section:ident . $field:ident, $default:expr) => {{
            let from_repo = repo
                .and_then(|f| f.$section.as_ref())
                .and_then(|s| s.$field.clone());
            let from_root = root
                .and_then(|f| f.$section.as_ref())
                .and_then(|s| s.$field.clone());
            if let Some(v) = from_repo {
                sources.insert($key.to_string(), Source::Repo);
                v
            } else if let Some(v) = from_root {
                sources.insert($key.to_string(), Source::Root);
                v
            } else {
                sources.insert($key.to_string(), Source::Default);
                $default
            }
        }};
    }

    let main = repo
        .and_then(|f| f.repo.as_ref())
        .and_then(|r| r.main.clone());
    sources.insert(
        "repo.main".into(),
        if main.is_some() {
            Source::Repo
        } else {
            Source::Default
        },
    );
    let base = repo
        .and_then(|f| f.branch.as_ref())
        .and_then(|b| b.base.clone());
    sources.insert(
        "branch.base".into(),
        if base.is_some() {
            Source::Repo
        } else {
            Source::Default
        },
    );

    let min_age_text: String = pick!("prune.min-age", prune.min_age, "10m".to_string());
    let min_age = Age(parse_duration(&min_age_text).context("prune.min-age")?);

    let inherit = pick!("hooks.inherit", hooks.inherit, true);
    let shell: Vec<String> = pick!("hooks.shell", hooks.shell, Vec::new());
    let mut hooks = HookSettings {
        inherit,
        shell: (!shell.is_empty()).then_some(shell),
        ..Default::default()
    };
    let repo_hooks = repo.and_then(|f| f.hooks.as_ref());
    let root_hooks = root.and_then(|f| f.hooks.as_ref());
    // Without a repo file there is nothing to opt out of inheriting.
    let use_root = inherit || repo.is_none();
    for event in HookEvent::ALL {
        let from_root = if use_root {
            root_hooks.and_then(|h| h.list(event))
        } else {
            None
        };
        let from_repo = repo_hooks.and_then(|h| h.list(event));
        let source = match (from_root.is_some(), from_repo.is_some()) {
            (true, true) => Source::RootAndRepo,
            (true, false) => Source::Root,
            (false, true) => Source::Repo,
            (false, false) => Source::Default,
        };
        let list = hooks.list_mut(event);
        list.extend(from_root.into_iter().flatten().cloned());
        list.extend(from_repo.into_iter().flatten().cloned());
        sources.insert(format!("hooks.{}", event.as_str()), source);
    }

    let settings = Settings {
        repo: RepoSettings {
            main,
            worktrees_dir: pick!(
                "repo.worktrees-dir",
                repo.worktrees_dir,
                DEFAULT_WORKTREES_DIR.to_string()
            ),
            relative_paths: pick!("repo.relative-paths", repo.relative_paths, false),
        },
        branch: BranchSettings {
            format: pick!("branch.format", branch.format, "{name}".to_string()),
            base,
            fetch: pick!("branch.fetch", branch.fetch, true),
            remote: pick!("branch.remote", branch.remote, "origin".to_string()),
            auto_delete: pick!(
                "branch.auto-delete",
                branch.auto_delete,
                AutoDelete::Created
            ),
        },
        worktree: WorktreeSettings {
            include: pick!(
                "worktree.include",
                worktree.include,
                DEFAULT_INCLUDE
                    .iter()
                    .map(std::string::ToString::to_string)
                    .collect()
            ),
        },
        wip: WipSettings {
            branch: pick!("wip.branch", wip.branch, "wip/{branch}".to_string()),
        },
        prune: PruneSettings { min_age },
        merge: MergeSettings {
            mode: pick!("merge.mode", merge.mode, MergeMode::FfOnly),
            remove: pick!("merge.remove", merge.remove, true),
        },
        hooks,
    };
    Ok(Resolved { settings, sources })
}

impl Settings {
    /// Built-in defaults only, for repos without grove config (the Claude hook fallback).
    pub fn defaults() -> Settings {
        resolve(None, None)
            .expect("defaults always resolve")
            .settings
    }

    /// `branch.format` with `{name}` substituted.
    pub fn branch_for(&self, name: &str) -> String {
        self.branch.format.replace("{name}", name)
    }

    /// `wip.branch` with `{branch}` substituted.
    pub fn wip_branch_for(&self, branch: &str) -> String {
        self.wip.branch.replace("{branch}", branch)
    }
}

/// Flattens settings into `(dotted key, JSON value)` pairs, sorted by key.
pub fn flatten(settings: &Settings) -> Vec<(String, serde_json::Value)> {
    fn walk(prefix: &str, v: serde_json::Value, out: &mut Vec<(String, serde_json::Value)>) {
        match v {
            serde_json::Value::Object(map) => {
                for (k, v) in map {
                    let key = if prefix.is_empty() {
                        k
                    } else {
                        format!("{prefix}.{k}")
                    };
                    walk(&key, v, out);
                }
            }
            other => out.push((prefix.to_string(), other)),
        }
    }
    let mut out = Vec::new();
    walk(
        "",
        serde_json::to_value(settings).expect("settings serialize"),
        &mut out,
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_repo_file(path: &Path) -> Result<RepoFile> {
        parse_repo_file(path, &fs_err::read_to_string(path)?)
    }

    fn load_root_file(path: &Path) -> Result<RootFile> {
        parse_root_file(path, &fs_err::read_to_string(path)?)
    }

    fn repo(text: &str) -> RepoFile {
        toml::from_str(text).unwrap()
    }

    fn root(text: &str) -> RootFile {
        toml::from_str(text).unwrap()
    }

    fn write(dir: &Path, name: &str, text: &str) -> std::path::PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, text).unwrap();
        p
    }

    #[test]
    fn empty_files_give_defaults() {
        let r = resolve(Some(&repo("")), Some(&root(""))).unwrap();
        let s = &r.settings;
        assert_eq!(s.repo.worktrees_dir, "worktrees");
        assert_eq!(s.repo.main, None);
        assert_eq!(s.branch.format, "{name}");
        assert_eq!(s.branch.remote, "origin");
        assert!(s.branch.fetch);
        assert_eq!(s.branch.auto_delete, AutoDelete::Created);
        assert_eq!(
            s.worktree.include,
            vec!["CLAUDE.local.md", ".claude/settings.local.json"]
        );
        assert_eq!(s.wip.branch, "wip/{branch}");
        assert_eq!(s.prune.min_age, Age(Duration::from_secs(600)));
        assert_eq!(s.merge.mode, MergeMode::FfOnly);
        assert!(s.merge.remove);
        assert!(s.hooks.inherit);
        assert_eq!(s.hooks.shell, None);
        assert!(r.sources.values().all(|s| *s == Source::Default));
    }

    #[test]
    fn repo_beats_root_beats_default_and_lists_replace() {
        let rf = repo(
            r#"
            [branch]
            remote = "upstream"
            [worktree]
            include = ["a"]
            "#,
        );
        let rt = root(
            r#"
            repos = "repos"
            [branch]
            format = "me/{name}"
            remote = "origin2"
            [worktree]
            include = ["b", "c"]
            [merge]
            mode = "merge"
            "#,
        );
        let r = resolve(Some(&rf), Some(&rt)).unwrap();
        assert_eq!(r.settings.branch.remote, "upstream");
        assert_eq!(r.settings.branch.format, "me/{name}");
        assert_eq!(r.settings.worktree.include, vec!["a"]);
        assert_eq!(r.settings.merge.mode, MergeMode::Merge);
        assert_eq!(r.sources["branch.remote"], Source::Repo);
        assert_eq!(r.sources["branch.format"], Source::Root);
        assert_eq!(r.sources["wip.branch"], Source::Default);
        assert_eq!(r.settings.branch_for("x"), "me/x");
        assert_eq!(r.settings.wip_branch_for("me/x"), "wip/me/x");
    }

    #[test]
    fn hook_lists_concatenate_root_first_when_inheriting() {
        let rt = root(
            r#"[hooks]
            after-worktree-create = ["root-a"]
            before-repo-rename = ["root-only"]"#,
        );
        let rf = repo(
            r#"[hooks]
            after-worktree-create = ["repo-a", ["node", "x.js"]]"#,
        );
        let r = resolve(Some(&rf), Some(&rt)).unwrap();
        assert_eq!(
            r.settings.hooks.list(HookEvent::AfterWorktreeCreate),
            &[
                Hook::Shell("root-a".into()),
                Hook::Shell("repo-a".into()),
                Hook::Argv(vec!["node".into(), "x.js".into()])
            ]
        );
        assert_eq!(
            r.sources["hooks.after-worktree-create"],
            Source::RootAndRepo
        );
        assert_eq!(r.sources["hooks.before-repo-rename"], Source::Root);

        let rf = repo(
            r#"[hooks]
            inherit = false
            after-worktree-create = ["repo-a"]"#,
        );
        let r = resolve(Some(&rf), Some(&rt)).unwrap();
        assert_eq!(
            r.settings.hooks.list(HookEvent::AfterWorktreeCreate),
            &[Hook::Shell("repo-a".into())]
        );
        assert!(
            r.settings
                .hooks
                .list(HookEvent::BeforeRepoRename)
                .is_empty()
        );
    }

    #[test]
    fn unknown_fields_are_rejected_with_spans() {
        let tmp = tempfile::tempdir().unwrap();
        let p = write(tmp.path(), REPO_FILE, "[branch]\nfromat = \"x\"\n");
        let err = format!("{:#}", load_repo_file(&p).unwrap_err());
        assert!(err.contains("fromat"), "{err}");
        assert!(err.contains("format"), "{err}");

        let p = write(tmp.path(), REPO_FILE, "nope = 1\n");
        assert!(load_repo_file(&p).is_err());
    }

    #[test]
    fn repo_only_keys_are_rejected_in_root_file() {
        let tmp = tempfile::tempdir().unwrap();
        let p = write(tmp.path(), ROOT_FILE, "[repo]\nmain = \"x\"\n");
        let err = format!("{:#}", load_root_file(&p).unwrap_err());
        assert!(err.contains("repo.main"), "{err}");
        let p = write(tmp.path(), ROOT_FILE, "[branch]\nbase = \"main\"\n");
        let err = format!("{:#}", load_root_file(&p).unwrap_err());
        assert!(err.contains("branch.base"), "{err}");
        let p = write(
            tmp.path(),
            ROOT_FILE,
            "repos = \"repos\"\n[repo]\nworktrees-dir = \"wt\"\nrelative-paths = false\n",
        );
        let f = load_root_file(&p).unwrap();
        assert_eq!(f.repos.as_deref(), Some("repos"));
        // `repos` is root-only.
        let p = write(tmp.path(), REPO_FILE, "repos = \"repos\"\n");
        assert!(load_repo_file(&p).is_err());
    }

    #[test]
    fn validation() {
        let tmp = tempfile::tempdir().unwrap();
        for bad in [
            "[repo]\nmain = \"a/b\"\n",
            "[repo]\nworktrees-dir = \"../x\"\n",
            "[prune]\nmin-age = \"10x\"\n",
            "[hooks]\nshell = []\n",
            "[hooks]\nafter-worktree-create = [[]]\n",
            "[branch]\nauto-delete = \"always\"\n",
            "[merge]\nmode = \"rebase\"\n",
        ] {
            let p = write(tmp.path(), REPO_FILE, bad);
            assert!(load_repo_file(&p).is_err(), "accepted: {bad}");
        }
        let p = write(
            tmp.path(),
            REPO_FILE,
            "[repo]\nmain = \"my-app\"\nworktrees-dir = \"wt/x\"\n[prune]\nmin-age = \"1h30m\"\n[hooks]\nshell = [\"powershell\", \"-NoProfile\", \"-Command\"]\n",
        );
        let f = load_repo_file(&p).unwrap();
        let r = resolve(Some(&f), None).unwrap();
        assert_eq!(r.settings.repo.main.as_deref(), Some("my-app"));
        assert_eq!(r.settings.prune.min_age.0, Duration::from_secs(5400));
        assert_eq!(r.settings.hooks.shell.as_ref().unwrap()[0], "powershell");
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("0").unwrap(), Duration::ZERO);
        assert_eq!(parse_duration("90s").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("1w2d").unwrap().as_secs(), 604_800 + 172_800);
        for bad in ["", "m", "10", "1y", "-1m"] {
            assert!(parse_duration(bad).is_err(), "{bad}");
        }
        assert_eq!(format_duration(Duration::from_secs(5400)), "1h30m");
        assert_eq!(format_duration(Duration::ZERO), "0");
    }

    #[test]
    fn flatten_keys_match_sources() {
        let r = resolve(Some(&repo("")), None).unwrap();
        let flat = flatten(&r.settings);
        for (key, _) in &flat {
            assert!(r.sources.contains_key(key), "no source for {key}");
        }
        assert_eq!(flat.len(), r.sources.len());
    }
}
