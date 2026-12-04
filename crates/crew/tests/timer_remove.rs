use crew_core::Core;
use crew_store::{Store, clock::Clock, commands};
use serde_json::Value;
use std::{
    fs::{self, DirBuilder},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::Command,
};

struct State(PathBuf);

impl Drop for State {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn admit(state: &Path, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_crew"))
        .env("CREW_STATE", state)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(receipt["outcome"], "admitted");
    receipt["request_id"].as_str().unwrap().to_owned()
}

#[test]
fn at_remove_disables_only_the_exact_timer_across_restart() {
    let path = std::env::temp_dir().join(format!("crew-at-remove-{}", std::process::id()));
    DirBuilder::new().mode(0o700).create(&path).unwrap();
    let state = State(path);
    let clock = Clock::manual(Clock::System.now_ms());
    let mut core = Core::open(&state.0, clock.clone()).unwrap();
    let cancel = admit(
        &state.0,
        &["at", "1h", "lead", "--from", "fixture", "cancel"],
    );
    let keep = admit(&state.0, &["at", "1h", "lead", "--from", "fixture", "keep"]);
    core.tick().unwrap();
    let cancel = commands::read(&state.0, &cancel).unwrap();
    let keep = commands::read(&state.0, &keep).unwrap();
    let timer = cancel["id"].as_str().unwrap();
    assert_eq!(cancel["outcome"], "timer");
    assert_ne!(cancel["id"], keep["id"]);

    let bare = admit(
        &state.0,
        &["at", "--remove", timer.strip_prefix("timer:").unwrap()],
    );
    let remove = admit(&state.0, &["at", "--remove", timer]);
    let retry = admit(&state.0, &["at", "--remove", timer]);
    core.tick().unwrap();
    assert_eq!(
        commands::read(&state.0, &bare).unwrap()["reason"],
        "timer_id"
    );
    for id in [remove, retry] {
        let result = commands::read(&state.0, &id).unwrap();
        assert_eq!(result["outcome"], "timer_removed");
        assert_eq!(result["id"], timer);
    }
    drop(core);

    clock.advance(clock.now_ms() + 7_200_000).unwrap();
    let _core = Core::open(&state.0, clock).unwrap();
    let store = Store::read(&state.0).unwrap();
    let cancelled: (String, bool, i64) = store
        .connection
        .query_row(
            "SELECT t.status,x.enabled,(SELECT count(*) FROM timer_occurrences WHERE timer_id=t.id)
         FROM tasks t JOIN timers x ON x.task_id=t.id WHERE t.id=?",
            [timer],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(cancelled, ("done".into(), false, 0));
    let delivered: String = store.connection.query_row(
        "SELECT json_extract(m.row,'$.text') FROM timer_occurrences o JOIN mail m ON m.id=o.mail_id
         WHERE o.timer_id=?",
        [keep["id"].as_str().unwrap()],
        |row| row.get(0),
    ).unwrap();
    assert_eq!(delivered, "(timer set by fixture) keep");
}

#[test]
fn every_job_keeps_literal_arguments_and_a_distinct_working_directory() {
    let path = std::env::temp_dir().join(format!("crew-every-job-{}", std::process::id()));
    DirBuilder::new().mode(0o700).create(&path).unwrap();
    let state = State(path);
    let cwd = state.0.join("work tree");
    fs::create_dir(&cwd).unwrap();
    let root = state.0.join("state");
    let args = ["/usr/bin/printf", "%s", "$HOME", "`literal`", "", "--flag"];
    let request = admit(
        &root,
        &[
            &[
                "every",
                "maintenance",
                "1m",
                "--job",
                "--cwd",
                cwd.to_str().unwrap(),
                "--from",
                "fixture",
                "--",
            ][..],
            &args,
        ]
        .concat(),
    );
    let mail = admit(
        &root,
        &["every", "reminder", "1m", "lead", "keep", "working"],
    );
    let store = Store::read(&root).unwrap();
    let body = |id: &str| -> Value {
        let row: String = store
            .connection
            .query_row("SELECT body FROM commands WHERE id=?", [id], |r| r.get(0))
            .unwrap();
        serde_json::from_str(&row).unwrap()
    };
    let job = body(&request);
    assert_eq!(job["from"], "fixture");
    assert_eq!(job["job"], serde_json::json!({"worktree":cwd,"argv":args}));
    assert_eq!(body(&mail)["text"], "keep working");
    for invalid in [
        vec!["--job", "--", "/usr/bin/true"],
        vec!["--job", "--cwd", cwd.to_str().unwrap()],
        vec![
            "--job",
            "--cwd",
            cwd.to_str().unwrap(),
            "lead",
            "--",
            "/usr/bin/true",
        ],
    ] {
        assert!(
            !Command::new(env!("CARGO_BIN_EXE_crew"))
                .env("CREW_STATE", &root)
                .args(["every", "maintenance", "1m"])
                .args(invalid)
                .output()
                .unwrap()
                .status
                .success()
        );
    }
}
