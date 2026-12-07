//! Native callbacks are pulled through the holder lease; no vendor opens the store.
use super::{Caller, Core, Error, Result, hash, stamp};
use crew_session::LaunchSpec;
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use std::collections::BTreeSet;

fn usage_counts(
    counters: &Value,
    required: &[&str],
    optional: &[&str],
) -> Option<serde_json::Map<String, Value>> {
    let mut usage = serde_json::Map::new();
    for key in required {
        let count = counters[*key].as_i64().filter(|count| *count >= 0)?;
        usage.insert((*key).into(), count.into());
    }
    for key in optional {
        if let Some(value) = counters.get(*key) {
            let count = value.as_i64().filter(|count| *count >= 0)?;
            usage.insert((*key).into(), count.into());
        }
    }
    Some(usage)
}

fn native_fuel_usage(spec: &LaunchSpec, turn: &str, counters: &Value) -> Option<String> {
    // The holder lease binds native_id + generation to this immutable spec.
    // Keep that identity in measured evidence as well as the native-turn row.
    match spec.provider.as_str() {
        "codex" => {
            let usage = usage_counts(
                counters,
                &["input_tokens", "output_tokens", "total_tokens"],
                &["cached_input_tokens", "reasoning_output_tokens"],
            )?;
            Some(
                json!({"type":"token_usage_record","payload":{
                    "session_id":spec.native_id,"generation":spec.generation,"turn_id":turn,
                    "turn_token_usage":usage
                }})
                .to_string(),
            )
        }
        "claude" if !spec.claude_api() => {
            let usage = usage_counts(
                counters,
                &["input_tokens", "output_tokens"],
                &["cache_read_input_tokens", "cache_creation_input_tokens"],
            )?;
            Some(
                json!({"type":"result","session_id":spec.native_id,"generation":spec.generation,
                "turn_id":turn,"usage":usage})
                .to_string(),
            )
        }
        _ => None,
    }
}

impl Core {
    pub(crate) fn health(&mut self) -> Result<BTreeSet<String>> {
        let mut busy = BTreeSet::new();
        let natives: Vec<_> = self.clients.keys().cloned().collect();
        for id in natives {
            let generation = self.clients[&id].spec.generation.clone();
            let reply = self.session_call(&id, json!({"op":"health"}));
            if let Ok(value) = &reply
                && let Err(error) = self.observe_native_startup(&id, value)
            {
                if error.reason == "storage" {
                    return Err(error);
                }
                self.clients.remove(&id);
                self.alarm("session_recovery", &id, &error.reason)?;
                continue;
            }
            match reply {
                Ok(value) if value["reason"] == crew_session::CODEX_AUTH_EXPIRED => {
                    // The supervised launch exit provides the durable evidence and alarm.
                    self.clients.remove(&id);
                }
                Ok(value) if value["outcome"] == "exited" => {
                    self.native_exit(&id, &generation, &value)?;
                }
                Ok(value)
                    if value["outcome"] == "alive"
                        && value["native_id"] == id
                        && value["input_ready"] != false =>
                {
                    if value["busy"] == true {
                        busy.insert(id);
                    }
                }
                Ok(value) => {
                    let reason = if value["outcome"] == "refused" {
                        "session_readback_refused"
                    } else if value["input_ready"] == false {
                        match value["input_reason"].as_str() {
                            Some("native_reply_binding") => "native_reply_binding",
                            Some("native_write") => "native_write",
                            Some("native_io") => "native_io",
                            Some("native_closed") => "native_closed",
                            Some("native_frame") => "native_frame",
                            Some("session_forked") => "session_forked",
                            _ => "native_pending",
                        }
                    } else {
                        "session_health_unknown"
                    };
                    self.clients.remove(&id);
                    self.alarm(
                        if reason == "session_forked" {
                            "session_forked"
                        } else {
                            "session_recovery"
                        },
                        &id,
                        reason,
                    )?;
                }
                Err(error) if error.reason == "storage" => return Err(error),
                Err(_) => {}
            }
        }
        Ok(busy)
    }

    pub(crate) fn service_native(&mut self, deliver: bool, api_only: bool) -> Result<()> {
        let natives: Vec<String> = self
            .clients
            .iter()
            .filter(|(_, client)| client.spec.provider != "e1-fake")
            .map(|(native, _)| native.clone())
            .collect();
        for native in natives {
            let spec = self.clients[&native].spec.clone();
            let offset: i64 = self.receipt.database().query_row(
                "SELECT event_offset FROM sessions WHERE native_id=?",
                [&native],
                |row| row.get(0),
            )?;
            let observed = self.session_call(&native, json!({"op":"events","after":offset}))?;
            if observed["outcome"] != "events" {
                self.alarm("receipt_alarm", &native, "native_events_unknown")?;
                continue;
            }
            let events = observed["events"]
                .as_array()
                .ok_or_else(|| Error::from("native_events"))?;
            let mut last = offset;
            for event in events {
                let sequence = event["seq"]
                    .as_i64()
                    .filter(|seq| *seq == last + 1)
                    .ok_or_else(|| Error::from("native_event_gap"))?;
                if event["native_id"] != native {
                    self.alarm("receipt_alarm", &native, "native_event_identity")?;
                    return Err("native_event_identity".into());
                }
                let ms = event["at_ms"]
                    .as_i64()
                    .filter(|ms| *ms >= 0 && *ms <= self.clock.now_ms())
                    .ok_or_else(|| Error::from("native_event_time"))?;
                let mut observed_turn = None;
                let mut api_usage = None;
                if event["kind"] == "turn" {
                    let turn = event["turn_id"]
                        .as_str()
                        .filter(|id| !id.is_empty() && id.len() < 128)
                        .ok_or_else(|| Error::from("native_turn_identity"))?;
                    observed_turn = Some(turn);
                    if event["status"] == "completed" {
                        self.receipt.complete(&native, turn, ms)?;
                    } else {
                        // An interrupted/failed turn is a boundary, not a completed turn.
                        let deadline =
                            ms.checked_add(60_000).ok_or_else(|| Error::from("clock"))?;
                        self.receipt.database().execute(
                            "INSERT INTO receipt_boundaries(attempt_id,deadline_ms) SELECT id,? FROM attempts WHERE native_id=? AND state='attempted' ON CONFLICT DO NOTHING",
                            params![deadline,native])?;
                        self.alarm("native_interrupted", &native, turn)?;
                    }
                } else if event["kind"] == "claude_api_usage" && spec.claude_api() {
                    let boundary = event["boundary"]
                        .as_str()
                        .filter(|id| !id.is_empty() && id.len() < 128)
                        .ok_or_else(|| Error::from("native_turn_identity"))?;
                    api_usage = Some((
                        boundary,
                        event["turn_id"].as_str(),
                        event["usage"].to_string(),
                    ));
                } else {
                    let reason = event["reason"].as_str().unwrap_or("native_event_unknown");
                    let kind = if event["kind"] == "dialog" {
                        "session_dialog"
                    } else if event["kind"] == "session_forked" {
                        "session_forked"
                    } else {
                        "receipt_alarm"
                    };
                    self.alarm(kind, &native, reason)?;
                }
                // The fuel row and cursor share a durability boundary. A
                // replay of an earlier completion or suspicion is idempotent.
                let tx = self.receipt.database_mut().transaction()?;
                if let Some(turn) = observed_turn {
                    let id = format!("native-turn:{}", hash(&format!("{native}\0{turn}")));
                    let usage = native_fuel_usage(&spec, turn, &event["usage"]);
                    tx.execute(
                        "INSERT INTO fuel_invocations(id,at_ms,recipient,provider,cause,observed,session_id,turn_id,usage)
                         VALUES(?,?,?,?,'native',1,?,?,?) ON CONFLICT(id) DO UPDATE SET usage=excluded.usage
                         WHERE fuel_invocations.usage IS NULL AND excluded.usage IS NOT NULL",
                        params![id,ms,spec.recipient,if spec.claude_api() {"claude-api"} else {&spec.provider},native,turn,usage],
                    )?;
                }
                if let Some((boundary, turn, usage)) = api_usage {
                    let id = format!("native-turn:{}", hash(&format!("{native}\0{boundary}")));
                    tx.execute(
                        "INSERT INTO fuel_invocations(id,at_ms,recipient,provider,cause,observed,session_id,turn_id,usage)
                         VALUES(?,?,?,'claude-api','native',1,?,?,?)
                         ON CONFLICT(id) DO UPDATE SET usage=excluded.usage",
                        params![id,ms,spec.recipient,native,turn,usage],
                    )?;
                }
                tx.execute(
                    "UPDATE sessions SET event_offset=? WHERE native_id=?",
                    params![sequence, native],
                )?;
                tx.commit()?;
                last = sequence;
            }
            if !deliver || api_only && !spec.claude_api() {
                continue;
            }
            if let Err(error) = self.service_pending_calls(&native, &spec) {
                if matches!(
                    error.reason.as_str(),
                    "storage" | "clock" | "clock_regressed"
                ) {
                    return Err(error);
                }
                self.alarm("receipt_alarm", &native, &error.reason)?;
            }
        }
        Ok(())
    }

    fn service_pending_calls(&mut self, native: &str, spec: &LaunchSpec) -> Result<()> {
        let calls = self.session_call(native, json!({"op":"pending_calls"}))?;
        let calls = calls["calls"]
            .as_array()
            .filter(|_| calls["outcome"] == "calls")
            .ok_or("native_calls_unknown")?;
        let cutover_bootstrap = self.lead_bootstrap_mail.clone();
        for _ in calls.iter().take(64) {
            let gate = self.refresh_gate(native)?;
            let only = gate.pull_only();
            let admission = only.map(|mail| gate.admission_mail(mail));
            let mail: Option<String> = self.receipt.database().query_row(
                "SELECT m.id FROM mail m LEFT JOIN task_policy t ON t.id=m.task_id
                 WHERE m.recipient=? AND m.delivery IN ('admitted','passive') AND m.read_at IS NULL
                 AND NOT EXISTS(SELECT 1 FROM meta WHERE key='mail-output:'||m.id)
                 AND (m.task_id IS NULL OR t.mail_eligible)
                 AND (m.delivery='passive' OR ?=0 OR EXISTS(SELECT 1 FROM meta p WHERE p.key LIKE 'claude-wake:%' AND json_extract(p.value,'$.stage')='claimed' AND json_extract(p.value,'$.mail_id')=coalesce(?,m.id) AND json_extract(p.value,'$.native_id')=? AND json_extract(p.value,'$.model')=?))
                 AND (?=0 OR EXISTS(SELECT 1 FROM wakes w WHERE w.id='wake:'||m.id AND w.native_id=?))
                 AND (? IS NULL OR m.id=?) AND (? IS NULL OR (m.recipient='lead' AND m.id=?))
                 ORDER BY m.delivery,m.rowid LIMIT 1",
                params![spec.recipient,spec.claude_subscription_governed(),admission,native,spec.model,gate.old,native,only,only,cutover_bootstrap,cutover_bootstrap], |row| row.get(0)).optional()?;
            if let Some(id) = mail {
                let caller = Caller {
                    recipient: spec.recipient.clone(),
                    native_id: native.to_owned(),
                    endpoint: spec.endpoint.to_string_lossy().into_owned(),
                };
                self.pull(&caller, &id)?;
            } else {
                let call = self.session_call(native, json!({"op":"prepare_pull"}))?;
                let (provider_id, _) = super::validate_call(&call, spec)?;
                let response =
                    self.session_call(native, json!({"op":"empty","provider_id":provider_id}))?;
                if response["outcome"] != "effect_recorded" {
                    return Err("provider_result_unknown".into());
                }
            }
        }
        Ok(())
    }

    pub(crate) fn native_task(
        &mut self,
        spec: &LaunchSpec,
        id: &str,
        row: &mut Value,
        owner: &str,
    ) -> Result<()> {
        let sequence = row["dispatch_sequence"]
            .as_u64()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| Error::from("task_sequence"))?;
        let mid = format!("task-mail-{}", hash(&format!("{id}\0{sequence}")));
        let body = row["next_action"]
            .as_str()
            .ok_or_else(|| Error::from("task_body"))?
            .to_owned();
        let at = stamp(self.clock.now_ms())?;
        let sender = row["sender"].as_str().unwrap_or(owner);
        let message = json!({"id":mid,"from":sender,"to":spec.recipient,"text":body,
            "admitted_at":at,"task_id":id});
        row["status"] = "active".into();
        row["dispatch_sequence"] = sequence.into();
        let tx = self
            .receipt
            .database_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("INSERT INTO mail(id,recipient,row,body_hash,delivery,task_id) VALUES(?,?,?,?,'admitted',?)",
            params![mid,spec.recipient,message.to_string(),hash(&body),id])?;
        tx.execute(
            "UPDATE tasks SET row=? WHERE id=?",
            params![row.to_string(), id],
        )?;
        tx.commit()?;
        // Work leaves only when a native inbox call commits its exact attempt.
        Ok(())
    }

    pub fn interrupt(&mut self, native: &str) -> Result<Value> {
        self.check_clock()?;
        self.session_call(native, json!({"op":"interrupt"}))
    }

    pub fn end(&mut self, native: &str) -> Result<Value> {
        self.check_clock()?;
        self.session_call(native, json!({"op":"end"}))
    }

    /// Attach only an already resolved native identity; the holder has sent no work yet.
    pub fn attach_resolved(&mut self, spec: LaunchSpec) -> Result<Value> {
        if self.native_retired(&spec.native_id)? {
            return Err("native_retired".into());
        }
        if spec.native_id == "pending" || spec.provider == "e1-fake" {
            return Err("native_identity_pending".into());
        }
        let saved: bool = self.receipt.database().query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE native_id=?)",
            [&spec.native_id],
            |r| r.get(0),
        )?;
        if saved {
            self.resume(spec)
        } else if ["lead", "concierge"].contains(&spec.recipient.as_str()) {
            self.attach(spec)
        } else {
            self.register_session(spec, "helper")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crew_store::clock::Clock;
    use std::{
        fs::{self, DirBuilder},
        io::{BufRead, BufReader, Write},
        os::unix::{fs::DirBuilderExt, net::UnixListener},
        thread,
        time::{SystemTime, UNIX_EPOCH},
    };

    #[test]
    fn stale_native_pull_preserves_timer_and_other_native_wake() {
        const NOW: i64 = 1_760_000_000_000;
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let state = std::env::temp_dir().join(format!("crew-stale-pull-{nonce}"));
        DirBuilder::new().mode(0o700).create(&state).unwrap();
        let adapter = state.join("fixture.py");
        fs::write(&adapter, "synthetic").unwrap();
        let mut core = Core::open_unticked(&state, Clock::manual(NOW), None, false, false).unwrap();
        let mut holders = Vec::new();
        for (native, recipient, stale) in [("a", "stale", true), ("b", "healthy", false)] {
            let records = state.join(native);
            DirBuilder::new().mode(0o700).create(&records).unwrap();
            let config = json!({"native_id":native,"generation":"g1","provider":"codex",
                "model":"gpt-6.2-sol","mode":"never/danger-full-access","cwd":state,"record_root":records});
            let spec: LaunchSpec = serde_json::from_value(json!({
                "recipient":recipient,"native_id":native,"generation":"g1","provider":"codex",
                "model":config["model"],"mode":config["mode"],"cwd":state,
                "endpoint":state.join(format!("{native}.sock")),"record_root":records,
                "executable":"/bin/false","argv":[adapter],"unit":format!("fixture-{native}"),
                "environment":{"CREW_NATIVE_CONFIG":config.to_string(),
                    "CREW_NATIVE_ADAPTER_SHA256":hash("synthetic")}
            }))
            .unwrap();
            let listener = UnixListener::bind(&spec.endpoint).unwrap();
            let fixture = spec.clone();
            holders.push(thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                let mut wakes = 0;
                while stream.read_line(&mut line).unwrap() != 0 {
                    let request: Value = serde_json::from_str(&line).unwrap();
                    line.clear();
                    let body = match request["body"]["op"].as_str().unwrap() {
                        "lease" => json!({"outcome":"leased","native_id":native,"generation":"g1",
                            "provider":fixture.provider,"model":fixture.model,"mode":fixture.mode,
                            "spec_sha256":fixture.fingerprint(),"input_cloexec":true}),
                        "health" => json!({"outcome":"alive","native_id":native,"busy":stale}),
                        "events" => json!({"outcome":"events","events":[]}),
                        "pending_calls" if stale => json!({"outcome":"calls","calls":[
                            {"provider_id":"call-a","turn_id":"completed"}]}),
                        "pending_calls" => json!({"outcome":"calls","calls":[]}),
                        "prepare_pull" if stale => json!({
                        "outcome":"native_call","native_id":native,"provider":"codex",
                        "provider_id":"call-a","turn_id":"completed","effective":{
                            "native_id":native,"provider":"codex","model":fixture.model,
                            "mode":fixture.mode,"cwd":fixture.cwd
                        }}),
                        "wake" if !stale => {
                            wakes += 1;
                            json!({"outcome":"effect_recorded"})
                        }
                        op => panic!("unexpected operation {native} {op}"),
                    };
                    writeln!(
                        stream.get_mut(),
                        "{}",
                        json!({
                            "request_id":request["request_id"],"body":body
                        })
                    )
                    .unwrap();
                }
                wakes
            }));
            core.attach_resolved(spec).unwrap();
        }
        core.receipt.complete("a", "completed", NOW).unwrap();
        core.admit("stale-mail", "stale", "lead", "queued", None)
            .unwrap();
        core.receipt
            .wake(
                "wake:stale-mail",
                "stale",
                "a",
                state.join("a.sock").to_str().unwrap(),
            )
            .unwrap();
        super::super::commands::save_timer(core.receipt.database(), "timer-fixture", &json!({
            "id":"timer-fixture","owner":"healthy","status":"monitoring","due_at":stamp(NOW).unwrap(),
            "next_action":"due"
        }), true).unwrap();

        let first = core.tick();
        if first.is_ok() {
            core.tick().unwrap();
        }
        let db = core.receipt.database();
        let alarms: Vec<String> = db
            .prepare("SELECT metadata FROM events WHERE kind='receipt_alarm'")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let attempts: i64 = db
            .query_row(
                "SELECT count(*) FROM attempts WHERE mail_id='stale-mail'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        drop(core);
        let wakes: Vec<_> = holders
            .into_iter()
            .map(|holder| holder.join().unwrap())
            .collect();
        fs::remove_dir_all(state).unwrap();

        let first = first.unwrap();
        assert_eq!(first["timers"], 1);
        assert_eq!(first["wakes"], 1);
        assert_eq!(wakes, [0, 1]);
        assert_eq!(attempts, 0);
        assert_eq!(alarms.len(), 1);
        assert_eq!(
            serde_json::from_str::<Value>(&alarms[0]).unwrap(),
            json!({"id":"a","reason":"turn_already_complete"})
        );
    }

    #[test]
    fn native_fuel_binds_generation_and_turn_without_optional_counter_invention() {
        let mut spec: LaunchSpec = serde_json::from_value(json!({
            "recipient":"worker","native_id":"native","generation":"g7","provider":"codex",
            "model":"gpt-6.2-sol","mode":"never/danger-full-access","cwd":"/tmp/work",
            "endpoint":"/tmp/socket","record_root":"/tmp/records","executable":"/bin/false",
            "argv":[],"environment":{},"unit":"fixture"
        }))
        .unwrap();
        let counters = json!({"input_tokens":10,"output_tokens":5,"total_tokens":15,
                             "cached_input_tokens":4,"ignored":"prompt"});
        let actual: Value =
            serde_json::from_str(&native_fuel_usage(&spec, "turn", &counters).unwrap()).unwrap();
        assert_eq!(
            actual,
            json!({"type":"token_usage_record","payload":{
                "session_id":"native","generation":"g7","turn_id":"turn",
                "turn_token_usage":{"input_tokens":10,"output_tokens":5,"total_tokens":15,"cached_input_tokens":4}
            }})
        );
        spec.provider = "claude".into();
        let counters = json!({"input_tokens":10,"output_tokens":5,"cache_read_input_tokens":40,
                             "cache_creation_input_tokens":2,"ignored":"result"});
        let actual: Value =
            serde_json::from_str(&native_fuel_usage(&spec, "turn", &counters).unwrap()).unwrap();
        assert_eq!(
            actual,
            json!({"type":"result","session_id":"native","generation":"g7","turn_id":"turn",
                "usage":{"input_tokens":10,"output_tokens":5,"cache_read_input_tokens":40,"cache_creation_input_tokens":2}
            })
        );
        assert!(native_fuel_usage(&spec, "turn", &Value::Null).is_none());
    }

    #[test]
    fn codex_fuel_projects_only_bounded_integer_counters() {
        let mut usage = json!({
            "input_tokens": 65, "cached_input_tokens": 18,
            "output_tokens": 12, "reasoning_output_tokens": 4, "total_tokens": 77,
        });
        let expected = json!({
            "input_tokens":65,"cached_input_tokens":18,"output_tokens":12,
            "reasoning_output_tokens":4,"total_tokens":77
        });
        usage["extra"] = json!("Never persisted");
        let actual = usage_counts(
            &usage,
            &["input_tokens", "output_tokens", "total_tokens"],
            &["cached_input_tokens", "reasoning_output_tokens"],
        )
        .unwrap();
        assert_eq!(Value::Object(actual), expected);
        assert!(usage_counts(&Value::Null, &["input_tokens"], &[]).is_none());
        for invalid in [
            json!(-1),
            json!(u64::MAX),
            json!(true),
            json!(1.5),
            Value::Null,
        ] {
            usage["total_tokens"] = invalid;
            assert!(usage_counts(&usage, &["total_tokens"], &[]).is_none());
        }
    }
}
