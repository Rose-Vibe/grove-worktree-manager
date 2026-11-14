mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{TestEnv, stderr_of, stdout_of};
use predicates::str::contains;

fn new_wt(env: &TestEnv, repo: &Path, name: &str) -> PathBuf {
    let out = stdout_of(env.grove(repo).args(["wt", "new", name, "--no-fetch"]));
    PathBuf::from(out.trim())
}

fn status_ok(env: &TestEnv, checkout: &Path) {
    let out = env
        .git_cmd(checkout)
        .args(["status", "--porcelain"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git status in {} failed: {}",
        checkout.display(),
        stderr_of(&out)
    );
}

fn git_at_least(env: &TestEnv, major: u32, minor: u32) -> bool {
    let v = env.git(&env.dir, &["--version"]);
    let nums: Vec<u32> = v
        .trim_start_matches("git version ")
        .split(|c: char| !c.is_ascii_digit())
        .take(2)
        .map(|n| n.parse().unwrap_or(0))
        .collect();
    (nums[0], nums[1]) >= (major, minor)
}

// ---------------------------------------------------------------------------------------------
// init / init-root

#[test]
fn init_is_idempotent_and_finds_the_repo_dir() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let file = repo.join("grove.repo.toml");
    fs::remove_file(&file).unwrap();

    env.grove(&repo)
        .args(["repo", "init"])
        .assert()
        .success()
        .stderr(contains("initialized"));
    assert!(file.is_file());
    env.grove(&repo)
        .args(["repo", "init"])
        .assert()
        .success()
        .stderr(contains("already has"));

    // From the main checkout, the parent is the repo dir.
    fs::remove_file(&file).unwrap();
    env.grove(&env.main_of(&repo))
        .args(["repo", "init"])
        .assert()
        .success();
    assert!(file.is_file());

    env.grove(&env.outside())
        .args(["repo", "init"])
        .assert()
        .code(1)
        .stderr(contains("is not a repo dir"));
}

#[test]
fn init_all_under_root() {
    let env = TestEnv::new();
    let root = env.root("r", "repos = \"repos\"\n");
    let repos = root.join("repos");
    let a = env.repo(&repos, "a");
    let b = env.repo(&repos, "b");
    fs::remove_file(b.join("grove.repo.toml")).unwrap();
    fs::create_dir_all(repos.join("notes")).unwrap();

    let out = stdout_of(env.grove(&root).args(["repo", "init", "--all", "--json"]));
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["initialized"].as_array().unwrap().len(), 1);
    assert!(v["initialized"][0].as_str().unwrap().ends_with('b'));
    assert_eq!(v["already"].as_array().unwrap().len(), 1);
    assert!(b.join("grove.repo.toml").is_file());
    assert!(a.join("grove.repo.toml").is_file());
    assert!(!repos.join("notes").join("grove.repo.toml").exists());

    env.grove(&env.outside())
        .args(["repo", "init", "--all"])
        .assert()
        .code(1)
        .stderr(contains("no root"));
}

#[test]
fn init_root_writes_repos_and_is_idempotent() {
    let env = TestEnv::new();
    let dir = env.path("top");
    fs::create_dir_all(&dir).unwrap();
    env.grove(&env.dir)
        .args(["repo", "init-root", "top", "--repos", "repos"])
        .assert()
        .success();
    let text = fs::read_to_string(dir.join("grove.root.toml")).unwrap();
    assert!(text.contains("repos = \"repos\""), "{text}");
    assert!(dir.join("repos").is_dir());
    env.grove(&dir)
        .args(["repo", "init-root"])
        .assert()
        .success()
        .stderr(contains("already exists"));

    let other = env.path("other");
    fs::create_dir_all(&other).unwrap();
    env.grove(&other)
        .args(["repo", "init-root", "--repos", "../x"])
        .assert()
        .code(1);
    assert!(!other.join("grove.root.toml").exists());
}

// ---------------------------------------------------------------------------------------------
// clone / create

#[test]
fn clone_from_a_bare_remote() {
    let env = TestEnv::new();
    let remote = env.bare_remote("alpha");
    let root = env.root("r", "repos = \"repos\"\n");

    let out = stdout_of(
        env.grove(&root)
            .args(["repo", "clone", remote.to_str().unwrap()]),
    );
    let main = root.join("repos").join("alpha").join("alpha");
    assert!(common::same_path(Path::new(out.trim()), &main));
    assert!(main.join("README.md").is_file());
    assert!(root.join("repos/alpha/grove.repo.toml").is_file());
    assert!(!env.git(&main, &["remote", "get-url", "origin"]).is_empty());
    // The clone is a working grove repo.
    new_wt(&env, &root.join("repos/alpha"), "feat");

    env.grove(&root)
        .args(["repo", "clone", remote.to_str().unwrap()])
        .assert()
        .code(1)
        .stderr(contains("already exists"));
    env.grove(&root)
        .args(["repo", "clone", remote.to_str().unwrap(), "second"])
        .assert()
        .success();
    assert!(root.join("repos/second/second/.git").exists());

    // A failed clone leaves nothing behind.
    env.grove(&root)
        .args(["repo", "clone", env.path("nope.git").to_str().unwrap()])
        .assert()
        .code(1);
    assert!(!root.join("repos/nope").exists());

    env.grove(&env.outside())
        .args(["repo", "clone", remote.to_str().unwrap()])
        .assert()
        .code(1)
        .stderr(contains("no root"));
}

#[test]
fn create_inits_an_empty_repo() {
    let env = TestEnv::new();
    let root = env.root("r", "");
    env.grove(&root)
        .args(["repo", "create", "beta"])
        .assert()
        .success();
    let main = root.join("beta").join("beta");
    assert_eq!(env.git(&main, &["symbolic-ref", "HEAD"]), "refs/heads/main");
    assert!(root.join("beta/grove.repo.toml").is_file());
    env.grove(&root)
        .args(["repo", "create", "beta"])
        .assert()
        .code(1)
        .stderr(contains("already exists"));
    env.grove(&root)
        .args(["repo", "create", "a b"])
        .assert()
        .code(1)
        .stderr(contains("invalid repo name"));
}

// ---------------------------------------------------------------------------------------------
// rename

const RENAME_HOOKS: &str = r#"[hooks]
before-repo-rename = ['echo "$GROVE_EVENT:$GROVE_OLD_NAME:$GROVE_NEW_NAME" > before.txt']
after-repo-rename = ['echo "$GROVE_EVENT:$GROVE_REPO:$GROVE_NEW_NAME" > after.txt']
"#;

#[test]
fn rename_moves_both_dirs_and_repairs_every_worktree() {
    let env = TestEnv::new();
    let parent = env.path("p");
    let repo = env.repo_with_config(&parent, "alpha", RENAME_HOOKS);
    let main = env.main_of(&repo);
    let a = new_wt(&env, &repo, "a");
    new_wt(&env, &repo, "b");
    let foreign = env.path("elsewhere").join("f");
    env.git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "f",
            foreign.to_str().unwrap(),
        ],
    );
    env.write(&repo.join("agent-docs").join("notes.md"), "keep\n");

    // Run from inside a worktree: grove must leave the tree before renaming it.
    let out = stdout_of(env.grove(&a).args(["repo", "rename", "gamma"]));
    let new_dir = parent.join("gamma");
    assert!(common::same_path(Path::new(out.trim()), &new_dir));
    assert!(!repo.exists());
    let new_main = new_dir.join("gamma");
    assert!(new_main.join(".git").is_dir());
    assert!(new_dir.join("agent-docs/notes.md").is_file());

    for checkout in [
        new_main.clone(),
        new_dir.join("worktrees/a"),
        new_dir.join("worktrees/b"),
        foreign.clone(),
    ] {
        status_ok(&env, &checkout);
    }
    let list = env.git(&new_main, &["worktree", "list", "--porcelain"]);
    assert!(!list.contains("prunable"), "{list}");
    // Slots live in the admin dirs, which the repair kept.
    let slot = stdout_of(env.grove(&new_dir).args(["slot", "a"]));
    assert_eq!(slot.trim(), "1");

    let before = fs::read_to_string(parent.join("before.txt")).unwrap();
    assert_eq!(before.trim(), "before-repo-rename:alpha:gamma");
    let after = fs::read_to_string(new_dir.join("after.txt")).unwrap();
    assert_eq!(after.trim(), "after-repo-rename:gamma:gamma");
}

#[test]
fn rename_keeps_a_configured_main_dir() {
    let env = TestEnv::new();
    let repo = env.repo_with_config(&env.dir, "alpha", "[repo]\nmain = \"alpha\"\n");
    let a = new_wt(&env, &repo, "a");
    env.grove(&env.outside())
        .args(["--repo", repo.to_str().unwrap(), "repo", "rename", "gamma"])
        .assert()
        .success();
    let new_dir = env.path("gamma");
    assert!(new_dir.join("alpha").join(".git").is_dir());
    assert!(!new_dir.join("gamma").exists());
    status_ok(&env, &new_dir.join("worktrees/a"));
    assert!(!a.exists());
}

#[test]
fn rename_refuses_an_existing_target_before_running_hooks() {
    let env = TestEnv::new();
    let parent = env.path("p");
    let repo = env.repo_with_config(&parent, "alpha", RENAME_HOOKS);
    fs::create_dir_all(parent.join("gamma")).unwrap();
    env.grove(&repo)
        .args(["repo", "rename", "gamma"])
        .assert()
        .code(1)
        .stderr(contains("already exists"));
    assert!(env.main_of(&repo).join(".git").is_dir());
    assert!(!parent.join("before.txt").exists());

    env.grove(&repo)
        .args(["repo", "rename", "alpha"])
        .assert()
        .code(1)
        .stderr(contains("already named"));
    env.grove(&repo)
        .args(["repo", "rename", "bad/name"])
        .assert()
        .code(1);
}

#[test]
fn rename_refuses_an_entry_named_like_the_new_main_checkout() {
    let env = TestEnv::new();
    let parent = env.path("p");
    let repo = env.repo_with_config(&parent, "delta", RENAME_HOOKS);
    fs::create_dir_all(repo.join("echo")).unwrap();
    env.write(&repo.join("foxtrot"), "notes file");
    for new in ["foxtrot", "echo"] {
        env.grove(&env.outside())
            .args(["--repo", repo.to_str().unwrap(), "repo", "rename", new])
            .assert()
            .code(1)
            .stderr(contains("already exists"));
        env.grove(&env.outside())
            .args([
                "--repo",
                repo.to_str().unwrap(),
                "repo",
                "rename",
                new,
                "--dry-run",
            ])
            .assert()
            .code(1)
            .stderr(contains("already exists"));
    }
    assert!(env.main_of(&repo).join(".git").is_dir());
    assert_eq!(
        fs::read_to_string(repo.join("foxtrot")).unwrap(),
        "notes file"
    );
    assert!(repo.join("echo").is_dir());
    assert!(!parent.join("before.txt").exists());
    assert!(!parent.join("foxtrot").exists() && !parent.join("echo").exists());
}

#[cfg(windows)]
#[test]
fn rename_rolls_back_the_main_checkout_when_the_repo_dir_is_in_use() {
    let env = TestEnv::new();
    let parent = env.path("p");
    let repo = env.repo_with_config(&parent, "alpha", RENAME_HOOKS);
    let held = repo.join("agent-docs").join("held.txt");
    env.write(&held, "x");
    let handle = fs::File::open(&held).unwrap();

    let out = env
        .grove(&repo)
        .args(["repo", "rename", "gamma"])
        .output()
        .unwrap();
    drop(handle);
    assert_eq!(out.status.code(), Some(1), "{}", stderr_of(&out));
    let in_use = format!("{} is in use", repo.display());
    assert!(stderr_of(&out).contains(&in_use), "{}", stderr_of(&out));
    assert!(env.main_of(&repo).join(".git").is_dir());
    assert!(!repo.join("gamma").exists());
    assert!(!parent.join("gamma").exists());
    assert!(!parent.join("after.txt").exists());
    status_ok(&env, &env.main_of(&repo));
}

#[cfg(unix)]
#[test]
fn rename_rolls_back_the_main_checkout_when_the_repo_dir_cant_move() {
    use std::os::unix::fs::PermissionsExt;
    let env = TestEnv::new();
    let parent = env.path("p");
    let repo = env.repo(&parent, "alpha");
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o555)).unwrap();
    let out = env
        .grove(&repo)
        .args(["repo", "rename", "gamma"])
        .output()
        .unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
    if out.status.success() {
        // Running as root: permissions don't stop the rename.
        return;
    }
    assert!(env.main_of(&repo).join(".git").is_dir());
    assert!(!repo.join("gamma").exists());
}

#[test]
fn rename_match_remote() {
    let env = TestEnv::new();
    let remote = env.bare_remote("alpha");
    let repo = env.clone_repo(&env.dir, "wrong", &remote, "");
    new_wt(&env, &repo, "a");
    env.grove(&repo).args(["repo", "rename"]).assert().success();
    let new_dir = env.path("alpha");
    assert!(new_dir.join("alpha/.git").is_dir());
    status_ok(&env, &new_dir.join("worktrees/a"));

    let local = env.repo(&env.dir, "local");
    env.grove(&local)
        .args(["repo", "rename", "--match-remote"])
        .assert()
        .code(1)
        .stderr(contains("no remote `origin`"));
}

#[test]
fn rename_all_needs_confirmation() {
    let env = TestEnv::new();
    let root = env.root("r", "");
    let alpha = env.bare_remote("alpha");
    let beta = env.bare_remote("beta");
    env.clone_repo(&root, "x1", &alpha, "");
    env.clone_repo(&root, "beta", &beta, "");
    env.repo(&root, "local");

    env.grove(&root)
        .args(["repo", "rename", "--all"])
        .assert()
        .code(3)
        .stderr(contains("x1 -> alpha"))
        .stderr(contains("no remote"));
    assert!(root.join("x1").is_dir());

    let out = stdout_of(
        env.grove(&root)
            .args(["repo", "rename", "--all", "--dry-run", "--json"]),
    );
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let token = v["token"].as_str().unwrap().to_string();
    assert_eq!(v["targets"].as_array().unwrap().len(), 1);

    env.grove(&root)
        .args(["repo", "rename", "--all", "--confirm", &token])
        .assert()
        .success();
    assert!(!root.join("x1").exists());
    assert!(root.join("alpha/alpha/.git").is_dir());
    assert!(root.join("beta/beta/.git").is_dir());
    assert!(root.join("local/local/.git").is_dir());
}

#[test]
fn rename_relative_mode_keeps_relative_links() {
    let env = TestEnv::new();
    if !git_at_least(&env, 2, 48) {
        return;
    }
    let repo = env.repo(&env.dir, "alpha");
    let main = env.main_of(&repo);
    let wt = repo.join("worktrees").join("r");
    env.git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "--relative-paths",
            "-b",
            "r",
            wt.to_str().unwrap(),
        ],
    );
    let out = stdout_of(env.grove(&repo).args(["repo", "rename", "gamma", "--json"]));
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["relative_paths"], true);
    let new_wt = env.path("gamma").join("worktrees").join("r");
    status_ok(&env, &new_wt);
    let link = fs::read_to_string(new_wt.join(".git")).unwrap();
    assert!(link.starts_with("gitdir: ../"), "{link}");
}

// ---------------------------------------------------------------------------------------------
// remove

const REMOVE_HOOKS: &str = r#"[hooks]
before-repo-remove = ['echo "$GROVE_EVENT:$GROVE_REPO" > before-remove.txt']
after-repo-remove = ['echo "$GROVE_EVENT:$GROVE_REPO" > after-remove.txt']
"#;

fn remove(env: &TestEnv, cwd: &Path, args: &[&str]) -> std::process::Output {
    env.grove(cwd)
        .args(["repo", "remove"])
        .args(args)
        .output()
        .unwrap()
}

fn assert_blocked(out: &std::process::Output, needle: &str) {
    assert_eq!(out.status.code(), Some(4), "{}", stderr_of(out));
    assert!(stderr_of(out).contains(needle), "{}", stderr_of(out));
}

#[test]
fn remove_confirmation_flow_and_hooks() {
    let env = TestEnv::new();
    let root = env.root("r", "");
    let remote = env.bare_remote("alpha");
    let repo = env.clone_repo(&root, "alpha", &remote, REMOVE_HOOKS);
    new_wt(&env, &repo, "a");

    let out = remove(&env, &root, &["alpha"]);
    assert_eq!(out.status.code(), Some(3), "{}", stderr_of(&out));
    assert!(repo.is_dir());

    let out = remove(&env, &root, &["alpha", "--dry-run", "--json"]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let token = v["token"].as_str().unwrap().to_string();
    assert_eq!(v["plan"]["verdict"], "remove");
    assert!(repo.is_dir());

    let out = remove(&env, &root, &["alpha", "--confirm", "0000000000"]);
    assert_eq!(out.status.code(), Some(3), "{}", stderr_of(&out));
    assert!(repo.is_dir());

    // Run from inside the repo: grove must leave it first.
    let out = remove(&env, &env.main_of(&repo), &["alpha", "--confirm", &token]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert!(!repo.exists());
    assert_eq!(
        fs::read_to_string(root.join("before-remove.txt"))
            .unwrap()
            .trim(),
        "before-repo-remove:alpha"
    );
    assert_eq!(
        fs::read_to_string(root.join("after-remove.txt"))
            .unwrap()
            .trim(),
        "after-repo-remove:alpha"
    );
    // Nothing is left behind next to it.
    let leftovers: Vec<_> = fs::read_dir(&root)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains("grove-removing"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[test]
fn remove_requires_a_name() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    env.grove(&repo).args(["repo", "remove"]).assert().code(2);
    env.grove(&repo)
        .args(["repo", "remove", "nope", "--yes"])
        .assert()
        .code(1)
        .stderr(contains("no repo named `nope`"));
}

#[test]
fn remove_no_remote_blocks_until_forced() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    assert_blocked(&remove(&env, &repo, &["alpha", "--yes"]), "no remote");
    assert!(repo.is_dir());
    let out = remove(&env, &repo, &["alpha", "--force", "--yes"]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert!(!repo.exists());
}

#[test]
fn remove_block_reasons() {
    let env = TestEnv::new();
    let root = env.root("r", "");
    let remote = env.bare_remote("alpha");
    let repo = env.clone_repo(&root, "alpha", &remote, "");
    let main = env.main_of(&repo);
    let a = new_wt(&env, &repo, "a");
    let ok = |env: &TestEnv| {
        let out = remove(env, &root, &["alpha", "--dry-run"]);
        assert!(out.status.success(), "{}", stderr_of(&out));
    };
    ok(&env);

    // Uncommitted work in the main checkout and in a worktree.
    env.write(&main.join("dirty.txt"), "x");
    assert_blocked(
        &remove(&env, &root, &["alpha", "--yes"]),
        "1 uncommitted change(s)",
    );
    fs::remove_file(main.join("dirty.txt")).unwrap();
    env.write(&a.join("dirty.txt"), "x");
    assert_blocked(&remove(&env, &root, &["alpha", "--yes"]), "worktrees");
    fs::remove_file(a.join("dirty.txt")).unwrap();
    ok(&env);

    // Unpushed commits, including a stash and a detached HEAD.
    env.commit_file(&a, "a.txt", "a\n", "unpushed");
    assert_blocked(
        &remove(&env, &root, &["alpha", "--yes"]),
        "1 commit(s) not on any remote",
    );
    env.git(&a, &["reset", "-q", "--hard", "HEAD~1"]);
    env.git(&a, &["reflog", "expire", "--expire=now", "--all"]);
    ok(&env);
    env.write(&main.join("README.md"), "stashed\n");
    env.git(&main, &["stash", "-q"]);
    assert_blocked(
        &remove(&env, &root, &["alpha", "--yes"]),
        "not on any remote",
    );
    env.git(&main, &["stash", "drop", "-q"]);
    ok(&env);

    // In-progress operation.
    env.git(&a, &["bisect", "start"]);
    assert_blocked(
        &remove(&env, &root, &["alpha", "--yes"]),
        "bisect in progress",
    );
    env.git(&a, &["bisect", "reset"]);
    ok(&env);

    // Extra content, including an unregistered dir inside worktrees.
    env.write(&repo.join("agent-docs").join("plan.md"), "x");
    env.write(&repo.join("worktrees").join("stray").join("f.txt"), "x");
    let out = remove(&env, &root, &["alpha", "--yes"]);
    assert_blocked(&out, "aren't checkouts");
    let err = stderr_of(&out);
    assert!(err.contains("agent-docs"), "{err}");
    assert!(err.contains("stray"), "{err}");
    assert!(!err.contains(&format!("{}", a.display())), "{err}");

    // A foreign worktree would lose its repository.
    let foreign = env.path("elsewhere");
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
    assert_blocked(
        &remove(&env, &root, &["alpha", "--yes"]),
        "outside the repo dir",
    );

    // --force overrides all of these at once.
    env.write(&a.join("dirty.txt"), "x");
    env.commit_file(&main, "m.txt", "m\n", "unpushed on main");
    let out = remove(&env, &root, &["alpha", "--force", "--yes"]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert!(!repo.exists());
}

#[test]
fn remove_lock_blocks_even_force() {
    let env = TestEnv::new();
    let root = env.root("r", "");
    let remote = env.bare_remote("alpha");
    let repo = env.clone_repo(&root, "alpha", &remote, "");
    let a = new_wt(&env, &repo, "a");
    env.grove(&repo)
        .args(["wt", "lock", "a"])
        .assert()
        .success();
    let out = remove(&env, &root, &["alpha", "--force", "--yes"]);
    assert_blocked(&out, "even with --force");
    assert!(stderr_of(&out).contains("grove wt unlock a"));
    assert!(a.is_dir());

    // A stale lock doesn't block.
    env.grove(&repo)
        .args(["wt", "unlock", "a"])
        .assert()
        .success();
    env.git(
        &env.main_of(&repo),
        &[
            "worktree",
            "lock",
            "--reason",
            "grove pid 999999: x",
            a.to_str().unwrap(),
        ],
    );
    let out = remove(&env, &root, &["alpha", "--yes"]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert!(!repo.exists());
}

#[test]
fn remove_reports_nested_worktrees_and_ignored_files() {
    let env = TestEnv::new();
    let root = env.root("r", "");
    let remote = env.bare_remote("alpha");
    let repo = env.clone_repo(&root, "alpha", &remote, "");
    let main = env.main_of(&repo);
    env.commit_file(&main, ".gitignore", "*.log\n.claude/\n", "ignores");
    env.git(&main, &["push", "-q", "origin", "main"]);
    env.write(&main.join("a.log"), "x");
    env.write(&main.join("b.log"), "x");
    let a = new_wt(&env, &repo, "a");
    let inner = a.join(".claude").join("worktrees").join("inner");
    env.git(
        &a,
        &["worktree", "add", "-q", "--detach", inner.to_str().unwrap()],
    );

    let out = remove(&env, &root, &["alpha", "--dry-run", "--json"]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["plan"]["verdict"], "remove");
    let ignored = v["plan"]["ignored"].as_array().unwrap();
    let main_count = ignored
        .iter()
        .find(|e| common::same_path(Path::new(e["checkout"].as_str().unwrap()), &main))
        .unwrap();
    assert_eq!(main_count["count"], 2);
    let notes = v["plan"]["notes"].to_string();
    assert!(notes.contains("inner"), "{notes}");

    let out = remove(&env, &root, &["alpha", "--dry-run"]);
    let err = stderr_of(&out);
    assert!(err.contains("2 ignored"), "{err}");
    assert!(err.contains("registered worktree"), "{err}");

    let out = remove(&env, &root, &["alpha", "--yes"]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert!(!repo.exists());
}

#[test]
fn remove_blocks_initialized_submodules_until_forced() {
    let env = TestEnv::new();
    let root = env.root("r", "");
    let remote = env.bare_remote("alpha");
    let repo = env.clone_repo(&root, "alpha", &remote, "");
    let main = env.main_of(&repo);
    let src = env.main_of(&env.repo(&env.dir, "subsrc"));
    env.git(
        &main,
        &["submodule", "add", "-q", src.to_str().unwrap(), "sub"],
    );
    env.git(&main, &["commit", "-q", "-m", "add submodule"]);
    env.git(&main, &["push", "-q", "origin", "main"]);

    assert_blocked(&remove(&env, &root, &["alpha", "--yes"]), "submodule");
    assert!(repo.is_dir());
    let out = remove(&env, &root, &["alpha", "--force", "--yes"]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert!(!repo.exists());
}

#[test]
fn remove_blocks_nested_repos_until_forced() {
    let env = TestEnv::new();
    let root = env.root("r", "");
    let remote = env.bare_remote("alpha");
    let repo = env.clone_repo(&root, "alpha", &remote, "");
    let main = env.main_of(&repo);
    env.commit_file(&main, ".gitignore", "vendor/\n", "ignore vendor");
    env.git(&main, &["push", "-q", "origin", "main"]);
    let lib = main.join("vendor").join("lib");
    fs::create_dir_all(&lib).unwrap();
    env.git(&lib, &["init", "-q"]);
    env.commit_file(&lib, "a.txt", "a\n", "local only");

    assert_blocked(&remove(&env, &root, &["alpha", "--yes"]), "nested git repo");
    assert!(lib.join(".git").exists());
    let out = remove(&env, &root, &["alpha", "--force", "--yes"]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert!(!repo.exists());
}

#[test]
fn remove_blocks_skip_worktree_edits_until_forced() {
    let env = TestEnv::new();
    let root = env.root("r", "");
    let remote = env.bare_remote("alpha");
    let repo = env.clone_repo(&root, "alpha", &remote, "");
    let main = env.main_of(&repo);
    env.git(&main, &["update-index", "--skip-worktree", "README.md"]);
    env.write(&main.join("README.md"), "local edit\n");

    assert_blocked(&remove(&env, &root, &["alpha", "--yes"]), "skip-worktree");
    assert!(repo.is_dir());
    let out = remove(&env, &root, &["alpha", "--force", "--yes"]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert!(!repo.exists());
}

#[test]
fn remove_unlinks_links_without_touching_targets() {
    let env = TestEnv::new();
    let root = env.root("r", "");
    let remote = env.bare_remote("alpha");
    let repo = env.clone_repo(&root, "alpha", &remote, "");
    let a = new_wt(&env, &repo, "a");
    let target = env.path("shared");
    env.write(&target.join("keep.txt"), "keep\n");
    env.write(&a.join(".gitignore"), "link\n");
    env.git(&a, &["add", ".gitignore"]);
    env.git(&a, &["commit", "-q", "-m", "ignore link"]);
    env.git(&a, &["push", "-q", "origin", "a"]);
    #[cfg(windows)]
    junction::create(&target, a.join("link")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, a.join("link")).unwrap();

    let out = remove(&env, &root, &["alpha", "--yes"]);
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert!(!repo.exists());
    assert_eq!(
        fs::read_to_string(target.join("keep.txt")).unwrap(),
        "keep\n"
    );
}
