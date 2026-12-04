use super::*;
use crate::{native_lifecycle, worker_fuel};
use crew_session::{Client, LaunchSpec, native_mode};
use crew_store::{Store, clock::Clock, commands};
use rusqlite::params;
use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Write},
    os::unix::{fs::PermissionsExt, net::UnixListener},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
    thread,
};

struct State(PathBuf);

impl Drop for State {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn git(path: &Path, args: &[&str]) -> String {
    git_output(path, args).unwrap()
}

fn write_line(path: &Path, row: Value) {
    writeln!(
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap(),
        "{row}"
    )
    .unwrap();
}

fn claude(path: &Path, id: &str, at: i64, cache: u64) {
    let row = json!({
        "type":"assistant","sessionId":"claude-native","isSidechain":false,"requestId":id,
        "timestamp":stamp(at).unwrap(),
        "message":{"id":id,"stop_reason":"tool_use","usage":{
            "input_tokens":3,"cache_creation_input_tokens":7,"cache_read_input_tokens":cache,"output_tokens":11},
        }
    });
    write_line(path, row.clone());
    write_line(path, row);
}

fn worker(core: &mut Core, provider: &str, started: i64, checkout: &Path) -> (LaunchSpec, PathBuf) {
    let name = format!("{provider}-fixture");
    let lifetime = format!("spawn-{provider}");
    let root = core.state.join(provider);
    let records = root.join("records");
    fs::create_dir_all(&records).unwrap();
    fs::set_permissions(&records, fs::Permissions::from_mode(0o700)).unwrap();
    let adapter = root.join("adapter.py");
    fs::write(&adapter, "synthetic").unwrap();
    let unit = native_lifecycle::spawn_unit(&native_lifecycle::spawn_root(&core.state, &lifetime));
    let native = format!("{provider}-native");
    let model = if provider == "claude" {
        "claude-mythos-5-2"
    } else {
        "gpt-6.2-sol"
    };
    let mode = native_mode(provider, model).unwrap();
    let config = json!({"provider":provider,"model":model,"mode":mode,"generation":"g1",
        "cwd":checkout,"record_root":records,"native_id":native});
    let mut env = BTreeMap::new();
    env.insert("CREW_NATIVE_CONFIG".into(), config.to_string());
    env.insert("CREW_NATIVE_ADAPTER_SHA256".into(), hash("synthetic"));
    let spec = LaunchSpec {
        recipient: name.clone(),
        native_id: native.clone(),
        generation: "g1".into(),
        provider: provider.into(),
        model: model.into(),
        mode: mode.into(),
        cwd: checkout.into(),
        record_root: records.clone(),
        endpoint: root.join("input.sock"),
        executable: "/usr/bin/true".into(),
        argv: vec![adapter.to_string_lossy().into()],
        environment: env,
        unit: unit.strip_suffix(".service").unwrap().into(),
    };
    let db = core.receipt.database();
    db.execute(
        "INSERT INTO sessions(native_id,recipient,spec,state,record_root,generation) VALUES(?,?,?,'running',?,'g1')",
        params![native,name,serde_json::to_string(&spec).unwrap(),records.to_str()],
    ).unwrap();
    db.execute(
        "INSERT INTO principals(name,kind,state) VALUES(?,'helper','running')",
        [&name],
    )
    .unwrap();
    put_meta(
        db,
        &format!("unit:{unit}"),
        &json!({"name":unit,"recipient":name,"system":false}),
    )
    .unwrap();

    let mut agents = meta(db, "snapshot:agents.json", json!({})).unwrap();
    agents[&name] = json!({"status":"running","kind":provider,"model":"stale",
        "native_id":native,"started":stamp(started).unwrap(),"spawn_request":lifetime,
        "checkout":checkout,"checkout_lifetime":{"field":"spawn_request","id":lifetime},
        "report_dir":"assigned"});
    put_meta(db, "snapshot:agents.json", &agents).unwrap();
    let log = if provider == "claude" {
        records.join(format!("{native}.jsonl"))
    } else {
        records.join(format!("rollout-2026-11-30T12-00-00-{native}.jsonl"))
    };
    (spec, log)
}

#[test]
fn budget_resets_on_progress_and_closed_claude_gets_one_wip_and_one_mail() {
    let now = Clock::System.now_ms().div_euclid(1000) * 1000 + 1000;
    let state = State(std::env::temp_dir().join(format!("crew-fuel-{}-{now}", std::process::id())));
    fs::create_dir(&state.0).unwrap();
    let clock = Clock::manual(now);
    let mut core = Core::open(&state.0, clock.clone()).unwrap();
    let checkout = state.0.join("checkout");
    fs::create_dir(&checkout).unwrap();
    git(&checkout, &["init", "-b", "worker-branch"]);
    git(
        &checkout,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@localhost",
            "commit",
            "--allow-empty",
            "-m",
            "checkpoint",
        ],
    );
    let base = git(&checkout, &["rev-parse", "HEAD"]);
    let commit_at = git(&checkout, &["show", "-s", "--format=%ct", "HEAD"])
        .trim()
        .parse::<i64>()
        .unwrap()
        * 1000;
    let started = now - 40 * 60_000;
    let (spec, log) = worker(&mut core, "claude", started, &checkout);
    let (_, codex_log) = worker(&mut core, "codex", started, &checkout);

    write_line(
        &log,
        json!({"type":"user","sessionId":"claude-native","isSidechain":false,
        "uuid":"prompt","timestamp":stamp(started).unwrap(),"message":{"role":"user","content":"fixture"}}),
    );
    claude(&log, "first", started + 1, 13_000_000);
    claude(&log, "second", started + 2, 13_000_000);

    write_line(
        &codex_log,
        json!({"type":"session_meta","timestamp":stamp(started).unwrap(),
        "payload":{"id":"codex-native"}}),
    );
    write_line(
        &codex_log,
        json!({"type":"event_msg","timestamp":stamp(now).unwrap(),
        "payload":{"type":"token_count","info":{
            "total_token_usage":{"cached_input_tokens":50_000_000,"input_tokens":50_001_100,"output_tokens":23},
            "last_token_usage":{"total_tokens":240_000}}}}),
    );
    core.scan_worker_fuel(now, |_| panic!("progress and Codex should stay open"))
        .unwrap();
    let report = worker_fuel::report(&state.0, now).unwrap();
    assert_eq!(report["workers"][0]["cache_read"], 26_000_000);
    assert_eq!(report["workers"][0]["context"], 13_000_010);
    assert_eq!(report["workers"][0]["turns"], 1);
    assert_eq!(report["workers"][0]["uncached_input"], 20);
    assert_eq!(report["workers"][0]["output"], 22);
    assert_eq!(report["workers"][0]["commits"], 1);
    assert_eq!(report["workers"][1]["model"], "gpt-6.2-sol");
    assert_eq!(report["workers"][1]["cache_read"], 50_000_000);
    assert_eq!(report["workers"][1]["context"], 240_000);
    assert_eq!(report["workers"][1]["uncached_input"], 1100);

    // The registered report belongs to this lifetime and is newer than this charge.
    claude(&log, "before-report", commit_at + 1, 26_000_000);
    fs::create_dir_all(state.0.join("reports/assigned")).unwrap();
    let note = state.0.join("reports/assigned/progress.md");
    fs::write(&note, "fixture progress").unwrap();
    let report_at = now + 1_000;
    fs::File::open(&note)
        .unwrap()
        .set_times(
            fs::FileTimes::new()
                .set_modified(UNIX_EPOCH + std::time::Duration::from_millis(report_at as u64)),
        )
        .unwrap();
    let mut ms = now + SAMPLE_MS;
    clock.advance(ms).unwrap();
    core.scan_worker_fuel(ms, |_| {
        panic!("report progress should keep the worker open")
    })
    .unwrap();
    assert!(!pending(core.receipt.database(), "spawn-claude").unwrap());

    fs::remove_file(&note).unwrap();
    ms += SAMPLE_MS;
    clock.advance(ms).unwrap();
    core.scan_worker_fuel(ms, |_| panic!("observed progress survives report removal"))
        .unwrap();
    assert!(!pending(core.receipt.database(), "spawn-claude").unwrap());

    claude(&log, "before-done", report_at + 1, 26_000_000);
    ms += SAMPLE_MS;
    clock.advance(ms).unwrap();
    commands::admit(
        &state.0,
        "fixture-done",
        &json!({"op":"done","from":"claude-fixture","summary":"progress"}),
    )
    .unwrap();
    core.process_commands(ms).unwrap();
    assert_eq!(
        commands::read(&state.0, "fixture-done").unwrap()["outcome"],
        "done"
    );
    core.scan_worker_fuel(ms, |_| panic!("accepted done should keep the worker open"))
        .unwrap();
    assert!(!pending(core.receipt.database(), "spawn-claude").unwrap());

    let listener = UnixListener::bind(&spec.endpoint).unwrap();
    let busy = Arc::new(AtomicBool::new(true));
    let interrupts = Arc::new(AtomicUsize::new(0));
    let server = {
        let (busy, interrupts, spec) = (busy.clone(), interrupts.clone(), spec.clone());
        thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            while stream.read_line(&mut line).unwrap() != 0 {
                let request: Value = serde_json::from_str(&line).unwrap();
                line.clear();
                let body = match request["body"]["op"].as_str().unwrap() {
                    "lease" => {
                        json!({"outcome":"leased","native_id":spec.native_id,"generation":spec.generation,
                        "provider":spec.provider,"model":spec.model,"mode":spec.mode,
                        "spec_sha256":spec.fingerprint(),"input_cloexec":true})
                    }
                    "health" => {
                        json!({"outcome":"alive","native_id":spec.native_id,"busy":busy.load(SeqCst)})
                    }
                    "interrupt" => {
                        interrupts.fetch_add(1, SeqCst);
                        json!({"outcome":"interrupt_requested"})
                    }
                    "end" => json!({"outcome":"native_end_requested"}),
                    op => panic!("unexpected operation {op}"),
                };
                writeln!(
                    stream.get_mut(),
                    "{}",
                    json!({"request_id":request["request_id"],"body":body})
                )
                .unwrap();
            }
        })
    };
    let client = Client::connect(spec.clone(), core.generation()).unwrap();
    core.clients.insert(spec.native_id.clone(), client);
    fs::write(checkout.join("work.txt"), "preserved work").unwrap();
    claude(&log, "future", ms + 1, 25_000_000);
    ms += SAMPLE_MS;
    clock.advance(ms).unwrap();
    core.scan_worker_fuel(ms, |_| panic!("25M is still within budget"))
        .unwrap();
    assert!(!pending(core.receipt.database(), "spawn-claude").unwrap());

    claude(&log, "crosses", ms + 1, 1);
    ms += SAMPLE_MS;
    clock.advance(ms).unwrap();
    core.scan_worker_fuel(ms, |_| panic!("wait for the turn boundary"))
        .unwrap();
    assert!(pending(core.receipt.database(), "spawn-claude").unwrap());
    assert_eq!(interrupts.load(SeqCst), 1);

    ms += SAMPLE_MS;
    clock.advance(ms).unwrap();
    core.scan_worker_fuel(ms, |_| panic!("wait for the turn boundary"))
        .unwrap();
    assert_eq!(interrupts.load(SeqCst), 1);
    busy.store(false, SeqCst);

    ms += SAMPLE_MS;
    clock.advance(ms).unwrap();
    let stops = AtomicUsize::new(0);
    core.scan_worker_fuel(ms, |unit| {
        assert_eq!(unit.name, format!("{}.service", spec.unit));
        assert_eq!(git(&checkout, &["rev-parse", "HEAD"]), base);
        stops.fetch_add(1, SeqCst);
        Ok(())
    })
    .unwrap();
    server.join().unwrap();
    assert_eq!(stops.load(SeqCst), 1);
    assert_eq!(
        git(&checkout, &["log", "-1", "--format=%s"]).trim(),
        WIP_SUBJECT
    );
    assert_eq!(git(&checkout, &["log", "-1", "--format=%P"]), base);
    assert_eq!(git(&checkout, &["show", "HEAD:work.txt"]), "preserved work");
    assert_eq!(
        git(&checkout, &["branch", "--show-current"]).trim(),
        "worker-branch"
    );
    let sha = git(&checkout, &["rev-parse", "HEAD"]);
    assert_eq!(
        save_wip(&checkout, "spawn-claude").unwrap().as_deref(),
        Some(sha.trim())
    );

    ms += SAMPLE_MS;
    clock.advance(ms).unwrap();
    core.scan_worker_fuel(ms, |_| panic!("closed Claude and Codex cannot trip"))
        .unwrap();
    let reader = Store::read(&state.0).unwrap();
    let db = reader.connection;
    let (recipient, delivery, body): (String, String, String) = db
        .query_row(
            "SELECT recipient,delivery,json_extract(row,'$.text') FROM mail WHERE id=?",
            [key("spawn-claude")],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(recipient, "lead");
    assert_eq!(delivery, "passive");
    assert_eq!(
        body,
        format!(
            "claude-fixture: fuel breaker, cache-read > 25M since progress, WIP {}",
            sha.trim()
        )
    );
    let count: i64 = db
        .query_row(
            "SELECT count(*) FROM mail WHERE id GLOB 'fuel-breaker:*'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
    let report = worker_fuel::report(&state.0, ms).unwrap();
    assert_eq!(report["workers"].as_array().unwrap().len(), 1);
    assert_eq!(report["workers"][0]["name"], "codex-fixture");
}
