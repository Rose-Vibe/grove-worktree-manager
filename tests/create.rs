mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{TestEnv, same_path, stderr_of, stdout_of};
use predicates::str::contains;

fn rev(env: &TestEnv, cwd: &Path, r: &str) -> String {
    env.git(cwd, &["rev-parse", r])
}

fn config_get(env: &TestEnv, cwd: &Path, key: &str) -> Option<String> {
    let out = env
        .git_cmd(cwd)
        .args(["config", "--get", key])
        .output()
        .unwrap();
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn new_wt(env: &TestEnv, cwd: &Path, args: &[&str]) -> (PathBuf, String) {
    let out = env
        .grove(cwd)
        .args(["wt", "new"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr_of(&out));
    let path = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    (path, stderr_of(&out))
}

#[test]
fn new_creates_worktree_with_slot_metadata_includes_and_hooks() {
    let env = TestEnv::new();
    let repo = env.repo_with_config(
        &env.dir,
        "alpha",
        r#"
[branch]
format = "me/{name}"
[hooks]
before-worktree-create = ['echo "$GROVE_WORKTREE_NAME:${GROVE_SLOT-none}" > before.txt']
after-worktree-create = ['echo "$GROVE_SLOT $GROVE_BRANCH $GROVE_WORKTREE_NAME" > hook.txt']
"#,
    );
    let main = env.main_of(&repo);
    env.write(&main.join("CLAUDE.local.md"), "local notes");
    env.write(&main.join(".claude").join("settings.local.json"), "{}");

    let (path, stderr) = new_wt(&env, &repo, &["feat"]);
    let expected = repo.join("worktrees").join("feat");
    assert!(same_path(&path, &expected));
    assert!(stderr.contains("from init.defaultBranch"), "{stderr}");

    assert_eq!(env.git(&path, &["branch", "--show-current"]), "me/feat");
    assert_eq!(rev(&env, &path, "HEAD"), rev(&env, &main, "main"));
    let admin = env.admin_dir(&path);
    assert_eq!(
        fs::read_to_string(admin.join("grove-slot")).unwrap().trim(),
        "1"
    );
    let created: u64 = fs::read_to_string(admin.join("grove-created-at"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(created > 1_700_000_000);
    assert!(!admin.join("locked").exists(), "worktree left locked");
    assert_eq!(
        config_get(&env, &main, "branch.me/feat.grove-created").as_deref(),
        Some("true")
    );
    assert_eq!(
        config_get(&env, &main, "branch.me/feat.grove-base").as_deref(),
        Some("main")
    );
    // No upstream: the new branch must not track the base.
    assert_eq!(config_get(&env, &main, "branch.me/feat.merge"), None);

    assert_eq!(
        fs::read_to_string(path.join("CLAUDE.local.md")).unwrap(),
        "local notes"
    );
    assert!(path.join(".claude").join("settings.local.json").is_file());
    assert_eq!(
        fs::read_to_string(repo.join("before.txt")).unwrap().trim(),
        "feat:none"
    );
    assert_eq!(
        fs::read_to_string(path.join("hook.txt")).unwrap().trim(),
        "1 me/feat feat"
    );

    let json = stdout_of(env.grove(&repo).args(["wt", "new", "two", "--json"]));
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(v["slot"], 2);
    assert_eq!(v["branch"], "me/two");
    assert_eq!(v["base"]["base"]["step"], "init-default-branch");
    assert_eq!(v["base"]["fetch"]["outcome"], "no-remote");

    // --branch bypasses the format.
    let (p, _) = new_wt(
        &env,
        &repo,
        &["three", "--branch", "custom/three", "--no-hooks"],
    );
    assert_eq!(env.git(&p, &["branch", "--show-current"]), "custom/three");
    assert!(!p.join("hook.txt").exists());
}

#[test]
fn new_rejects_bad_names_and_collisions() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let main = env.main_of(&repo);

    for bad in ["a..b", "con", "x.lock", "a b", "trailing."] {
        env.grove(&repo)
            .args(["wt", "new", bad])
            .assert()
            .code(1)
            .stderr(contains("invalid worktree name"));
    }
    env.grove(&repo)
        .args(["wt", "new", "ok", "--branch", "bad..branch"])
        .assert()
        .code(1)
        .stderr(contains("not a valid branch name"));

    env.git(&main, &["branch", "taken"]);
    env.grove(&repo)
        .args(["wt", "new", "taken"])
        .assert()
        .code(1)
        .stderr(contains("grove wt checkout taken"));

    // An empty leftover dir is reused; one with content is refused.
    let leftover = repo.join("worktrees").join("left");
    fs::create_dir_all(&leftover).unwrap();
    let (reused, _) = new_wt(&env, &repo, &["left"]);
    assert!(same_path(&reused, &leftover));
    assert!(reused.join(".git").is_file());
    fs::create_dir_all(repo.join("worktrees").join("Stray")).unwrap();
    fs::write(repo.join("worktrees").join("Stray").join("x"), "x").unwrap();
    env.grove(&repo)
        .args(["wt", "new", "stray"])
        .assert()
        .code(1)
        .stderr(contains("not a registered worktree"));

    new_wt(&env, &repo, &["feat"]);
    env.grove(&repo)
        .args(["wt", "new", "FEAT", "--branch", "other"])
        .assert()
        .code(1)
        .stderr(contains("already exists"));
    env.grove(&repo)
        .args(["wt", "new", "alpha", "--branch", "x"])
        .assert()
        .code(1)
        .stderr(contains("already exists"));
}

#[test]
fn failing_before_hook_aborts_creation() {
    let env = TestEnv::new();
    let repo = env.repo_with_config(
        &env.dir,
        "alpha",
        "[hooks]\nbefore-worktree-create = [\"exit 3\"]\n",
    );
    env.grove(&repo)
        .args(["wt", "new", "feat"])
        .assert()
        .code(1)
        .stderr(contains("exited with 3"));
    assert!(!repo.join("worktrees").join("feat").exists());
    assert!(
        env.git(&env.main_of(&repo), &["branch", "--list", "feat"])
            .is_empty()
    );
}

#[test]
fn after_hook_failure_exits_1_but_keeps_worktree_unlocked() {
    let env = TestEnv::new();
    let repo = env.repo_with_config(
        &env.dir,
        "alpha",
        "[hooks]\nafter-worktree-create = [\"exit 2\"]\n",
    );
    env.grove(&repo)
        .args(["wt", "new", "feat"])
        .assert()
        .code(1);
    let wt = repo.join("worktrees").join("feat");
    assert!(wt.is_dir());
    assert!(!env.admin_dir(&wt).join("locked").exists());
}

#[test]
fn base_cascade_with_remote() {
    let env = TestEnv::new();
    let bare = env.bare_remote("alpha");
    let repo = env.clone_repo(&env.dir, "alpha", &bare, "");
    let main = env.main_of(&repo);
    let initial = rev(&env, &main, "main");

    // The remote moves on: a fetch-first `wt new` starts from it.
    let ahead = env.remote_commit("alpha", "main", "r1.txt", "remote 1");
    let (a, stderr) = new_wt(&env, &repo, &["a"]);
    assert_eq!(rev(&env, &a, "HEAD"), ahead);
    assert!(stderr.contains("origin/main"), "{stderr}");
    assert!(stderr.contains("from remote HEAD"), "{stderr}");
    assert_eq!(
        config_get(&env, &main, "branch.a.grove-base").as_deref(),
        Some("main")
    );

    // --no-fetch uses the stale remote-tracking ref.
    env.remote_commit("alpha", "main", "r2.txt", "remote 2");
    let (b, stderr) = new_wt(&env, &repo, &["b", "--no-fetch"]);
    assert_eq!(rev(&env, &b, "HEAD"), ahead);
    assert!(!stderr.contains("not on origin/main"), "{stderr}");

    // The local branch has commits the remote lacks: origin/main is still used, with a warning.
    env.git(&main, &["merge", "-q", "--ff-only", "origin/main"]);
    env.commit_file(&main, "local.txt", "l\n", "local only");
    let (lb, stderr) = new_wt(&env, &repo, &["lb", "--no-fetch"]);
    assert_eq!(rev(&env, &lb, "HEAD"), ahead);
    assert!(
        stderr.contains("local main has 1 commit(s) not on origin/main"),
        "{stderr}"
    );

    // --base with a local branch, `origin`, and a tag.
    let (c, _) = new_wt(
        &env,
        &repo,
        &["c", "--no-fetch", "--base", "refs/heads/main"],
    );
    assert_eq!(
        rev(&env, &c, "HEAD"),
        ahead,
        "origin/main is preferred for a branch name"
    );
    let (d, stderr) = new_wt(&env, &repo, &["d", "--base", "origin"]);
    assert!(stderr.contains("from --base"), "{stderr}");
    assert_eq!(
        config_get(&env, &main, "branch.d.grove-base").as_deref(),
        Some("main")
    );
    assert_ne!(
        rev(&env, &d, "HEAD"),
        ahead,
        "fetched the second remote commit"
    );
    env.git(&main, &["tag", "v1", &initial]);
    let (e, _) = new_wt(&env, &repo, &["e", "--base", "v1", "--no-fetch"]);
    assert_eq!(rev(&env, &e, "HEAD"), initial);
    assert_eq!(config_get(&env, &main, "branch.e.grove-base"), None);
    assert_eq!(
        config_get(&env, &main, "branch.e.grove-created").as_deref(),
        Some("true")
    );
    env.grove(&repo)
        .args(["wt", "new", "f", "--base", "nope", "--no-fetch"])
        .assert()
        .code(1)
        .stderr(contains("--base `nope`"));

    // Without origin/HEAD, ls-remote finds the default branch and restores origin/HEAD. (Newer
    // gits recreate it on fetch unless followRemoteHEAD says not to.)
    env.git(
        &main,
        &["config", "remote.origin.followRemoteHEAD", "never"],
    );
    env.git(&main, &["remote", "set-head", "origin", "-d"]);
    let (_, stderr) = new_wt(&env, &repo, &["g"]);
    assert!(stderr.contains("ls-remote"), "{stderr}");
    assert_eq!(
        env.git(&main, &["symbolic-ref", "refs/remotes/origin/HEAD"]),
        "refs/remotes/origin/main"
    );

    // A failing fetch warns and continues on local refs.
    env.git(
        &main,
        &[
            "remote",
            "set-url",
            "origin",
            env.path("no-such-remote").to_str().unwrap(),
        ],
    );
    let (_, stderr) = new_wt(&env, &repo, &["h"]);
    assert!(stderr.contains("continuing with local refs"), "{stderr}");
}

#[test]
fn configured_base_and_current_branch_fallback() {
    let env = TestEnv::new();
    let repo = env.repo_with_config(&env.dir, "alpha", "[branch]\nbase = \"develop\"\n");
    let main = env.main_of(&repo);
    env.git(&main, &["branch", "develop"]);
    let (_, stderr) = new_wt(&env, &repo, &["a"]);
    assert!(stderr.contains("from branch.base"), "{stderr}");
    assert_eq!(
        config_get(&env, &main, "branch.a.grove-base").as_deref(),
        Some("develop")
    );

    // No base config, no main/master: the current checkout's branch.
    let other = env.repo(&env.dir, "beta");
    let beta_main = env.main_of(&other);
    env.git(&beta_main, &["branch", "-m", "main", "trunk"]);
    let (_, stderr) = new_wt(&env, &beta_main, &["x"]);
    assert!(stderr.contains("from current branch"), "{stderr}");
}

#[test]
fn legacy_include_file_is_used_only_without_configured_include() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let main = env.main_of(&repo);
    env.write(&main.join("CLAUDE.local.md"), "default include");
    env.write(&main.join("secret.txt"), "s");
    env.write(&main.join("cfg").join("deep").join("x.json"), "x");
    env.write(&main.join("other.txt"), "o");
    env.write(
        &repo.join("worktree-include"),
        "# legacy list\nsecret.txt\n\ncfg/\nmissing.txt\n../escape\n",
    );

    let (a, _) = new_wt(&env, &repo, &["a"]);
    assert!(a.join("secret.txt").is_file());
    assert!(a.join("cfg").join("deep").join("x.json").is_file());
    assert!(
        !a.join("CLAUDE.local.md").exists(),
        "legacy list replaces the default"
    );

    env.write(
        &repo.join("grove.repo.toml"),
        "[worktree]\ninclude = [\"other.txt\"]\n",
    );
    let (b, _) = new_wt(&env, &repo, &["b"]);
    assert!(b.join("other.txt").is_file());
    assert!(!b.join("secret.txt").exists());
}

#[test]
fn checkout_local_remote_and_already_checked_out() {
    let env = TestEnv::new();
    let bare = env.bare_remote("alpha");
    let repo = env.clone_repo(
        &env.dir,
        "alpha",
        &bare,
        "[branch]\nformat = \"me/{name}\"\n",
    );
    let main = env.main_of(&repo);
    let topic = env.remote_commit("alpha", "me/topic", "t.txt", "topic");

    let out = stdout_of(env.grove(&repo).args(["wt", "checkout", "me/topic"]));
    let wt = PathBuf::from(out.trim());
    assert!(same_path(&wt, &repo.join("worktrees").join("topic")));
    assert_eq!(rev(&env, &wt, "HEAD"), topic);
    assert_eq!(
        config_get(&env, &main, "branch.me/topic.merge").as_deref(),
        Some("refs/heads/me/topic")
    );
    assert_eq!(
        config_get(&env, &main, "branch.me/topic.grove-created"),
        None
    );
    assert!(!env.admin_dir(&wt).join("locked").exists());

    env.git(&main, &["branch", "local/x"]);
    let out = stdout_of(
        env.grove(&repo)
            .args(["wt", "checkout", "local/x", "--no-fetch"]),
    );
    assert!(same_path(
        Path::new(out.trim()),
        &repo.join("worktrees").join("local-x")
    ));

    env.remote_commit("alpha", "me/other", "o.txt", "other");
    let out =
        stdout_of(
            env.grove(&repo)
                .args(["wt", "checkout", "origin/me/other", "--name", "o"]),
        );
    assert!(same_path(
        Path::new(out.trim()),
        &repo.join("worktrees").join("o")
    ));

    let out = env
        .grove(&repo)
        .args(["wt", "checkout", "main"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", stderr_of(&out));
    assert!(same_path(
        Path::new(String::from_utf8_lossy(&out.stdout).trim()),
        &main
    ));
    assert!(stderr_of(&out).contains("already checked out"));

    env.grove(&repo)
        .args(["wt", "checkout", "nope"])
        .assert()
        .code(1)
        .stderr(contains("no branch `nope`"));
}

#[test]
fn lock_and_unlock() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let (wt, _) = new_wt(&env, &repo, &["feat"]);
    let locked = env.admin_dir(&wt).join("locked");

    env.grove(&repo)
        .args(["wt", "lock", "feat"])
        .assert()
        .success();
    assert_eq!(fs::read_to_string(&locked).unwrap().trim(), "grove: locked");
    env.grove(&repo)
        .args(["wt", "lock", "feat"])
        .assert()
        .code(1)
        .stderr(contains("already locked"));
    env.grove(&wt).args(["wt", "unlock"]).assert().success();
    assert!(!locked.exists());
    env.grove(&repo)
        .args(["wt", "unlock", "feat"])
        .assert()
        .code(1)
        .stderr(contains("not locked"));

    env.grove(&repo)
        .args(["wt", "lock", "feat", "--pid", "4242"])
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(&locked).unwrap().trim(),
        "grove pid 4242: locked"
    );
    env.grove(&repo)
        .args(["wt", "unlock", "feat"])
        .assert()
        .success();
    env.grove(&repo)
        .args(["wt", "lock", "feat", "--reason", "agent run"])
        .assert()
        .success();
    assert_eq!(fs::read_to_string(&locked).unwrap().trim(), "agent run");

    env.grove(&env.main_of(&repo))
        .args(["wt", "lock"])
        .assert()
        .code(4)
        .stderr(contains("main checkout"));
}
