use crew_store::Store;
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::{ffi::OsStrExt, fs::DirBuilderExt},
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "crew-job-timeout-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }

    fn cli(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_crew"));
        command
            .env("CREW_STATE", &self.0)
            .env("CREW_NAME", "fixture-timeout");
        command
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn job_options_are_validated_and_preserve_workload_arguments() {
    let fixture = Fixture::new();
    let store = Store::open(&fixture.0).unwrap();
    let argv = ["/usr/bin/echo", "--timeout", "999", "--agent", "codex"];
    for (options, timeout, agent) in [
        (
            vec!["--timeout", "7", "--agent", "codex"],
            json!(7),
            json!("codex"),
        ),
        (vec![], Value::Null, Value::Null),
    ] {
        let output = fixture
            .cli()
            .args(["job", "run", "check"])
            .args(options)
            .arg("--")
            .args(argv)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
        let body: String = store
            .connection
            .query_row(
                "SELECT body FROM commands WHERE id=?",
                [receipt["request_id"].as_str().unwrap()],
                |row| row.get(0),
            )
            .unwrap();
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["timeout_seconds"], timeout);
        assert_eq!(body["agent"], agent);
        assert_eq!(body["argv"], json!(argv));
    }
    let output = fixture
        .cli()
        .args([
            "job",
            "run",
            "invalid",
            "--agent",
            "claude",
            "--",
            "/usr/bin/true",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    for invalid in [
        "0",
        "-1",
        "1.5",
        "never",
        "18446744073709551615",
        "18446744073709551616",
    ] {
        let output = fixture
            .cli()
            .args([
                "job",
                "run",
                "invalid",
                "--timeout",
                invalid,
                "--",
                "/usr/bin/true",
            ])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{invalid}: {output:?}");
    }
    let count: i64 = store
        .connection
        .query_row("SELECT count(*) FROM commands", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 2);
}

#[test]
fn exit_receipt_distinguishes_timeout_from_signal_and_explicit_exit() {
    let fixture = Fixture::new();
    let store = Store::open(&fixture.0).unwrap();
    let directory = fixture.0.join("jobs").join("fixture-job");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)
        .unwrap();
    let encoded = directory
        .as_os_str()
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let invocation = directory.join("invocation.json");
    let record = |result: &str, cause: &str, status: &str| {
        let output = fixture
            .cli()
            .args(["job-exit", &encoded])
            .env("SERVICE_RESULT", result)
            .env("EXIT_CODE", cause)
            .env("EXIT_STATUS", status)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice::<Value>(&fs::read(directory.join("exit.json")).unwrap()).unwrap()
    };
    for (result, cause, status, code, stop_requested, reason) in [
        (
            "timeout",
            "killed",
            "TERM",
            143,
            Some(false),
            Some("timed_out"),
        ),
        ("signal", "killed", "TERM", 143, Some(false), None),
        ("exit-code", "exited", "143", 143, Some(false), None),
        ("timeout", "exited", "0", 0, Some(false), Some("timed_out")),
        (
            "timeout",
            "killed",
            "KILL",
            137,
            Some(true),
            Some("stop_timeout"),
        ),
        (
            "timeout",
            "killed",
            "KILL",
            137,
            Some(false),
            Some("timed_out"),
        ),
        (
            "timeout",
            "killed",
            "KILL",
            137,
            None,
            Some("service_timeout"),
        ),
    ] {
        fs::write(
            &invocation,
            json!({"owner":"fixture", "worktree":fixture.0,
                "argv":["/usr/bin/true"], "timeout_seconds":7})
            .to_string(),
        )
        .unwrap();
        if let Some(stop_requested) = stop_requested {
            store
                .connection
                .execute(
                    "INSERT INTO meta(key,value) VALUES('detached-job:fixture:receipt',?)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                    [json!({"id":"fixture-job","stop_requested":stop_requested}).to_string()],
                )
                .unwrap();
        } else {
            store
                .connection
                .execute(
                    "DELETE FROM meta WHERE key='detached-job:fixture:receipt'",
                    [],
                )
                .unwrap();
        }
        let receipt = record(result, cause, status);
        assert_eq!(receipt["result"], result);
        assert_eq!(receipt["cause"], cause);
        assert_eq!(receipt["status"], status);
        assert_eq!(receipt["exit_code"], code);
        assert_eq!(receipt["timed_out"], reason == Some("timed_out"));
        assert_eq!(receipt["reason"], json!(reason));
        assert_eq!(receipt["timeout_seconds"], 7);
    }

    store
        .connection
        .execute(
            "INSERT INTO meta(key,value) VALUES('detached-job:fixture:receipt',?)",
            [json!({"id":"fixture-job","stop_requested":false}).to_string()],
        )
        .unwrap();
    // Budget lookup failure must not erase native evidence or durable stop intent.
    for content in [
        Some("{invalid"),
        None,
        Some(r#"{"owner":"fixture","worktree":"/tmp","argv":["/usr/bin/true"]}"#),
    ] {
        if let Some(content) = content {
            fs::write(&invocation, content).unwrap();
        } else {
            fs::remove_file(&invocation).unwrap();
        }
        let receipt = record("timeout", "killed", "TERM");
        assert_eq!(receipt["timed_out"], true);
        assert_eq!(receipt["exit_code"], 143);
        assert!(receipt["timeout_seconds"].is_null());
    }

    // An inaccessible or corrupt Store leaves stop intent unknown. The raw
    // result still commits, without falsely attributing it to a wall budget.
    drop(store);
    fs::write(fixture.0.join("crew.db"), b"invalid sqlite database").unwrap();
    let receipt = record("timeout", "killed", "KILL");
    assert_eq!(receipt["result"], "timeout");
    assert_eq!(receipt["exit_code"], 137);
    assert_eq!(receipt["timed_out"], false);
    assert_eq!(receipt["reason"], "service_timeout");
}
