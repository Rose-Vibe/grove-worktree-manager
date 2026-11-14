mod common;

use std::path::{Path, PathBuf};

use common::{TestEnv, same_path, stderr_of};
use predicates::str::contains;

fn hook_log(env: &TestEnv) -> PathBuf {
    let home = env.path("home");
    let base = if cfg!(windows) {
        home.join("AppData")
    } else {
        home.join(".state")
    };
    base.join("grove").join("hook.log")
}

fn hook(env: &TestEnv, event: &str, input: &serde_json::Value) -> std::process::Output {
    env.grove(&env.outside())
        .args(["hook", event])
        .write_stdin(input.to_string())
        .output()
        .unwrap()
}

fn create(env: &TestEnv, name: &str, cwd: &Path) -> PathBuf {
    let out = hook(
        env,
        "worktree-create",
        &serde_json::json!({ "name": name, "cwd": cwd, "session_id": "s1", "hook_event_name": "WorktreeCreate" }),
    );
    assert!(out.status.success(), "{}", stderr_of(&out));
    let stdout = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "stdout must be only the path: {stdout:?}");
    PathBuf::from(lines[0])
}

fn remove(env: &TestEnv, path: &Path) -> std::process::Output {
    hook(
        env,
        "worktree-remove",
        &serde_json::json!({ "worktree_path": path, "session_id": "s1" }),
    )
}

#[test]
fn input_with_a_utf8_bom_is_accepted() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let main = env.main_of(&repo);
    let json = serde_json::json!({ "name": "bom", "cwd": main, "session_id": "s1" });
    let out = env
        .grove(&env.outside())
        .args(["hook", "worktree-create"])
        .write_stdin(format!("\u{feff}{json}\r\n"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr_of(&out));
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(same_path(
        Path::new(stdout.trim()),
        &repo.join("worktrees").join("bom")
    ));
}

fn branch_exists(env: &TestEnv, main: &Path, branch: &str) -> bool {
    !env.git(main, &["branch", "--list", branch]).is_empty()
}

#[test]
fn create_in_grove_repo_prints_only_the_path_and_logs() {
    let env = TestEnv::new();
    let repo = env.repo_with_config(
        &env.dir,
        "alpha",
        "[branch]\nformat = \"me/{name}\"\n[hooks]\nafter-worktree-create = [\"echo noise-from-hook\"]\n",
    );
    let main = env.main_of(&repo);
    let out = hook(
        &env,
        "worktree-create",
        &serde_json::json!({ "name": "bold-oak", "cwd": main, "session_id": "s1", "extra": 1 }),
    );
    assert!(out.status.success(), "{}", stderr_of(&out));
    let stdout = String::from_utf8(out.stdout.clone()).unwrap();
    assert_eq!(stdout.lines().count(), 1, "{stdout:?}");
    assert!(stderr_of(&out).contains("noise-from-hook"));
    let path = PathBuf::from(stdout.trim());
    assert!(same_path(&path, &repo.join("worktrees").join("bold-oak")));
    assert_eq!(env.git(&path, &["branch", "--show-current"]), "me/bold-oak");
    assert_eq!(
        env.git(&main, &["config", "branch.me/bold-oak.grove-base"]),
        "main"
    );
    let slot = std::fs::read_to_string(env.admin_dir(&path).join("grove-slot")).unwrap();
    assert_eq!(slot.trim(), "1");
    // Locked for the nearest `claude*` ancestor (which exists when the tests run under Claude
    // Code), else grove's parent: this test process.
    let lock = std::fs::read_to_string(env.admin_dir(&path).join("locked")).unwrap();
    let pid: u32 = lock
        .trim()
        .strip_prefix("grove pid ")
        .and_then(|r| r.strip_suffix(": claude worktree s1"))
        .and_then(|p| p.parse().ok())
        .unwrap_or_else(|| panic!("unexpected lock reason {lock:?}"));
    assert!(pid != 0);

    let log = std::fs::read_to_string(hook_log(&env)).unwrap();
    assert!(log.contains("worktree-create ok -> "), "{log}");
    assert!(log.contains("keys=cwd,extra,name,session_id"), "{log}");
}

#[test]
fn create_from_a_worktree_uses_the_same_repo() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let first = create(&env, "one", &env.main_of(&repo));
    std::fs::create_dir_all(first.join("sub")).unwrap();
    let second = create(&env, "two", &first.join("sub"));
    assert!(same_path(&second, &repo.join("worktrees").join("two")));
}

#[test]
fn create_and_remove_in_a_repo_without_grove_config() {
    let env = TestEnv::new();
    let main = env.path("plain");
    std::fs::create_dir_all(&main).unwrap();
    env.git(&main, &["init", "-q", "-b", "main"]);
    env.commit_file(&main, "README.md", "x\n", "initial");

    let path = create(&env, "fox", &main);
    assert!(same_path(
        &path,
        &main.join(".claude").join("worktrees").join("fox")
    ));
    assert_eq!(
        env.git(&path, &["branch", "--show-current"]),
        "worktree-fox"
    );

    let out = remove(&env, &path);
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert!(!path.exists());
    assert!(!branch_exists(&env, &main, "worktree-fox"));

    // An unmerged branch is kept.
    let path = create(&env, "kept", &main);
    env.commit_file(&path, "k.txt", "k\n", "work");
    let out = remove(&env, &path);
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert!(!path.exists());
    assert!(branch_exists(&env, &main, "worktree-kept"));
}

#[test]
fn create_outside_any_repo_fails_with_advice() {
    let env = TestEnv::new();
    let out = hook(
        &env,
        "worktree-create",
        &serde_json::json!({ "name": "x", "cwd": env.outside() }),
    );
    assert_eq!(out.status.code(), Some(1), "{}", stderr_of(&out));
    assert!(out.stdout.is_empty());
    assert!(
        stderr_of(&out).contains("grove wt new"),
        "{}",
        stderr_of(&out)
    );
    let log = std::fs::read_to_string(hook_log(&env)).unwrap();
    assert!(log.contains("worktree-create FAIL"), "{log}");
}

#[test]
fn bad_input_fails() {
    let env = TestEnv::new();
    env.grove(&env.outside())
        .args(["hook", "worktree-create"])
        .write_stdin("not json")
        .assert()
        .code(1)
        .stderr(contains("not a JSON object"));
    env.grove(&env.outside())
        .args(["hook", "worktree-remove"])
        .write_stdin("{}")
        .assert()
        .code(1)
        .stderr(contains("worktree_path"));
}

#[test]
fn remove_saves_wip_and_treats_ancestor_locks_as_stale() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let main = env.main_of(&repo);
    let path = create(&env, "agent", &main);
    env.write(&path.join("notes.txt"), "unsaved");

    // The create hook locked it for this test process (grove's parent, standing in for
    // Claude), which is alive but an ancestor of the remove hook.
    let out = remove(&env, &path);
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert!(!path.exists());
    assert_eq!(env.git(&main, &["show", "wip/agent:notes.txt"]), "unsaved");
    let log = std::fs::read_to_string(hook_log(&env)).unwrap();
    assert!(log.contains("worktree-remove ok"), "{log}");
    assert!(
        log.contains("claude worktree s1\" (locked(stale))"),
        "{log}"
    );

    // Already gone: nothing to do.
    let out = remove(&env, &path);
    assert!(out.status.success(), "{}", stderr_of(&out));
}

#[test]
fn remove_is_blocked_by_an_unrelated_live_lock() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let main = env.main_of(&repo);
    let path = create(&env, "busy", &main);
    // A live process that is not an ancestor of grove.
    let mut holder = std::process::Command::new("git")
        .args(["hash-object", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    env.git(&main, &["worktree", "unlock", path.to_str().unwrap()]);
    env.git(
        &main,
        &[
            "worktree",
            "lock",
            "--reason",
            &format!("grove pid {}: holder", holder.id()),
            path.to_str().unwrap(),
        ],
    );
    let out = remove(&env, &path);
    let _ = holder.kill();
    let _ = holder.wait();
    assert_eq!(out.status.code(), Some(4), "{}", stderr_of(&out));
    assert!(stderr_of(&out).contains("worktree unlock"));
    assert!(path.exists());
}

#[test]
fn cleanup_dir_deletes_only_an_empty_dir() {
    let env = TestEnv::new();
    let cleanup = |dir: &Path| {
        env.grove(&env.outside())
            .args(["hook", "cleanup-dir"])
            .arg(dir)
            .assert()
            .success();
    };
    let empty = env.path("empty");
    std::fs::create_dir_all(&empty).unwrap();
    cleanup(&empty);
    assert!(!empty.exists());

    let full = env.path("full");
    env.write(&full.join("keep.txt"), "keep");
    cleanup(&full);
    assert_eq!(
        std::fs::read_to_string(full.join("keep.txt")).unwrap(),
        "keep"
    );

    cleanup(&env.path("missing"));
    let log = std::fs::read_to_string(hook_log(&env)).unwrap();
    assert!(log.contains("empty: deleted"), "{log}");
    assert!(log.contains("full: no longer empty; left alone"), "{log}");
    assert!(log.contains("missing: already gone"), "{log}");
}

/// Claude Code runs the hook through a shell whose cwd is the worktree being removed, and
/// Windows can't delete a process's cwd until that shell exits.
#[test]
fn remove_while_the_calling_shell_sits_in_the_worktree() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let main = env.main_of(&repo);
    let path = create(&env, "held", &main);
    let grove = env!("CARGO_BIN_EXE_grove");
    let mut cmd = if cfg!(windows) {
        let mut c = env.command("cmd", &path);
        c.args(["/C", grove]);
        c
    } else {
        let mut c = env.command("sh", &path);
        c.args(["-c", &format!("'{grove}' \"$@\""), "sh"]);
        c
    };
    let out = cmd
        .args(["hook", "worktree-remove"])
        .write_stdin(serde_json::json!({ "worktree_path": path }).to_string())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr_of(&out));
    assert!(!branch_exists(&env, &main, "held"));
    assert!(!env.worktree_list(&repo).contains("held"));
    // The deferred cleanup deletes the emptied dir once the shell has exited.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while path.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(!path.exists(), "{} was not cleaned up", path.display());

    // A name whose emptied dir was left behind can be reused.
    std::fs::create_dir_all(&path).unwrap();
    let again = create(&env, "held", &main);
    assert!(same_path(&again, &path));
}
