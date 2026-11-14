mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{TestEnv, stderr_of, stdout_of};
use predicates::str::contains;

fn new_wt(env: &TestEnv, repo: &Path, name: &str) -> PathBuf {
    let out = stdout_of(env.grove(repo).args(["wt", "new", name, "--no-fetch"]));
    PathBuf::from(out.trim())
}

fn registered(env: &TestEnv, repo: &Path, wt: &Path) -> bool {
    let needle = wt.to_string_lossy().replace('\\', "/").to_lowercase();
    env.worktree_list(repo)
        .lines()
        .filter_map(|l| l.strip_prefix("worktree "))
        .any(|p| p.to_lowercase() == needle)
}

fn branch_exists(env: &TestEnv, repo: &Path, branch: &str) -> bool {
    !env.git(&env.main_of(repo), &["branch", "--list", branch])
        .is_empty()
}

fn assert_gone(env: &TestEnv, repo: &Path, wt: &Path) {
    assert!(!wt.exists(), "{} still exists", wt.display());
    assert!(
        !registered(env, repo, wt),
        "{} still registered",
        wt.display()
    );
}

/// A pid no process can have: Windows pids are multiples of 4, and it exceeds Unix pid_max.
/// (The pid of an exited child is not safe: Windows recycles pids within milliseconds under
/// load, so a "dead" pid can briefly read as alive.)
fn dead_pid() -> u32 {
    999_999_999
}

fn lock_with(env: &TestEnv, repo: &Path, wt: &Path, reason: &str) {
    env.git(
        &env.main_of(repo),
        &["worktree", "lock", "--reason", reason, wt.to_str().unwrap()],
    );
}

fn prune(env: &TestEnv, repo: &Path, args: &[&str]) -> std::process::Output {
    env.grove(repo)
        .args(["wt", "prune", "--min-age", "0"])
        .args(args)
        .output()
        .unwrap()
}

fn json_token(env: &TestEnv, repo: &Path) -> String {
    let out = prune(env, repo, &["--dry-run", "--json"]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    v["token"].as_str().unwrap().to_string()
}

#[test]
fn rm_clean_worktree_and_branch_auto_delete() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let main = env.main_of(&repo);

    // Merged (no commits) and grove-created: the branch goes too.
    let feat = new_wt(&env, &repo, "feat");
    let admin = env.admin_dir(&feat);
    env.grove(&repo)
        .args(["wt", "rm", "feat"])
        .assert()
        .success()
        .stderr(contains("deleted branch feat"));
    assert_gone(&env, &repo, &feat);
    assert!(!admin.exists());
    assert!(!branch_exists(&env, &repo, "feat"));

    // Unmerged: the worktree goes, the branch stays.
    let u = new_wt(&env, &repo, "u");
    env.commit_file(&u, "u.txt", "u\n", "unmerged");
    env.grove(&repo)
        .args(["wt", "rm", "u"])
        .assert()
        .success()
        .stderr(contains("kept branch u (not merged)"));
    assert_gone(&env, &repo, &u);
    assert!(branch_exists(&env, &repo, "u"));

    // Not grove-created (wt checkout): kept even though merged.
    env.git(&main, &["branch", "co"]);
    env.grove(&repo)
        .args(["wt", "checkout", "co", "--no-fetch"])
        .assert()
        .success();
    env.grove(&repo).args(["wt", "rm", "co"]).assert().success();
    assert!(branch_exists(&env, &repo, "co"));

    // WIP branches are never auto-deleted.
    env.grove(&repo)
        .args(["wt", "new", "w", "--branch", "wip/w", "--no-fetch"])
        .assert()
        .success();
    env.grove(&repo).args(["wt", "rm", "w"]).assert().success();
    assert!(branch_exists(&env, &repo, "wip/w"));

    // auto-delete = "never".
    env.write(
        &repo.join("grove.repo.toml"),
        "[branch]\nauto-delete = \"never\"\n",
    );
    new_wt(&env, &repo, "n");
    env.grove(&repo).args(["wt", "rm", "n"]).assert().success();
    assert!(branch_exists(&env, &repo, "n"));
}

#[test]
fn rm_targets_cwd_and_json() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let wt = new_wt(&env, &repo, "here");
    fs::create_dir_all(wt.join("sub")).unwrap();
    let json = stdout_of(env.grove(&wt.join("sub")).args(["wt", "rm", "--json"]));
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(v["name"], "here");
    assert_eq!(v["branch_deleted"], "here");
    assert_gone(&env, &repo, &wt);
}

#[test]
fn main_checkout_is_never_removed() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let main = env.main_of(&repo);
    for args in [
        vec!["wt", "rm", "alpha"],
        vec!["wt", "rm", "--force", main.to_str().unwrap()],
    ] {
        env.grove(&repo)
            .args(&args)
            .assert()
            .code(4)
            .stderr(contains("main checkout"));
    }
    env.grove(&main)
        .args(["wt", "rm", "--force"])
        .assert()
        .code(4)
        .stderr(contains("main checkout"));
    new_wt(&env, &repo, "x");
    let out = prune(&env, &repo, &["--force", "--dry-run", "--json"]);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let names: Vec<&str> = v["targets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["x"]);
    assert!(main.join(".git").exists());
}

#[test]
fn dirty_worktree_dispositions() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");

    let a = new_wt(&env, &repo, "a");
    env.write(&a.join("new.txt"), "x");
    env.grove(&repo)
        .args(["wt", "rm", "a"])
        .assert()
        .code(4)
        .stderr(contains("uncommitted"));
    assert!(a.join("new.txt").exists());

    env.grove(&repo)
        .args(["wt", "rm", "a", "--dry-run"])
        .assert()
        .code(4);
    env.grove(&repo)
        .args(["wt", "rm", "a", "--force", "--dry-run"])
        .assert()
        .success();
    assert!(a.exists());

    env.grove(&repo)
        .args(["wt", "rm", "a", "--force"])
        .assert()
        .success();
    assert_gone(&env, &repo, &a);
    assert!(!branch_exists(&env, &repo, "wip/a"));

    let b = new_wt(&env, &repo, "b");
    env.write(&b.join("new.txt"), "x");
    env.grove(&repo)
        .args(["wt", "rm", "b", "--wip"])
        .assert()
        .success()
        .stderr(contains("saved b to wip/b"));
    assert_gone(&env, &repo, &b);
    assert_eq!(
        env.git(&env.main_of(&repo), &["show", "wip/b:new.txt"]),
        "x"
    );
}

#[test]
fn wip_commit_contents_and_remove_hooks() {
    let env = TestEnv::new();
    let repo = env.repo_with_config(
        &env.dir,
        "alpha",
        r#"
[hooks]
before-worktree-remove = ['echo "$GROVE_SLOT $GROVE_DISPOSITION" > "$GROVE_REPO_DIR/before.txt"']
after-worktree-remove = ['echo "$GROVE_WIP_BRANCH $GROVE_WORKTREE_NAME" > after.txt']
"#,
    );
    let main = env.main_of(&repo);
    let wt = new_wt(&env, &repo, "feat");
    env.commit_file(&wt, ".gitignore", "*.log\n", "ignore");
    env.commit_file(&wt, "gone.txt", "bye\n", "to delete");
    env.write(&wt.join("staged.txt"), "staged\n");
    env.git(&wt, &["add", "staged.txt"]);
    env.write(&wt.join("README.md"), "unstaged\n");
    fs::remove_file(wt.join("gone.txt")).unwrap();
    env.write(&wt.join("dir").join("untracked.txt"), "new\n");
    env.write(&wt.join("debug.log"), "ignored\n");
    let head = env.git(&wt, &["rev-parse", "HEAD"]);

    env.grove(&repo)
        .args(["wt", "rm", "feat", "--wip"])
        .assert()
        .success();
    assert_gone(&env, &repo, &wt);

    let files = env.git(&main, &["ls-tree", "-r", "--name-only", "wip/feat"]);
    let files: Vec<&str> = files.lines().collect();
    assert_eq!(
        files,
        vec![".gitignore", "README.md", "dir/untracked.txt", "staged.txt"]
    );
    assert_eq!(env.git(&main, &["show", "wip/feat:README.md"]), "unstaged");
    assert_eq!(env.git(&main, &["rev-parse", "wip/feat^"]), head);
    assert!(branch_exists(&env, &repo, "feat"), "unmerged branch kept");

    assert_eq!(
        fs::read_to_string(repo.join("before.txt")).unwrap().trim(),
        "1 wip"
    );
    assert_eq!(
        fs::read_to_string(repo.join("after.txt")).unwrap().trim(),
        "wip/feat feat"
    );
}

#[test]
fn in_progress_operation() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let main = env.main_of(&repo);
    let wt = new_wt(&env, &repo, "c");
    env.commit_file(&wt, "README.md", "worktree\n", "wt side");
    env.commit_file(&main, "README.md", "main\n", "main side");
    let out = env.git_cmd(&wt).args(["merge", "main"]).output().unwrap();
    assert!(!out.status.success(), "expected a conflict");

    for args in [vec![], vec!["--wip"]] {
        env.grove(&repo)
            .args(["wt", "rm", "c"])
            .args(&args)
            .assert()
            .code(4)
            .stderr(contains("merge in progress"));
    }
    assert!(wt.exists());
    env.grove(&repo)
        .args(["wt", "rm", "c", "--force"])
        .assert()
        .success();
    assert_gone(&env, &repo, &wt);
}

#[test]
fn live_and_no_pid_locks_block_even_force_with_lock_report() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let live = new_wt(&env, &repo, "live");
    let manual = new_wt(&env, &repo, "manual");
    let me = std::process::id();
    lock_with(&env, &repo, &live, &format!("grove pid {me}: agent"));
    env.grove(&repo)
        .args(["wt", "lock", "manual"])
        .assert()
        .success();

    let out = env
        .grove(&repo)
        .args(["wt", "rm", "live", "--force"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(4), "{}", stderr_of(&out));
    let err = stderr_of(&out);
    let lock_file = env.admin_dir(&live).join("locked");
    assert!(err.contains(&lock_file.display().to_string()), "{err}");
    assert!(err.contains(&format!("\"grove pid {me}: agent\"")), "{err}");
    assert!(err.contains(&format!("pid: {me} (alive)")), "{err}");
    assert!(err.contains("worktree unlock"), "{err}");
    assert!(err.contains("grove wt unlock live"), "{err}");

    env.grove(&repo)
        .args(["wt", "rm", "manual", "--force"])
        .assert()
        .code(4)
        .stderr(contains("no pid"))
        .stderr(contains("grove: locked"));

    let out = prune(&env, &repo, &["--force", "--yes"]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert!(live.exists() && manual.exists());
    let err = stderr_of(&out);
    assert!(err.contains("nothing to prune"), "{err}");
    assert!(err.contains("lock file:"), "{err}");

    // Locks survive the attempts.
    assert!(lock_file.exists());
    assert_eq!(
        fs::read_to_string(env.admin_dir(&manual).join("locked"))
            .unwrap()
            .trim(),
        "grove: locked"
    );
}

#[test]
fn only_groves_reason_format_names_a_pid() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let a = new_wt(&env, &repo, "a");
    // Mentions a dead pid, but isn't grove's format: never stale.
    lock_with(&env, &repo, &a, &format!("agent pid {}", dead_pid()));
    env.grove(&repo)
        .args(["wt", "rm", "a", "--force"])
        .assert()
        .code(4)
        .stderr(contains("no pid"));
    assert!(a.exists());
}

#[test]
fn stale_lock_is_taken_over() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let a = new_wt(&env, &repo, "a");
    let b = new_wt(&env, &repo, "b");
    lock_with(
        &env,
        &repo,
        &a,
        &format!("grove pid {}: creating", dead_pid()),
    );
    lock_with(
        &env,
        &repo,
        &b,
        &format!("grove pid {}: creating", dead_pid()),
    );
    env.grove(&repo).args(["wt", "rm", "a"]).assert().success();
    assert_gone(&env, &repo, &a);
    let out = prune(&env, &repo, &["--yes"]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert_gone(&env, &repo, &b);
}

#[test]
fn rows_combine_and_blocks_win() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");

    // A stale lock alone would allow removal, but the dirty row still blocks.
    let a = new_wt(&env, &repo, "a");
    lock_with(&env, &repo, &a, &format!("grove pid {}: x", dead_pid()));
    env.write(&a.join("new.txt"), "x");
    let out = env
        .grove(&repo)
        .args(["wt", "rm", "a", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(4), "{}", stderr_of(&out));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let reasons: Vec<&str> = v["assessment"]["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r.as_str().unwrap())
        .collect();
    assert!(
        reasons.iter().any(|r| r.starts_with("stale lock")),
        "{reasons:?}"
    );
    assert!(
        reasons
            .iter()
            .any(|r| r.starts_with("block: 1 uncommitted")),
        "{reasons:?}"
    );
    env.grove(&repo)
        .args(["wt", "rm", "a", "--force"])
        .assert()
        .success();
    assert_gone(&env, &repo, &a);

    // Live lock + dirty + --force: the lock still wins, and --json carries the lock report.
    let b = new_wt(&env, &repo, "b");
    env.write(&b.join("new.txt"), "x");
    lock_with(
        &env,
        &repo,
        &b,
        &format!("grove pid {}: x", std::process::id()),
    );
    let out = env
        .grove(&repo)
        .args(["wt", "rm", "b", "--force", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(4), "{}", stderr_of(&out));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let lock = &v["assessment"]["lock"];
    assert_eq!(lock["pid"], std::process::id());
    assert_eq!(lock["pid_alive"], true);
    assert!(lock["lock_file"].as_str().unwrap().ends_with("locked"));
    assert!(
        lock["unlock_commands"][0]
            .as_str()
            .unwrap()
            .contains("worktree unlock")
    );

    // Merged but young, in prune: keep.
    let out = env
        .grove(&repo)
        .args([
            "wt",
            "prune",
            "--force",
            "--dry-run",
            "--json",
            "--min-age",
            "1d",
        ])
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let t = &v["targets"][0];
    assert_eq!(t["verdict"], "keep");
    let reasons = t["reasons"].to_string();
    assert!(reasons.contains("merged (ancestor into main)"), "{reasons}");
    assert!(reasons.contains("keep: younger"), "{reasons}");
}

#[test]
fn failing_before_hook_aborts_removal_and_releases_claim() {
    let env = TestEnv::new();
    let repo = env.repo_with_config(
        &env.dir,
        "alpha",
        "[hooks]\nbefore-worktree-remove = [\"exit 5\"]\n",
    );
    let a = new_wt(&env, &repo, "a");
    env.grove(&repo)
        .args(["wt", "rm", "a"])
        .assert()
        .code(1)
        .stderr(contains("exited with 5"));
    assert!(a.exists() && registered(&env, &repo, &a));
    assert!(!env.admin_dir(&a).join("locked").exists());
    env.grove(&repo)
        .args(["wt", "rm", "a", "--no-hooks"])
        .assert()
        .success();
}

#[test]
fn prune_merged_rule_and_dispositions() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let m = new_wt(&env, &repo, "m");
    let u = new_wt(&env, &repo, "u");
    env.commit_file(&u, "u.txt", "u\n", "unmerged");
    let du = new_wt(&env, &repo, "du");
    env.commit_file(&du, "du.txt", "du\n", "unmerged");
    env.write(&du.join("dirty.txt"), "dirty");
    let d = new_wt(&env, &repo, "d");
    env.write(&d.join("dirty.txt"), "dirty");

    let out = prune(&env, &repo, &["--yes"]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert_gone(&env, &repo, &m);
    assert!(u.exists() && du.exists() && d.exists());

    // --force discards the merged dirty one but never unmerged work.
    let out = prune(&env, &repo, &["--force", "--yes"]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert_gone(&env, &repo, &d);
    assert!(u.exists() && du.exists());
    assert!(stderr_of(&out).contains("prune --force never discards unmerged work"));

    // --wip removes the rest, saving dirty work and keeping unmerged branches.
    let out = prune(&env, &repo, &["--wip", "--yes"]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert_gone(&env, &repo, &u);
    assert_gone(&env, &repo, &du);
    assert!(branch_exists(&env, &repo, "u"));
    assert!(branch_exists(&env, &repo, "du"));
    assert_eq!(
        env.git(&env.main_of(&repo), &["show", "wip/du:dirty.txt"]),
        "dirty"
    );
    assert!(
        !branch_exists(&env, &repo, "wip/u"),
        "clean: nothing to save"
    );
}

#[test]
fn prune_min_age() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let y = new_wt(&env, &repo, "young");
    let out = env
        .grove(&repo)
        .args(["wt", "prune", "--yes"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert!(stderr_of(&out).contains("younger than the minimum age (10m)"));
    assert!(y.exists());
    for args in [vec!["--wip"], vec!["--force"]] {
        env.grove(&repo)
            .args(["wt", "prune", "--yes", "--min-age", "1h"])
            .args(&args)
            .assert()
            .success();
        assert!(y.exists());
    }
    // Age comes from grove-created-at.
    let admin = env.admin_dir(&y);
    fs::write(admin.join("grove-created-at"), "1000\n").unwrap();
    env.grove(&repo)
        .args(["wt", "prune", "--yes"])
        .assert()
        .success();
    assert_gone(&env, &repo, &y);
}

#[test]
fn prunable_missing_dir() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let a = new_wt(&env, &repo, "a");
    let b = new_wt(&env, &repo, "b");
    fs::remove_dir_all(&a).unwrap();
    fs::remove_dir_all(&b).unwrap();
    env.grove(&repo)
        .args(["wt", "rm", "a"])
        .assert()
        .success()
        .stderr(contains("deleted branch a"));
    assert_gone(&env, &repo, &a);
    let out = prune(&env, &repo, &["--yes"]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert_gone(&env, &repo, &b);
}

#[test]
fn prunable_dir_with_missing_git_file_is_repaired_then_removed() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let a = new_wt(&env, &repo, "a");
    env.write(&a.join("work.txt"), "unsaved");
    fs::remove_file(a.join(".git")).unwrap();

    // After repair it classifies normally: dirty blocks.
    env.grove(&repo)
        .args(["wt", "rm", "a"])
        .assert()
        .code(4)
        .stderr(contains("repairing"))
        .stderr(contains("uncommitted"));
    assert!(a.join(".git").is_file());
    env.grove(&repo)
        .args(["wt", "rm", "a", "--wip"])
        .assert()
        .success();
    assert_gone(&env, &repo, &a);
    assert_eq!(
        env.git(&env.main_of(&repo), &["show", "wip/a:work.txt"]),
        "unsaved"
    );
}

#[test]
fn broken_worktree_only_removed_by_explicit_force() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    // Prunable but unmerged, so prune keeps it; a repo-wide `git worktree prune` would drop it.
    let keep = new_wt(&env, &repo, "keep");
    env.commit_file(&keep, "k.txt", "k\n", "unmerged");
    fs::remove_dir_all(&keep).unwrap();
    let brk = new_wt(&env, &repo, "brk");
    let admin = env.admin_dir(&brk);
    fs::remove_file(brk.join(".git")).unwrap();
    fs::remove_file(admin.join("HEAD")).unwrap();

    for args in [vec![], vec!["--wip"]] {
        env.grove(&repo)
            .args(["wt", "rm", "brk"])
            .args(&args)
            .assert()
            .code(4)
            .stderr(contains("broken"));
    }
    let out = prune(&env, &repo, &["--force", "--yes"]);
    assert!(brk.exists(), "{}", stderr_of(&out));

    env.grove(&repo)
        .args(["wt", "rm", "brk", "--force"])
        .assert()
        .success();
    assert!(!brk.exists());
    assert!(!admin.exists());
    assert!(!registered(&env, &repo, &brk));
    assert!(
        env.admin_dir(&env.main_of(&repo))
            .join("worktrees")
            .join("keep")
            .exists(),
        "other admin dirs untouched"
    );
}

#[test]
fn detached_head_on_no_branch() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let main = env.main_of(&repo);
    let det = new_wt(&env, &repo, "det");
    env.git(&det, &["checkout", "-q", "--detach"]);
    let orphan = env.commit_file(&det, "d.txt", "d\n", "detached work");

    env.grove(&repo)
        .args(["wt", "rm", "det"])
        .assert()
        .code(4)
        .stderr(contains("is on no branch"));
    let out = prune(&env, &repo, &["--force", "--yes"]);
    assert!(det.exists(), "{}", stderr_of(&out));
    assert!(stderr_of(&out).contains("only `grove wt rm --force det` discards it"));

    // --wip keeps the commit on wip/detached-<name>, even though the tree is clean.
    env.grove(&repo)
        .args(["wt", "rm", "det", "--wip"])
        .assert()
        .success();
    assert_gone(&env, &repo, &det);
    assert_eq!(env.git(&main, &["rev-parse", "wip/detached-det"]), orphan);

    let det2 = new_wt(&env, &repo, "det2");
    env.git(&det2, &["checkout", "-q", "--detach"]);
    env.commit_file(&det2, "d2.txt", "d\n", "more detached work");
    env.grove(&repo)
        .args(["wt", "rm", "det2", "--force"])
        .assert()
        .success();
    assert_gone(&env, &repo, &det2);

    // Detached on a commit a branch reaches is fine.
    let det3 = new_wt(&env, &repo, "det3");
    env.git(&det3, &["checkout", "-q", "--detach", "main"]);
    env.grove(&repo)
        .args(["wt", "rm", "det3"])
        .assert()
        .success();
}

#[test]
fn foreign_worktrees() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let main = env.main_of(&repo);
    let foreign = env.dir.join("elsewhere").join("fx");
    env.git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "fx",
            foreign.to_str().unwrap(),
        ],
    );

    let out = prune(&env, &repo, &["--force", "--yes", "--json"]);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(v["targets"].as_array().unwrap().is_empty());
    assert!(foreign.exists());

    env.grove(&repo)
        .args(["wt", "rm", "fx"])
        .assert()
        .code(1)
        .stderr(contains("foreign worktree"));
    env.grove(&foreign)
        .args(["wt", "rm"])
        .assert()
        .code(1)
        .stderr(contains("foreign worktree"));
    env.grove(&repo)
        .args(["wt", "rm", foreign.to_str().unwrap()])
        .assert()
        .success();
    assert_gone(&env, &repo, &foreign);
}

fn make_dir_link(target: &Path, link: &Path) -> bool {
    #[cfg(windows)]
    {
        junction::create(target, link).is_ok()
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
}

fn make_file_symlink(target: &Path, link: &Path) -> bool {
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(target, link).is_ok()
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
}

#[test]
fn junction_targets_survive_and_worktree_dir_is_gone() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let target = env.path("shared");
    env.write(&target.join("keep.txt"), "precious");
    env.write(&target.join("nested").join("deep.txt"), "deep");
    let file_target = env.path("shared-file.txt");
    env.write(&file_target, "file target");

    // Untracked junction plus one nested in an ignored dir: needs --force.
    let a = new_wt(&env, &repo, "a");
    assert!(make_dir_link(&target, &a.join("link")));
    fs::create_dir_all(a.join("node_modules")).unwrap();
    assert!(make_dir_link(&target, &a.join("node_modules").join("pkg")));
    let has_file_link = make_file_symlink(&file_target, &a.join("file-link.txt"));
    env.grove(&repo)
        .args(["wt", "rm", "a", "--force"])
        .assert()
        .success();
    assert_gone(&env, &repo, &a);
    assert_eq!(
        fs::read_to_string(target.join("keep.txt")).unwrap(),
        "precious"
    );
    assert_eq!(
        fs::read_to_string(target.join("nested").join("deep.txt")).unwrap(),
        "deep"
    );
    if has_file_link {
        assert_eq!(fs::read_to_string(&file_target).unwrap(), "file target");
    }

    // An ignored junction leaves the worktree clean, so a plain rm removes it.
    let b = new_wt(&env, &repo, "b");
    env.write(&b.join(".gitignore"), "linked\n");
    env.git(&b, &["add", ".gitignore"]);
    env.git(&b, &["commit", "-q", "-m", "ignore linked"]);
    assert!(make_dir_link(&target, &b.join("linked")));
    env.grove(&repo).args(["wt", "rm", "b"]).assert().success();
    assert_gone(&env, &repo, &b);
    assert_eq!(
        fs::read_to_string(target.join("keep.txt")).unwrap(),
        "precious"
    );
}

#[test]
fn confirmation_flow_and_token_invalidation() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let m = new_wt(&env, &repo, "m");

    let out = prune(&env, &repo, &[]);
    assert_eq!(out.status.code(), Some(3), "{}", stderr_of(&out));
    assert!(stderr_of(&out).contains("--confirm"));
    assert!(m.exists());

    let out = prune(&env, &repo, &["--dry-run"]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert!(m.exists());

    let token = json_token(&env, &repo);
    assert_eq!(token.len(), 10);
    assert_eq!(json_token(&env, &repo), token, "same state, same token");

    // HEAD moves (still merged: no net changes), so the old token is refused.
    env.git(&m, &["commit", "-q", "--allow-empty", "-m", "empty"]);
    let out = prune(&env, &repo, &["--confirm", &token]);
    assert_eq!(out.status.code(), Some(3), "{}", stderr_of(&out));
    let err = stderr_of(&out);
    assert!(err.contains("the plan changed"), "{err}");
    assert!(m.exists());

    // A dirty file also changes it (now kept rather than removed).
    let token2 = json_token(&env, &repo);
    assert_ne!(token2, token);
    env.write(&m.join("x.txt"), "x");
    prune(&env, &repo, &["--confirm", &token2]);
    assert!(m.exists());
    fs::remove_file(m.join("x.txt")).unwrap();

    let out = prune(&env, &repo, &["--confirm", &token2]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert_gone(&env, &repo, &m);
}

#[test]
fn recheck_skips_targets_that_change_after_confirmation() {
    let env = TestEnv::new();
    let repo = env.repo_with_config(
        &env.dir,
        "alpha",
        r#"
[hooks]
before-worktree-remove = ['if [ "$GROVE_WORKTREE_NAME" = a ]; then echo x > ../b/late.txt; fi']
"#,
    );
    let a = new_wt(&env, &repo, "a");
    let b = new_wt(&env, &repo, "b");
    let c = new_wt(&env, &repo, "c");
    let token = json_token(&env, &repo);

    let out = prune(&env, &repo, &["--confirm", &token]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr_of(&out));
    let err = stderr_of(&out);
    assert!(err.contains("skipped"), "{err}");
    assert!(err.contains("uncommitted changes changed"), "{err}");
    assert_gone(&env, &repo, &a);
    assert_gone(&env, &repo, &c);
    assert!(b.join("late.txt").exists());
    assert!(
        !env.admin_dir(&b).join("locked").exists(),
        "the claim lock is released on skip"
    );
}

#[test]
fn status_config_cannot_hide_untracked_work() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let main = env.main_of(&repo);
    let feat = new_wt(&env, &repo, "feat");
    env.git(&main, &["config", "status.showUntrackedFiles", "no"]);
    env.git(&main, &["config", "diff.ignoreSubmodules", "all"]);
    env.write(&feat.join("precious.txt"), "unsaved work");

    env.grove(&repo)
        .args(["wt", "rm", "feat"])
        .assert()
        .code(4)
        .stderr(contains("uncommitted"));
    assert!(feat.join("precious.txt").exists());
    let out = prune(&env, &repo, &["--yes"]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert!(feat.join("precious.txt").exists());
    env.grove(&repo)
        .args(["wt", "merge", "feat"])
        .assert()
        .code(4)
        .stderr(contains("uncommitted"));
    assert!(feat.join("precious.txt").exists());
}

#[test]
fn nested_registered_worktree_blocks_every_disposition() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let main = env.main_of(&repo);
    env.commit_file(&main, ".gitignore", ".claude/\n", "ignore .claude");
    let outer = new_wt(&env, &repo, "outer");
    let inner = outer.join(".claude").join("worktrees").join("inner");
    env.git(
        &outer,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "inner",
            inner.to_str().unwrap(),
        ],
    );
    env.write(&inner.join("innerwork.txt"), "inner unsaved");

    for args in [vec![], vec!["--wip"], vec!["--force"]] {
        env.grove(&repo)
            .args(["wt", "rm", "outer"])
            .args(&args)
            .assert()
            .code(4)
            .stderr(contains("registered worktree"));
    }
    let out = prune(&env, &repo, &["--force", "--yes"]);
    assert!(
        stderr_of(&out).contains("registered worktree"),
        "{}",
        stderr_of(&out)
    );
    assert!(inner.join("innerwork.txt").exists());
    assert!(registered(&env, &repo, &inner));

    // Once the inner one is gone, the outer one goes normally.
    env.grove(&repo)
        .args(["wt", "rm", "--force", inner.to_str().unwrap()])
        .assert()
        .success();
    env.grove(&repo)
        .args(["wt", "rm", "outer"])
        .assert()
        .success();
    assert_gone(&env, &repo, &outer);
}

#[test]
fn nested_git_repos_block_until_forced() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let main = env.main_of(&repo);

    // Untracked: status counts it, and --wip would save only a gitlink.
    let w = new_wt(&env, &repo, "w");
    let lib = w.join("vendor").join("lib");
    fs::create_dir_all(&lib).unwrap();
    env.git(&lib, &["init", "-q"]);
    env.commit_file(&lib, "a.txt", "a\n", "local only commit");
    env.write(&lib.join("b.txt"), "uncommitted in nested");
    env.grove(&repo)
        .args(["wt", "rm", "w"])
        .assert()
        .code(4)
        .stderr(contains("uncommitted"))
        .stderr(contains("nested git repo"));
    env.grove(&repo)
        .args(["wt", "rm", "w", "--wip"])
        .assert()
        .code(4)
        .stderr(contains("nested git repo"));
    assert!(lib.join("b.txt").exists());
    assert!(!branch_exists(&env, &repo, "wip/w"));

    // Ignored: status is clean, but the repo's history would still be lost.
    let i = new_wt(&env, &repo, "i");
    env.commit_file(&i, ".gitignore", "vendor/\n", "ignore vendor");
    let ilib = i.join("vendor").join("lib");
    fs::create_dir_all(&ilib).unwrap();
    env.git(&ilib, &["init", "-q"]);
    env.commit_file(&ilib, "a.txt", "a\n", "local only commit");
    env.grove(&repo)
        .args(["wt", "rm", "i"])
        .assert()
        .code(4)
        .stderr(contains("nested git repo"));
    let out = prune(&env, &repo, &["--wip", "--yes"]);
    assert!(ilib.exists(), "{}", stderr_of(&out));

    env.grove(&repo)
        .args(["wt", "rm", "i", "--force"])
        .assert()
        .success();
    assert_gone(&env, &repo, &i);
    assert!(main.join(".git").exists());
}

#[test]
fn wip_refuses_to_record_changed_gitlinks() {
    let env = TestEnv::new();
    let repo = env.repo_with_config(
        &env.dir,
        "alpha",
        "[hooks]\nbefore-worktree-remove = ['echo ran > \"$GROVE_REPO_DIR/hook-ran\"']\n",
    );
    let main = env.main_of(&repo);
    let first = env.git(&main, &["rev-parse", "HEAD"]);
    let second = env.commit_file(&main, "m.txt", "m\n", "second");
    let w = new_wt(&env, &repo, "w");
    // An uninitialized gitlink whose staged commit differs from HEAD's.
    fs::create_dir_all(w.join("sub")).unwrap();
    env.git(
        &w,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{first},sub"),
        ],
    );
    env.git(&w, &["commit", "-q", "-m", "gitlink"]);
    env.git(
        &w,
        &[
            "update-index",
            "--cacheinfo",
            &format!("160000,{second},sub"),
        ],
    );

    // Refused at classification: dry runs show it, and no hook runs.
    env.grove(&repo)
        .args(["wt", "rm", "w", "--wip", "--dry-run"])
        .assert()
        .code(4)
        .stderr(contains("gitlink"));
    env.grove(&repo)
        .args(["wt", "rm", "w", "--wip"])
        .assert()
        .code(4)
        .stderr(contains("gitlink"));
    assert!(!repo.join("hook-ran").exists());
    assert!(w.exists() && registered(&env, &repo, &w));
    assert!(!branch_exists(&env, &repo, "wip/w"));
    assert!(!env.admin_dir(&w).join("locked").exists());
}

#[test]
fn registration_inside_with_its_dir_gone_does_not_block() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let main = env.main_of(&repo);
    let outer = new_wt(&env, &repo, "outer");
    let inner = outer.join("sub").join("inner");
    env.git(
        &main,
        &["worktree", "add", "-q", "--detach", inner.to_str().unwrap()],
    );
    fs::remove_dir_all(outer.join("sub")).unwrap();
    env.grove(&repo)
        .args(["wt", "rm", "outer"])
        .assert()
        .success();
    assert_gone(&env, &repo, &outer);
}

#[test]
fn initialized_submodules_block_until_forced() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let src = env.main_of(&env.repo(&env.dir, "subsrc"));
    let w = new_wt(&env, &repo, "w");
    env.git(
        &w,
        &["submodule", "add", "-q", src.to_str().unwrap(), "sub"],
    );
    env.git(&w, &["commit", "-q", "-m", "add submodule"]);
    env.commit_file(&w.join("sub"), "local.txt", "x\n", "unpushed in submodule");

    for args in [vec![], vec!["--wip"]] {
        env.grove(&repo)
            .args(["wt", "rm", "w"])
            .args(&args)
            .assert()
            .code(4)
            .stderr(contains("submodule"));
    }
    assert!(w.join("sub").join("local.txt").exists());
    env.grove(&repo)
        .args(["wt", "rm", "w", "--force"])
        .assert()
        .success();
    assert_gone(&env, &repo, &w);
}

#[test]
fn tag_named_like_a_branch_does_not_make_it_merged() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let main = env.main_of(&repo);

    // A tag named like B, pointing into M.
    let feat = new_wt(&env, &repo, "feat");
    let tip = env.commit_file(&feat, "work.txt", "unmerged\n", "unmerged work");
    env.git(&main, &["tag", "feat", "main"]);
    env.grove(&repo)
        .args(["wt", "rm", "feat"])
        .assert()
        .success()
        .stderr(contains("kept branch feat (not merged)"));
    assert!(branch_exists(&env, &repo, "feat"));

    // A tag named like M, pointing at B.
    let u = new_wt(&env, &repo, "u");
    let utip = env.commit_file(&u, "u.txt", "u\n", "unmerged");
    env.git(&main, &["tag", "main", &utip]);
    env.grove(&repo)
        .args(["wt", "rm", "u"])
        .assert()
        .success()
        .stderr(contains("kept branch u (not merged)"));
    assert!(branch_exists(&env, &repo, "u"));
    assert_eq!(env.git(&main, &["rev-parse", "refs/heads/feat"]), tip);
}

#[test]
fn dry_runs_and_plans_never_repair() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let x = new_wt(&env, &repo, "x");
    fs::remove_dir_all(&x).unwrap();
    env.write(&x.join("mine.txt"), "unrelated new stuff");

    env.grove(&repo)
        .args(["wt", "rm", "x", "--dry-run"])
        .assert()
        .code(4)
        .stderr(contains("needs repair"));
    assert!(!x.join(".git").exists());
    let out = prune(&env, &repo, &["--dry-run"]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert!(
        stderr_of(&out).contains("needs repair"),
        "{}",
        stderr_of(&out)
    );
    assert!(!x.join(".git").exists());
    let out = prune(&env, &repo, &["--force", "--yes"]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert!(x.join("mine.txt").exists());
    assert!(!x.join(".git").exists());
    assert!(registered(&env, &repo, &x));
}

#[test]
fn removal_aborts_when_before_hooks_change_the_worktree() {
    let env = TestEnv::new();
    let repo = env.repo_with_config(
        &env.dir,
        "alpha",
        "[hooks]\nbefore-worktree-remove = ['echo late > late.txt']\n",
    );
    let a = new_wt(&env, &repo, "a");
    env.grove(&repo)
        .args(["wt", "rm", "a"])
        .assert()
        .code(1)
        .stderr(contains("changed"));
    assert!(a.join("late.txt").exists());
    assert!(registered(&env, &repo, &a));
    assert!(!env.admin_dir(&a).join("locked").exists());

    // --wip saves what the hook wrote; --force discards it.
    fs::remove_file(a.join("late.txt")).unwrap();
    env.grove(&repo)
        .args(["wt", "rm", "a", "--wip"])
        .assert()
        .success();
    assert_gone(&env, &repo, &a);
    assert_eq!(
        env.git(&env.main_of(&repo), &["show", "wip/a:late.txt"]),
        "late"
    );
    let b = new_wt(&env, &repo, "b");
    env.grove(&repo)
        .args(["wt", "rm", "b", "--force"])
        .assert()
        .success();
    assert_gone(&env, &repo, &b);
}

#[test]
fn concurrent_removals_of_a_stale_locked_worktree() {
    for _ in 0..3 {
        let env = TestEnv::new();
        let repo = env.repo_with_config(
            &env.dir,
            "alpha",
            "[hooks]\nbefore-worktree-remove = ['echo run >> \"$GROVE_REPO_DIR/runs.txt\"']\n",
        );
        let a = new_wt(&env, &repo, "a");
        env.write(&a.join("work.txt"), "unsaved");
        lock_with(
            &env,
            &repo,
            &a,
            &format!("grove pid {}: creating", dead_pid()),
        );
        let spawn = || {
            env.grove_std(&repo)
                .args(["wt", "rm", "a", "--wip"])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        };
        let (p1, p2) = (spawn(), spawn());
        let outs = [
            p1.wait_with_output().unwrap(),
            p2.wait_with_output().unwrap(),
        ];
        let report: Vec<String> = outs
            .iter()
            .map(|o| format!("{:?}: {}", o.status.code(), stderr_of(o)))
            .collect();
        let winners = outs.iter().filter(|o| o.status.success()).count();
        assert_eq!(winners, 1, "{report:#?}");
        for o in &outs {
            assert!(matches!(o.status.code(), Some(0 | 1 | 4)), "{report:#?}");
        }
        let runs = fs::read_to_string(repo.join("runs.txt")).unwrap();
        assert_eq!(runs.lines().count(), 1, "{report:#?}");
        assert_gone(&env, &repo, &a);
        let main = env.main_of(&repo);
        assert_eq!(env.git(&main, &["show", "wip/a:work.txt"]), "unsaved");
        let parents = env.git(&main, &["log", "-1", "--format=%P", "wip/a"]);
        assert_eq!(parents.split_whitespace().count(), 1, "{report:#?}");
    }
}

#[test]
fn locks_naming_groves_parent_block_outside_hook_mode() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let a = new_wt(&env, &repo, "a");
    // This test process is grove's parent.
    lock_with(
        &env,
        &repo,
        &a,
        &format!("grove pid {}: agent", std::process::id()),
    );
    env.grove(&repo)
        .args(["wt", "rm", "a", "--force"])
        .assert()
        .code(4)
        .stderr(contains("locked by running pid"));
    let out = prune(&env, &repo, &["--force", "--yes"]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert!(a.exists() && registered(&env, &repo, &a));
}

#[test]
fn repo_prune_across_root() {
    let env = TestEnv::new();
    let root = env.root("r", "repos = \"repos\"\n[prune]\nmin-age = \"0\"\n");
    let repos = root.join("repos");
    let alpha = env.repo(&repos, "alpha");
    let beta = env.repo(&repos, "beta");
    let a = new_wt(&env, &alpha, "a");
    let b = new_wt(&env, &beta, "b");
    let keep = new_wt(&env, &beta, "keep");
    env.commit_file(&keep, "k.txt", "k\n", "unmerged");

    env.grove(&root).args(["repo", "prune"]).assert().code(3);
    let out = env
        .grove(&root)
        .args(["repo", "prune", "--dry-run", "--json"])
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["targets"].as_array().unwrap().len(), 3);
    let token = v["token"].as_str().unwrap().to_string();

    env.grove(&root)
        .args(["repo", "prune", "--confirm", &token])
        .assert()
        .success();
    assert_gone(&env, &alpha, &a);
    assert_gone(&env, &beta, &b);
    assert!(keep.exists());
}

/// A worktree whose committed `config.json` is flagged with `flag` and then edited.
fn hidden_edit(env: &TestEnv, repo: &Path, name: &str, flag: &str) -> PathBuf {
    let wt = new_wt(env, repo, name);
    env.git(&wt, &["update-index", flag, "config.json"]);
    env.write(&wt.join("config.json"), "{ \"local\": true }\n");
    assert_eq!(env.git(&wt, &["status", "--porcelain"]), "");
    wt
}

#[test]
fn skip_worktree_and_assume_unchanged_edits_count_as_uncommitted() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let main = env.main_of(&repo);
    env.commit_file(&main, "config.json", "{}\n", "config");

    let g = hidden_edit(&env, &repo, "g", "--skip-worktree");
    env.grove(&repo)
        .args(["wt", "rm", "g"])
        .assert()
        .code(4)
        .stderr(contains("skip-worktree"))
        .stderr(contains("config.json"));
    env.grove(&repo)
        .args(["wt", "rm", "g", "--dry-run"])
        .assert()
        .code(4);
    let out = prune(&env, &repo, &["--yes"]);
    assert!(g.exists(), "{}", stderr_of(&out));
    assert_eq!(
        fs::read_to_string(g.join("config.json")).unwrap(),
        "{ \"local\": true }\n"
    );
    assert!(branch_exists(&env, &repo, "g"));

    // --wip saves both kinds of hidden edit.
    env.grove(&repo)
        .args(["wt", "rm", "g", "--wip"])
        .assert()
        .success();
    assert_gone(&env, &repo, &g);
    assert_eq!(
        env.git(&main, &["show", "wip/g:config.json"]),
        "{ \"local\": true }"
    );
    let h = hidden_edit(&env, &repo, "h", "--assume-unchanged");
    env.grove(&repo)
        .args(["wt", "rm", "h", "--wip"])
        .assert()
        .success();
    assert_gone(&env, &repo, &h);
    assert_eq!(
        env.git(&main, &["show", "wip/h:config.json"]),
        "{ \"local\": true }"
    );

    let f = hidden_edit(&env, &repo, "f", "--skip-worktree");
    env.grove(&repo)
        .args(["wt", "rm", "f", "--force"])
        .assert()
        .success();
    assert_gone(&env, &repo, &f);
}

#[test]
fn unedited_or_absent_flagged_files_are_clean() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let main = env.main_of(&repo);
    env.commit_file(&main, "config.json", "{}\n", "config");
    env.commit_file(&main, ".gitattributes", "*.bat text eol=crlf\n", "attrs");
    env.commit_file(&main, "run.bat", "echo 1\n", "bat");
    env.commit_file(&main, "notes.txt", "a\nb\n", "notes");
    env.git(&main, &["config", "core.autocrlf", "true"]);

    // Checked out with CRLF line endings (eol attribute and autocrlf): the clean filters make
    // them match their LF index blobs.
    let c = new_wt(&env, &repo, "c");
    assert_eq!(fs::read(c.join("run.bat")).unwrap(), b"echo 1\r\n");
    assert_eq!(fs::read(c.join("notes.txt")).unwrap(), b"a\r\nb\r\n");
    env.git(
        &c,
        &["update-index", "--skip-worktree", "run.bat", "notes.txt"],
    );
    env.git(&c, &["update-index", "--assume-unchanged", "config.json"]);
    // Absent, as outside a sparse checkout.
    env.git(&c, &["update-index", "--skip-worktree", "README.md"]);
    fs::remove_file(c.join("README.md")).unwrap();
    env.grove(&repo).args(["wt", "rm", "c"]).assert().success();
    assert_gone(&env, &repo, &c);
}

#[test]
fn removal_aborts_when_before_hooks_move_head() {
    let env = TestEnv::new();
    let repo = env.repo_with_config(
        &env.dir,
        "alpha",
        "[hooks]\nbefore-worktree-remove = ['echo \"$GROVE_WORKTREE_NAME\" > hook.txt && git add hook.txt && git commit -qm agentwork']\n",
    );
    let subject = |wt: &Path| env.git(wt, &["log", "-1", "--format=%s"]);

    // Detached: nothing would keep the new commit.
    for (name, args) in [("d", vec![]), ("dw", vec!["--wip"])] {
        let wt = new_wt(&env, &repo, name);
        env.git(&wt, &["checkout", "-q", "--detach"]);
        env.grove(&repo)
            .args(["wt", "rm", name])
            .args(&args)
            .assert()
            .code(1)
            .stderr(contains("HEAD moved"));
        assert!(registered(&env, &repo, &wt));
        assert_eq!(subject(&wt), "agentwork");
        assert!(!env.admin_dir(&wt).join("locked").exists());
    }

    // On a branch: the default disposition aborts too, --wip keeps the commit on the branch.
    let b = new_wt(&env, &repo, "b");
    env.grove(&repo)
        .args(["wt", "rm", "b"])
        .assert()
        .code(1)
        .stderr(contains("HEAD moved"));
    assert!(registered(&env, &repo, &b));
    let bw = new_wt(&env, &repo, "bw");
    env.grove(&repo)
        .args(["wt", "rm", "bw", "--wip"])
        .assert()
        .success()
        .stderr(contains("kept branch bw"));
    assert_gone(&env, &repo, &bw);
    let main = env.main_of(&repo);
    assert_eq!(
        env.git(&main, &["log", "-1", "--format=%s", "bw"]),
        "agentwork"
    );
}

#[test]
fn removal_aborts_when_before_hooks_make_an_ignored_nested_repo() {
    let env = TestEnv::new();
    let repo = env.repo_with_config(
        &env.dir,
        "alpha",
        "[hooks]\nbefore-worktree-remove = ['git init -q vendor/lib && git -C vendor/lib commit -q --allow-empty -m hookwork']\n",
    );
    env.commit_file(&env.main_of(&repo), ".gitignore", "vendor/\n", "ignore");
    for (name, args) in [("a", vec![]), ("aw", vec!["--wip"])] {
        let wt = new_wt(&env, &repo, name);
        env.grove(&repo)
            .args(["wt", "rm", name])
            .args(&args)
            .assert()
            .code(1)
            .stderr(contains("nested git repo appeared"))
            .stderr(contains("lib"));
        assert!(registered(&env, &repo, &wt));
        assert_eq!(
            env.git(
                &wt.join("vendor").join("lib"),
                &["log", "-1", "--format=%s"]
            ),
            "hookwork"
        );
        assert!(!env.admin_dir(&wt).join("locked").exists());
    }
}

fn hold_lock(path: &Path) -> fs::File {
    let f = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .unwrap();
    f.lock().unwrap();
    f
}

/// Runs `cmd`, checks it is still waiting after a moment, then releases `held`.
fn run_after_release(mut cmd: std::process::Command, held: fs::File) -> std::process::Output {
    let mut child = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let waiting = child.try_wait().unwrap().is_none();
    drop(held);
    let out = child.wait_with_output().unwrap();
    assert!(waiting, "didn't wait for the lock: {}", stderr_of(&out));
    out
}

#[test]
fn waiting_for_a_held_lock_is_announced() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let common = env.main_of(&repo).join(".git");
    let a = new_wt(&env, &repo, "a");

    let held = hold_lock(&common.join("grove-claim.lock"));
    let mut rm = env.grove_std(&repo);
    rm.args(["wt", "rm", "a"]);
    let out = run_after_release(rm, held);
    assert!(out.status.success(), "{}", stderr_of(&out));
    let err = stderr_of(&out);
    assert!(
        err.contains("waiting for") && err.contains("grove-claim.lock"),
        "{err}"
    );
    assert_gone(&env, &repo, &a);

    let held = hold_lock(&common.join("grove.lock"));
    let mut new = env.grove_std(&repo);
    new.args(["wt", "new", "b", "--no-fetch"]);
    let out = run_after_release(new, held);
    assert!(out.status.success(), "{}", stderr_of(&out));
    let err = stderr_of(&out);
    assert!(
        err.contains("waiting for") && err.contains("grove.lock"),
        "{err}"
    );
}

#[test]
fn removal_does_not_wait_for_a_slow_creation() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let main = env.main_of(&repo);
    let small = new_wt(&env, &repo, "small");
    let hook = main.join(".git").join("hooks").join("post-checkout");
    env.write(&hook, "#!/bin/sh\nsleep 8\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let mut slow = env
        .grove_std(&repo)
        .args(["wt", "new", "slow", "--no-fetch"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let started = std::time::Instant::now();
    // `wt new` holds grove.lock from before `git worktree add` until after the hook.
    while !repo.join("worktrees").join("slow").join(".git").exists() {
        assert!(started.elapsed().as_secs() < 30, "wt new never started");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let out = env
        .grove(&repo)
        .args(["wt", "rm", "small"])
        .output()
        .unwrap();
    let still_creating = slow.try_wait().unwrap().is_none();
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert!(
        !stderr_of(&out).contains("waiting for"),
        "{}",
        stderr_of(&out)
    );
    assert!(still_creating, "wt rm waited for wt new to finish");
    assert_gone(&env, &repo, &small);
    assert!(slow.wait().unwrap().success());
}

/// Denies everyone listing `dir` until dropped.
#[cfg(windows)]
struct Unlistable(PathBuf);

#[cfg(windows)]
impl Unlistable {
    fn new(dir: &Path) -> Unlistable {
        let out = std::process::Command::new("icacls")
            .arg(dir)
            .args(["/deny", "*S-1-1-0:(RD)"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", stderr_of(&out));
        Unlistable(dir.to_path_buf())
    }
}

#[cfg(windows)]
impl Drop for Unlistable {
    fn drop(&mut self) {
        let _ = std::process::Command::new("icacls")
            .arg(&self.0)
            .args(["/remove:d", "*S-1-1-0"])
            .output();
    }
}

#[cfg(windows)]
#[test]
fn nested_repo_search_errors_block_only_that_target() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let main = env.main_of(&repo);
    env.commit_file(&main, ".gitignore", "private/\nlink/\n", "ignores");
    let a = new_wt(&env, &repo, "a");
    let w = new_wt(&env, &repo, "w");

    // A junction to another repo is not followed, so it isn't a nested repo.
    let other = env.main_of(&env.repo(&env.dir, "other"));
    assert!(make_dir_link(&other, &a.join("link")));

    let private = w.join("private");
    fs::create_dir_all(private.join("inner")).unwrap();
    let _deny = Unlistable::new(&private);
    assert!(fs::read_dir(&private).is_err());

    env.grove(&repo)
        .args(["wt", "rm", "w", "--dry-run"])
        .assert()
        .code(4)
        .stderr(contains("couldn't search it for nested git repos"));
    let out = prune(&env, &repo, &["--yes"]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert!(
        stderr_of(&out).contains("couldn't search it"),
        "{}",
        stderr_of(&out)
    );
    assert_gone(&env, &repo, &a);
    assert!(other.join(".git").exists());
    assert!(w.exists() && registered(&env, &repo, &w));
}
