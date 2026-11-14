//! The worktree model: `git worktree list --porcelain -z` plus per-worktree state read from
//! admin dirs and git.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result};
use serde::Serialize;

use crate::discover::Repo;
use crate::git::Git;
use crate::lock::LockInfo;
use crate::merged::{self, Depth, Merged};
use crate::plan;
use crate::{paths, slot};

/// One record of `git worktree list --porcelain -z`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RawWorktree {
    pub path: PathBuf,
    /// `None` for an unborn HEAD (all zeros) or a bare entry.
    pub head: Option<String>,
    /// Full ref, e.g. `refs/heads/main`.
    pub branch: Option<String>,
    pub detached: bool,
    pub bare: bool,
    /// Lock reason (possibly empty) when locked.
    pub locked: Option<String>,
    /// Prunable reason when prunable.
    pub prunable: Option<String>,
}

pub fn parse_porcelain(bytes: &[u8]) -> Vec<RawWorktree> {
    let mut out = Vec::new();
    let mut cur: Option<RawWorktree> = None;
    for field in bytes.split(|b| *b == 0) {
        if field.is_empty() {
            if let Some(wt) = cur.take() {
                out.push(wt);
            }
            continue;
        }
        let text = String::from_utf8_lossy(field);
        let (label, value) = match text.split_once(' ') {
            Some((l, v)) => (l, Some(v)),
            None => (&text[..], None),
        };
        if label == "worktree" {
            if let Some(wt) = cur.take() {
                out.push(wt);
            }
            cur = Some(RawWorktree {
                path: paths::normalize(Path::new(value.unwrap_or_default())),
                ..Default::default()
            });
            continue;
        }
        let Some(wt) = cur.as_mut() else { continue };
        match label {
            "HEAD" => {
                wt.head = value
                    .filter(|v| !v.bytes().all(|b| b == b'0'))
                    .map(String::from)
            }
            "branch" => wt.branch = value.map(String::from),
            "detached" => wt.detached = true,
            "bare" => wt.bare = true,
            "locked" => wt.locked = Some(value.unwrap_or_default().to_string()),
            "prunable" => wt.prunable = Some(value.unwrap_or_default().to_string()),
            _ => {}
        }
    }
    if let Some(wt) = cur {
        out.push(wt);
    }
    out
}

pub fn list_raw(git: &Git) -> Result<Vec<RawWorktree>> {
    Ok(parse_porcelain(&git.run([
        "worktree",
        "list",
        "--porcelain",
        "-z",
    ])?))
}

/// A linked worktree's admin dir (`<common dir>/worktrees/<id>`) and the worktree path its
/// `gitdir` file points at.
#[derive(Debug, Clone)]
pub struct AdminDir {
    pub id: String,
    pub dir: PathBuf,
    pub worktree: Option<PathBuf>,
}

/// Maps worktree paths to admin dirs by reading each `gitdir` file, since ids need not match
/// dir names (collisions, `git worktree move`).
pub fn admin_dirs(common_dir: &Path) -> Result<Vec<AdminDir>> {
    Ok(slot::scan(common_dir)?
        .into_iter()
        .map(|e| AdminDir {
            worktree: read_gitdir(&e.admin_dir),
            id: e.id,
            dir: e.admin_dir,
        })
        .collect())
}

fn read_gitdir(admin_dir: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(admin_dir.join("gitdir")).ok()?;
    let target = paths::normalize(Path::new(text.trim()));
    // Relative mode stores the path relative to the admin dir.
    let dot_git = paths::absolutize(&target, admin_dir);
    dot_git.parent().map(Path::to_path_buf)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Operation {
    Merge,
    Rebase,
    Am,
    CherryPick,
    Revert,
    Sequencer,
    Bisect,
}

impl Operation {
    pub fn as_str(self) -> &'static str {
        match self {
            Operation::Merge => "merge",
            Operation::Rebase => "rebase",
            Operation::Am => "am",
            Operation::CherryPick => "cherry-pick",
            Operation::Revert => "revert",
            Operation::Sequencer => "sequencer",
            Operation::Bisect => "bisect",
        }
    }
}

/// Detects an in-progress operation from marker files in a checkout's git dir (status porcelain
/// doesn't report these).
pub fn detect_operation(git_dir: &Path) -> Option<Operation> {
    let has = |name: &str| git_dir.join(name).exists();
    if has("rebase-merge") {
        return Some(Operation::Rebase);
    }
    if has("rebase-apply") {
        return Some(if has("rebase-apply/applying") {
            Operation::Am
        } else {
            Operation::Rebase
        });
    }
    if has("MERGE_HEAD") {
        return Some(Operation::Merge);
    }
    if has("CHERRY_PICK_HEAD") {
        return Some(Operation::CherryPick);
    }
    if has("REVERT_HEAD") {
        return Some(Operation::Revert);
    }
    if has("sequencer") {
        return Some(Operation::Sequencer);
    }
    if has("BISECT_LOG") || has("BISECT_START") {
        return Some(Operation::Bisect);
    }
    None
}

/// The branch being rebased, which porcelain reports as `detached`.
pub fn rebase_branch(git_dir: &Path) -> Option<String> {
    ["rebase-merge/head-name", "rebase-apply/head-name"]
        .iter()
        .find_map(|f| std::fs::read_to_string(git_dir.join(f)).ok())
        .and_then(|s| s.trim().strip_prefix("refs/heads/").map(String::from))
}

/// Number of entries in `status --porcelain=v2 -z` output (renames and copies count once).
pub fn count_status_entries(raw: &[u8]) -> usize {
    let mut count = 0;
    let mut skip_next = false;
    for field in raw.split(|b| *b == 0) {
        if skip_next {
            skip_next = false;
            continue;
        }
        if field.is_empty() || field.starts_with(b"#") {
            continue;
        }
        if field.starts_with(b"2 ") {
            skip_next = true;
        }
        count += 1;
    }
    count
}

#[derive(Debug, Clone, Serialize)]
pub struct Worktree {
    pub name: String,
    pub path: PathBuf,
    pub is_main: bool,
    /// Outside the repo's worktrees dir. Never a prune target.
    pub foreign: bool,
    pub head: Option<String>,
    /// Short branch name. For a detached worktree mid-rebase, the branch being rebased.
    pub branch: Option<String>,
    pub detached: bool,
    /// The checkout's git dir: the common dir for main, `<common>/worktrees/<id>` otherwise.
    pub git_dir: Option<PathBuf>,
    pub id: Option<String>,
    pub lock: Option<LockInfo>,
    pub prunable: Option<String>,
    pub slot: Option<u32>,
    /// Unix seconds.
    pub created_at: Option<u64>,
    pub in_progress: Option<Operation>,
    /// Only filled when status was requested and the dir exists.
    pub status: Option<Status>,
    /// Set instead of `status` when `git status` failed (e.g. a broken `.git` file).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_error: Option<String>,
    pub merged: Option<Merged>,
    /// The worktree's `wip/` branch, if it exists.
    pub wip_branch: Option<String>,
    /// Other registered checkouts strictly inside this one's dir.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub nested: Vec<PathBuf>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Status {
    /// Changed, staged and untracked entries, plus `hidden`.
    pub dirty: usize,
    /// [`plan::fingerprint`] of the raw status output and the hidden changes.
    pub fingerprint: String,
    /// Edited files `git status` doesn't report because they are skip-worktree or
    /// assume-unchanged.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hidden: Vec<String>,
}

impl Status {
    /// `" (including ...)"` naming the hidden changes, or empty.
    pub fn hidden_note(&self) -> String {
        if self.hidden.is_empty() {
            return String::new();
        }
        const SHOWN: usize = 5;
        let mut list = self.hidden[..self.hidden.len().min(SHOWN)].join(", ");
        if self.hidden.len() > SHOWN {
            list.push_str(&format!(", and {} more", self.hidden.len() - SHOWN));
        }
        format!(
            " (including {} edited skip-worktree or assume-unchanged file(s) `git status` doesn't show: {list}; under core.autocrlf, an unedited file committed with CRLF line endings also shows here)",
            self.hidden.len()
        )
    }
}

impl Worktree {
    pub fn exists(&self) -> bool {
        self.path.is_dir()
    }

    /// Seconds since creation.
    pub fn age_secs(&self, now: SystemTime) -> Option<u64> {
        let created = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(self.created_at?);
        Some(now.duration_since(created).unwrap_or_default().as_secs())
    }

    /// The `{branch}` value for `wip.branch`: the branch, or `detached-<name>`.
    pub fn wip_key(&self) -> String {
        match &self.branch {
            Some(b) if !self.detached => b.clone(),
            _ => format!("detached-{}", self.name),
        }
    }

    /// Flags as shown by `ls`.
    pub fn flags(&self) -> Vec<String> {
        let mut f = Vec::new();
        if self.is_main {
            f.push("main".into());
        }
        if self.foreign {
            f.push("foreign".into());
        }
        if let Some(s) = &self.status
            && s.dirty > 0
        {
            f.push(format!("dirty:{}", s.dirty));
        }
        if let Some(m) = &self.merged {
            f.push(format!("merged({})", m.rule.as_str()));
        }
        if let Some(l) = &self.lock {
            f.push(l.flag().into());
        }
        if let Some(op) = self.in_progress {
            f.push(op.as_str().into());
        }
        if self.prunable.is_some() {
            f.push("prunable".into());
        }
        if self.status_error.is_some() {
            f.push("broken".into());
        }
        if self.wip_branch.is_some() {
            f.push("wip-branch".into());
        }
        f
    }

    pub fn status_fingerprint(&self) -> Option<&str> {
        self.status.as_ref().map(|s| s.fingerprint.as_str())
    }
}

#[derive(Debug, Clone, Default)]
pub struct LoadOptions {
    /// Run `git status` in each existing worktree.
    pub status: bool,
    /// Merged detection depth; `None` skips it.
    pub merged: Option<Depth>,
    /// Pids whose locks count as stale (hook mode).
    pub stale_pids: Vec<u32>,
    /// Limits status and merged detection to the checkout at this path.
    pub only: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct RepoState {
    pub common_dir: PathBuf,
    /// Main checkout first.
    pub worktrees: Vec<Worktree>,
    pub branches: BTreeSet<String>,
}

impl RepoState {
    pub fn load(repo: &Repo, opts: &LoadOptions) -> Result<RepoState> {
        repo.ensure_main_exists()?;
        let git = repo.git();
        let common_dir = git.rev_parse_path("--git-common-dir")?;
        let raw = list_raw(&git)?;
        let admins = admin_dirs(&common_dir)?;
        let branches = local_branches(&git)?;
        let settings = repo.settings();

        let main_branch = raw
            .first()
            .and_then(|r| r.branch.as_deref())
            .and_then(|b| b.strip_prefix("refs/heads/"))
            .map(String::from);

        let mut worktrees = Vec::new();
        for (i, r) in raw.iter().enumerate() {
            if r.bare {
                continue;
            }
            let is_main = i == 0;
            let admin = if is_main {
                None
            } else {
                admins
                    .iter()
                    .find(|a| a.worktree.as_deref().is_some_and(|w| paths::eq(w, &r.path)))
            };
            let git_dir = if is_main {
                Some(common_dir.clone())
            } else {
                admin.map(|a| a.dir.clone())
            };
            let name = if is_main {
                repo.main
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            } else {
                r.path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            };
            let foreign = !is_main
                && !r
                    .path
                    .parent()
                    .is_some_and(|p| paths::eq(p, &repo.worktrees_dir));
            let in_progress = git_dir.as_deref().and_then(detect_operation);
            let mut branch = r
                .branch
                .as_deref()
                .map(|b| b.strip_prefix("refs/heads/").unwrap_or(b).to_string());
            if branch.is_none() && r.detached {
                branch = git_dir.as_deref().and_then(rebase_branch);
            }
            let lock = r.locked.as_deref().map(|reason| {
                LockInfo::classify(
                    reason,
                    git_dir.as_ref().map(|d| d.join("locked")),
                    &opts.stale_pids,
                )
            });
            let slot = if is_main {
                Some(0)
            } else {
                git_dir.as_deref().and_then(slot::read_slot)
            };
            let created_at = if is_main {
                None
            } else {
                git_dir.as_deref().and_then(slot::created_at).map(|t| {
                    t.duration_since(SystemTime::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs()
                })
            };

            let mut wt = Worktree {
                name,
                path: r.path.clone(),
                is_main,
                foreign,
                head: r.head.clone(),
                branch,
                detached: r.detached,
                git_dir,
                id: admin.map(|a| a.id.clone()),
                lock,
                prunable: r.prunable.clone(),
                slot,
                created_at,
                in_progress,
                status: None,
                status_error: None,
                merged: None,
                wip_branch: None,
                nested: Vec::new(),
            };
            let wip = settings.wip_branch_for(&wt.wip_key());
            if branches.contains(&wip) {
                wt.wip_branch = Some(wip);
            }
            let selected = opts.only.as_deref().is_none_or(|p| paths::eq(p, &wt.path));
            // A prunable worktree's `.git` link is broken, so git would walk up into any
            // enclosing repo and report its status instead.
            if opts.status && selected && wt.exists() && wt.prunable.is_none() {
                match read_status(&wt.path) {
                    Ok(s) => wt.status = Some(s),
                    Err(e) => wt.status_error = Some(format!("{e:#}")),
                }
            }
            if let Some(depth) = opts.merged
                && !is_main
                && selected
            {
                wt.merged = merged_for(&git, &wt, main_branch.as_deref(), repo, depth)?;
            }
            worktrees.push(wt);
        }
        let all: Vec<PathBuf> = raw
            .iter()
            // A prunable registration whose dir is gone holds nothing to lose.
            .filter(|r| !r.bare && (r.prunable.is_none() || r.path.exists()))
            .map(|r| r.path.clone())
            .collect();
        for wt in &mut worktrees {
            wt.nested = all
                .iter()
                .filter(|p| !paths::eq(p, &wt.path) && paths::starts_with(p, &wt.path))
                .cloned()
                .collect();
        }
        // git lists linked worktrees in admin-dir enumeration order, which isn't stable.
        if worktrees.len() > 1 {
            worktrees[1..].sort_by(|a, b| {
                a.name
                    .to_lowercase()
                    .cmp(&b.name.to_lowercase())
                    .then_with(|| a.path.cmp(&b.path))
            });
        }
        Ok(RepoState {
            common_dir,
            worktrees,
            branches,
        })
    }

    pub fn main(&self) -> &Worktree {
        &self.worktrees[0]
    }

    /// The checkout containing `path` (deepest match wins, so a worktree nested under the main
    /// checkout is found).
    pub fn containing(&self, path: &Path) -> Option<&Worktree> {
        self.worktrees
            .iter()
            .filter(|w| paths::starts_with(path, &w.path))
            .max_by_key(|w| w.path.components().count())
    }

    pub fn by_path(&self, path: &Path) -> Option<&Worktree> {
        self.worktrees.iter().find(|w| paths::eq(&w.path, path))
    }

    /// A worktree by dir name (case-insensitive), then by slot number.
    pub fn find(&self, name: &str) -> Option<&Worktree> {
        self.worktrees
            .iter()
            .find(|w| paths::name_eq(&w.name, name))
            .or_else(|| {
                let slot: u32 = name.parse().ok()?;
                self.worktrees.iter().find(|w| w.slot == Some(slot))
            })
    }
}

fn local_branches(git: &Git) -> Result<BTreeSet<String>> {
    let out = git.text(["for-each-ref", "--format=%(refname:short)", "refs/heads/"])?;
    Ok(out.lines().map(String::from).collect())
}

/// `git status` with every config-dependent filter overridden, so `status.showUntrackedFiles`,
/// `diff.ignoreSubmodules` and `submodule.<name>.ignore` can't hide work.
pub const STATUS_ARGS: &[&str] = &[
    "status",
    "--porcelain=v2",
    "-z",
    "--untracked-files=all",
    "--ignore-submodules=none",
    "--no-renames",
];

/// Passed to the status, `ls-files` and `add` calls grove's safety checks rely on: a stale or
/// misbehaving fsmonitor daemon could otherwise report a changed file as unchanged.
pub const NO_FSMONITOR: &str = "core.fsmonitor=false";

pub fn read_status(path: &Path) -> Result<Status> {
    let raw = Git::new(path)
        .read_only()
        .config(NO_FSMONITOR)
        .run(STATUS_ARGS)
        .with_context(|| format!("reading status of {}", path.display()))?;
    let hidden = hidden_changes(path).with_context(|| {
        format!(
            "checking skip-worktree and assume-unchanged files in {}",
            path.display()
        )
    })?;
    let mut fingerprinted = raw.clone();
    for h in &hidden {
        fingerprinted.extend_from_slice(b"\0hidden\0");
        fingerprinted.extend_from_slice(h.path.as_bytes());
        fingerprinted.push(0);
        fingerprinted.extend_from_slice(h.worktree_oid.as_deref().unwrap_or("?").as_bytes());
    }
    Ok(Status {
        dirty: count_status_entries(&raw) + hidden.len(),
        fingerprint: plan::fingerprint(&fingerprinted),
        hidden: hidden.into_iter().map(|h| h.path).collect(),
    })
}

/// A skip-worktree or assume-unchanged file whose content differs from its index entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HiddenChange {
    /// Relative to the checkout, `/`-separated, as in the index.
    pub path: String,
    pub mode: String,
    /// The file's blob id with the path's clean filters applied; `None` when it couldn't be
    /// hashed (it is then treated as changed).
    pub worktree_oid: Option<String>,
}

struct FlaggedEntry {
    mode: String,
    oid: String,
    path: String,
}

/// Stage-0 index entries flagged skip-worktree or assume-unchanged, except gitlinks.
fn flagged_entries(git: &Git) -> Result<Vec<FlaggedEntry>> {
    let raw = git.run(["ls-files", "-v", "-s", "-z"])?;
    let mut out = Vec::new();
    for rec in raw.split(|b| *b == 0) {
        // `<tag> <mode> <oid> <stage>\t<path>`: tag `S` is skip-worktree, a lowercase tag is
        // assume-unchanged.
        let Some(tab) = rec.iter().position(|b| *b == b'\t') else {
            continue;
        };
        let meta = String::from_utf8_lossy(&rec[..tab]);
        let mut f = meta.split(' ');
        let (Some(tag), Some(mode), Some(oid), Some(stage)) =
            (f.next(), f.next(), f.next(), f.next())
        else {
            continue;
        };
        let flagged = tag == "S" || tag.bytes().all(|b| b.is_ascii_lowercase());
        if !flagged || stage != "0" || mode == "160000" {
            continue;
        }
        out.push(FlaggedEntry {
            mode: mode.to_string(),
            oid: oid.to_string(),
            path: String::from_utf8_lossy(&rec[tab + 1..]).into_owned(),
        });
    }
    Ok(out)
}

/// `hash-object --stdin-paths`, which applies each path's clean filters (autocrlf,
/// `.gitattributes` eol, filter drivers), so the ids compare with index ids. Paths are relative
/// to `git`'s dir, which must be the checkout's top level.
pub fn hash_paths(git: &Git, paths: &[&str], write: bool) -> Result<Vec<String>> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = vec!["hash-object"];
    if write {
        args.push("-w");
    }
    args.push("--stdin-paths");
    let input: Vec<u8> = paths
        .iter()
        .flat_map(|p| [p.as_bytes(), b"\n"])
        .flatten()
        .copied()
        .collect();
    let out = git.run_with_input(&args, &input)?;
    let oids: Vec<String> = String::from_utf8_lossy(&out)
        .lines()
        .map(String::from)
        .collect();
    if oids.len() != paths.len() {
        anyhow::bail!(
            "`git hash-object --stdin-paths` returned {} ids for {} paths",
            oids.len(),
            paths.len()
        );
    }
    Ok(oids)
}

/// Edits `git status` can't see: skip-worktree or assume-unchanged files that exist on disk and
/// differ from their index entry. Flagged files absent from disk (e.g. outside a sparse
/// checkout) don't count.
pub fn hidden_changes(path: &Path) -> Result<Vec<HiddenChange>> {
    let git = Git::new(path)
        .read_only()
        .config(NO_FSMONITOR)
        .config("core.safecrlf=false");
    let mut changed = Vec::new();
    let mut to_hash = Vec::new();
    for e in flagged_entries(&git)? {
        let full = path.join(&e.path);
        let unhashable = |e: FlaggedEntry| HiddenChange {
            path: e.path,
            mode: e.mode,
            worktree_oid: None,
        };
        let meta = match std::fs::symlink_metadata(&full) {
            Ok(m) => m,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                changed.push(unhashable(e));
                continue;
            }
        };
        if meta.is_symlink() && e.mode == "120000" {
            let target = std::fs::read_link(&full)
                .ok()
                .map(|t| t.to_string_lossy().replace('\\', "/"));
            let blob = git.run(["cat-file", "blob", &e.oid]).ok();
            if target.zip(blob).is_none_or(|(t, b)| t.as_bytes() != b) {
                changed.push(unhashable(e));
            }
        } else if meta.is_file()
            && !meta.is_symlink()
            // `--stdin-paths` reads lines and C-unquotes a leading `"`.
            && !e.path.contains('\n')
            && !e.path.starts_with('"')
        {
            to_hash.push(e);
        } else {
            changed.push(unhashable(e));
        }
    }
    let names: Vec<&str> = to_hash.iter().map(|e| e.path.as_str()).collect();
    let oids = hash_paths(&git, &names, false)?;
    for (e, oid) in to_hash.into_iter().zip(oids) {
        if oid != e.oid {
            changed.push(HiddenChange {
                path: e.path,
                mode: e.mode,
                worktree_oid: Some(oid),
            });
        }
    }
    changed.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(changed)
}

/// The submodule paths `.gitmodules` in `root` declares, as absolute paths.
pub fn submodule_paths(root: &Path) -> Result<Vec<PathBuf>> {
    if !root.join(".gitmodules").is_file() {
        return Ok(Vec::new());
    }
    let out = Git::new(root).output([
        "config",
        "-f",
        ".gitmodules",
        "-z",
        "--get-regexp",
        r"^submodule\..*\.path$",
    ])?;
    // Exit 1 means no matches.
    if !out.success() && out.code != Some(1) {
        anyhow::bail!(
            "reading {}: {}",
            root.join(".gitmodules").display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out
        .stdout
        .split(|b| *b == 0)
        .filter_map(|entry| {
            let entry = String::from_utf8_lossy(entry);
            let (_, value) = entry.split_once('\n')?;
            (!value.is_empty()).then(|| paths::normalize(&root.join(value)))
        })
        .collect())
}

/// Submodules of the checkout at `root` whose repos exist: a declared path holding a `.git`, or
/// anything under `<git_dir>/modules` (which also keeps the repos of deinitialized submodules).
pub fn initialized_submodules(root: &Path, git_dir: Option<&Path>) -> Result<Vec<String>> {
    let mut out: Vec<String> = submodule_paths(root)?
        .iter()
        .filter(|p| p.join(".git").symlink_metadata().is_ok())
        .map(|p| {
            paths::strip_prefix(p, root)
                .unwrap_or_else(|| p.clone())
                .display()
                .to_string()
        })
        .collect();
    if let Some(modules) = git_dir.map(|d| d.join("modules"))
        && modules.is_dir()
        && !paths::is_empty_dir(&modules)
        && out.is_empty()
    {
        out.push(format!("repos in {}", modules.display()));
    }
    Ok(out)
}

/// Dirs strictly below `root` holding a `.git` entry of any type, other than those in `skip`.
/// Links ([`paths::is_link`]) aren't followed, and nothing below a found repo or a skipped dir is
/// searched. Entries that vanish mid-walk are skipped; any other io error ends the walk.
pub fn nested_repos(root: &Path, skip: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let gone = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    let mut children = Vec::new();
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if gone(&e) => continue,
            Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
        };
        let mut has_git = false;
        children.clear();
        for entry in entries {
            let entry = match entry {
                Ok(e) => e,
                Err(e) if gone(&e) => continue,
                Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
            };
            if entry.file_name() == ".git" {
                has_git = !dangling_gitfile(&entry.path());
                continue;
            }
            // On Windows the type comes from the directory listing; no extra syscall.
            match entry.file_type() {
                Ok(ft) if ft.is_dir() && !paths::is_link(&ft) => children.push(entry.path()),
                Ok(_) => {}
                Err(e) if gone(&e) => {}
                Err(e) => {
                    return Err(e).with_context(|| format!("reading {}", entry.path().display()));
                }
            }
        }
        if has_git && dir != root {
            found.push(dir);
            continue;
        }
        stack.extend(
            children
                .drain(..)
                .filter(|c| !skip.iter().any(|s| paths::eq(s, c))),
        );
    }
    found.sort();
    Ok(found)
}

/// A `.git` *file* whose `gitdir:` target doesn't exist. No repo lives there, so deleting the
/// dir loses only its plain files; package managers (e.g. wally) vendor submodule checkouts with
/// such files. Anything unreadable or in another format counts as a real repo.
fn dangling_gitfile(dot_git: &Path) -> bool {
    let Ok(meta) = dot_git.symlink_metadata() else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let Ok(text) = std::fs::read_to_string(dot_git) else {
        return false;
    };
    let Some(target) = text.trim().strip_prefix("gitdir:").map(str::trim) else {
        return false;
    };
    let parent = dot_git.parent().unwrap_or(Path::new("."));
    !parent.join(target).exists()
}

/// Whether `wt`'s branch (or detached HEAD) is merged into its base.
pub fn merged_for(
    git: &Git,
    wt: &Worktree,
    main_branch: Option<&str>,
    repo: &Repo,
    depth: Depth,
) -> Result<Option<Merged>> {
    let b = match (&wt.branch, wt.detached, &wt.head) {
        (Some(b), false, _) => format!("refs/heads/{b}"),
        (_, _, Some(head)) => head.clone(),
        _ => return Ok(None),
    };
    merged_at(git, wt, &b, main_branch, repo, depth)
}

/// [`merged_for`] with B given as `b` (a full refname or oid) instead of read from `wt`; the base
/// is still resolved from `wt`'s branch.
pub fn merged_at(
    git: &Git,
    wt: &Worktree,
    b: &str,
    main_branch: Option<&str>,
    repo: &Repo,
    depth: Depth,
) -> Result<Option<Merged>> {
    let remote = &repo.settings().branch.remote;
    let Some(base) = merged::resolve_base(git, wt.branch.as_deref(), main_branch, remote)? else {
        return Ok(None);
    };
    if wt.branch.as_deref() == Some(base.name.as_str()) {
        return Ok(None);
    }
    let into = merged::candidates(git, &base, remote)?;
    merged::check(git, b, &into, depth)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discover::Selection;
    use crate::testutil::TempRepo;

    #[test]
    fn dangling_gitfiles_are_not_nested_repos() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // wally-style vendored submodule: gitdir points at a modules dir that doesn't exist.
        let vendored = root
            .join("Packages")
            .join("pkg")
            .join("modules")
            .join("testez");
        std::fs::create_dir_all(&vendored).unwrap();
        std::fs::write(
            vendored.join(".git"),
            "gitdir: ../../.git/modules/modules/testez\n",
        )
        .unwrap();
        // A gitfile whose target exists is a real checkout.
        let target = root.join("admin");
        std::fs::create_dir_all(&target).unwrap();
        let linked = root.join("linked");
        std::fs::create_dir_all(&linked).unwrap();
        std::fs::write(linked.join(".git"), "gitdir: ../admin\n").unwrap();
        // A gitfile in an unknown format is treated as real.
        let odd = root.join("odd");
        std::fs::create_dir_all(&odd).unwrap();
        std::fs::write(odd.join(".git"), "something else\n").unwrap();
        // A real repo below a dangling gitfile is still found.
        let inner = vendored.join("inner");
        std::fs::create_dir_all(inner.join(".git")).unwrap();

        let found = nested_repos(root, &[]).unwrap();
        assert_eq!(found, {
            let mut v = vec![inner, linked, odd];
            v.sort();
            v
        });
    }

    #[test]
    fn parses_porcelain_records() {
        let raw = b"worktree C:/r/r\0HEAD 5d61ed0c5d61ed0c5d61ed0c5d61ed0c5d61ed0c\0branch refs/heads/main\0\0\
worktree C:/r/worktrees/moved2\0HEAD 5d61ed0c5d61ed0c5d61ed0c5d61ed0c5d61ed0c\0branch refs/heads/x2\0locked grove pid 1234\0\0\
worktree C:/r/worktrees/x\0HEAD 5d61ed0c5d61ed0c5d61ed0c5d61ed0c5d61ed0c\0branch refs/heads/x1\0prunable gitdir file points to non-existent location\0\0\
worktree C:/r/worktrees/det\0HEAD 5d61ed0c5d61ed0c5d61ed0c5d61ed0c5d61ed0c\0detached\0locked\0future-label x\0\0\
worktree C:/r/worktrees/fresh\0HEAD 0000000000000000000000000000000000000000\0branch refs/heads/fresh\0\0";
        let wts = parse_porcelain(raw);
        assert_eq!(wts.len(), 5);
        assert_eq!(wts[0].branch.as_deref(), Some("refs/heads/main"));
        assert_eq!(wts[1].locked.as_deref(), Some("grove pid 1234"));
        assert!(wts[2].prunable.is_some());
        assert!(wts[3].detached);
        assert_eq!(wts[3].locked.as_deref(), Some(""));
        assert_eq!(wts[4].head, None);
        assert_eq!(
            wts[1].path,
            paths::normalize(Path::new("C:/r/worktrees/moved2"))
        );
    }

    #[test]
    fn counts_status_entries() {
        let raw = b"1 .M N... 100644 100644 100644 a a x.txt\x002 R. N... 100644 100644 100644 a a R100 new.txt\x00old.txt\x00? u.txt\x00";
        assert_eq!(count_status_entries(raw), 3);
        assert_eq!(count_status_entries(b""), 0);
    }

    fn load(t: &TempRepo, opts: &LoadOptions) -> RepoState {
        let repo = Repo::load(&t.repo_dir(), None, Selection::Cwd).unwrap();
        RepoState::load(&repo, opts).unwrap()
    }

    #[test]
    fn loads_real_worktrees() {
        let t = TempRepo::new();
        let feat = t.add_worktree("feat", "feat");
        let dirty = t.add_worktree("dirty", "dirty");
        std::fs::write(dirty.join("new.txt"), "x").unwrap();
        std::fs::write(dirty.join("README.md"), "changed").unwrap();
        t.commit(&feat, "f.txt", "f\n", "feature");
        let foreign = t.dir().join("elsewhere");
        t.git(
            &t.main(),
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                foreign.to_str().unwrap(),
            ],
        );
        t.git(
            &t.main(),
            &[
                "worktree",
                "lock",
                "--reason",
                "manual",
                dirty.to_str().unwrap(),
            ],
        );
        t.git(&t.main(), &["branch", "wip/feat"]);

        let state = load(
            &t,
            &LoadOptions {
                status: true,
                merged: Some(Depth::Cheap),
                ..Default::default()
            },
        );
        assert_eq!(state.worktrees.len(), 4);
        let main = state.main();
        assert!(main.is_main);
        assert_eq!(main.slot, Some(0));
        assert_eq!(main.name, "alpha");
        assert_eq!(main.flags(), vec!["main"]);

        let feat = state.find("FEAT").unwrap();
        assert!(!feat.foreign);
        assert_eq!(feat.merged, None);
        assert_eq!(feat.wip_branch.as_deref(), Some("wip/feat"));
        assert!(feat.created_at.is_some());
        assert_eq!(feat.flags(), vec!["wip-branch"]);

        let dirty = state.find("dirty").unwrap();
        assert_eq!(dirty.status.as_ref().unwrap().dirty, 2);
        assert_eq!(
            dirty.lock.as_ref().unwrap().kind,
            crate::lock::LockKind::NoPid
        );
        assert_eq!(dirty.flags(), vec!["dirty:2", "merged(ancestor)", "locked"]);

        let foreign = state.find("elsewhere").unwrap();
        assert!(foreign.foreign && foreign.detached);
        assert!(foreign.id.is_some());

        let inside = t.repo_dir().join("worktrees").join("dirty").join("sub");
        assert_eq!(state.containing(&inside).unwrap().name, "dirty");
        assert!(state.containing(&t.main().join("x")).unwrap().is_main);
        assert!(state.containing(&t.dir().join("nowhere")).is_none());
    }

    #[test]
    fn in_progress_and_prunable() {
        let t = TempRepo::new();
        let wt = t.add_worktree("rb", "rb");
        t.commit(&wt, "a.txt", "1\n", "one");
        t.commit(&wt, "a.txt", "2\n", "two");
        let gone = t.add_worktree("gone", "gone");
        std::fs::remove_dir_all(&gone).unwrap();
        // Stop a rebase with `break` so the worktree is mid-rebase with a clean tree.
        let mut cmd = std::process::Command::new("git");
        cmd.current_dir(&wt).args(["rebase", "-i", "HEAD~1"]);
        crate::testutil::isolate_git(&mut cmd);
        // git appends the todo file path; prepend `break` without GNU-only `sed -i`.
        cmd.env(
            "GIT_SEQUENCE_EDITOR",
            r#"f() { printf 'break\n' | cat - "$1" > "$1.tmp" && mv "$1.tmp" "$1"; }; f"#,
        );
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );

        let state = load(&t, &LoadOptions::default());
        let rb = state.find("rb").unwrap();
        assert_eq!(rb.in_progress, Some(Operation::Rebase));
        assert!(rb.detached);
        assert_eq!(rb.branch.as_deref(), Some("rb"));
        let gone = state.find("gone").unwrap();
        assert!(gone.prunable.is_some());
        assert!(!gone.exists());
        assert!(gone.git_dir.is_some());
    }
}
