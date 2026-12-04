//! Startup observations are independent of the task attempt and receipt ledger.
use crate::{
    Core, Error, Result,
    commands::{meta, post, put_meta},
    hash,
};
use crew_session::{
    CODEX_AUTH_EXIT, CODEX_AUTH_EXPIRED, Client, LAUNCH_CONFIG_EXIT, LaunchSpec, NativeHealth,
    NativePhase,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

pub(crate) const STARTUP_DEADLINE_MS: i64 = 90_000;
const HEARTBEAT_MS: i64 = 10_000;
const UNREACHABLE_MS: i64 = 30_000;
const STALL_MS: i64 = 60_000;

pub(crate) fn spawn_root(state: &Path, request: &str) -> PathBuf {
    let identity = hash(&format!("{}\0{request}", state.display()));
    state.join("native").join(&identity[..20])
}

pub(crate) fn spawn_unit(root: &Path) -> String {
    format!(
        "crew-agent-{}.service",
        root.file_name().unwrap().to_string_lossy()
    )
}

pub(crate) fn check_unit_peer(client: &Client) -> Result<()> {
    let pid = client.peer_pid().map_err(Error::from)?;
    let cgroup = fs::read_to_string(format!("/proc/{pid}/cgroup"))
        .map_err(|_| Error::from("startup_unit_peer"))?;
    let expected = format!("0::/system.slice/{}.service", client.spec.unit);
    if !cgroup.lines().any(|line| line == expected) {
        return Err("startup_unit_peer".into());
    }
    Ok(())
}

pub(crate) fn bind(db: &Connection, request: &str, spec: &LaunchSpec) -> Result<()> {
    let changed = db.execute(
        "UPDATE native_lifecycle SET native_id=? WHERE spawn_request=? AND generation=?
         AND (native_id IS NULL OR native_id=?)",
        params![spec.native_id, request, spec.generation, spec.native_id],
    )?;
    if changed != 1 {
        return Err("native_health_binding".into());
    }
    Ok(())
}

pub(crate) fn record_health(
    db: &Connection,
    request: &str,
    health: &NativeHealth,
    now: i64,
) -> Result<()> {
    let (state, failure) = match health.phase {
        NativePhase::Starting => ("starting", None),
        NativePhase::Idle | NativePhase::Working => ("online", None),
        NativePhase::Refused => ("failed", Some("effective_mode")),
        NativePhase::Stalled => ("unreachable", None),
        NativePhase::Exited => ("exited", Some("native_exit")),
    };
    db.execute(
        "UPDATE native_lifecycle SET native_id=:native, runtime_instance=:instance,
            state=:state,
            failure=CASE WHEN :stall AND runtime_instance IS :instance
                 AND last_seen_ms>=:recent AND stall_since_ms<=:stall_due
                 AND stall_observations>=2 THEN 'startup_protocol_stall' ELSE :failure END,
            stall_since_ms=CASE WHEN :stall THEN
                 CASE WHEN runtime_instance IS :instance AND last_seen_ms>=:recent
                      THEN COALESCE(stall_since_ms,:now) ELSE :now END END,
            stall_observations=CASE WHEN :stall THEN
                 CASE WHEN runtime_instance IS :instance AND last_seen_ms>=:recent
                      THEN stall_observations+1 ELSE 1 END ELSE 0 END,
            last_seen_ms=:now,
            started_at_ms=COALESCE(started_at_ms, CASE WHEN :ready THEN :now END),
            last_progress_ms=CASE WHEN runtime_instance IS NOT :instance OR last_progress_seq IS NULL
                OR last_progress_seq < :progress THEN :now ELSE last_progress_ms END,
            last_progress_seq=CASE WHEN runtime_instance IS NOT :instance OR last_progress_seq IS NULL
                THEN :progress ELSE max(last_progress_seq,:progress) END
         WHERE spawn_request=:request AND generation=:generation
           AND (native_id IS NULL OR native_id=:native)
           AND failure IS NOT 'codex_auth_expired'
           AND (runtime_instance IS NOT :instance OR state<>:state OR (:stall AND stall_since_ms IS NULL)
                OR last_seen_ms IS NULL OR last_seen_ms<=:heartbeat)",
        rusqlite::named_params! {
            ":native": health.native_id, ":instance": health.runtime_instance, ":state": state,
            ":failure": failure, ":now": now, ":ready": health.provider_ready,
            ":progress": health.progress_seq, ":request": request, ":generation": health.generation,
            ":heartbeat": now.saturating_sub(HEARTBEAT_MS),
            ":stall": health.phase == NativePhase::Stalled, ":recent": now.saturating_sub(UNREACHABLE_MS),
            ":stall_due": now.saturating_sub(STALL_MS),
        },
    )?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LaunchExit {
    spawn_request: String,
    generation: String,
    unit: String,
    runtime_instance: String,
    status: i32,
    at_ms: i64,
}

impl Core {
    pub(crate) fn startup_binding(&self, spec: &LaunchSpec) -> Result<Option<String>> {
        let db = self.receipt.database();
        let agents = meta(db, "snapshot:agents.json", json!({}))?;
        let active = &agents[&spec.recipient];
        let Some(request) = active["spawn_request"].as_str().filter(|_| {
            active["start_deadline_ms"].is_i64()
                && (matches!(active["status"].as_str(), Some("admitted" | "running"))
                    || (active["status"] == "done" && active["native_id"] == spec.native_id))
        }) else {
            return Ok(None);
        };
        let row = meta(db, &format!("spawn:{request}"), Value::Null)?;
        let root = spawn_root(&self.state, request);
        let record = if spec.provider == "codex" {
            "codex-home/sessions"
        } else {
            "claude-home/projects"
        };
        // The API runtime's private cwd and its admitted project directory have separate roles.
        let cwd_matches = match (row["claude_api"] == true, spec.claude_api()) {
            (true, true) => {
                spec.cwd == root.join("cwd")
                    && spec
                        .environment
                        .get("CREW_NATIVE_CONFIG")
                        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                        .is_some_and(|config| {
                            config["workspace"].is_string() && config["workspace"] == row["cwd"]
                        })
            }
            (false, false) => row["cwd"].as_str() == spec.cwd.to_str(),
            _ => false,
        };
        if row["spawn_request"] != request
            || row["name"] != spec.recipient
            || row["kind"] != spec.provider
            || row["model"] != spec.model
            || row["generation"] != spec.generation
            || !cwd_matches
            || spawn_unit(&root).strip_suffix(".service") != Some(spec.unit.as_str())
            || spec.endpoint != root.join("control/input.sock")
            || spec.record_root != root.join(record)
        {
            return Err("native_health_binding".into());
        }
        Ok(Some(request.to_owned()))
    }

    pub(crate) fn observe_native_startup(&self, native: &str, reply: &Value) -> Result<()> {
        let client = &self.clients[native];
        let db = self.receipt.database();
        let request: Option<String> = db
            .query_row(
                "SELECT spawn_request FROM native_lifecycle WHERE native_id=? AND generation=?",
                params![native, client.spec.generation],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(request) = request
            && let Some(health) =
                NativeHealth::from_reply(reply, &client.spec, &client.hello["runtime_instance"])
                    .map_err(Error::from)?
        {
            record_health(db, &request, &health, self.clock.now_ms())?;
        }
        Ok(())
    }

    pub(crate) fn observe_launch_exit(
        &mut self,
        root: &Path,
        request: &str,
        generation: &str,
        unit: &str,
        name: &str,
        provider: &str,
    ) -> Result<Option<&'static str>> {
        let key = format!("native-start-refused:{unit}");
        let terminal_reason = |status| match status {
            LAUNCH_CONFIG_EXIT => Some("launch_spec"),
            CODEX_AUTH_EXIT if provider == "codex" => Some(CODEX_AUTH_EXPIRED),
            _ => None,
        };
        let saved = meta(self.receipt.database(), &key, Value::Null)?;
        if let Some(status) = saved["status"].as_i64().and_then(|n| i32::try_from(n).ok())
            && let Some(reason) = terminal_reason(status)
        {
            return Ok(Some(reason));
        }
        let Ok(file) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(root.join("control/startup-exit.json"))
        else {
            return Ok(None);
        };
        if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
            return Ok(None);
        }
        let mut bytes = Vec::new();
        if file.take(4097).read_to_end(&mut bytes).is_err() || bytes.len() > 4096 {
            return Ok(None);
        }
        let Ok(exit) = serde_json::from_slice::<LaunchExit>(&bytes) else {
            return Ok(None);
        };
        if exit.spawn_request == request
            && exit.generation == generation
            && exit.unit == unit
            && exit.runtime_instance.len() == 32
            && exit
                .runtime_instance
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
            && exit.status != 0
            && (0..=self.clock.now_ms()).contains(&exit.at_ms)
        {
            if let Some(reason) = terminal_reason(exit.status) {
                if reason == CODEX_AUTH_EXPIRED {
                    let native: Option<String> = self.receipt.database().query_row(
                        "SELECT native_id FROM native_lifecycle WHERE spawn_request=? AND generation=?",
                        params![request, generation],
                        |row| row.get(0),
                    )?;
                    if let Some(native) = native {
                        // A supervised holder exit arms suspicion without settling any receipt.
                        self.boundary(
                            &native,
                            &format!("death:{}", exit.runtime_instance),
                            "death",
                        )?;
                    }
                }
                let observed_at = crate::stamp(exit.at_ms)?;
                let tx = self
                    .receipt
                    .database_mut()
                    .transaction_with_behavior(TransactionBehavior::Immediate)?;
                put_meta(
                    &tx,
                    &key,
                    &json!({"spawn_request":request,"generation":generation,
                    "runtime_instance":exit.runtime_instance,"status":exit.status,"at_ms":exit.at_ms}),
                )?;
                tx.execute(
                    "UPDATE native_lifecycle SET state='failed',failure=?,
                       runtime_instance=?,last_seen_ms=? WHERE spawn_request=? AND generation=?",
                    params![
                        reason,
                        exit.runtime_instance,
                        exit.at_ms,
                        request,
                        generation
                    ],
                )?;
                if reason == CODEX_AUTH_EXPIRED {
                    let mut agents = meta(&tx, "snapshot:agents.json", json!({}))?;
                    if agents[name]["spawn_request"] == request
                        && agents[name]["generation"] == generation
                    {
                        agents[name]["status"] = json!("failed");
                        agents[name]["outcome"] = json!(reason);
                        put_meta(&tx, "snapshot:agents.json", &agents)?;
                    }
                    let body = format!(
                        "Codex worker {name} stopped because its login expired (codex_auth_expired). Sign in again before closing and respawning the worker."
                    );
                    let launch = meta(&tx, &format!("spawn:{request}"), Value::Null)?;
                    let parent = launch["parent"].as_str().unwrap_or("lead");
                    for recipient in [parent, "concierge"] {
                        let id = format!(
                            "codex-auth-expired:{}",
                            hash(&format!("{request}\0{generation}\0{recipient}"))
                        );
                        post(
                            &tx,
                            &id,
                            recipient,
                            "crew-core",
                            &body,
                            &observed_at,
                            crew_store::mail::Kind::Blocked,
                        )?;
                    }
                    crew_store::mail::alarm_once(
                        &tx,
                        &format!("alarm:{key}"),
                        reason,
                        &json!({"name":name,"request_id":request,"generation":generation,"reason":reason}),
                        &observed_at,
                    )?;
                }
                tx.commit()?;
                return Ok(Some(reason));
            }
            self.receipt.database().execute(
                "UPDATE native_lifecycle SET state='failed',failure='holder_exit',
                    runtime_instance=?,last_seen_ms=?,last_progress_seq=NULL,last_progress_ms=NULL,
                    stall_since_ms=NULL,stall_observations=0
                 WHERE spawn_request=? AND generation=? AND started_at_ms IS NULL
                   AND (last_seen_ms IS NULL OR last_seen_ms<?)",
                params![
                    exit.runtime_instance,
                    exit.at_ms,
                    request,
                    generation,
                    exit.at_ms
                ],
            )?;
        }
        Ok(None)
    }

    pub(crate) fn mark_unreachable_startups(&self, now: i64) -> Result<()> {
        self.receipt.database().execute(
            "UPDATE native_lifecycle SET state='unreachable'
             WHERE state IN ('online','starting') AND last_seen_ms<=?",
            [now.saturating_sub(UNREACHABLE_MS)],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::put_meta;
    use crew_store::{clock::Clock, mail::Binding};
    use rusqlite::TransactionBehavior;

    #[test]
    fn native_startup_lifecycle() {
        const NOW: i64 = 1_700_000_000_000;
        let state = std::env::temp_dir().join(format!("crew-startup-{}", std::process::id()));
        fs::create_dir(&state).unwrap();
        let clock = Clock::manual(NOW);
        let mut core = Core::open(&state, clock.clone()).unwrap();
        let sample = json!({"source":"Claude Code /usage","observed_at":NOW / 1000,"buckets":{
            "session":{"used":10,"resets_at":NOW / 1000 + 3600,"period_seconds":18000},
            "weekly":{"used":20,"resets_at":NOW / 1000 + 453600,"period_seconds":604800},
            "fable":{"used":23,"resets_at":NOW / 1000 + 151200,"period_seconds":604800}
        }});
        put_meta(
            core.receipt.database(),
            crate::claude_admission::SAMPLE,
            &sample,
        )
        .unwrap();
        let names = [
            "healthy-codex",
            "healthy-claude",
            "healthy-claude-api",
            "early-exit",
            "stale-ack",
            "reopen",
        ];
        let workspace = state.join("workspace");
        fs::create_dir(&workspace).unwrap();
        put_meta(
            core.receipt.database(),
            "model-policy:healthy-claude-api",
            &json!({"mode":"pin","model":"claude-api:claude-opus-5-5","revision":1}),
        )
        .unwrap();
        for name in names {
            let api = name == "healthy-claude-api";
            let claude = name == "healthy-claude" || api;
            let provider = if claude { "claude" } else { "codex" };
            let model = if claude {
                "claude-opus-5-5"
            } else {
                "gpt-6.2-sol"
            };
            crew_store::commands::admit(
                &state,
                name,
                &json!({"op":"spawn","name":name,"kind":provider,"model":model,"cwd":workspace,"claude_api":api,
                    "parent":"lead","brief":"synthetic.md","claude_sample_sha256":hash(&sample.to_string())}),
            )
            .unwrap();
        }
        core.tick().unwrap();
        let mut specs = Vec::new();
        for name in names {
            let api = name == "healthy-claude-api";
            let claude = name == "healthy-claude" || api;
            let root = spawn_root(&state, name);
            let cwd = if api {
                root.join("cwd")
            } else {
                workspace.clone()
            };
            let environment = if api {
                json!({"CREW_NATIVE_CONFIG":json!({"claude_api":true,"included":false,"workspace":workspace}).to_string()})
            } else {
                json!({})
            };
            let spec: LaunchSpec = serde_json::from_value(json!({
                "recipient":name, "native_id":format!("native-{name}"), "generation":"g1",
                "provider":if claude {"claude"} else {"codex"},
                "model":if claude {"claude-opus-5-5"} else {"gpt-6.2-sol"},
                "mode":if api {"default"} else if claude {"bypassPermissions"} else {"never/danger-full-access"},
                "unit":format!("crew-agent-{}",root.file_name().unwrap().to_string_lossy()),
                "cwd":cwd,"endpoint":root.join("control/input.sock"),
                "record_root":root.join(if claude {"claude-home/projects"} else {"codex-home/sessions"}),
                "executable":"/usr/bin/python3","argv":[],"environment":environment
            }))
            .unwrap();
            let endpoint = spec.endpoint.to_string_lossy();
            let task = format!("task:spawn:{}", hash(name));
            let mid = format!("task-mail:{name}");
            core.receipt
                .register(name, &spec.native_id, &endpoint)
                .unwrap();
            core.admit(&mid, name, "lead", "synthetic assignment", Some(&task))
                .unwrap();
            let binding = Binding {
                provider: spec.provider.clone(),
                provider_id: format!("call-{name}"),
                owner: "lead".into(),
                recipient: name.into(),
                native_id: spec.native_id.clone(),
                endpoint: endpoint.into_owned(),
                turn_id: format!("turn-{name}"),
            };
            core.receipt.pull(&mid, &binding).unwrap();
            specs.push((name, spec));
        }
        let original_fences = fences(core.receipt.database());
        assert_eq!(original_fences.len(), names.len());

        for (name, spec) in specs {
            let claude = spec.provider == "claude";
            assert_eq!(core.startup_binding(&spec).unwrap().as_deref(), Some(name));
            if spec.claude_api() {
                let mut wrong_cwd = spec.clone();
                wrong_cwd.cwd = workspace.clone();
                assert_eq!(
                    core.startup_binding(&wrong_cwd).err().unwrap().reason,
                    "native_health_binding"
                );
                let mut wrong_workspace = spec.clone();
                wrong_workspace.environment.insert(
                    "CREW_NATIVE_CONFIG".into(),
                    json!({"claude_api":true,"included":false,"workspace":state}).to_string(),
                );
                assert_eq!(
                    core.startup_binding(&wrong_workspace).err().unwrap().reason,
                    "native_health_binding"
                );
            }
            let instance = json!("runtime-instance");
            let observation = |generation, phase, ready, alive| {
                json!({
                "outcome":if alive {"alive"} else {"exited"}, "runtime_instance":instance,
                "native_id":spec.native_id,"input_ready":alive,"effective_verified":ready, "startup":{
                        "native_id":spec.native_id,"generation":generation,"runtime_instance":instance,
                        "phase":phase,"provider_ready":ready,"runtime_alive":alive,"progress_seq":0
                    }
                })
            };
            let tx = core
                .receipt
                .database_mut()
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            bind(&tx, name, &spec).unwrap();
            if claude {
                let pending = observation("g1", "starting", false, true);
                let health = NativeHealth::from_reply(&pending, &spec, &instance)
                    .unwrap()
                    .unwrap();
                record_health(&tx, name, &health, NOW + 1).unwrap();
                assert_eq!(started(&tx, name), None);
            }
            let health = match name {
                "early-exit" => observation("g1", "exited", false, false),
                "stale-ack" => observation("g0", "idle", true, true),
                _ => observation("g1", "idle", true, true),
            };
            let observed = NativeHealth::from_reply(&health, &spec, &instance);
            if name == "stale-ack" {
                assert_eq!(observed.err(), Some("native_health_binding"));
                let mut stale = observation("g1", "idle", true, true);
                stale["startup"]["runtime_instance"] = json!("previous-runtime");
                assert_eq!(
                    NativeHealth::from_reply(&stale, &spec, &instance).err(),
                    Some("native_health_binding")
                );
                assert_eq!(started(&tx, name), None);
            } else {
                record_health(&tx, name, &observed.unwrap().unwrap(), NOW + 2).unwrap();
                if name != "early-exit" {
                    assert_eq!(started(&tx, name), Some(NOW + 2));
                }
            }
            tx.commit().unwrap();
        }

        clock.advance(NOW + STARTUP_DEADLINE_MS - 1).unwrap();
        core.tick().unwrap();
        assert!(alarms(core.receipt.database()).is_empty());
        assert_eq!(fences(core.receipt.database()), original_fences);
        core.hold(true).unwrap();
        let generation = core.generation().to_owned();
        drop(core);

        clock.advance(NOW + STARTUP_DEADLINE_MS + 1).unwrap();
        let mut core = Core::open(&state, clock.clone()).unwrap();
        assert_ne!(core.generation(), generation);
        assert_eq!(started(core.receipt.database(), "reopen"), Some(NOW + 2));
        assert_eq!(started(core.receipt.database(), "stale-ack"), None);
        assert!(alarms(core.receipt.database()).is_empty());
        core.hold(false).unwrap();
        core.tick().unwrap();
        core.tick().unwrap();
        assert_eq!(alarms(core.receipt.database()), ["early-exit".to_string()]);
        let alarm_mail: i64 = core
            .receipt
            .database()
            .query_row(
                "SELECT count(*) FROM mail WHERE id GLOB 'spawn-not-started:*'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(alarm_mail, 1);
        assert_eq!(fences(core.receipt.database()), original_fences);
        drop(core);
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn codex_auth_refusal_binds_exit_and_mails_each_recipient_once() {
        const NOW: i64 = 1_700_000_000_000;
        let state = std::env::temp_dir().join(format!("crew-auth-expired-{}", std::process::id()));
        fs::create_dir(&state).unwrap();
        let clock = Clock::manual(NOW);
        let mut core = Core::open(&state, clock.clone()).unwrap();
        let root = spawn_root(&state, "auth-probe");
        let unit = spawn_unit(&root);
        let control = root.join("control");
        fs::create_dir_all(&control).unwrap();
        let db = core.receipt.database();
        db.execute(
            "INSERT INTO native_lifecycle(spawn_request,generation,state) VALUES('auth-probe','g1','starting')", [],
        ).unwrap();
        put_meta(
            db,
            "snapshot:agents.json",
            &json!({"worker":{"status":"admitted",
            "spawn_request":"auth-probe","generation":"g1","kind":"codex"}}),
        )
        .unwrap();
        let marker = control.join("startup-exit.json");
        let mut exit = json!({"spawn_request":"auth-probe","generation":"wrong","unit":unit,
            "runtime_instance":"0123456789abcdef0123456789abcdef","status":CODEX_AUTH_EXIT,"at_ms":NOW});
        fs::write(&marker, exit.to_string()).unwrap();
        let observe = |core: &mut Core, provider| {
            core.observe_launch_exit(&root, "auth-probe", "g1", &unit, "worker", provider)
                .unwrap()
        };
        assert_eq!(observe(&mut core, "codex"), None);
        exit["generation"] = json!("g1");
        fs::write(&marker, exit.to_string()).unwrap();
        assert_eq!(observe(&mut core, "codex"), Some(CODEX_AUTH_EXPIRED));
        assert_eq!(
            core.status().unwrap()["native_failures"],
            json!([{"name":"worker","outcome":"codex_auth_expired"}])
        );
        fs::remove_file(marker).unwrap();
        drop(core);
        let mut core = Core::open(&state, clock).unwrap();
        assert_eq!(observe(&mut core, "codex"), Some(CODEX_AUTH_EXPIRED));
        let db = core.receipt.database();
        for name in ["lead", "concierge"] {
            let count: i64 = db.query_row(
                "SELECT count(*) FROM mail WHERE recipient=? AND id LIKE 'codex-auth-expired:%'",
                [name], |row| row.get(0),
            ).unwrap();
            assert_eq!(count, 1);
        }
        let count: i64 = db
            .query_row(
                "SELECT count(*) FROM events WHERE kind='codex_auth_expired'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
        drop(core);
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn startup_protocol_stall_needs_repeated_observations_from_one_runtime() {
        let state = std::env::temp_dir().join(format!("crew-startup-stall-{}", std::process::id()));
        fs::create_dir(&state).unwrap();
        let store = crew_store::Store::open(&state).unwrap();
        let db = &store.connection;
        db.execute("INSERT INTO native_lifecycle(spawn_request,generation,state) VALUES('worker','g1','starting')", []).unwrap();
        let mut health = NativeHealth {
            native_id: "native".into(),
            generation: "g1".into(),
            runtime_instance: "instance-one".into(),
            runtime_alive: true,
            provider_ready: false,
            phase: NativePhase::Stalled,
            progress_seq: 0,
        };
        let failure = || -> Option<String> {
            db.query_row("SELECT failure FROM native_lifecycle", [], |r| r.get(0))
                .unwrap()
        };
        for ms in [1, 10_001, 20_001, 30_001, 40_001] {
            record_health(db, "worker", &health, ms).unwrap();
        }
        health.runtime_instance = "instance-two".into();
        for ms in [60_001, 101_001, 111_001, 121_001, 131_001, 141_001, 151_001] {
            record_health(db, "worker", &health, ms).unwrap();
            assert_eq!(failure(), None);
        }
        record_health(db, "worker", &health, 161_001).unwrap();
        assert_eq!(failure().as_deref(), Some("startup_protocol_stall"));
        drop(store);
        fs::remove_dir_all(state).unwrap();
    }

    fn started(db: &Connection, request: &str) -> Option<i64> {
        db.query_row(
            "SELECT started_at_ms FROM native_lifecycle WHERE spawn_request=?",
            [request],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn alarms(db: &Connection) -> Vec<String> {
        db.prepare("SELECT json_extract(metadata,'$.request_id') FROM events WHERE kind='spawn_not_started'")
            .unwrap().query_map([], |r| r.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap()
    }

    fn fences(db: &Connection) -> Vec<(String, String, String, String)> {
        db.prepare(
            "SELECT id,task_id,provider_id,state FROM attempts WHERE state='attempted' ORDER BY id",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }
}
