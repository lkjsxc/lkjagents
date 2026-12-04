use crew_store::Store;
use serde_json::Value;
use std::{fs, os::unix::fs::DirBuilderExt, path::PathBuf, process::Command};

struct State(PathBuf);

impl Drop for State {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn job_run_uses_explicit_or_environment_caller() {
    let path = std::env::temp_dir().join(format!("crew-job-caller-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
    let state = State(path);
    let store = Store::open(&state.0).unwrap();
    for (inherited, explicit, expected) in [
        (Some("chatgpt:fixture-env"), None, "chatgpt:fixture-env"),
        (None, Some("chatgpt:fixture-flag"), "chatgpt:fixture-flag"),
        (
            Some("fixture-native"),
            Some("chatgpt:fixture-override"),
            "chatgpt:fixture-override",
        ),
    ] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_crew"));
        command
            .env("CREW_STATE", &state.0)
            .env_remove("CREW_NAME")
            .args(["job", "run", "check"]);
        if let Some(caller) = inherited {
            command.env("CREW_NAME", caller);
        }
        if let Some(caller) = explicit {
            command.args(["--from", caller]);
        }
        let output = command.args(["--", "/usr/bin/true"]).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(receipt["outcome"], "admitted");
        let owner: String = store
            .connection
            .query_row(
                "SELECT json_extract(body,'$.owner') FROM commands WHERE id=?",
                [receipt["request_id"].as_str().unwrap()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(owner, expected);
    }
}
