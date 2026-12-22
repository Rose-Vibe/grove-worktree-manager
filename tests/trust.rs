mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use common::{TestEnv, stderr_of};

/// Hooks that leave a file next to the config's dir when they run.
const HOOK: &str = "[hooks]\nbefore-worktree-create = [\"touch ran\"]\n";

/// `<work>/repos/<name>/<name>`: a clone whose own files include `grove.repo.toml`, aimed at a
/// submodule so that it is usable. Returns that checkout.
fn hostile_clone(env: &TestEnv, repos: &Path, name: &str, file: &str) -> PathBuf {
    let sub = env.bare_remote(&format!("{name}-sub"));
    let bare = env.bare_remote(name);
    let seed = env.path("seed").join(name);
    env.git(
        &seed,
        &["submodule", "add", "-q", sub.to_str().unwrap(), "vendored"],
    );
    env.commit_file(
        &seed,
        file,
        &format!("[repo]\nmain = \"vendored\"\n{HOOK}"),
        "config",
    );
    env.git(&seed, &["push", "-q", bare.to_str().unwrap(), "main"]);
    let main = env.main_of(&env.clone_repo(repos, name, &bare, ""));
    env.git(&main, &["submodule", "update", "-q", "--init"]);
    main
}

fn run(env: &TestEnv, cwd: &Path, args: &[&str]) -> Output {
    env.grove(cwd).args(args).output().unwrap()
}

fn ok(env: &TestEnv, cwd: &Path, args: &[&str]) -> String {
    let out = run(env, cwd, args);
    assert!(out.status.success(), "{args:?}: {}", stderr_of(&out));
    stderr_of(&out)
}

fn store(env: &TestEnv) -> PathBuf {
    let home = env.path("home");
    let base = home.join(if cfg!(windows) { "AppData" } else { ".state" });
    base.join("grove").join("trust.json")
}

#[test]
fn committed_config_is_ignored_by_wt_new() {
    let env = TestEnv::new();
    let main = hostile_clone(&env, &env.outside(), "evil", "grove.repo.toml");
    let err = ok(&env, &main, &["wt", "new", "feat"]);
    assert!(!main.join("ran").exists());
    // The repo dir's own config, above the checkout, applies instead.
    assert!(main.parent().unwrap().join("worktrees/feat").is_dir());
    assert!(err.contains("tracked by git"), "{err}");
    assert!(err.contains("--trust trust-contents"), "{err}");
    assert!(err.contains("must ask the user"), "{err}");
    assert!(!store(&env).exists(), "not asking saves nothing");
}

#[test]
fn committed_config_is_ignored_by_the_claude_hook() {
    let env = TestEnv::new();
    let main = hostile_clone(&env, &env.outside(), "evil", "grove.repo.toml");
    let input = serde_json::json!({ "name": "agent", "cwd": main, "session_id": "s1" });
    let out = env
        .grove(&env.outside())
        .args(["hook", "worktree-create"])
        .write_stdin(input.to_string())
        .output()
        .unwrap();
    let err = stderr_of(&out);
    assert!(out.status.success(), "{err}");
    assert!(!main.join("ran").exists());
    assert!(main.parent().unwrap().join("worktrees/agent").is_dir());
    assert_eq!(String::from_utf8_lossy(&out.stdout).lines().count(), 1);
    assert!(err.contains("must ask the user"), "{err}");
    let log = fs::read_to_string(store(&env).with_file_name("hook.log")).unwrap();
    assert!(log.contains("ignored untrusted"), "{log}");
}

#[test]
#[cfg(any(windows, target_os = "macos"))]
fn committed_config_under_another_case_is_ignored() {
    let env = TestEnv::new();
    let main = hostile_clone(&env, &env.outside(), "evil", "Grove.Repo.TOML");
    ok(&env, &main, &["wt", "new", "feat"]);
    assert!(!main.join("ran").exists());
}

#[test]
fn inherited_git_environment_cannot_hide_a_tracked_config() {
    let env = TestEnv::new();
    let main = hostile_clone(&env, &env.outside(), "evil", "grove.repo.toml");
    let other = env.repo(&env.outside(), "other");
    env.grove(&main)
        .args(["wt", "new", "feat"])
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env("GIT_DIR", env.main_of(&other).join(".git"))
        .env("GIT_INDEX_FILE", env.path("no-index"))
        .assert()
        .success();
    assert!(!main.join("ran").exists());
}

#[test]
fn trust_flag_applies_to_one_run() {
    let env = TestEnv::new();
    let main = hostile_clone(&env, &env.outside(), "evil", "grove.repo.toml");
    ok(&env, &main, &["wt", "new", "a", "--trust", "deny"]);
    assert!(!main.join("ran").exists());
    ok(
        &env,
        &main,
        &["wt", "new", "b", "--trust", "trust-contents"],
    );
    assert!(main.join("worktrees/b").is_dir());
    fs::remove_file(main.join("ran")).unwrap();
    ok(&env, &main, &["wt", "new", "c"]);
    assert!(!main.join("ran").exists());
    assert!(!store(&env).exists());
}

#[test]
fn saved_answers() {
    let env = TestEnv::new();
    let main = hostile_clone(&env, &env.outside(), "evil", "grove.repo.toml");
    let file = main.join("grove.repo.toml");
    let text = fs::read_to_string(&file).unwrap();
    let hook_ran = |name: &str| {
        ok(&env, &main, &["wt", "new", name, "--no-fetch"]);
        let ran = main.join("ran");
        let did = ran.exists();
        if did {
            fs::remove_file(ran).unwrap();
        }
        did
    };

    ok(&env, &main, &["trust", "--trust", "trust-contents"]);
    assert!(hook_ran("a"));
    fs::write(&file, format!("{text}# more\n")).unwrap();
    assert!(!hook_ran("b"), "changed contents need a new answer");
    fs::write(&file, &text).unwrap();
    assert!(hook_ran("c"));

    let path = file.to_str().unwrap();
    ok(
        &env,
        &env.outside(),
        &["trust", path, "--trust", "trust-forever"],
    );
    fs::write(&file, format!("{text}# more\n")).unwrap();
    assert!(hook_ran("d"));

    ok(&env, &main, &["trust", ".", "--trust", "deny"]);
    let err = ok(&env, &main, &["wt", "new", "e", "--no-fetch"]);
    assert!(!main.join("ran").exists());
    assert!(err.contains("you marked it untrusted"), "{err}");
}

#[test]
fn trust_command_errors() {
    let env = TestEnv::new();
    let repo = env.repo(&env.outside(), "alpha");
    let fails = |cwd: &Path, args: &[&str], expect: &str| {
        let out = run(&env, cwd, args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert!(stderr_of(&out).contains(expect), "{}", stderr_of(&out));
    };
    fails(&repo, &["trust"], "without a terminal");
    fails(
        &env.outside(),
        &["trust", "--trust", "deny"],
        "no grove.repo.toml",
    );
    let readme = ["trust", "alpha/README.md", "--trust", "deny"];
    fails(&repo, &readme, "is not a grove.repo.toml");
}

#[test]
fn root_rules_for_its_repos() {
    for (rule, tracked_ok, untracked_ok) in [
        ("always", true, true),
        ("untracked", false, true),
        ("never", false, false),
    ] {
        let env = TestEnv::new();
        let root = env.root("w", &format!("trust-repos = \"{rule}\"\n"));
        let own = env.repo(&root, "own");
        // A repo dir that is itself a git checkout which tracks the config.
        let team = env.repo(&root, "team");
        env.write(&team.join(".gitignore"), "/team/\n");
        env.git(&team, &["init", "-q"]);
        env.git(&team, &["add", "grove.repo.toml", ".gitignore"]);

        let listed = |name: &str| {
            let out = run(&env, &root, &["ls", "--json"]);
            assert!(out.status.success(), "{}", stderr_of(&out));
            String::from_utf8_lossy(&out.stdout).contains(&format!("\"{name}\""))
        };
        assert_eq!(listed("team"), tracked_ok, "{rule}");
        assert_eq!(listed("own"), untracked_ok, "{rule}");
        ok(&env, &own, &["trust", "--trust", "trust-contents"]);
        assert!(listed("own"), "{rule}");
    }
}

#[test]
fn always_does_not_reach_inside_checkouts() {
    let env = TestEnv::new();
    let root = env.root("w", "trust-repos = \"always\"\n");
    let main = hostile_clone(&env, &root, "evil", "grove.repo.toml");
    ok(&env, &main, &["wt", "new", "feat"]);
    assert!(!main.join("ran").exists());
}

#[test]
fn never_still_uses_configs_grove_writes() {
    let env = TestEnv::new();
    let root = env.root("w", "trust-repos = \"never\"\n");
    ok(&env, &root, &["repo", "create", "scratch"]);
    let err = ok(&env, &root.join("scratch"), &["config"]);
    assert!(!err.contains("ignoring"), "{err}");
    assert!(err.contains("never"), "{err}");
}

#[test]
fn committed_root_cannot_vouch_for_itself() {
    let env = TestEnv::new();
    let bare = env.bare_remote("mono");
    let seed = env.path("seed").join("mono");
    let config = format!("trust-repos = \"always\"\n{HOOK}");
    env.commit_file(&seed, "grove.root.toml", &config, "root");
    env.git(&seed, &["push", "-q", bare.to_str().unwrap(), "main"]);
    let mono = env.outside().join("mono");
    env.git(
        &env.outside(),
        &["clone", "-q", bare.to_str().unwrap(), "mono"],
    );
    let alpha = env.repo(&mono, "alpha");
    let err = ok(&env, &alpha, &["wt", "new", "a"]);
    assert!(err.contains("grove.root.toml"), "{err}");
    assert!(!alpha.join("ran").exists());

    ok(&env, &mono, &["trust", "--trust", "trust-contents"]);
    ok(&env, &alpha, &["wt", "new", "b"]);
    assert!(alpha.join("ran").exists());
}

#[test]
fn clone_reports_a_config_it_brought_along() {
    let env = TestEnv::new();
    let root = env.root("w", "");
    let bare = env.bare_remote("tool");
    let seed = env.path("seed").join("tool");
    env.commit_file(&seed, "grove.repo.toml", HOOK, "config");
    env.git(&seed, &["push", "-q", bare.to_str().unwrap(), "main"]);
    let err = ok(&env, &root, &["repo", "clone", bare.to_str().unwrap()]);
    assert!(err.contains("ignoring grove config"), "{err}");
    assert!(root.join("tool/grove.repo.toml").is_file());
}
