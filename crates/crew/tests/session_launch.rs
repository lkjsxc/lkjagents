use serde_json::{Value, json};
use std::{fs, process::Command};

#[test]
fn launch_spec_refusal_is_a_permanent_exit() {
    let dir = std::env::temp_dir().join(format!("crew-invalid-spec-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let spec = dir.join("template.json");
    fs::write(&spec, "{}").unwrap();
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_crew"))
            .args(["session", "--spec"])
            .arg(&spec)
            .output()
            .unwrap()
    };
    let refused = run();
    assert_eq!(
        refused.status.code(),
        Some(crew_session::LAUNCH_CONFIG_EXIT)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&refused.stderr).unwrap(),
        json!({"outcome":"refused","reason":"launch_spec"})
    );
    fs::remove_file(&spec).unwrap();
    let missing = run();
    assert_eq!(missing.status.code(), Some(2));
    assert_eq!(
        serde_json::from_slice::<Value>(&missing.stderr).unwrap(),
        json!({"outcome":"refused","reason":"launch_read"})
    );
    fs::remove_dir(dir).unwrap();
}
