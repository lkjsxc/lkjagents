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
    for (inherited, explicit, expected, binding, expected_binding) in [
        (
            Some("chatgpt:fixture-env"),
            None,
            "chatgpt:fixture-env",
            None,
            Some("env-id"),
        ),
        (
            None,
            Some("chatgpt:fixture-flag"),
            "chatgpt:fixture-flag",
            Some("flag-id"),
            Some("flag-id"),
        ),
        (
            Some("fixture-native"),
            Some("chatgpt:fixture-override"),
            "chatgpt:fixture-override",
            Some("override-id"),
            Some("override-id"),
        ),
        (Some("fixture-native"), None, "fixture-native", None, None),
    ] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_crew"));
        command
            .env("CREW_STATE", &state.0)
            .env_remove("CREW_NAME")
            .env("CREW_CHATGPT_CONVERSATION", "env-id")
            .args(["job", "run", "check"]);
        if let Some(caller) = inherited {
            command.env("CREW_NAME", caller);
        }
        if let Some(caller) = explicit {
            command.args(["--from", caller]);
        }
        if let Some(binding) = binding {
            command.args(["--conversation", binding]);
        }
        let output = command.args(["--", "/usr/bin/true"]).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(receipt["outcome"], "admitted");
        let (owner, conversation): (String, Option<String>) = store
            .connection
            .query_row(
                "SELECT json_extract(body,'$.owner'),json_extract(body,'$.conversation') FROM commands WHERE id=?",
                [receipt["request_id"].as_str().unwrap()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(owner, expected);
        assert_eq!(conversation.as_deref(), expected_binding);
    }
}
