//! Base branch (M) resolution and "is B merged into M" detection.

use anyhow::Result;
use serde::Serialize;

use crate::git::{Git, trim_newline};

/// Which rule found B merged. Rules are tried in this order and the first hit wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum MergedRule {
    /// `merge-base --is-ancestor B M`
    Ancestor,
    /// `B^{tree} == merge-base(M, B)^{tree}`: B has no net changes.
    NoNetChanges,
    /// `merge-tree --write-tree M B` is clean and yields `M^{tree}`.
    MergeTree,
    /// B's net diff squashed onto the merge base is patch-equivalent to a commit in M.
    Cherry,
    /// B has no commit yet.
    Unborn,
}

impl MergedRule {
    pub fn as_str(self) -> &'static str {
        match self {
            MergedRule::Ancestor => "ancestor",
            MergedRule::NoNetChanges => "no-net-changes",
            MergedRule::MergeTree => "merge-tree",
            MergedRule::Cherry => "cherry",
            MergedRule::Unborn => "unborn",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Merged {
    pub rule: MergedRule,
    /// The ref B was found in, e.g. `main` or `origin/main`.
    pub into: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Depth {
    /// Rules 1-2 only (cheap; used by `ls`).
    Cheap,
    /// All rules (`ls --merged-full`, prune).
    Full,
}

/// Where M came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BaseSource {
    /// `branch.<b>.grove-base`
    GroveBase,
    /// The main checkout's branch.
    MainCheckout,
    /// The branch `<remote>/HEAD` names.
    RemoteHead,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Base {
    /// Short ref name: a local branch (`main`) or remote-tracking ref (`origin/main`).
    pub name: String,
    /// True when no local branch exists and `name` is remote-tracking. `merge` refuses these.
    pub remote_tracking: bool,
    pub source: BaseSource,
}

/// Resolves M for `branch`: its `grove-base`, else the main checkout's branch, else the branch
/// `<remote>/HEAD` names (local if it exists, else remote-tracking). `None` if nothing applies.
pub fn resolve_base(
    git: &Git,
    branch: Option<&str>,
    main_branch: Option<&str>,
    remote: &str,
) -> Result<Option<Base>> {
    if let Some(b) = branch
        && let Some(base) = git.config_get(&format!("branch.{b}.grove-base"))?
        && git.ref_exists(&format!("refs/heads/{base}"))?
    {
        return Ok(Some(Base {
            name: base,
            remote_tracking: false,
            source: BaseSource::GroveBase,
        }));
    }
    if let Some(m) = main_branch {
        return Ok(Some(Base {
            name: m.to_string(),
            remote_tracking: false,
            source: BaseSource::MainCheckout,
        }));
    }
    let head_ref = format!("refs/remotes/{remote}/HEAD");
    let out = git.output(["symbolic-ref", "-q", &head_ref])?;
    if out.success() {
        let target = out.stdout_text();
        let prefix = format!("refs/remotes/{remote}/");
        if let Some(name) = target.strip_prefix(&prefix) {
            if git.ref_exists(&format!("refs/heads/{name}"))? {
                return Ok(Some(Base {
                    name: name.to_string(),
                    remote_tracking: false,
                    source: BaseSource::RemoteHead,
                }));
            }
            return Ok(Some(Base {
                name: format!("{remote}/{name}"),
                remote_tracking: true,
                source: BaseSource::RemoteHead,
            }));
        }
    }
    Ok(None)
}

impl Base {
    /// `refs/heads/<name>` or `refs/remotes/<name>`.
    pub fn full_ref(&self) -> String {
        if self.remote_tracking {
            format!("refs/remotes/{}", self.name)
        } else {
            format!("refs/heads/{}", self.name)
        }
    }
}

/// The full refnames to test B against: M itself, plus `refs/remotes/<remote>/<M>` when M is
/// local and that exists (the main checkout may be behind).
pub fn candidates(git: &Git, base: &Base, remote: &str) -> Result<Vec<String>> {
    let mut out = vec![base.full_ref()];
    if !base.remote_tracking {
        let remote_ref = format!("refs/remotes/{remote}/{}", base.name);
        if git.ref_exists(&remote_ref)? {
            out.push(remote_ref);
        }
    }
    Ok(out)
}

/// `main` for `refs/heads/main`, `origin/main` for `refs/remotes/origin/main`.
fn short_ref(full: &str) -> &str {
    full.strip_prefix("refs/heads/")
        .or_else(|| full.strip_prefix("refs/remotes/"))
        .unwrap_or(full)
}

fn tree_of(git: &Git, rev: &str) -> Result<Option<String>> {
    git.resolve(&format!("{rev}^{{tree}}"))
}

/// Whether `b` (a full refname or oid) is merged into any of `into` (full refnames, so a tag
/// can't shadow a branch). Each rule is tried against every candidate before moving to the next
/// rule. `Merged::into` is the short name.
pub fn check(git: &Git, b: &str, into: &[String], depth: Depth) -> Result<Option<Merged>> {
    let Some(b_oid) = git.resolve(&format!("{b}^{{commit}}"))? else {
        return Ok(Some(Merged {
            rule: MergedRule::Unborn,
            into: into
                .first()
                .map(|m| short_ref(m).to_string())
                .unwrap_or_default(),
        }));
    };
    let mut targets = Vec::new();
    for m in into {
        if let Some(m_oid) = git.resolve(&format!("{m}^{{commit}}"))? {
            targets.push((m.clone(), m_oid));
        }
    }
    let hit = |rule, m: &String| {
        Ok(Some(Merged {
            rule,
            into: short_ref(m).to_string(),
        }))
    };

    for (m, m_oid) in &targets {
        if git.test(["merge-base", "--is-ancestor", &b_oid, m_oid])? {
            return hit(MergedRule::Ancestor, m);
        }
    }

    let mut bases = Vec::new();
    for (m, m_oid) in &targets {
        let out = git.output(["merge-base", m_oid, &b_oid])?;
        if out.success() {
            bases.push((m, m_oid, out.stdout_text()));
        }
    }
    let b_tree = tree_of(git, &b_oid)?;
    for (m, _, mb) in &bases {
        if b_tree.is_some() && tree_of(git, mb)? == b_tree {
            return hit(MergedRule::NoNetChanges, m);
        }
    }
    if depth == Depth::Cheap {
        return Ok(None);
    }

    for (m, m_oid, _) in &bases {
        let out = git.output(["merge-tree", "--write-tree", m_oid, &b_oid])?;
        if out.code == Some(0) {
            let tree = trim_newline(&out.stdout);
            let tree = tree.lines().next().unwrap_or_default();
            if Some(tree.to_string()) == tree_of(git, m_oid)? {
                return hit(MergedRule::MergeTree, m);
            }
        }
    }

    let Some(b_tree) = b_tree else {
        return Ok(None);
    };
    let scratch = git.clone().scratch_identity();
    for (m, m_oid, mb) in &bases {
        let tmp = scratch.text(["commit-tree", &b_tree, "-p", mb, "-m", "grove merged check"])?;
        let cherry = git.text(["cherry", m_oid, &tmp])?;
        if cherry.lines().any(|l| l.starts_with('-')) {
            return hit(MergedRule::Cherry, m);
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempRepo;

    fn setup() -> (TempRepo, Git) {
        let t = TempRepo::new();
        let git = Git::new(t.main());
        (t, git)
    }

    fn main_only() -> Vec<String> {
        vec!["refs/heads/main".into()]
    }

    #[test]
    fn fresh_branch_is_ancestor() {
        let (t, git) = setup();
        t.git(&t.main(), &["branch", "fresh"]);
        let m = check(&git, "refs/heads/fresh", &main_only(), Depth::Cheap)
            .unwrap()
            .unwrap();
        assert_eq!(m.rule, MergedRule::Ancestor);
        assert_eq!(m.into, "main");
    }

    #[test]
    fn unmerged_branch_is_not_merged() {
        let (t, git) = setup();
        let wt = t.add_worktree("feat", "feat");
        t.commit(&wt, "f.txt", "feature\n", "feature");
        assert_eq!(
            check(&git, "refs/heads/feat", &main_only(), Depth::Full).unwrap(),
            None
        );
    }

    #[test]
    fn no_net_changes() {
        let (t, git) = setup();
        let wt = t.add_worktree("feat", "feat");
        t.commit(&wt, "f.txt", "x\n", "add");
        t.git(&wt, &["rm", "-q", "f.txt"]);
        t.git(&wt, &["commit", "-q", "-m", "remove"]);
        t.commit(&t.main(), "m.txt", "m\n", "main moves on");
        let m = check(&git, "refs/heads/feat", &main_only(), Depth::Cheap)
            .unwrap()
            .unwrap();
        assert_eq!(m.rule, MergedRule::NoNetChanges);
    }

    #[test]
    fn squash_merge_found_by_full_rules_only() {
        let (t, git) = setup();
        let wt = t.add_worktree("feat", "feat");
        t.commit(&wt, "a.txt", "a\n", "a");
        t.commit(&wt, "b.txt", "b\n", "b");
        t.git(&t.main(), &["merge", "-q", "--squash", "feat"]);
        t.git(&t.main(), &["commit", "-q", "-m", "squash feat"]);
        t.commit(&t.main(), "later.txt", "later\n", "main moves on");
        assert_eq!(
            check(&git, "refs/heads/feat", &main_only(), Depth::Cheap).unwrap(),
            None
        );
        let m = check(&git, "refs/heads/feat", &main_only(), Depth::Full)
            .unwrap()
            .unwrap();
        assert_eq!(m.rule, MergedRule::MergeTree);
    }

    #[test]
    fn squash_then_conflicting_edit_found_by_cherry() {
        let (t, git) = setup();
        let wt = t.add_worktree("feat", "feat");
        t.commit(&wt, "a.txt", "one\n", "a1");
        t.commit(&wt, "a.txt", "two\n", "a2");
        t.git(&t.main(), &["merge", "-q", "--squash", "feat"]);
        t.git(&t.main(), &["commit", "-q", "-m", "squash feat"]);
        t.commit(&t.main(), "a.txt", "three\n", "edit same lines");
        let m = check(&git, "refs/heads/feat", &main_only(), Depth::Full)
            .unwrap()
            .unwrap();
        assert_eq!(m.rule, MergedRule::Cherry);
    }

    #[test]
    fn remote_candidate_is_checked() {
        let (t, git) = setup();
        let wt = t.add_worktree("feat", "feat");
        t.commit(&wt, "f.txt", "f\n", "f");
        // Simulate origin/main having merged feat while local main is behind.
        let feat = t.git(&t.main(), &["rev-parse", "feat"]);
        t.git(
            &t.main(),
            &["update-ref", "refs/remotes/origin/main", &feat],
        );
        let base = Base {
            name: "main".into(),
            remote_tracking: false,
            source: BaseSource::MainCheckout,
        };
        let c = candidates(&git, &base, "origin").unwrap();
        assert_eq!(
            c,
            vec![
                "refs/heads/main".to_string(),
                "refs/remotes/origin/main".to_string()
            ]
        );
        let m = check(&git, "refs/heads/feat", &c, Depth::Cheap)
            .unwrap()
            .unwrap();
        assert_eq!(m.into, "origin/main");
    }

    #[test]
    fn unborn_branch() {
        let (t, git) = setup();
        let wt = t.dir().join("orphan");
        t.git(
            &t.main(),
            &[
                "worktree",
                "add",
                "-q",
                "--orphan",
                "-b",
                "fresh",
                wt.to_str().unwrap(),
            ],
        );
        let m = check(&git, "refs/heads/fresh", &main_only(), Depth::Full)
            .unwrap()
            .unwrap();
        assert_eq!(m.rule, MergedRule::Unborn);
    }

    #[test]
    fn base_resolution_order() {
        let (t, git) = setup();
        t.git(&t.main(), &["branch", "develop"]);
        t.git(&t.main(), &["branch", "feat"]);

        let b = resolve_base(&git, Some("feat"), Some("main"), "origin")
            .unwrap()
            .unwrap();
        assert_eq!(
            (b.name.as_str(), b.source),
            ("main", BaseSource::MainCheckout)
        );

        t.git(&t.main(), &["config", "branch.feat.grove-base", "develop"]);
        let b = resolve_base(&git, Some("feat"), Some("main"), "origin")
            .unwrap()
            .unwrap();
        assert_eq!(
            (b.name.as_str(), b.source),
            ("develop", BaseSource::GroveBase)
        );

        assert_eq!(resolve_base(&git, None, None, "origin").unwrap(), None);

        let head = t.git(&t.main(), &["rev-parse", "HEAD"]);
        t.git(
            &t.main(),
            &["update-ref", "refs/remotes/origin/trunk", &head],
        );
        t.git(
            &t.main(),
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/trunk",
            ],
        );
        let b = resolve_base(&git, None, None, "origin").unwrap().unwrap();
        assert_eq!(b.name, "origin/trunk");
        assert!(b.remote_tracking);
        t.git(&t.main(), &["branch", "trunk"]);
        let b = resolve_base(&git, None, None, "origin").unwrap().unwrap();
        assert_eq!(b.name, "trunk");
        assert!(!b.remote_tracking);
    }
}
