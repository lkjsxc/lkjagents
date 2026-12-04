use crew_store::{
    mail::{self, Binding, ReceiptCore},
    native::Source,
};
use std::{
    fs,
    time::{SystemTime, UNIX_EPOCH},
};
#[test]
fn every_build_requires_the_permanently_registered_generation_root() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let state =
        std::env::temp_dir().join(format!("crew-default-root-{}-{nonce}", std::process::id()));
    let root = state.join("records");
    fs::create_dir_all(&root).unwrap();
    mail::admit(
        &state,
        "synthetic",
        "lead",
        "fixture",
        "Generated root guard.",
    )
    .unwrap();
    let mut core = ReceiptCore::open(&state).unwrap();
    core.register("lead", "native", "endpoint").unwrap();
    core.pull(
        "synthetic",
        &Binding {
            recipient: "lead".into(),
            native_id: "native".into(),
            endpoint: "endpoint".into(),
            provider: "codex".into(),
            provider_id: "call".into(),
            turn_id: "turn".into(),
            owner: "lead".into(),
        },
    )
    .unwrap();
    let source = Source {
        vendor: "codex".into(),
        root: root.clone(),
        record: "record.jsonl".into(),
    };
    assert_eq!(
        core.accept_native("synthetic", &source).unwrap_err().reason,
        "receipt_root_owner"
    );
    core.database_mut().execute("INSERT INTO sessions(native_id,spec,state,generation,record_root) VALUES('native','{}','running','g1',?)",
        [state.join("other").to_str().unwrap()]).unwrap();
    assert_eq!(
        core.accept_native("synthetic", &source).unwrap_err().reason,
        "receipt_root_owner"
    );
    core.database_mut()
        .execute(
            "UPDATE sessions SET record_root=? WHERE native_id='native'",
            [root.to_str().unwrap()],
        )
        .unwrap();
    // Correct registration permits evidence inspection, but the absent native receipt still refuses.
    assert_ne!(
        core.accept_native("synthetic", &source).unwrap_err().reason,
        "receipt_root_owner"
    );
    core.database_mut()
        .execute(
            "UPDATE sessions SET state='dead' WHERE native_id='native'",
            [],
        )
        .unwrap();
    // Ended/dead ownership remains valid; absence still refuses, without a duplicate alarm.
    assert_ne!(
        core.accept_native("synthetic", &source).unwrap_err().reason,
        "receipt_root_owner"
    );
    core.database_mut()
        .execute(
            "UPDATE sessions SET generation=NULL WHERE native_id='native'",
            [],
        )
        .unwrap();
    assert_eq!(
        core.accept_native("synthetic", &source).unwrap_err().reason,
        "receipt_root_owner"
    );
    let saved: (String, i64) = core.database().query_row(
        "SELECT delivery,(SELECT count(*) FROM events WHERE kind='receipt_alarm') FROM mail WHERE id='synthetic'",
        [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!(saved, ("attempted".into(), 2));
    drop(core);
    fs::remove_dir_all(state).unwrap();
}
