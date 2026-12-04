use crew_core::Core;
use crew_store::{Store, clock::Clock};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, symlink},
    path::PathBuf,
    process::Command,
};

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn cli_registers_physical_checkout_and_board_exposes_closed_history() {
    let root = std::env::temp_dir().join(format!("crew-checkout-cli-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    let fixture = Fixture(root);
    let main = fixture.0.join("main");
    let linked = fixture.0.join("linked");
    let state = fixture.0.join("state");
    fs::DirBuilder::new().mode(0o700).create(&state).unwrap();
    for args in [
        vec!["init", "-q", main.to_str().unwrap()],
        vec![
            "-C",
            main.to_str().unwrap(),
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--allow-empty",
            "-qm",
            "fixture",
        ],
        vec![
            "-C",
            main.to_str().unwrap(),
            "worktree",
            "add",
            "-q",
            "--detach",
            linked.to_str().unwrap(),
        ],
    ] {
        let output = Command::new("git").args(args).output().unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    fs::create_dir(linked.join("nested")).unwrap();
    let alias = fixture.0.join("alias");
    symlink(linked.join("nested"), &alias).unwrap();
    let mut core = Core::open(&state, Clock::manual(1_795_558_800_000)).unwrap();
    let store = Store::open(&state).unwrap();
    let agents = json!({"worker":{"name":"worker","kind":"codex","status":"running",
        "spawn_request":"spawn-fixture","cwd":main}});
    store
        .connection
        .execute(
            "INSERT INTO meta(key,value) VALUES('snapshot:agents.json',?)",
            [agents.to_string()],
        )
        .unwrap();
    let cli = |args: &[&str], cwd: &std::path::Path| {
        Command::new(env!("CARGO_BIN_EXE_crew"))
            .args(args)
            .current_dir(cwd)
            .env("CREW_STATE", &state)
            .env("CREW_NAME", "worker")
            // Repository redirection inherited from another tool cannot change the observation.
            .env("GIT_DIR", main.join(".git"))
            .env("GIT_WORK_TREE", &main)
            .output()
            .unwrap()
    };
    let board = || {
        let output = cli(&["board", "--all"], &main);
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let done = cli(
        &[
            "done",
            "--id",
            "completion-fixture",
            "completed in linked checkout",
        ],
        &alias,
    );
    assert!(done.status.success(), "{done:?}");
    core.tick().unwrap();
    assert_eq!(board()["agents"]["worker"]["checkout"], json!(linked));
    assert_eq!(board()["agents"]["worker"]["checkout_source"], "done");
    let retry = cli(
        &[
            "done",
            "--id",
            "completion-fixture",
            "completed in linked checkout",
        ],
        &fixture.0,
    );
    assert!(retry.status.success(), "{retry:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&retry.stdout).unwrap()["outcome"],
        "done"
    );
    assert_eq!(
        cli(
            &["done", "--id", "completion-fixture", "changed summary"],
            &fixture.0
        )
        .status
        .code(),
        Some(2)
    );

    let registration = cli(&["checkout", "--from", "worker"], &alias);
    assert!(registration.status.success(), "{registration:?}");
    let receipt: Value = serde_json::from_slice(&registration.stdout).unwrap();
    let body: String = store
        .connection
        .query_row(
            "SELECT body FROM commands WHERE id=?",
            [receipt["request_id"].as_str().unwrap()],
            |row| row.get(0),
        )
        .unwrap();
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["checkout"]["path"], json!(linked));
    assert_eq!(body["checkout"]["lifetime"]["id"], "spawn-fixture");
    core.tick().unwrap();
    let current = board()["agents"]["worker"].clone();
    assert_eq!(current["cwd"], json!(main));
    assert_eq!(current["checkout_source"], "explicit");
    assert_eq!(cli(&["checkout"], &fixture.0).status.code(), Some(2));
    assert!(
        cli(&["done", "outside repository"], &fixture.0)
            .status
            .success()
    );
    core.tick().unwrap();
    assert_eq!(board()["agents"]["worker"]["checkout"], json!(linked));
    let mut closed = current;
    closed["status"] = json!("closed");
    store
        .connection
        .execute(
            "INSERT INTO meta(key,value) VALUES('agent-history:worker:fixture',?)",
            [closed.to_string()],
        )
        .unwrap();
    assert_eq!(board()["agent_history"][0]["checkout"], json!(linked));
    assert_eq!(
        board()["agent_history"][0]["spawn_request"],
        "spawn-fixture"
    );
    let mut agents = board()["agents"].clone();
    agents["removed-worker"] =
        json!({"kind":"codex","status":"running","spawn_request":"spawn-removed","cwd":main});
    store
        .connection
        .execute(
            "UPDATE meta SET value=? WHERE key='snapshot:agents.json'",
            [agents.to_string()],
        )
        .unwrap();
    let queued = cli(
        &[
            "done",
            "--from",
            "removed-worker",
            "--id",
            "removed-done",
            "finished before cleanup",
        ],
        &linked,
    );
    assert!(queued.status.success(), "{queued:?}");
    let removed = Command::new("git")
        .arg("-C")
        .arg(&main)
        .args(["worktree", "remove", "--force"])
        .arg(&linked)
        .output()
        .unwrap();
    assert!(removed.status.success(), "{removed:?}");
    core.tick().unwrap();
    assert_eq!(
        crew_store::commands::read(&state, "removed-done").unwrap()["outcome"],
        "done"
    );
    assert_eq!(
        board()["agents"]["removed-worker"]["checkout"],
        json!(linked)
    );

    // Looking for an earlier --id must not require creating the Store first.
    // Normal command admission still creates a previously unused state directory.
    let fresh_state = fixture.0.join("fresh-state");
    let first = Command::new(env!("CARGO_BIN_EXE_crew"))
        .args([
            "done",
            "--from",
            "fixture",
            "--id",
            "fresh-done",
            "complete",
        ])
        .current_dir(&fixture.0)
        .env("CREW_STATE", &fresh_state)
        .output()
        .unwrap();
    assert!(first.status.success(), "{first:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&first.stdout).unwrap()["outcome"],
        "admitted"
    );
    assert_eq!(
        crew_store::commands::read(&fresh_state, "fresh-done").unwrap()["outcome"],
        "admitted"
    );
}
