mod common;

use common::TestEnv;
use predicates::str::contains;

#[test]
fn version_prints() {
    let env = TestEnv::new();
    env.grove(&env.outside())
        .arg("--version")
        .assert()
        .success()
        .stdout(contains("grove"));
}

#[test]
fn harness_builds_repo_and_worktree() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    let wt = env.add_worktree(&repo, "feat", "feat");
    assert!(wt.join("README.md").is_file());
    assert_eq!(env.git(&wt, &["branch", "--show-current"]), "feat");
    let remote = env.bare_remote("origin-src");
    assert!(remote.join("HEAD").is_file());
}
