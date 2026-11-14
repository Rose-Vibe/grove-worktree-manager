mod common;

use std::path::{Path, PathBuf};

use common::{TestEnv, redact};
use predicates::str::contains;

fn stdout_of(cmd: &mut assert_cmd::Command) -> String {
    let out = cmd.assert().success().get_output().stdout.clone();
    String::from_utf8(out).unwrap()
}

fn same_path(printed: &str, expected: &Path) -> bool {
    let a = dunce::canonicalize(printed.trim()).unwrap();
    let b = dunce::canonicalize(expected).unwrap();
    a == b
}

/// alpha with: feat (one unmerged commit, wip/feat exists), dirty (merged, one untracked file,
/// stale lock), plus a foreign detached worktree outside the repo dir.
fn fixture(env: &TestEnv, parent: &Path) -> (PathBuf, PathBuf) {
    let repo = env.repo(parent, "alpha");
    let main = env.main_of(&repo);
    let feat = env.add_worktree(&repo, "feat", "feat");
    env.commit_file(&feat, "f.txt", "f\n", "feature");
    env.git(&main, &["branch", "wip/feat"]);
    let dirty = env.add_worktree(&repo, "dirty", "dirty");
    env.write(&dirty.join("new.txt"), "x");
    env.git(
        &main,
        &[
            "worktree",
            "lock",
            "--reason",
            "grove pid 0: removing",
            dirty.to_str().unwrap(),
        ],
    );
    let foreign = env.dir.join("elsewhere").join("x");
    env.git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            foreign.to_str().unwrap(),
        ],
    );
    (repo, foreign)
}

/// Replaces volatile JSON values (timestamps) before path/oid redaction.
fn scrub_json(env: &TestEnv, text: &str) -> String {
    fn walk(v: &mut serde_json::Value) {
        match v {
            serde_json::Value::Object(map) => {
                for (k, v) in map.iter_mut() {
                    if k == "created_at" && !v.is_null() {
                        *v = serde_json::Value::String("[TS]".into());
                    } else {
                        walk(v);
                    }
                }
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(walk),
            _ => {}
        }
    }
    let mut v: serde_json::Value = serde_json::from_str(text).unwrap();
    walk(&mut v);
    redact(env, &serde_json::to_string_pretty(&v).unwrap())
}

#[test]
fn ls_single_repo_human() {
    let env = TestEnv::new();
    let (repo, _) = fixture(&env, &env.dir);
    let out = stdout_of(env.grove(&repo).arg("ls"));
    insta::assert_snapshot!(redact(&env, &out));
}

#[test]
fn ls_single_repo_json() {
    let env = TestEnv::new();
    let (repo, _) = fixture(&env, &env.dir);
    let out = stdout_of(env.grove(&env.main_of(&repo)).args(["ls", "--json"]));
    insta::assert_snapshot!(scrub_json(&env, &out));
}

#[test]
fn ls_never_writes_slots_and_slot_assigns_lazily() {
    let env = TestEnv::new();
    let (repo, _) = fixture(&env, &env.dir);
    let main = env.main_of(&repo);
    let admin = main.join(".git").join("worktrees");

    stdout_of(env.grove(&repo).arg("ls"));
    assert!(!admin.join("feat").join("grove-slot").exists());

    let feat = repo.join("worktrees").join("feat");
    assert_eq!(stdout_of(env.grove(&feat).arg("slot")).trim(), "1");
    assert_eq!(
        stdout_of(env.grove(&repo).args(["slot", "dirty"])).trim(),
        "2"
    );
    assert_eq!(stdout_of(env.grove(&feat).arg("slot")).trim(), "1");
    assert_eq!(stdout_of(env.grove(&main).arg("slot")).trim(), "0");
    let json = stdout_of(env.grove(&repo).args(["slot", "x", "--json"]));
    assert!(json.contains("\"slot\": 3"), "{json}");
    assert_eq!(
        std::fs::read_to_string(admin.join("feat").join("grove-slot"))
            .unwrap()
            .trim(),
        "1"
    );

    let ls = stdout_of(env.grove(&repo).arg("ls"));
    assert!(ls.lines().any(|l| l.starts_with("1  feat")), "{ls}");

    env.grove(&repo)
        .args(["slot", "nope"])
        .assert()
        .code(1)
        .stderr(contains("no worktree `nope`"));
    env.grove(&repo)
        .arg("slot")
        .assert()
        .code(1)
        .stderr(contains("not inside a checkout"));
}

#[test]
fn ls_under_root_lists_every_repo_and_reports_broken_ones() {
    let env = TestEnv::new();
    let root = env.root("r", "repos = \"repos\"\n");
    let repos = root.join("repos");
    fixture(&env, &repos);
    env.repo(&repos, "beta");
    env.repo_with_config(&repos, "broken", "[nope]\n");

    let out = stdout_of(env.grove(&root).arg("ls"));
    insta::assert_snapshot!(redact(&env, &out));

    let json = stdout_of(
        env.grove(&env.outside())
            .args(["ls", "--json", "--root"])
            .arg(&root),
    );
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    let names: Vec<_> = v["repos"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, vec!["alpha", "beta", "broken"]);
    assert!(v["repos"][2]["error"].as_str().unwrap().contains("nope"));

    // Inside a repo, only that repo is listed; --repo picks one by name from anywhere under the root.
    let only = stdout_of(env.grove(&repos.join("beta")).args(["ls", "--json"]));
    let v: serde_json::Value = serde_json::from_str(&only).unwrap();
    assert_eq!(v["repos"].as_array().unwrap().len(), 1);
    let named = stdout_of(env.grove(&root).args(["ls", "--json", "--repo", "beta"]));
    let v: serde_json::Value = serde_json::from_str(&named).unwrap();
    assert_eq!(v["repos"][0]["name"], "beta");
}

#[test]
fn ls_merged_full_finds_squash_merges() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let main = env.main_of(&repo);
    let wt = env.add_worktree(&repo, "sq", "sq");
    env.commit_file(&wt, "a.txt", "a\n", "a");
    env.commit_file(&wt, "b.txt", "b\n", "b");
    env.git(&main, &["merge", "-q", "--squash", "sq"]);
    env.git(&main, &["commit", "-q", "-m", "squash"]);

    let cheap = stdout_of(env.grove(&repo).arg("ls"));
    assert!(!cheap.contains("merged("), "{cheap}");
    let full = stdout_of(env.grove(&repo).args(["ls", "--merged-full"]));
    assert!(full.contains("merged(merge-tree)"), "{full}");
}

#[test]
fn path_resolution() {
    let env = TestEnv::new();
    let root = env.root("r", "repos = \"repos\"\n");
    let repos = root.join("repos");
    let (repo, foreign) = fixture(&env, &repos);
    let main = env.main_of(&repo);
    let feat = repo.join("worktrees").join("feat");
    std::fs::create_dir_all(feat.join("deep")).unwrap();

    let p = |cwd: &Path, args: &[&str]| stdout_of(env.grove(cwd).arg("path").args(args));
    assert!(same_path(&p(&feat.join("deep"), &[]), &feat));
    assert!(same_path(&p(&main, &[]), &main));
    assert!(same_path(&p(&foreign, &[]), &foreign));
    assert!(same_path(&p(&root, &["alpha"]), &repo));
    assert!(same_path(&p(&root, &["alpha/"]), &main));
    assert!(same_path(&p(&root, &["alpha/0"]), &main));
    assert!(same_path(&p(&root, &["alpha/feat"]), &feat));
    assert!(same_path(
        &p(
            &env.outside(),
            &["--root", root.to_str().unwrap(), "alpha/dirty"]
        ),
        &repo.join("worktrees").join("dirty")
    ));

    let json = stdout_of(env.grove(&root).args(["path", "alpha/feat", "--json"]));
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert!(same_path(v["path"].as_str().unwrap(), &feat));

    env.grove(&root)
        .args(["path", "alpha/nope"])
        .assert()
        .code(1)
        .stderr(contains("no worktree `nope`"));
    env.grove(&main)
        .args(["path", "feat"])
        .assert()
        .code(1)
        .stderr(contains("hint: to name a worktree"));
    env.grove(&repo)
        .arg("path")
        .assert()
        .code(1)
        .stderr(contains("not inside a checkout"));
}

#[test]
fn path_in_standalone_repo_by_own_name() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "solo");
    let wt = env.add_worktree(&repo, "w", "w");
    let out = stdout_of(env.grove(&repo).args(["path", "solo/w"]));
    assert!(same_path(&out, &wt));
}

#[test]
fn completions_generate() {
    let env = TestEnv::new();
    let ps = stdout_of(
        env.grove(&env.outside())
            .args(["completions", "powershell"]),
    );
    assert!(ps.contains("Register-ArgumentCompleter"));
    assert!(ps.contains("'wt'"));
    let bash = stdout_of(env.grove(&env.outside()).args(["completions", "bash"]));
    assert!(bash.contains("_grove"));
}
