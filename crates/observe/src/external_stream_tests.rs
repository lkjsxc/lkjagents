use super::{CONCIERGE_CLAUDE_STREAM, LEAD_AGY_STREAM, StoreObserver, Tail};
use crew_records::Vendor;
use crew_store::Store;
use crew_web::{
    dto::{Config, Source, View},
    hub::{Message, Want},
};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs::{self, OpenOptions},
    io::Write,
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[tokio::test]
async fn external_streams_deliver_first_read_and_appends_beside_native_agents() {
    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let state = std::env::temp_dir().join(format!("crew-agy-{}-{nonce}", std::process::id()));
    fs::create_dir(&state).unwrap();
    let fixture = Fixture(state);
    let state = &fixture.0;
    let stream = state.join(LEAD_AGY_STREAM);
    fs::create_dir(stream.parent().unwrap()).unwrap();
    let concierge_stream = state.join(CONCIERGE_CLAUDE_STREAM);
    fs::create_dir(concierge_stream.parent().unwrap()).unwrap();
    let db = Store::open(state).unwrap().connection;
    db.execute(
        "INSERT INTO meta(key,value) VALUES('snapshot:agents.json',?)",
        [json!({
            "lead":{"kind":"agy","model":"gemini-pro-orchestrator-neon","effort":"high","status":"running"},
            "concierge":{"kind":"claude","model":"stale-model","effort":"high","status":"running"},
            "worker":{"kind":"codex","effort":"xhigh","status":"running"}
        })
        .to_string()],
    )
    .unwrap();
    for (name, provider, status) in [
        ("lead", "codex", "closed"),
        ("worker", "codex", "running"),
        ("concierge", "claude", "ended"),
    ] {
        let control = state.join(name);
        fs::create_dir(&control).unwrap();
        if name == "worker" {
            fs::write(
                control.join("view.jsonl"),
                b"{\"type\":\"session_meta\",\"payload\":{\"cli_version\":\"0.171.0\"}}\n",
            )
            .unwrap();
        }
        let spec = json!({"recipient":name,"provider":provider,"environment":{
            "CREW_NATIVE_CONFIG":json!({"control_dir":control}).to_string()
        }});
        db.execute(
            "INSERT INTO sessions(native_id,spec,state) VALUES(?1,?2,?3)",
            [name, &spec.to_string(), status],
        )
        .unwrap();
    }
    let config = Config {
        state_dir: state.clone(),
        listen: "127.0.0.1:1".parse().unwrap(),
        allowed_hosts: Vec::new(),
        allowed_origins: Vec::new(),
        owner_post: None,
        reports_dir: None,
        ui_tabs_dir: None,
    };
    let source = StoreObserver::open(config, false).unwrap();
    source.poll().unwrap();
    let roster = source.snapshot(&View::from_key("agents").unwrap()).unwrap();
    let rows = roster.data["agents"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["name"], "concierge");
    assert_eq!(rows[0]["kind"], "claude");
    assert_eq!(rows[0]["external"], true);
    assert!(rows[0]["native"].is_null());
    assert_eq!(rows[1]["name"], "lead");
    assert_eq!(rows[1]["kind"], "agy");
    assert!(rows[1]["native"].is_null());
    assert_eq!(rows[1]["model"], "gemini-pro-orchestrator-neon");
    assert!(rows[0]["effort"].is_null());
    assert!(rows[1]["effort"].is_null());
    assert_eq!(rows[2]["kind"], "codex");
    assert_eq!(rows[2]["effort"], "xhigh");

    let view = View::from_key("agent:lead").unwrap();
    let empty = source.snapshot(&view).unwrap();
    assert_eq!(empty.data["total_lines"], 0);
    let hub = source.hub();
    let concierge = View::from_key("agent:concierge").unwrap();
    let empty_concierge = source.snapshot(&concierge).unwrap();
    assert_eq!(empty_concierge.data["total_lines"], 0);
    assert_eq!(empty_concierge.sources["record:concierge"].state, "missing");
    let subscription = hub.subscribe(
        &[
            Want {
                view: view.clone(),
                after: empty.seq,
            },
            Want {
                view: concierge.clone(),
                after: empty_concierge.seq,
            },
        ],
        &hub.generation,
    );
    let text = r#"{"event":"step_update","step_update":{"conversation_id":"fixture","step_index":2,"state":"ACTIVE","step_type":"agent_response","text_delta":"Observe me"}}"#;
    fs::write(&stream, text).unwrap();
    source.poll().unwrap();
    assert_eq!(source.snapshot(&view).unwrap().data["total_lines"], 0);

    let mut writer = OpenOptions::new().append(true).open(&stream).unwrap();
    writeln!(writer).unwrap();
    source.poll().unwrap();
    writeln!(
        writer,
        "{}",
        json!({"event":"result","result":{"conversation_id":"fixture","status":"SUCCESS","response":"Observe me"}})
    )
    .unwrap();
    let time = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    writer.set_modified(time).unwrap();
    source.poll().unwrap();

    let append_concierge = |event: Value| {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&concierge_stream)
            .unwrap();
        writeln!(file, "{event}").unwrap();
        source.poll().unwrap();
    };
    append_concierge(json!({
        "type":"system","subtype":"init","claude_code_version":"2.1.332",
        "model":"claude-sonnet-5-5","permissionMode":"bypassPermissions"
    }));
    append_concierge(json!({
        "type":"assistant","parent_tool_use_id":null,
        "message":{"role":"assistant","stop_reason":"end_turn",
            "usage":{"input_tokens":3,"cache_read_input_tokens":10,"cache_creation_input_tokens":2},
            "content":[{"type":"text","text":"Concierge fixture reply"}]}
    }));
    let response = source.snapshot(&concierge).unwrap();
    assert_eq!(response.data["agent"]["record"]["turn"]["state"], "in_turn");
    append_concierge(
        json!({"type":"result","subtype":"success","is_error":false,"result":"Concierge fixture reply"}),
    );

    for (name, expected) in [
        ("lead", "assistant"),
        ("lead", "system"),
        ("concierge", "meta"),
        ("concierge", "assistant"),
        ("concierge", "system"),
    ] {
        let patch = tokio::time::timeout(Duration::from_secs(1), async {
            while let Some(Message::Patch(patch, to)) = subscription.next().await {
                if patch.source.starts_with("record:") && patch.op == "append" {
                    assert_eq!(patch.source, format!("record:{name}"));
                    assert_eq!(to, [format!("agent:{name}")]);
                    return patch;
                }
            }
            panic!("an external stream lost its subscription");
        })
        .await
        .unwrap();
        assert_eq!(patch.value["kind"], expected);
    }
    let snapshot = source.snapshot(&view).unwrap();
    let record = &snapshot.data["agent"]["record"];
    assert_eq!(record["turn"]["state"], "idle");
    assert!(record["turn"]["since"].is_null());
    assert_eq!(record["last_line_at"], "2023-11-14T22:13:20.000Z");
    assert_eq!(snapshot.data["lines"][0]["blocks"][0]["text"], "Observe me");
    assert_eq!(
        source.page(&view, "2", 1).unwrap().data["lines"][0],
        snapshot.data["lines"][0]
    );
    assert_eq!(source.item(&view, "1").unwrap(), snapshot.data["lines"][0]);

    let snapshot = source.snapshot(&concierge).unwrap();
    let record = &snapshot.data["agent"]["record"];
    assert_eq!(snapshot.data["agent"]["model"], "claude-sonnet-5-5");
    assert_eq!(record["file"], CONCIERGE_CLAUDE_STREAM);
    assert_eq!(record["version"], "2.1.332");
    assert_eq!(record["mode"]["ok"], true);
    assert_eq!(record["context_tokens"], 15);
    assert_eq!(record["turn"]["state"], "idle");
    assert_eq!(
        snapshot.data["lines"][1]["blocks"][0]["text"],
        "Concierge fixture reply"
    );
    assert_eq!(
        source.item(&concierge, "2").unwrap(),
        snapshot.data["lines"][1]
    );
    assert_eq!(
        source.page(&concierge, "3", 1).unwrap().data["lines"][0],
        snapshot.data["lines"][1]
    );

    let seat_state = stream.with_file_name("model-state.json");
    fs::write(
        &seat_state,
        br#"{"active":"claude:claude-opus-5-5","primary":"agy:gemini-pro-orchestrator-neon"}"#,
    )
    .unwrap();
    source.poll().unwrap();
    let switched = source.snapshot(&view).unwrap();
    assert_eq!(switched.data["total_lines"], 2);
    assert_eq!(switched.data["agent"]["kind"], "claude");
    assert_eq!(switched.data["agent"]["model"], "claude-opus-5-5");
    assert!(switched.data["agent"]["effort"].is_null());
    let model_state = &switched.data["agent"]["model_state"];
    assert_eq!(model_state["failover"], true);
    assert_eq!(model_state["mode"], "auto");
    assert_eq!(model_state["primary"], "agy:gemini-pro-orchestrator-neon");
    assert_eq!(model_state["switch_pending"], false);
    assert_eq!(switched.data["agent"]["record"]["turn"]["state"], "unknown");

    let early = json!({"type":"assistant","message":{"content":"Unpinned Claude record"}});
    write!(writer, "{early}").unwrap();
    writer
        .set_modified(time + Duration::from_secs(120))
        .unwrap();
    source.poll().unwrap();
    assert_eq!(
        source.snapshot(&view).unwrap().data["agent"]["record"]["last_line_at"],
        "2023-11-14T22:13:20.000Z",
    );
    writeln!(writer).unwrap();
    writeln!(
        writer,
        "{}",
        json!({"type":"system","subtype":"init","claude_code_version":"2.1.332",
            "model":"claude-fixture-observed","permissionMode":"bypassPermissions"})
    )
    .unwrap();
    let reply = json!({"type":"assistant","message":{
        "usage":{"input_tokens":2,"cache_read_input_tokens":500},
        "content":[{"type":"text","text":"Lead failover fixture reply"}]
    }});
    for _ in 0..=128 {
        writeln!(writer, "{reply}").unwrap();
    }
    writeln!(writer, "{}", json!({"type":"result","subtype":"success"})).unwrap();
    source.poll().unwrap();
    let switched = source.snapshot(&view).unwrap();
    let record = &switched.data["agent"]["record"];
    assert_eq!(switched.data["agent"]["model"], "claude-opus-5-5");
    assert_eq!(record["version"], "2.1.332");
    assert_eq!(record["turn"]["state"], "idle");
    assert_eq!(record["mode"]["value"], "bypassPermissions");
    assert_eq!(record["context_tokens"], 502);
    assert_eq!(source.item(&view, "3").unwrap()["kind"], "unknown");
    assert_eq!(
        source.item(&view, "130").unwrap()["blocks"][0]["text"],
        "Lead failover fixture reply",
    );
    assert_eq!(
        source.item(&view, "1").unwrap()["blocks"][0]["text"],
        "Observe me"
    );
    fs::remove_file(&seat_state).unwrap();
    source.poll().unwrap();
    let fallback = source.snapshot(&view).unwrap();
    assert_eq!(fallback.data["agent"]["kind"], "claude");
    assert_eq!(fallback.data["agent"]["model"], "claude-fixture-observed");

    fs::write(
        concierge_stream.with_file_name("model-state.json"),
        br#"{"active":"agy:claude-opus-5-5-high"}"#,
    )
    .unwrap();
    append_concierge(json!({"event":"init","init":{
        "model":"claude-opus-5-5-high","permission_mode":"always-proceed"
    }}));
    append_concierge(json!({"event":"step_update","step_update":{
        "conversation_id":"fixture","step_index":1,"state":"ACTIVE","step_type":"agent_response",
        "text_delta":"Concierge failover fixture reply","usage":{"input_tokens":6,"cache_read_tokens":44}
    }}));
    let switched = source.snapshot(&concierge).unwrap();
    let row = &switched.data["agent"];
    assert_eq!(row["kind"], "agy");
    assert_eq!(row["model"], "claude-opus-5-5-high");
    assert!(row["effort"].is_null());
    assert_eq!(row["record"]["mode"]["value"], "always-proceed");
    assert_eq!(row["record"]["turn"]["state"], "in_turn");
    assert_eq!(row["record"]["context_tokens"], 50);
    assert!(row["record"]["version"].is_null());
    assert_eq!(
        switched.data["lines"][4]["blocks"][0]["text"],
        "Concierge failover fixture reply"
    );

    db.execute(
        "UPDATE sessions SET state='running' WHERE native_id IN ('lead','concierge')",
        [],
    )
    .unwrap();
    source.poll().unwrap();
    let native = source.snapshot(&view).unwrap();
    assert_eq!(native.data["agent"]["kind"], "codex");
    assert_eq!(native.data["agent"]["native"]["native_id"], "lead");
    assert_eq!(native.data["total_lines"], 0);
    let native_concierge = source.snapshot(&concierge).unwrap();
    assert_eq!(
        native_concierge.data["agent"]["native"]["native_id"],
        "concierge"
    );
    assert_eq!(native_concierge.data["agent"]["external"], false);
    assert_eq!(native_concierge.data["total_lines"], 0);
}

// Opt-in local evidence gate. The live journal stays in its private directory.
#[test]
fn real_antigravity_stream_yields_observed_items() {
    let Some(path) = std::env::var_os("CREW_AGY_EVIDENCE") else {
        return;
    };
    let mut tail = Tail::new(
        path.into(),
        LEAD_AGY_STREAM.into(),
        Some(Vendor::Antigravity),
    );
    assert!(tail.poll().is_ok(), "can read the Antigravity evidence");
    assert!(tail.total >= 4, "evidence has too few complete events");
    let mut calls = HashSet::new();
    let mut paired = 0;
    let mut deltas = 0;
    for line in 1..=tail.total {
        let row = tail.item(line).expect("complete record can be read");
        assert_eq!(row["line"].as_u64(), Some(line));
        for block in row["blocks"].as_array().unwrap() {
            match block["type"].as_str() {
                Some("tool_use") => {
                    calls.insert(block["id"].as_str().unwrap().to_owned());
                }
                Some("tool_result") if calls.remove(block["id"].as_str().unwrap()) => paired += 1,
                Some("text") if row["kind"] == "assistant" => {
                    assert!(block["text"].as_str().is_some_and(|text| !text.is_empty()));
                    deltas += 1;
                }
                _ => {}
            }
        }
    }
    assert!(paired > 0, "no matching real tool call and result");
    assert!(deltas > 0, "no real assistant response delta");
    eprintln!(
        "Antigravity evidence: {} lines, {paired} paired tools, {deltas} text deltas",
        tail.total
    );
}

// The opted-in gate reads the live file in place and prints only class counts.
#[test]
fn real_concierge_stream_yields_provider_events() {
    let Some(path) = std::env::var_os("CREW_CONCIERGE_EVIDENCE") else {
        return;
    };
    let mut tail = Tail::new(
        path.into(),
        CONCIERGE_CLAUDE_STREAM.into(),
        Some(Vendor::ClaudeStream),
    );
    assert!(tail.poll().is_ok(), "can read the Claude stream");
    assert!(
        tail.parser.as_ref().is_some_and(|p| p.state.pinned),
        "Claude stream version is pinned"
    );
    let (mut inits, mut results, mut replies, mut paired) = (0, 0, 0, 0);
    let mut calls = HashSet::new();
    for line in 1..=tail.total {
        let row = tail.item(line).expect("complete record can be read");
        if row["kind"] == "meta" && row["subtype"] == "init" {
            inits += 1;
        }
        if row["kind"] == "system" && row["blocks"][0]["json"]["type"] == "result" {
            results += 1;
        }
        for block in row["blocks"].as_array().unwrap() {
            match block["type"].as_str() {
                Some("tool_use") => {
                    calls.insert(block["id"].as_str().unwrap().to_owned());
                }
                Some("tool_result") if calls.remove(block["id"].as_str().unwrap()) => paired += 1,
                Some("text") if row["kind"] == "assistant" => replies += 1,
                _ => {}
            }
        }
    }
    assert!(
        inits > 0 && results > 0 && replies > 0 && paired > 0,
        "missing a required Claude stream event shape"
    );
    eprintln!(
        "Claude stream evidence: {} lines, {inits} inits, {results} results, {replies} text blocks, {paired} paired tools",
        tail.total
    );
}
