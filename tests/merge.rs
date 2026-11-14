mod common;

use std::path::{Path, PathBuf};

use common::{TestEnv, stderr_of, stdout_of};
use predicates::str::contains;

fn new_wt(env: &TestEnv, repo: &Path, name: &str, extra: &[&str]) -> PathBuf {
    let out = stdout_of(
        env.grove(repo)
            .args(["wt", "new", name, "--no-fetch"])
            .args(extra),
    );
    PathBuf::from(out.trim())
}

fn rev(env: &TestEnv, repo: &Path, r: &str) -> String {
    env.git(&env.main_of(repo), &["rev-parse", r])
}

fn branch_exists(env: &TestEnv, repo: &Path, branch: &str) -> bool {
    !env.git(&env.main_of(repo), &["branch", "--list", branch])
        .is_empty()
}

#[test]
fn ff_only_into_checked_out_main_then_removes() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let wt = new_wt(&env, &repo, "feat", &[]);
    let tip = env.commit_file(&wt, "f.txt", "f\n", "feature");

    // Run from inside the worktree: grove must leave it before deleting it.
    env.grove(&wt)
        .args(["wt", "merge"])
        .assert()
        .success()
        .stderr(contains("fast-forward"))
        .stderr(contains("deleted branch feat"));
    assert_eq!(rev(&env, &repo, "main"), tip);
    assert!(!wt.exists());
    assert!(!branch_exists(&env, &repo, "feat"));
    // The main checkout's files moved with its branch.
    assert!(env.main_of(&repo).join("f.txt").is_file());
}

#[test]
fn nested_repo_made_during_the_merge_keeps_the_worktree() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let main = env.main_of(&repo);
    env.commit_file(&main, ".gitignore", "vendor/\n", "ignore");
    let wt = new_wt(&env, &repo, "feat", &[]);
    env.commit_file(&wt, "f.txt", "f\n", "feature");
    let lib = wt.join("vendor").join("lib");
    let lib_arg = lib.to_string_lossy().replace('\\', "/");
    // A git post-merge hook in the checkout being merged into, run after grove's pre-check.
    let hook = main.join(".git").join("hooks").join("post-merge");
    env.write(
        &hook,
        &format!(
            "#!/bin/sh\nunset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE\ngit init -q '{lib_arg}' && git -C '{lib_arg}' commit -q --allow-empty -m hookwork\n"
        ),
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    env.grove(&repo)
        .args(["wt", "merge", "feat"])
        .assert()
        .code(4)
        .stderr(contains("merged, but kept"))
        .stderr(contains("nested git repo"));
    assert!(lib.join(".git").exists());
    assert!(wt.exists());
    assert!(branch_exists(&env, &repo, "feat"));
}

#[test]
fn merges_the_branch_not_a_tag_with_the_same_name() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let main = env.main_of(&repo);
    let wt = new_wt(&env, &repo, "feat", &[]);
    let tip = env.commit_file(&wt, "f.txt", "f\n", "feature");
    env.git(&main, &["tag", "feat", "main"]);
    env.grove(&repo)
        .args(["wt", "merge", "feat"])
        .assert()
        .success();
    assert_eq!(rev(&env, &repo, "refs/heads/main"), tip);
    assert!(!wt.exists());
}

#[test]
fn merge_mode_creates_a_merge_commit() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let main = env.main_of(&repo);
    let wt = new_wt(&env, &repo, "feat", &[]);
    let tip = env.commit_file(&wt, "f.txt", "f\n", "feature");
    let moved = env.commit_file(&main, "m.txt", "m\n", "main moves on");

    // ff-only refuses diverged history and changes nothing.
    let out = env
        .grove(&repo)
        .args(["wt", "merge", "feat", "--ff-only"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", stderr_of(&out));
    assert!(stderr_of(&out).contains("--merge"), "{}", stderr_of(&out));
    assert_eq!(rev(&env, &repo, "main"), moved);
    assert!(wt.exists());

    env.grove(&repo)
        .args(["wt", "merge", "feat", "--merge"])
        .assert()
        .success()
        .stderr(contains("merge commit"));
    assert_eq!(rev(&env, &repo, "main^1"), moved);
    assert_eq!(rev(&env, &repo, "main^2"), tip);
    assert!(!wt.exists());
    assert!(!branch_exists(&env, &repo, "feat"));
}

#[test]
fn merge_mode_from_config_and_conflicts_are_aborted() {
    let env = TestEnv::new();
    let repo = env.repo_with_config(&env.dir, "alpha", "[merge]\nmode = \"merge\"\n");
    let main = env.main_of(&repo);
    let wt = new_wt(&env, &repo, "feat", &[]);
    env.commit_file(&wt, "README.md", "theirs\n", "feature edit");
    let moved = env.commit_file(&main, "README.md", "ours\n", "main edit");

    env.grove(&repo)
        .args(["wt", "merge", "feat"])
        .assert()
        .code(1)
        .stderr(contains("the merge was aborted"));
    assert_eq!(rev(&env, &repo, "main"), moved);
    assert!(!main.join(".git").join("MERGE_HEAD").exists());
    assert_eq!(env.git(&main, &["status", "--porcelain"]), "");
    assert!(wt.exists());
}

#[test]
fn keep_and_config_remove_false_keep_the_worktree() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let wt = new_wt(&env, &repo, "feat", &[]);
    let tip = env.commit_file(&wt, "f.txt", "f\n", "feature");
    env.grove(&repo)
        .args(["wt", "merge", "feat", "--keep"])
        .assert()
        .success();
    assert_eq!(rev(&env, &repo, "main"), tip);
    assert!(wt.exists());
    assert!(branch_exists(&env, &repo, "feat"));

    env.write(&repo.join("grove.repo.toml"), "[merge]\nremove = false\n");
    let tip = env.commit_file(&wt, "g.txt", "g\n", "more");
    env.grove(&repo)
        .args(["wt", "merge", "feat"])
        .assert()
        .success();
    assert_eq!(rev(&env, &repo, "main"), tip);
    assert!(wt.exists());
}

#[test]
fn not_checked_out_base_uses_update_ref_for_ff_only() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let main = env.main_of(&repo);
    env.git(&main, &["branch", "develop"]);
    let wt = new_wt(&env, &repo, "feat", &["--base", "develop"]);
    let tip = env.commit_file(&wt, "f.txt", "f\n", "feature");
    let main_before = rev(&env, &repo, "main");

    // Merge mode needs a checkout of develop.
    env.grove(&repo)
        .args(["wt", "merge", "feat", "--merge"])
        .assert()
        .code(1)
        .stderr(contains("isn't checked out anywhere"));

    let out = stdout_of(env.grove(&repo).args(["wt", "merge", "feat", "--json"]));
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["method"], "update-ref");
    assert_eq!(v["into"], "develop");
    assert_eq!(v["into_source"], "grove-base");
    assert_eq!(v["new"], tip.as_str());
    assert_eq!(rev(&env, &repo, "develop"), tip);
    assert_eq!(rev(&env, &repo, "main"), main_before);
    assert!(!wt.exists());
}

#[test]
fn into_flag_and_already_merged() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let main = env.main_of(&repo);
    env.git(&main, &["branch", "release"]);
    let wt = new_wt(&env, &repo, "feat", &[]);
    let tip = env.commit_file(&wt, "f.txt", "f\n", "feature");
    env.grove(&repo)
        .args(["wt", "merge", "feat", "--into", "release", "--keep"])
        .assert()
        .success();
    assert_eq!(rev(&env, &repo, "release"), tip);

    // Already contained: nothing to merge, the worktree is still removed.
    env.git(&main, &["merge", "-q", "--ff-only", "feat"]);
    env.grove(&repo)
        .args(["wt", "merge", "feat"])
        .assert()
        .success()
        .stderr(contains("already up to date"));
    assert!(!wt.exists());
}

#[test]
fn into_other_branch_deletes_the_merged_branch() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let main = env.main_of(&repo);
    env.git(&main, &["branch", "release"]);
    let wt = new_wt(&env, &repo, "feat", &[]);
    let tip = env.commit_file(&wt, "f.txt", "f\n", "feature");
    // feat's recorded base is main, which doesn't contain it; release does after the merge.
    env.grove(&repo)
        .args(["wt", "merge", "feat", "--into", "release"])
        .assert()
        .success()
        .stderr(contains("deleted branch feat"));
    assert_eq!(rev(&env, &repo, "release"), tip);
    assert!(!wt.exists());
    assert!(!branch_exists(&env, &repo, "feat"));
}

#[test]
fn dry_run_changes_nothing() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let wt = new_wt(&env, &repo, "feat", &[]);
    env.commit_file(&wt, "f.txt", "f\n", "feature");
    let before = rev(&env, &repo, "main");
    env.grove(&repo)
        .args(["wt", "merge", "feat", "--dry-run"])
        .assert()
        .success()
        .stderr(contains("would merge feat into main"))
        .stderr(contains("would then remove worktree feat"));
    assert_eq!(rev(&env, &repo, "main"), before);
    assert!(wt.exists());
}

#[test]
fn refuses_dirty_or_busy_checkouts() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let main = env.main_of(&repo);
    let wt = new_wt(&env, &repo, "feat", &[]);
    env.commit_file(&wt, "f.txt", "f\n", "feature");
    let before = rev(&env, &repo, "main");

    env.write(&wt.join("dirty.txt"), "x");
    env.grove(&repo)
        .args(["wt", "merge", "feat"])
        .assert()
        .code(4)
        .stderr(contains("uncommitted"));
    std::fs::remove_file(wt.join("dirty.txt")).unwrap();

    // An edit `git status` hides counts too.
    env.git(&wt, &["update-index", "--assume-unchanged", "f.txt"]);
    env.write(&wt.join("f.txt"), "edited\n");
    env.grove(&repo)
        .args(["wt", "merge", "feat"])
        .assert()
        .code(4)
        .stderr(contains("assume-unchanged"));
    env.git(&wt, &["update-index", "--no-assume-unchanged", "f.txt"]);
    env.git(&wt, &["checkout", "--", "f.txt"]);

    // An untracked file in the target checkout blocks too, stricter than git.
    env.write(&main.join("untracked.txt"), "x");
    env.grove(&repo)
        .args(["wt", "merge", "feat"])
        .assert()
        .code(4)
        .stderr(contains("`main`'s checkout"));
    std::fs::remove_file(main.join("untracked.txt")).unwrap();

    env.git(&main, &["bisect", "start"]);
    env.grove(&repo)
        .args(["wt", "merge", "feat"])
        .assert()
        .code(4)
        .stderr(contains("bisect in progress"));
    env.git(&main, &["bisect", "reset"]);

    env.git(&wt, &["bisect", "start"]);
    env.grove(&repo)
        .args(["wt", "merge", "feat"])
        .assert()
        .code(4)
        .stderr(contains("bisect in progress"));
    env.git(&wt, &["bisect", "reset"]);

    // A lock that removal would refuse stops the merge before anything happens.
    env.git(
        &main,
        &[
            "worktree",
            "lock",
            "--reason",
            "manual",
            wt.to_str().unwrap(),
        ],
    );
    env.grove(&repo)
        .args(["wt", "merge", "feat"])
        .assert()
        .code(4)
        .stderr(contains("--keep"));
    assert_eq!(rev(&env, &repo, "main"), before);
    assert!(wt.exists());
}

#[test]
fn refuses_detached_and_remote_tracking() {
    let env = TestEnv::new();
    let remote = env.bare_remote("alpha");
    let repo = env.clone_repo(&env.dir, "alpha", &remote, "");
    let main = env.main_of(&repo);
    let det = repo.join("worktrees").join("det");
    env.git(
        &main,
        &["worktree", "add", "-q", "--detach", det.to_str().unwrap()],
    );
    env.grove(&repo)
        .args(["wt", "merge", "det"])
        .assert()
        .code(1)
        .stderr(contains("detached HEAD"));

    let wt = new_wt(&env, &repo, "feat", &[]);
    env.commit_file(&wt, "f.txt", "f\n", "feature");
    env.grove(&repo)
        .args(["wt", "merge", "feat", "--into", "origin/main"])
        .assert()
        .code(1)
        .stderr(contains("remote-tracking"));

    // With the main checkout detached and no local main, M is origin/main: refused.
    env.git(&main, &["checkout", "-q", "--detach"]);
    env.git(&main, &["branch", "-D", "main"]);
    env.git(&main, &["config", "--unset", "branch.feat.grove-base"]);
    env.grove(&repo)
        .args(["wt", "merge", "feat"])
        .assert()
        .code(1)
        .stderr(contains("remote-tracking ref `origin/main`"));
    assert!(wt.exists());
}
