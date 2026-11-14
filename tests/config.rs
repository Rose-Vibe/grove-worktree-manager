mod common;

use common::{TestEnv, redact};
use predicates::str::contains;

#[test]
fn config_json_under_root() {
    let env = TestEnv::new();
    let root = env.root(
        "work",
        "repos = \"repos\"\n[branch]\nformat = \"me/{name}\"\n[hooks]\nafter-worktree-create = [\"echo root\"]\n",
    );
    let repo = env.repo_with_config(
        &root.join("repos"),
        "alpha",
        "[branch]\nbase = \"develop\"\n[hooks]\nafter-worktree-create = [[\"node\", \"x.js\"]]\n",
    );
    let out = env
        .grove(&env.main_of(&repo))
        .args(["config", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let text = redact(&env, &String::from_utf8(out).unwrap());
    insta::assert_snapshot!(text);
}

#[test]
fn config_human_goes_to_stderr() {
    let env = TestEnv::new();
    let repo = env.repo(&env.dir, "alpha");
    env.grove(&repo)
        .arg("config")
        .assert()
        .success()
        .stdout("")
        .stderr(contains("branch.format"))
        .stderr(contains("# default"));
}

#[test]
fn config_at_root_without_repo() {
    let env = TestEnv::new();
    let root = env.root("r", "[wip]\nbranch = \"saved/{branch}\"\n");
    env.grove(&root)
        .args(["config", "--json"])
        .assert()
        .success()
        .stdout(contains("saved/{branch}"))
        .stdout(contains("\"repo\": null"));
}

#[test]
fn config_errors() {
    let env = TestEnv::new();
    env.grove(&env.outside())
        .arg("config")
        .assert()
        .code(1)
        .stderr(contains("no repo selected"));

    let repo = env.repo_with_config(&env.dir, "bad", "[branch]\nfromat = \"x\"\n");
    env.grove(&repo)
        .arg("config")
        .assert()
        .code(1)
        .stderr(contains("fromat"));

    let root = env.root("badroot", "[repo]\nmain = \"x\"\n");
    env.grove(&root)
        .arg("config")
        .assert()
        .code(1)
        .stderr(contains("only valid in grove.repo.toml"));
}

#[test]
fn usage_errors_exit_2_and_stubs_exit_1() {
    let env = TestEnv::new();
    env.grove(&env.outside())
        .args(["wt", "rm", "x", "--wip", "--force"])
        .assert()
        .code(2);
    env.grove(&env.outside())
        .args(["hook", "worktree-create"])
        .assert()
        .code(1)
        .stderr(contains("not implemented"));
}
