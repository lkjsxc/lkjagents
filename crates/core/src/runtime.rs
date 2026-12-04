//! Native callbacks are pulled through the holder lease; no vendor opens the store.
use super::{Caller, Core, Error, Result, hash, stamp};
use crew_session::LaunchSpec;
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use std::collections::BTreeSet;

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
                    tx.execute(
                        "INSERT INTO fuel_invocations(id,at_ms,recipient,provider,cause,observed,session_id,turn_id)
                         VALUES(?,?,?,?,'native',1,?,?) ON CONFLICT(id) DO NOTHING",
                        params![id,ms,spec.recipient,if spec.claude_api() {"claude-api"} else {&spec.provider},native,turn],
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
            let calls = self.session_call(&native, json!({"op":"pending_calls"}))?;
            if calls["outcome"] != "calls" {
                self.alarm("receipt_alarm", &native, "native_calls_unknown")?;
                continue;
            }
            let count = calls["calls"].as_array().map_or(0, Vec::len).min(64);
            let (refreshing, bootstrap) = self.refresh_gate(&native)?;
            let cutover_bootstrap = self.lead_bootstrap_mail.clone();
            for _ in 0..count {
                let mail: Option<String> = self.receipt.database().query_row(
                    "SELECT m.id FROM mail m LEFT JOIN task_policy t ON t.id=m.task_id
                     WHERE m.recipient=? AND m.delivery IN ('admitted','passive') AND m.read_at IS NULL
                     AND NOT EXISTS(SELECT 1 FROM meta WHERE key='mail-output:'||m.id)
                     AND (m.task_id IS NULL OR t.mail_eligible)
                     AND (m.delivery='passive' OR ?=0 OR EXISTS(SELECT 1 FROM meta p WHERE p.key LIKE 'claude-wake:%' AND json_extract(p.value,'$.stage')='claimed' AND json_extract(p.value,'$.mail_id')=m.id AND json_extract(p.value,'$.native_id')=? AND json_extract(p.value,'$.model')=?))
                     AND (?=0 OR EXISTS(SELECT 1 FROM wakes w WHERE w.id='wake:'||m.id AND w.native_id=?))
                     AND (? IS NULL OR m.id=?) AND (? IS NULL OR (m.recipient='lead' AND m.id=?))
                     ORDER BY m.delivery,m.rowid LIMIT 1",
                    params![spec.recipient,spec.claude_subscription_governed(),native,spec.model,refreshing,native,bootstrap,bootstrap,cutover_bootstrap,cutover_bootstrap], |row| row.get(0)).optional()?;
                if let Some(id) = mail {
                    let caller = Caller {
                        recipient: spec.recipient.clone(),
                        native_id: native.clone(),
                        endpoint: spec.endpoint.to_string_lossy().into_owned(),
                    };
                    self.pull(&caller, &id)?;
                } else {
                    let call = self.session_call(&native, json!({"op":"prepare_pull"}))?;
                    let (provider_id, _) = super::validate_call(&call, &spec)?;
                    self.session_call(&native, json!({"op":"empty","provider_id":provider_id}))?;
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
