//! Lead refresh and parked worker handoff are drained, durable native lifetime transitions.
use super::{Core, Error, Result, hash, stamp};
use crate::{
    commands::{meta, post, put_meta, text},
    launch::Config,
    units::Unit,
};
use crew_session::LaunchSpec;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};

mod park_notes;

fn key(native: &str) -> String {
    format!("native-policy:refresh:{}", hash(native))
}

fn refresh_work_unsettled(
    c: &Connection,
    native: &str,
    parked_worker: bool,
) -> rusqlite::Result<bool> {
    // A verified park fences old input. The original attempt and receipt stay
    // with that native, while only unread, unattempted bodies can wake a successor.
    if parked_worker {
        return Ok(false);
    }
    // A pull can consume mail while answering a different wake. Use the durable
    // mail disposition for ordinary work and the delivery receipt for notices.
    c.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM attempts
             WHERE native_id=?1 AND state IN ('attempted','accepted','uncertain')
         ) OR EXISTS(
             SELECT 1 FROM wakes w
             LEFT JOIN mail m ON m.id=substr(w.id,6) AND w.id GLOB 'wake:*'
             WHERE w.native_id=?1 AND CASE
                 WHEN m.delivery <> 'admitted' THEN 0
                 WHEN m.id IS NULL
                   OR EXISTS(SELECT 1 FROM timer_occurrences t WHERE t.mail_id=m.id)
                   OR (json_extract(m.row,'$.from')='crew-core' AND
                       (m.id GLOB 'capacity:*' OR m.id GLOB 'codex-pace:*'
                        OR m.id GLOB 'claude-pace:*'))
                 THEN w.delivered_at IS NULL
                 ELSE 1
             END
         )",
        [native],
        |r| r.get(0),
    )
}

fn parked_mail(c: &Connection, recipient: &str, native: &str) -> rusqlite::Result<Option<String>> {
    c.query_row(
        "SELECT m.id FROM mail m LEFT JOIN task_policy t ON m.task_id=t.id
         JOIN principals p ON p.name=m.recipient
         LEFT JOIN wakes w ON w.id='wake:'||m.id
         WHERE m.recipient=?1 AND p.kind='helper' AND p.state IN ('running','done')
           AND m.delivery='admitted' AND m.read_at IS NULL
           AND (m.task_id IS NULL OR t.mail_eligible)
           AND (w.id IS NULL OR (w.recipient=m.recipient AND EXISTS(
               SELECT 1 FROM sessions s WHERE s.native_id=w.native_id
               AND s.endpoint=w.endpoint AND s.recipient=w.recipient
               AND (s.native_id=?2 OR s.state='closed'))))
           AND NOT EXISTS(SELECT 1 FROM meta WHERE key='mail-output:'||m.id)
         ORDER BY m.rowid LIMIT 1",
        params![recipient, native],
        |r| r.get(0),
    )
    .optional()
}

const PARK_GRACE_MS: i64 = 120_000;

fn refresh_pause(c: &Connection) -> rusqlite::Result<Option<String>> {
    c.query_row(
        "SELECT CASE
           WHEN EXISTS(SELECT 1 FROM meta WHERE key='hold' AND value='1') THEN 'hold'
           WHEN EXISTS(SELECT 1 FROM meta WHERE key='snapshot:capacity.json' AND json_extract(value,'$.paused')=1) THEN 'capacity_rest'
           WHEN EXISTS(SELECT 1 FROM meta WHERE key='automation-config' AND json_extract(value,'$.workspace_open')=0) THEN 'workspace_closed'
         END",
        [], |row| row.get(0),
    )
}

fn park_followup(c: &mut Connection, row: &Value, ms: i64, reason: &str) -> Result<()> {
    let native = text(row, "native_id")?;
    let recipient = text(row, "recipient")?;
    let Some(park_ms) = row["park_at_ms"]
        .as_i64()
        .filter(|at| (0..=ms).contains(at))
    else {
        return Ok(());
    };
    let identity = hash(&json!([native, row["park_instance"], row["park_boundary"]]).to_string());
    let wait_key = format!("park-intent:{identity}");
    let wait = meta(c, &wait_key, Value::Null)?;
    // A park without actionable mail is intentional, just like waiting on a job.
    // Start the grace interval when work actually becomes eligible.
    if matches!(reason, "active_job" | "no_eligible_mail") {
        if wait["reason"] != reason {
            put_meta(c, &wait_key, &json!({"reason":reason,"since_ms":ms}))?;
        }
        return Ok(());
    }
    if matches!(
        wait["reason"].as_str(),
        Some("active_job" | "no_eligible_mail")
    ) {
        put_meta(c, &wait_key, &json!({"ready_ms":ms}))?;
        return Ok(());
    }
    let since = wait["ready_ms"].as_i64().unwrap_or(park_ms);
    let id = format!("park-overdue:{identity}:{}", hash(reason));
    if ms - since < PARK_GRACE_MS || !meta(c, &id, Value::Null)?.is_null() {
        return Ok(());
    }
    let at = stamp(ms)?;
    let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // The journal owns past notices. Rebuild a missing suppression marker
    // from the event without sending the same reason twice.
    let previous: Option<i64> = tx
        .query_row(
            "SELECT seq FROM events WHERE kind='park_overdue' AND at>=?
             AND json_extract(metadata,'$.native_id')=?
             AND json_extract(metadata,'$.boundary')=?
             AND json_extract(metadata,'$.reason')=? LIMIT 1",
            params![stamp(park_ms)?, native, text(row, "park_boundary")?, reason],
            |record| record.get(0),
        )
        .optional()?;
    if let Some(seq) = previous {
        put_meta(&tx, &id, &json!(seq))?;
        tx.commit()?;
        return Ok(());
    }
    let message = format!(
        "Worker {recipient} is still parked without a successor. Core is waiting on {reason}."
    );
    post(
        &tx,
        &id,
        "lead",
        "crew-core",
        &message,
        &at,
        crew_store::mail::Kind::Blocked,
    )?;
    crew_store::mail::alarm_once(
        &tx,
        &id,
        "park_overdue",
        &json!({"recipient":recipient,"native_id":native,"boundary":row["park_boundary"],
            "runtime_instance":row["park_instance"],"reason":reason}),
        &at,
    )?;
    tx.commit()?;
    Ok(())
}

// A park preserves the work assignment, not the retired generation's model.
// Resolve the same-kind policy just as spawn does. Route changes that require
// a different runtime workspace (Claude API) still require close and spawn.
fn worker_successor(c: &Connection, prior: &Value, ms: i64) -> Result<Value> {
    let recipient = text(prior, "name")?;
    let kind = text(prior, "kind")?;
    let policy = meta(c, &crew_store::model_policy::key(recipient), Value::Null)?;
    let mut launch = prior.clone();
    if let Some((backend, model)) = crate::commands::native_policy_model(&policy, kind)? {
        if (backend == "claude-api") != (prior["claude_api"] == true) {
            return Err("park_model_route_changed".into());
        }
        launch["model"] = json!(model);
        if kind == "codex" && policy["effort"].is_string() {
            launch["effort"] = policy["effort"].clone();
        }
    }
    launch["policy_revision"] = policy["revision"].clone();
    if kind == "claude"
        && launch["claude_api"] != true
        && crate::claude_admission::park_model_blocked(c, text(&launch, "model")?, ms)?
    {
        return Err("park_claude_admission_held".into());
    }
    Ok(launch)
}

// Publish the successor, the generation fence, and bootstrap in one Store transaction.
fn publish_successor(
    tx: &Connection,
    row: &mut Value,
    launch: &Value,
    body: &str,
    ms: i64,
) -> Result<()> {
    crew_store::freeze::require_open(tx)?;
    let native = text(row, "native_id")?.to_owned();
    let recipient = row["recipient"].as_str().unwrap_or("lead").to_owned();
    let worker = recipient != "lead";
    let request = text(row, "spawn_request")?.to_owned();
    let bootstrap = text(row, "bootstrap_id")?.to_owned();
    let at = stamp(ms)?;
    let current = meta(tx, &key(&native), Value::Null)?;
    if current["state"] != "stopping" || current["spawn_request"] != request {
        *row = current;
        return Ok(());
    }
    let mut agents = meta(tx, "snapshot:agents.json", json!({}))?;
    if worker
        && (agents[&recipient]["spawn_request"] != row["prior_spawn"]
            || !matches!(
                agents[&recipient]["status"].as_str(),
                Some("running" | "done")
            ))
    {
        row["state"] = json!("complete");
        row["outcome"] = json!("park_cancelled");
        put_meta(tx, &key(&native), row)?;
        return Ok(());
    }
    if !agents[&recipient].is_null() {
        put_meta(
            tx,
            &format!(
                "agent-history:{}:{}",
                recipient,
                hash(&agents[&recipient].to_string())
            ),
            &agents[&recipient],
        )?;
    }
    agents[&recipient] = launch.clone();
    put_meta(tx, "snapshot:agents.json", &agents)?;
    put_meta(tx, &format!("spawn:{request}"), launch)?;
    if worker {
        // The unit has been released and its boundary recorded. Closing this
        // exact generation lets Store rebind unpulled wake notifications and
        // archive their old acknowledgements. Body attempts remain untouched.
        let closed = tx.execute(
            "UPDATE sessions SET state='closed' WHERE native_id=? AND recipient=? AND generation=? AND state IN ('ended','closed')",
            params![native, recipient, text(row, "old_generation")?],
        )?;
        if closed != 1 {
            return Err("park_retirement_binding".into());
        }
        tx.execute(
            "UPDATE principals SET state='admitted' WHERE name=? AND kind='helper'",
            [&recipient],
        )?;
        tx.execute(
            "INSERT INTO native_lifecycle(spawn_request,generation,state) VALUES(?,?,'starting')",
            params![request, text(row, "next_generation")?],
        )?;
    }
    let mail =
        json!({"id":bootstrap,"from":"crew-core","to":recipient,"text":body,"admitted_at":at});
    tx.execute("INSERT INTO mail(id,recipient,row,body_hash,delivery) VALUES(?,?,?,?,'admitted') ON CONFLICT DO NOTHING",
                params![bootstrap, recipient, mail.to_string(), hash(body)])?;
    row["state"] = json!("launching");
    row["stopped_ms"] = json!(ms);
    row.as_object_mut().map(|o| o.remove("notes_body"));
    put_meta(tx, &key(&native), row)?;
    Ok(())
}

pub(crate) fn observe(c: &Connection, context: &Value, ms: i64) -> Result<()> {
    let native = text(context, "native_id")?;
    context["input_tokens"]
        .as_u64()
        .ok_or_else(|| Error::from("context_observation"))?;
    context["record_mtime"]
        .as_f64()
        .filter(|n| n.is_finite() && *n >= 0. && *n * 1000. <= ms as f64 + 1000.)
        .ok_or_else(|| Error::from("context_observation"))?;
    let owned: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sessions WHERE native_id=? AND recipient='lead' AND state='running' AND json_extract(spec,'$.provider')='codex')",
        [native], |r| r.get(0))?;
    if !owned {
        return Ok(());
    }
    put_meta(c, "lead-context", context)
}

// A parked worker resumes because of one exact actionable mail. That mail owns
// the wake/admission, while the bootstrap is context for the same admitted work.
// The bootstrap must have a verified receipt before the triggering body is
// released; waiting for turn completion here would prevent the worker from
// reading the very work it was asked to resume in that turn.
pub(crate) struct RefreshGate {
    pub old: bool,
    pub bootstrapping: bool,
    bootstrap: Option<String>,
    trigger: Option<String>,
}

impl RefreshGate {
    pub(crate) fn pull_only(&self) -> Option<&str> {
        self.bootstrap.as_deref().or(self.trigger.as_deref())
    }

    fn wake_only(&self) -> Option<&str> {
        self.trigger.as_deref().or(self.bootstrap.as_deref())
    }

    pub(crate) fn admission_mail<'a>(&'a self, mail: &'a str) -> &'a str {
        if self.bootstrap.as_deref() == Some(mail) {
            self.trigger.as_deref().unwrap_or(mail)
        } else {
            mail
        }
    }

    pub(crate) fn pull_allowed(&self, c: &Connection, native: &str, mail: &str) -> Result<bool> {
        self.allowed(c, native, mail, self.pull_only())
    }

    pub(crate) fn wake_allowed(&self, c: &Connection, native: &str, mail: &str) -> Result<bool> {
        self.allowed(c, native, mail, self.wake_only())
    }

    fn allowed(
        &self,
        c: &Connection,
        native: &str,
        mail: &str,
        only: Option<&str>,
    ) -> Result<bool> {
        if only.is_some_and(|id| id != mail) {
            return Ok(false);
        }
        if !self.old {
            return Ok(true);
        }
        Ok(c.query_row(
            "SELECT EXISTS(SELECT 1 FROM wakes WHERE id='wake:'||? AND native_id=?)",
            params![mail, native],
            |r| r.get(0),
        )?)
    }
}

pub(crate) fn refresh_gate(c: &Connection, native: &str) -> Result<RefreshGate> {
    let old = !meta(c, &key(native), Value::Null)?.is_null();
    let mut gate = RefreshGate {
        old,
        bootstrapping: false,
        bootstrap: None,
        trigger: None,
    };
    let plan: Option<String> = c.query_row(
        "SELECT p.value FROM meta p JOIN sessions s ON s.native_id=? AND s.generation=json_extract(p.value,'$.next_generation')
         AND s.recipient=coalesce(json_extract(p.value,'$.recipient'),'lead')
         WHERE p.key GLOB 'native-policy:refresh:*' AND json_extract(p.value,'$.state') IN ('launching','bootstrapping')",
        [native], |r| r.get(0)).optional()?;
    if let Some(raw) = plan {
        let row: Value = serde_json::from_str(&raw).map_err(|_| Error::from("refresh_state"))?;
        let id = text(&row, "bootstrap_id")?;
        let receipt: Option<String> = c
            .query_row(
                "SELECT state FROM attempts WHERE mail_id=? AND native_id=?",
                params![id, native],
                |r| r.get(0),
            )
            .optional()?;
        gate.bootstrapping = receipt.as_deref() != Some("consumed");
        let worker = row["recipient"].as_str().is_some_and(|v| v != "lead");
        if worker && let Some(trigger) = row["park_mail"].as_str() {
            // The chosen mail may have been cancelled or otherwise fenced
            // during startup. In that case bootstrap on its own as before.
            let eligible: bool = c.query_row(
                "SELECT EXISTS(SELECT 1 FROM mail m LEFT JOIN task_policy t ON m.task_id=t.id
                 WHERE m.id=? AND m.recipient=? AND m.delivery='admitted' AND m.read_at IS NULL
                 AND NOT EXISTS(SELECT 1 FROM meta WHERE key='mail-output:'||m.id)
                 AND (m.task_id IS NULL OR t.mail_eligible))",
                params![trigger, text(&row, "recipient")?],
                |r| r.get(0),
            )?;
            if eligible {
                gate.trigger = Some(trigger.to_owned());
            }
        }
        if gate.bootstrapping && !(worker && receipt.as_deref() == Some("accepted")) {
            gate.bootstrap = Some(id.to_owned());
        }
    }
    Ok(gate)
}

impl Core {
    pub(crate) fn native_retired(&self, native: &str) -> Result<bool> {
        Ok(!meta(
            self.receipt.database(),
            &format!("native-retired:{}", hash(native)),
            Value::Null,
        )?
        .is_null())
    }

    pub(crate) fn refresh_gate(&self, native: &str) -> Result<RefreshGate> {
        refresh_gate(self.receipt.database(), native)
    }

    fn alarm_unreadable_park(
        &mut self,
        recipient: &str,
        native: &str,
        generation: &str,
        ms: i64,
    ) -> Result<()> {
        let reason = "park_evidence_unreadable";
        let id = format!(
            "core-alarm:park_resume_waiting:{}:{}",
            hash(native),
            hash(&json!([generation, reason]).to_string())
        );
        let c = self.receipt.database();
        if !meta(c, &id, Value::Null)?.is_null()
            || !self.clients.contains_key(native)
            || parked_mail(c, recipient, native)?.is_none()
        {
            return Ok(());
        }
        // An absent journal is normal before the first handoff. The leased
        // holder can confirm that it has fenced input, including when the
        // actionable mail's earlier wake has already been acknowledged.
        match self.session_call(native, json!({"op":"prepare_pull"})) {
            Ok(reply)
                if reply["outcome"] == "refused" && reply["reason"] == "native_handoff_ready" => {}
            Err(error) if error.reason == "storage" => return Err(error),
            _ => return Ok(()),
        }
        let at = stamp(ms)?;
        let tx = self
            .receipt
            .database_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        post(
            &tx,
            &id,
            "lead",
            "crew-core",
            &format!(
                "Worker {recipient} is parked with actionable mail. Core is waiting on {reason}."
            ),
            &at,
            crew_store::mail::Kind::Blocked,
        )?;
        crew_store::mail::alarm_once(
            &tx,
            &id,
            "park_resume_waiting",
            &json!({"id":native,"recipient":recipient,"generation":generation,"reason":reason}),
            &at,
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn reconcile_parked_workers(&mut self, ms: i64) -> Result<()> {
        let config = self.parked_config.clone();
        let pause = refresh_pause(self.receipt.database())?;
        let agents = self.agents_snapshot.read(self.receipt.database())?;
        for (recipient, agent) in agents.as_object().ok_or("agents_snapshot")? {
            if ["lead", "concierge"].contains(&recipient.as_str())
                || !matches!(agent["status"].as_str(), Some("running" | "done"))
            {
                continue;
            }
            let (Some(native), Some(request), Some(generation)) = (
                agent["native_id"].as_str(),
                agent["spawn_request"].as_str(),
                agent["generation"].as_str(),
            ) else {
                continue;
            };
            let root = crate::native_lifecycle::spawn_root(&self.state, request);
            let c = self.receipt.database();
            if !meta(c, &key(native), Value::Null)?.is_null() {
                continue;
            }
            let owned: bool = c.query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE native_id=? AND recipient=? AND generation=? AND endpoint=?)",
                params![native, recipient, generation, root.join("control/input.sock").to_str()], |row| row.get(0),
            )?;
            if !owned {
                continue;
            }
            let Some(park) = crew_store::parked::evidence(&root.join("control"), native) else {
                self.alarm_unreadable_park(recipient, native, generation, ms)?;
                continue;
            };
            let mut row = json!({"native_id":native,"recipient":recipient,"state":"requested",
                "park_boundary":park["boundary"],"park_instance":park["runtime_instance"],
                "park_at_ms":park["at_ms"],"park_marker":park["marker_stamp"],
                "prior_spawn":request,"worker_notes":root.join("handoff-notes.md")});
            let reason = if self.principal(recipient, Some(native)).is_err() {
                "recipient_unaddressable".to_owned()
            } else if let Some(mail) = parked_mail(c, recipient, native)? {
                row["park_mail"] = json!(mail);
                let result = match (&pause, &config) {
                    (Some(reason), _) => Err(Error::from(reason.as_str())),
                    _ if self.lead_bootstrap_mail.is_some() => {
                        Err("lead_bootstrap_input_fenced".into())
                    }
                    (_, None) => Err("refresh_native_config_required".into()),
                    (_, Some(_)) if crate::worker_fuel::breaker::pending(c, request)? => {
                        Err("worker_fuel_breaker".into())
                    }
                    (_, Some(config)) => self.refresh_step(config, &mut row),
                };
                match result {
                    Ok(()) => continue,
                    Err(error)
                        if ["storage", "clock", "clock_regressed"]
                            .contains(&error.reason.as_str()) =>
                    {
                        return Err(error);
                    }
                    Err(error) => {
                        self.alarm("park_resume_waiting", native, &error.reason)?;
                        error.reason
                    }
                }
            } else if crate::jobs::waiting_for_result(c, recipient)? {
                "active_job".to_owned()
            } else {
                "no_eligible_mail".to_owned()
            };
            park_followup(self.receipt.database_mut(), &row, ms, &reason)?;
        }
        Ok(())
    }

    pub(crate) fn maintain_lead_refresh(&mut self, config: Option<&Config>) -> Result<()> {
        if self.is_frozen()? {
            return Ok(());
        }
        let pause = refresh_pause(self.receipt.database())?;
        let plans: Vec<String> = {
            let mut query = self.receipt.database().prepare("SELECT value FROM meta WHERE key GLOB 'native-policy:refresh:*' AND json_extract(value,'$.state')!='complete' ORDER BY key LIMIT 128")?;
            query
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        for raw in plans {
            let mut row: Value =
                serde_json::from_str(&raw).map_err(|_| Error::from("refresh_state"))?;
            let native = text(&row, "native_id")?.to_owned();
            let worker = row["recipient"].as_str().is_some_and(|v| v != "lead");
            let mut guard = pause.as_deref().map(str::to_owned);
            let result = if pause.is_some() {
                Ok(())
            } else {
                config
                    .ok_or_else(|| Error::from("refresh_native_config_required"))
                    .and_then(|config| self.refresh_step(config, &mut row))
            };
            if let Err(error) = result {
                if ["storage", "clock", "clock_regressed"].contains(&error.reason.as_str()) {
                    return Err(error);
                }
                self.alarm(
                    if worker {
                        "park_resume_waiting"
                    } else {
                        "lead_refresh_waiting"
                    },
                    &native,
                    &error.reason,
                )?;
                guard = Some(error.reason);
            }
            if worker && matches!(row["state"].as_str(), Some("stopping" | "launching")) {
                let ms = self.clock.now_ms();
                let c = self.receipt.database_mut();
                if guard.is_none() && row["state"] == "launching" {
                    guard = c
                        .query_row(
                            "SELECT failure FROM native_lifecycle WHERE spawn_request=?",
                            [text(&row, "spawn_request")?],
                            |record| record.get(0),
                        )
                        .optional()?
                        .flatten();
                }
                let (phase_time, pending) = if row["state"] == "stopping" {
                    ("planned_ms", "refresh_unit_stopping")
                } else {
                    ("stopped_ms", "refresh_successor_startup")
                };
                // Report a stalled transition after its own grace period.
                // Explicit refusals still report against the park's work age.
                let stalled = row[phase_time]
                    .as_i64()
                    .is_some_and(|since| ms.saturating_sub(since) >= PARK_GRACE_MS);
                if let Some(reason) = guard.as_deref().or(stalled.then_some(pending)) {
                    park_followup(c, &row, ms, reason)?;
                }
            }
        }
        Ok(())
    }

    fn refresh_step(&mut self, config: &Config, row: &mut Value) -> Result<()> {
        self.refresh_step_with_unit(config, row, Unit::refresh_quiescent, Unit::refresh_stop)
    }

    fn refresh_step_with_unit(
        &mut self,
        config: &Config,
        row: &mut Value,
        quiescent: impl FnOnce(&Unit, u32, u32, &Value, &LaunchSpec) -> Result<Value>,
        stop: impl FnOnce(&Unit, &Value) -> Result<bool>,
    ) -> Result<()> {
        let native = text(row, "native_id")?.to_owned();
        let phase = text(row, "state")?.to_owned();
        let recipient = row["recipient"].as_str().unwrap_or("lead").to_owned();
        let worker = recipient != "lead";
        let ms = self.clock.now_ms();
        if phase == "requested" {
            let saved: String = self.receipt.database().query_row(
                "SELECT spec FROM sessions WHERE native_id=? AND recipient=? AND state='running'",
                params![native,recipient], |r| r.get(0)).optional()?.ok_or_else(|| Error::from("refresh_native_not_running"))?;
            let spec: LaunchSpec =
                serde_json::from_str(&saved).map_err(|_| Error::from("refresh_spec"))?;
            if if worker {
                crew_session::native_mode(&spec.provider, &spec.model) != Some(spec.mode.as_str())
            } else {
                spec.provider != "codex" || spec.mode != "never/danger-full-access"
            } {
                return Err("refresh_provider".into());
            }
            let old_config: Value = serde_json::from_str(
                spec.environment
                    .get("CREW_NATIVE_CONFIG")
                    .ok_or_else(|| Error::from("refresh_runtime_pin"))?,
            )
            .map_err(|_| Error::from("refresh_runtime_pin"))?;
            let runtime_pin = if spec.provider == "claude" {
                &config.claude_sha256
            } else {
                &config.codex_sha256
            };
            if old_config["runtime_sha256"] != *runtime_pin {
                return Err("refresh_runtime_pin".into());
            }
            for name in ["common.md", "lead.md"] {
                if !config.adapter_root.join("charters").join(name).is_file() {
                    return Err("refresh_charter_missing".into());
                }
            }
            let notes = if worker {
                std::path::PathBuf::from(text(row, "worker_notes")?)
            } else {
                config.lead_notes.clone()
            };
            if !notes.is_file() || std::fs::canonicalize(&notes).ok().as_ref() != Some(&notes) {
                return Err("refresh_notes_missing".into());
            }
            let health = self.session_call(&native, json!({"op":"health"}))?;
            if health["outcome"] != "alive"
                || health["native_id"] != native
                || health["busy"] != false
                || health["input_ready"] != true
                || health["effective_verified"] != true
            {
                return Err("refresh_native_not_idle".into());
            }
            let client = &self.clients[&native];
            if health["runtime_instance"]
                .as_str()
                .is_none_or(str::is_empty)
                || health["runtime_instance"] != client.hello["runtime_instance"]
            {
                return Err("refresh_runtime_binding".into());
            }
            let calls = self.session_call(&native, json!({"op":"pending_calls"}))?;
            if calls["outcome"] != "calls"
                || calls["calls"].as_array().is_none_or(|v| !v.is_empty())
            {
                return Err("refresh_native_calls_pending".into());
            }
            let cursor: i64 = self.receipt.database().query_row(
                "SELECT event_offset FROM sessions WHERE native_id=?",
                [&native],
                |r| r.get(0),
            )?;
            let events = self.session_call(&native, json!({"op":"events","after":cursor}))?;
            if events["outcome"] != "events"
                || events["events"].as_array().is_none_or(|v| !v.is_empty())
            {
                return Err("refresh_native_events_pending".into());
            }
            // The completed turn and handoff keep their original instance.
            // A replacement holder proves current idleness on the same native lease.
            if worker
                && (parked_mail(self.receipt.database(), &recipient, &native)?.as_deref()
                    != row["park_mail"].as_str()
                    || crew_store::parked::evidence(
                        spec.endpoint.parent().ok_or("park_endpoint")?,
                        &native,
                    )
                    .is_none_or(|v| {
                        v["boundary"] != row["park_boundary"]
                            || v["runtime_instance"] != row["park_instance"]
                            || v["at_ms"] != row["park_at_ms"]
                            || v["marker_stamp"] != row["park_marker"]
                    }))
            {
                return Err("park_evidence_changed".into());
            }
            if refresh_work_unsettled(self.receipt.database(), &native, worker)? {
                return Err("refresh_work_unsettled".into());
            }
            let unit_name = format!("{}.service", spec.unit);
            let unit: Unit = serde_json::from_value(meta(
                self.receipt.database(),
                &format!("unit:{unit_name}"),
                Value::Null,
            )?)
            .map_err(|_| Error::from("refresh_unit_config"))?;
            if unit.name != unit_name || unit.recipient != recipient {
                return Err("refresh_unit_binding".into());
            }
            let holder = self
                .clients
                .get(&native)
                .ok_or_else(|| Error::from("session_unattached"))?
                .peer_pid()
                .map_err(Error::from)?;
            let native_pid = health["native_pid"]
                .as_u64()
                .and_then(|p| u32::try_from(p).ok())
                .ok_or_else(|| Error::from("refresh_native_pid"))?;
            let kernel = quiescent(&unit, holder, native_pid, &health["mcp_worker"], &spec)?;
            let identity = hash(&json!([native, spec.generation]).to_string());
            let request = format!(
                "{}-refresh:{identity}",
                if worker { "park" } else { "lead" }
            );
            let agents = meta(self.receipt.database(), "snapshot:agents.json", json!({}))?;
            let effort = agents[&recipient]["effort"].as_str().unwrap_or("high");
            if worker {
                let prior = meta(
                    self.receipt.database(),
                    &format!("spawn:{}", text(row, "prior_spawn")?),
                    Value::Null,
                )?;
                if prior["name"] != recipient
                    || prior["generation"] != spec.generation
                    || prior["model"] != spec.model
                    || prior["kind"] != spec.provider
                {
                    return Err("park_spawn_binding".into());
                }
                // Refuse incompatible/blocked policy before retiring the old unit.
                worker_successor(self.receipt.database(), &prior, ms)?;
                let report = prior["report_dir"].as_str().unwrap_or(&recipient);
                let handoff = park_notes::read(&notes, &self.state, report, &identity)?;
                row["notes_body"] = json!(handoff.body);
                if let Some((path, bytes)) = handoff.archive {
                    row["notes_archive"] = json!({"path":path,"bytes":bytes});
                }
                row["prior_launch"] = prior;
            }
            row["state"] = json!("stopping");
            row["old_generation"] = json!(spec.generation);
            row["old_spec_sha256"] = json!(spec.fingerprint());
            row["unit"] = json!({"name":unit.name,"recipient":unit.recipient,"system":unit.system});
            row["kernel"] = kernel;
            row["retire_instance"] = health["runtime_instance"].clone();
            row["spawn_request"] = json!(request);
            row["next_generation"] = json!(format!("g-{}", &identity[..24]));
            row["bootstrap_id"] = json!(format!("{request}:bootstrap"));
            row["model"] = json!(spec.model);
            row["mode"] = json!(spec.mode);
            row["provider"] = json!(spec.provider);
            row["cwd"] = json!(spec.cwd);
            row["effort"] = json!(effort);
            row["planned_ms"] = json!(ms);
            row["charter_root"] = json!(config.adapter_root.join("charters"));
            row["lead_notes"] = json!(config.lead_notes);
            let tx = self
                .receipt
                .database_mut()
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            crew_store::freeze::require_open(&tx)?;
            if row["notes_archive"].is_object() {
                crate::commands::event(
                    &tx,
                    &stamp(ms)?,
                    "park_notes_archived",
                    &json!({"recipient":recipient,"native_id":native,"generation":spec.generation,
                        "path":row["notes_archive"]["path"],"bytes":row["notes_archive"]["bytes"]}),
                )?;
            }
            put_meta(
                &tx,
                &format!("unit-stop:{}", unit.name),
                &json!({"reason":if worker {"park_resume"} else {"lead_refresh"},"native_id":native,"request":request}),
            )?;
            put_meta(
                &tx,
                &format!("native-retired:{}", hash(&native)),
                &json!({"request":request,"generation":row["old_generation"]}),
            )?;
            put_meta(&tx, &key(&native), row)?;
            tx.commit()?;
            self.clients.remove(&native);
            return Ok(());
        }
        if phase == "stopping" {
            let unit: Unit = serde_json::from_value(row["unit"].clone())
                .map_err(|_| Error::from("refresh_unit_config"))?;
            if !stop(&unit, &row["kernel"])? {
                return Ok(());
            }
            let already_closed: bool = self.receipt.database().query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE native_id=? AND state='closed')",
                [&native],
                |record| record.get(0),
            )?;
            if !already_closed {
                self.boundary(
                    &native,
                    &format!("refresh-end:{}", text(row, "spawn_request")?),
                    "end",
                )?;
            }
            let request = text(row, "spawn_request")?.to_owned();
            let at = stamp(ms)?;
            let (body, launch) = if worker {
                // Core serializes command processing and successor publication.
                // Re-read here: policy may have changed while the old unit stopped.
                let mut launch =
                    worker_successor(self.receipt.database(), &row["prior_launch"], ms)?;
                row["model"] = launch["model"].clone();
                row["effort"] = launch["effort"].clone();
                launch["generation"] = row["next_generation"].clone();
                launch["status"] = json!("admitted");
                launch["started"] = json!(at);
                launch["spawn_request"] = json!(request);
                launch["refresh_from"] = json!(native);
                launch["start_deadline_ms"] =
                    json!(ms + crate::native_lifecycle::STARTUP_DEADLINE_MS);
                let body = format!(
                    "Resume your existing assignment, not a new task. Read your original brief at {}. Then pull your addressed mail with the native MCP inbox tool and act on the pending job/mail result. Preserve the existing worktree and report through crew.\n\nHandoff notes from the retired generation:\n{}",
                    text(&launch, "brief")?,
                    text(row, "notes_body")?
                );
                (body, launch)
            } else {
                let body = format!(
                    "You are lead, the main orchestrator of this crew. Read {}/common.md and {}/lead.md and {}, then run crew board, pull your addressed mail with the native MCP inbox tool, and act. Use crew spawn for delegation and keep this main conversation. Core completed a refresh of the previous conversation. The lead notes, mailboxes, timers and board hold the state.",
                    text(row, "charter_root")?,
                    text(row, "charter_root")?,
                    text(row, "lead_notes")?,
                );
                let launch = json!({"name":"lead","parent":"concierge","kind":"codex","model":row["model"],
                "cwd":row["cwd"],"effort":row["effort"],"generation":row["next_generation"],
                "status":"admitted","started":at,"spawn_request":request,"refresh_from":native});
                (body, launch)
            };
            let tx = self
                .receipt
                .database_mut()
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            publish_successor(&tx, row, &launch, &body, ms)?;
            tx.commit()?;
            return Ok(());
        }
        if !["launching", "bootstrapping"].contains(&phase.as_str()) {
            return Err("refresh_state".into());
        }
        let agents = meta(self.receipt.database(), "snapshot:agents.json", json!({}))?;
        let current = &agents[&recipient];
        if current["spawn_request"] != row["spawn_request"] {
            return Err("refresh_spawn_binding".into());
        }
        let Some(next) = current["native_id"].as_str() else {
            return Ok(());
        };
        if next == native {
            return Err("refresh_identity_reused".into());
        }
        let saved: String = self
            .receipt
            .database()
            .query_row(
                "SELECT spec FROM sessions WHERE native_id=? AND recipient=? AND state='running'",
                params![next, recipient],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| Error::from("refresh_new_session"))?;
        let spec: LaunchSpec =
            serde_json::from_str(&saved).map_err(|_| Error::from("refresh_spec"))?;
        if spec.generation != text(row, "next_generation")?
            || spec.model != text(row, "model")?
            || spec.cwd.to_str() != row["cwd"].as_str()
            || spec.mode != row["mode"].as_str().unwrap_or("never/danger-full-access")
        {
            return Err("refresh_new_binding".into());
        }
        row["new_native_id"] = json!(next);
        let consumed: bool = self.receipt.database().query_row(
            "SELECT EXISTS(SELECT 1 FROM attempts WHERE mail_id=? AND native_id=? AND state='consumed')",
            params![text(row, "bootstrap_id")?, next], |r| r.get(0))?;
        row["state"] = json!(if consumed {
            "complete"
        } else {
            "bootstrapping"
        });
        let tx = self
            .receipt
            .database_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if consumed {
            row["completed_ms"] = json!(ms);
            crew_store::mail::alarm_once(
                &tx,
                &format!(
                    "{}-refreshed:{}",
                    if worker { "park" } else { "lead" },
                    hash(&native)
                ),
                if worker {
                    "park_resumed"
                } else {
                    "lead_refreshed"
                },
                &json!({"old_native_id":native,"native_id":next,"generation":spec.generation,
                    "bootstrap_id":row["bootstrap_id"],"input_tokens":row["input_tokens"]}),
                &stamp(ms)?,
            )?;
        }
        put_meta(&tx, &key(&native), row)?;
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Config, Connection, LaunchSpec, key, meta, observe, refresh_work_unsettled};
    use crate::Core;
    use crew_store::clock::Clock;
    use serde_json::{Value, json};
    use std::{
        fs::{self, DirBuilder},
        io::{BufRead, BufReader, Write},
        os::unix::{
            fs::{DirBuilderExt, PermissionsExt},
            net::UnixListener,
        },
        path::Path,
        thread::{self, JoinHandle},
    };

    const NOW: i64 = 1_760_000_000_000;

    #[test]
    fn park_notes_keep_inline_limit_and_reuse_an_identical_archive() {
        let fixture = ParkFixture(
            std::env::temp_dir().join(format!("crew-park-notes-{}", std::process::id())),
        );
        fs::create_dir(&fixture.0).unwrap();
        let state = &fixture.0;
        let notes = state.join("handoff-notes.md");
        let inline = "☀".repeat(super::park_notes::MAX_NOTES / 3);
        fs::write(&notes, &inline).unwrap();
        let identity = crate::hash("park notes fixture");
        let read = || super::park_notes::read(&notes, state, "worker", &identity);
        let first = read().unwrap();
        assert_eq!(first.body, inline);
        assert!(first.archive.is_none());
        assert!(!state.join("reports").exists());

        let oversized = format!("{inline}☀");
        fs::write(&notes, &oversized).unwrap();
        let first = read().unwrap();
        let retry = read().unwrap();
        assert_eq!(first.body, retry.body);
        assert_eq!(first.archive, retry.archive);
        assert!(!retry.body.contains('�'));
        let (path, len) = retry.archive.unwrap();
        assert_eq!(len as usize, oversized.len());
        assert_eq!(fs::read_to_string(&path).unwrap(), oversized);
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);

        fs::write(&path, "Archive replaced").unwrap();
        assert_eq!(read().err().unwrap().reason, "park_notes_archive");
        assert_eq!(fs::read_to_string(&path).unwrap(), "Archive replaced");
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn parked_successor_publication_is_idempotent() {
        let (fixture, store) = parked_worker_with_fenced_pull("publication");
        let db = &store.connection;
        db.execute_batch(
            r#"
            UPDATE sessions SET state='ended' WHERE native_id='old';
            UPDATE principals SET state='closed' WHERE name='worker';
            INSERT INTO mail(id,recipient,row,body_hash,delivery)
                VALUES('job:done','worker','{}','h','admitted');
            INSERT INTO wakes VALUES('wake:job:done','worker','old','/old','earlier','confirmed');
        "#,
        )
        .unwrap();
        let mut row = json!({"native_id":"old","recipient":"worker","prior_spawn":"first","park_mail":"job:done","spawn_request":"next","old_generation":"g1","next_generation":"g-next","bootstrap_id":"next:bootstrap","state":"stopping"});
        super::put_meta(
            db,
            "snapshot:agents.json",
            &json!({"worker":{"status":"done","spawn_request":"first"}}),
        )
        .unwrap();
        super::put_meta(db, &key("old"), &row).unwrap();
        let mut replay = row.clone();
        let launch = json!({"name":"worker","status":"admitted","spawn_request":"next","generation":"g-next"});
        super::publish_successor(db, &mut row, &launch, "handoff notes", 1_760_000_000_000)
            .unwrap();
        drop(store);
        let mut core =
            Core::open_unticked(&fixture.0, Clock::manual(NOW + 1), None, false, false).unwrap();
        let db = core.receipt.database();
        super::publish_successor(db, &mut replay, &launch, "handoff notes", 1_760_000_000_001)
            .unwrap();
        assert_eq!(replay["state"], "launching");
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM native_lifecycle WHERE generation='g-next'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
        assert_eq!(db.query_row("SELECT count(*) FROM mail WHERE id='next:bootstrap' AND json_extract(row,'$.text')='handoff notes'",[],|r|r.get::<_,i64>(0)).unwrap(),1);
        assert_eq!(
            db.query_row("SELECT delivery FROM mail WHERE id='job:done'", [], |r| {
                r.get::<_, String>(0)
            })
            .unwrap(),
            "admitted"
        );
        assert_eq!(
            meta(db, "snapshot:agents.json", Value::Null).unwrap()["worker"]["generation"],
            "g-next"
        );
        db.execute_batch(
            r#"
            UPDATE principals SET state='running' WHERE name='worker';
            INSERT INTO sessions(native_id,spec,state,recipient,endpoint,generation)
                VALUES('fresh','{}','running','worker','/fresh','g-next');
            INSERT INTO mail_routes VALUES('worker','fresh','/fresh');
        "#,
        )
        .unwrap();
        let gate = core.refresh_gate("fresh").unwrap();
        assert!(gate.pull_allowed(db, "fresh", "next:bootstrap").unwrap());
        assert!(!gate.pull_allowed(db, "fresh", "job:done").unwrap());
        assert!(gate.wake_allowed(db, "fresh", "job:done").unwrap());
        assert!(!gate.wake_allowed(db, "fresh", "next:bootstrap").unwrap());
        assert_eq!(gate.admission_mail("next:bootstrap"), "job:done");
        assert_eq!(gate.admission_mail("unrelated"), "unrelated");
        db.execute("UPDATE mail SET delivery='passive' WHERE id='job:done'", [])
            .unwrap();
        let gate = core.refresh_gate("fresh").unwrap();
        assert!(gate.wake_allowed(db, "fresh", "next:bootstrap").unwrap());
        assert_eq!(gate.admission_mail("next:bootstrap"), "next:bootstrap");
        db.execute(
            "UPDATE mail SET delivery='admitted' WHERE id='job:done'",
            [],
        )
        .unwrap();

        // A committed attempt is not evidence of delivery; keep the bootstrap
        // fence until a verified receipt, but do not wait for the turn to end.
        db.execute_batch(
            r#"
            INSERT INTO attempts(id,mail_id,state,owner,native_id)
                VALUES('pull:next:bootstrap','next:bootstrap','attempted','lead','fresh');
            UPDATE mail SET delivery='attempted' WHERE id='next:bootstrap';
        "#,
        )
        .unwrap();
        assert_eq!(
            core.refresh_gate("fresh").unwrap().pull_only(),
            Some("next:bootstrap")
        );
        db.execute_batch(
            r#"
            UPDATE attempts SET state='accepted' WHERE id='pull:next:bootstrap';
            UPDATE mail SET delivery='accepted',read_at='verified' WHERE id='next:bootstrap';
        "#,
        )
        .unwrap();
        let gate = core.refresh_gate("fresh").unwrap();
        assert!(gate.bootstrapping);
        assert!(gate.pull_allowed(db, "fresh", "job:done").unwrap());
        assert!(!gate.pull_allowed(db, "fresh", "next:bootstrap").unwrap());
        assert!(!gate.pull_allowed(db, "fresh", "unrelated").unwrap());
        assert_eq!(gate.admission_mail("job:done"), "job:done");
        core.receipt
            .wake("wake:job:done", "worker", "fresh", "/fresh")
            .unwrap();
        let previous: String = core
            .receipt
            .database()
            .query_row(
                "SELECT value FROM meta WHERE key GLOB 'retired-wake:*'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let previous: Value = serde_json::from_str(&previous).unwrap();
        assert_eq!(previous["native_id"], "old");
        assert_eq!(previous["delivered_at"], "confirmed");
        let binding = crew_store::mail::Binding {
            recipient: "worker".into(),
            native_id: "fresh".into(),
            endpoint: "/fresh".into(),
            provider: "codex".into(),
            provider_id: "new-call".into(),
            turn_id: "new-turn".into(),
            owner: "lead".into(),
        };
        assert_eq!(
            core.receipt.pull("fenced", &binding).err().unwrap().reason,
            "delivery_fenced"
        );
        let original: (String, String, String, String) = core
            .receipt
            .database()
            .query_row(
                "SELECT state,native_id,provider_id,turn_id FROM attempts WHERE mail_id='fenced'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            original,
            (
                "uncertain".into(),
                "old".into(),
                "call-1".into(),
                "turn-1".into()
            )
        );
    }

    #[test]
    fn lead_refresh_still_waits_for_bootstrap_turn_completion() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            r#"
            CREATE TABLE meta(key TEXT PRIMARY KEY,value TEXT);
            CREATE TABLE sessions(native_id TEXT,generation TEXT,recipient TEXT);
            CREATE TABLE attempts(mail_id TEXT,native_id TEXT,state TEXT);
            INSERT INTO sessions VALUES ('fresh-lead','g-next','lead');
            INSERT INTO attempts VALUES ('bootstrap','fresh-lead','accepted');
        "#,
        )
        .unwrap();
        super::put_meta(
            &db,
            &key("old-lead"),
            &json!({"recipient":"lead","state":"bootstrapping",
            "next_generation":"g-next","bootstrap_id":"bootstrap"}),
        )
        .unwrap();
        let gate = super::refresh_gate(&db, "fresh-lead").unwrap();
        assert!(gate.bootstrapping);
        assert_eq!(gate.pull_only(), Some("bootstrap"));
        assert!(!gate.wake_allowed(&db, "fresh-lead", "ordinary").unwrap());
        db.execute("UPDATE attempts SET state='consumed'", [])
            .unwrap();
        let gate = super::refresh_gate(&db, "fresh-lead").unwrap();
        assert!(!gate.bootstrapping);
        assert_eq!(gate.pull_only(), None);
        assert!(gate.wake_allowed(&db, "fresh-lead", "ordinary").unwrap());
    }

    #[test]
    fn parked_owner_selects_one_unclaimed_eligible_durable_mail() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(r#"
          CREATE TABLE mail(id TEXT PRIMARY KEY, recipient TEXT, delivery TEXT, read_at TEXT, task_id TEXT);
          CREATE TABLE task_policy(id TEXT, mail_eligible INTEGER);
          CREATE TABLE principals(name TEXT,kind TEXT,state TEXT);
          CREATE TABLE wakes(id TEXT PRIMARY KEY, recipient TEXT, native_id TEXT, endpoint TEXT);
          CREATE TABLE sessions(native_id TEXT, endpoint TEXT, recipient TEXT, state TEXT);
          CREATE TABLE meta(key TEXT PRIMARY KEY,value TEXT);
          INSERT INTO principals VALUES('worker','helper','running');
          INSERT INTO task_policy VALUES('blocked',0),('eligible',1);
          INSERT INTO mail VALUES('review','worker','passive',NULL,NULL),
            ('held-task','worker','admitted',NULL,'blocked'),
            ('already-read','worker','admitted','done',NULL),
            ('other','other','admitted',NULL,NULL);
        "#).unwrap();
        assert_eq!(super::parked_mail(&db, "worker", "old").unwrap(), None);
        db.execute(
            "INSERT INTO mail VALUES('job:finished','worker','admitted',NULL,NULL)",
            [],
        )
        .unwrap();
        assert_eq!(
            super::parked_mail(&db, "worker", "old").unwrap().as_deref(),
            Some("job:finished")
        );
        // A wake with no matching lifetime cannot be rebound by Store.
        db.execute(
            "INSERT INTO wakes VALUES('wake:job:finished','worker','unknown','/unknown')",
            [],
        )
        .unwrap();
        assert_eq!(super::parked_mail(&db, "worker", "old").unwrap(), None);
        db.execute(
            "INSERT INTO mail VALUES('new-mail','worker','admitted',NULL,'eligible')",
            [],
        )
        .unwrap();
        assert_eq!(
            super::parked_mail(&db, "worker", "old").unwrap().as_deref(),
            Some("new-mail")
        );
        db.execute("UPDATE principals SET state='closed'", [])
            .unwrap();
        assert_eq!(super::parked_mail(&db, "worker", "old").unwrap(), None);
    }

    #[test]
    fn lead_context_is_recorded_without_requesting_a_refresh() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            r#"CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT);
               CREATE TABLE sessions(native_id TEXT, recipient TEXT, state TEXT, spec TEXT);
               INSERT INTO sessions VALUES ('lead-native','lead','running','{"provider":"codex"}');"#,
        )
        .unwrap();
        for tokens in [149_999, 150_000, 1_000_000] {
            let context =
                json!({"native_id":"lead-native","input_tokens":tokens,"record_mtime":2000.0});
            observe(&db, &context, 2_000_000).unwrap();
            assert_eq!(meta(&db, "lead-context", Value::Null).unwrap(), context);
            assert!(
                meta(&db, &key("lead-native"), Value::Null)
                    .unwrap()
                    .is_null()
            );
        }

        let context =
            json!({"native_id":"lead-native","input_tokens":1_000_000,"record_mtime":2002.0});
        assert_eq!(
            observe(&db, &context, 2_000_000).unwrap_err().reason,
            "context_observation"
        );
    }

    #[test]
    fn refresh_uses_mail_disposition_and_notice_delivery_with_active_attempt_fences() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            r#"CREATE TABLE mail(id TEXT PRIMARY KEY, delivery TEXT, row TEXT);
             CREATE TABLE wakes(id TEXT PRIMARY KEY, native_id TEXT, delivered_at TEXT);
             CREATE TABLE attempts(native_id TEXT, state TEXT);
             CREATE TABLE timer_occurrences(mail_id TEXT);
             INSERT INTO mail VALUES
                 ('consumed','consumed','{}'),
                 ('capacity:notice','admitted','{"from":"crew-core"}'),
                 ('timer-notice','admitted','{}'),
                 ('other','admitted','{}');
             INSERT INTO timer_occurrences VALUES ('timer-notice');
             INSERT INTO wakes VALUES
                 ('wake:consumed','lead',NULL),
                 ('wake:capacity:notice','lead','sent'),
                 ('wake:timer-notice','lead','sent'),
                 ('wake:orphan','lead','sent'),
                 ('wake:other','other',NULL);"#,
        )
        .unwrap();
        assert!(!refresh_work_unsettled(&db, "lead", false).unwrap());

        db.execute_batch(
            r#"INSERT INTO mail VALUES ('capacity:ordinary','admitted','{"from":"owner"}');
             INSERT INTO wakes VALUES ('wake:capacity:ordinary','lead','sent');"#,
        )
        .unwrap();
        assert!(refresh_work_unsettled(&db, "lead", false).unwrap());
        db.execute_batch("UPDATE mail SET delivery='consumed' WHERE id='capacity:ordinary';")
            .unwrap();
        assert!(!refresh_work_unsettled(&db, "lead", false).unwrap());

        db.execute_batch("UPDATE wakes SET delivered_at=NULL WHERE id='wake:timer-notice';")
            .unwrap();
        assert!(refresh_work_unsettled(&db, "lead", false).unwrap());
        db.execute_batch("UPDATE wakes SET delivered_at='sent' WHERE id='wake:timer-notice';")
            .unwrap();
        for state in ["attempted", "accepted", "uncertain", "consumed"] {
            db.execute("INSERT INTO attempts VALUES ('lead',?)", [state])
                .unwrap();
            assert_eq!(
                refresh_work_unsettled(&db, "lead", false).unwrap(),
                state != "consumed"
            );
            db.execute("DELETE FROM attempts", []).unwrap();
        }
    }

    struct ParkFixture(std::path::PathBuf);

    impl Drop for ParkFixture {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn parked_worker_with_fenced_pull(case: &str) -> (ParkFixture, crew_store::Store) {
        let state = std::env::temp_dir().join(format!("crew-park-{case}-{}", std::process::id()));
        std::fs::create_dir(&state).unwrap();
        let store = crew_store::Store::open(&state).unwrap();
        store
            .connection
            .execute_batch(
                r#"
            INSERT INTO principals VALUES('worker','helper','running');
            INSERT INTO sessions(native_id,spec,state,recipient,endpoint,generation)
                VALUES('old','{}','running','worker','/old','g1');
            INSERT INTO mail(id,recipient,row,body_hash,delivery,consuming_native_id)
                VALUES('fenced','worker','{}','fenced-hash','uncertain','old');
            INSERT INTO attempts(id,mail_id,state,owner,native_id,endpoint,provider_id,turn_id)
                VALUES('pull:fenced','fenced','uncertain','lead','old','/old','call-1','turn-1');
        "#,
            )
            .unwrap();
        (ParkFixture(state), store)
    }

    fn worker_spec(
        state: &Path,
        request: &str,
        native: &str,
        generation: &str,
        provider: &str,
    ) -> LaunchSpec {
        let root = crate::native_lifecycle::spawn_root(state, request);
        let (record_dir, model) = if provider == "claude" {
            ("claude-home/projects", crate::claude_policy::MYTHOS)
        } else {
            ("codex-home/sessions", "gpt-6.2-sol")
        };
        let records = root.join(record_dir);
        DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&records)
            .unwrap();
        fs::create_dir_all(root.join("control")).unwrap();
        let adapter = state.join("fixture.py");
        fs::write(&adapter, "synthetic").unwrap();
        let native_config = json!({"native_id":native,"generation":generation,"provider":provider,
            "model":model,"mode":crew_session::native_mode(provider, model).unwrap(),"cwd":state,
            "record_root":records,"runtime_sha256":"fixture-pin"});
        serde_json::from_value(json!({
            "recipient":"worker","native_id":native,"generation":generation,"provider":provider,
            "model":native_config["model"],"mode":native_config["mode"],"cwd":state,
            "endpoint":root.join("control/input.sock"),"record_root":records,
            "executable":"/bin/false","argv":[adapter],
            "unit":crate::native_lifecycle::spawn_unit(&root).trim_end_matches(".service"),
            "environment":{"CREW_NATIVE_CONFIG":native_config.to_string(),
                "CREW_NATIVE_ADAPTER_SHA256":super::hash("synthetic")}
        }))
        .unwrap()
    }

    fn worker_holder(spec: &LaunchSpec, instance: &str, parked: bool) -> JoinHandle<Vec<String>> {
        let listener = UnixListener::bind(&spec.endpoint).unwrap();
        let spec = spec.clone();
        let instance = instance.to_owned();
        thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut stream = BufReader::new(stream);
            let mut wakes = Vec::new();
            let mut line = String::new();
            while stream.read_line(&mut line).unwrap() != 0 {
                let request: Value = serde_json::from_str(&line).unwrap();
                line.clear();
                let body = match request["body"]["op"].as_str().unwrap() {
                    "lease" => json!({"outcome":"leased","native_id":spec.native_id,
                        "generation":spec.generation,"provider":spec.provider,"model":spec.model,
                        "mode":spec.mode,"spec_sha256":spec.fingerprint(),"input_cloexec":true,
                        "runtime_instance":instance}),
                    "health" => json!({"outcome":"alive","native_id":spec.native_id,"busy":false,
                        "input_ready":true,"effective_verified":true,"native_pid":42,
                        "runtime_instance":instance}),
                    "pending_calls" => json!({"outcome":"calls","calls":[]}),
                    "events" => json!({"outcome":"events","events":[]}),
                    "prepare_pull" => json!({"outcome":"refused","reason":
                        if parked { "native_handoff_ready" } else { "native_unverified" }}),
                    "wake" if parked => json!({"outcome":"refused","reason":"native_busy",
                        "input_reason":"native_handoff_ready"}),
                    "wake" => {
                        wakes.push(request["body"]["wake_id"].as_str().unwrap().to_owned());
                        json!({"outcome":"effect_recorded"})
                    }
                    op => panic!("unexpected fixture operation: {op}"),
                };
                writeln!(
                    stream.get_mut(),
                    "{}",
                    json!({"request_id":request["request_id"],"body":body})
                )
                .unwrap();
            }
            wakes
        })
    }

    #[test]
    fn parked_worker_refreshes_after_runtime_replacement_and_wakes_successor() {
        let fixture = ParkFixture(
            std::env::temp_dir().join(format!("crew-park-restart-{}", std::process::id())),
        );
        fs::create_dir(&fixture.0).unwrap();
        let state = &fixture.0;
        let old = worker_spec(state, "first", "old", "g1", "codex");
        let control = old.endpoint.parent().unwrap();
        let notes = control.parent().unwrap().join("handoff-notes.md");
        let header = "# Fixture handoff\nWorker\nAssignment\nReport\nCurrent work\n";
        let omitted = "This older entry belongs only in the archive.";
        let newest = format!("{}\nNewest handoff entry.\n", "☀".repeat(6_000));
        let full_notes = format!(
            "{header}{omitted}\n{}{newest}",
            "x".repeat(60 * 1024 - header.len() - omitted.len() - 1 - newest.len())
        );
        fs::write(&notes, &full_notes).unwrap();
        let report = state.join("reports/assigned");
        fs::create_dir_all(&report).unwrap();
        fs::write(report.join("report.md"), "Original report").unwrap();
        fs::create_dir(state.join("charters")).unwrap();
        for file in ["common.md", "lead.md"] {
            fs::write(state.join("charters").join(file), "").unwrap();
        }
        let config = Config {
            adapter_root: state.clone(),
            codex_package: state.join("package"),
            codex_sha256: "fixture-pin".into(),
            claude_runtime: state.join("claude"),
            claude_sha256: "unused".into(),
            lead_notes: state.join("lead-notes.md"),
        };
        let clock = Clock::manual(NOW);
        let mut core = Core::open_unticked(state, clock.clone(), None, false, false).unwrap();
        core.parked_config = Some(config.clone());
        let r1 = worker_holder(&old, "R1", true);
        core.register_session(old.clone(), "helper").unwrap();
        let turn = json!({"kind":"turn","native_id":"old","turn_id":"park-turn",
            "runtime_instance":"R1","status":"completed","at_ms":NOW-1});
        let handoff = json!({"kind":"seat_handoff","native_id":"old","boundary":"park-turn",
            "runtime_instance":"R1","marker_stamp":"marker","at_ms":NOW});
        fs::write(control.join("events.jsonl"), format!("{turn}\n")).unwrap();
        fs::write(control.join("seat-events.jsonl"), format!("{handoff}\n")).unwrap();
        let db = core.receipt.database();
        let prior = json!({"name":"worker","kind":"codex","status":"admitted","model":old.model,
            "cwd":state,"generation":"g1","spawn_request":"first","brief":"brief.md","effort":"high",
            "report_dir":"assigned"});
        super::put_meta(db, "spawn:first", &prior).unwrap();
        let mut running = prior;
        running["status"] = json!("running");
        running["native_id"] = json!("old");
        super::put_meta(db, "snapshot:agents.json", &json!({"worker":running})).unwrap();
        let unit = format!("{}.service", old.unit);
        super::put_meta(
            db,
            &format!("unit:{unit}"),
            &json!({"name":unit,"recipient":"worker"}),
        )
        .unwrap();
        // Exercise the production model command against the live generation.
        crew_store::commands::admit(
            state,
            "switch-model",
            &json!({
                "op":"model","name":"worker","mode":"pin","model":"codex:gpt-6.2-astra",
                "effort":"xhigh","from":"lead"
            }),
        )
        .unwrap();
        core.process_commands(NOW).unwrap();
        assert_eq!(
            crew_store::commands::read(state, "switch-model").unwrap()["applies"],
            "next_generation"
        );
        let db = core.receipt.database();
        let live = crew_store::model_policy::live(
            state,
            db,
            &meta(db, "snapshot:agents.json", json!({})).unwrap(),
        )
        .unwrap();
        assert_eq!(live["worker"]["live"]["model"], "gpt-6.2-sol");
        assert_eq!(live["worker"]["live"]["switch_pending"], true);
        let resume_ms = NOW + 2 * super::PARK_GRACE_MS;
        super::put_meta(
            db,
            "snapshot:capacity.json",
            &json!({"paused":true,"paused_until":resume_ms / 1000}),
        )
        .unwrap();
        core.admit("trigger", "worker", "lead", "queued before refresh", None)
            .unwrap();
        let not_delivered = |core: &Core| -> bool {
            core.receipt.database().query_row(
                "SELECT native_id='old' AND delivered_at IS NULL FROM wakes WHERE id='wake:trigger'",
                [], |row| row.get(0),
            ).unwrap()
        };
        assert_eq!(core.wake(false, &Default::default()).unwrap(), 0);
        assert!(not_delivered(&core));

        // Lose the transport during capacity rest, then lift rest one pass
        // before the replacement socket becomes available.
        core.clients.remove("old");
        assert!(r1.join().unwrap().is_empty());
        fs::remove_file(&old.endpoint).unwrap();
        core.advance(resume_ms - 1).unwrap();
        assert_eq!(core.tick().unwrap()["resting"], true);
        assert!(
            meta(core.receipt.database(), &key("old"), Value::Null)
                .unwrap()
                .is_null()
        );
        core.advance(resume_ms).unwrap();
        assert_eq!(core.tick().unwrap()["wakes"], 0);
        let reasons = |core: &Core| {
            let mut query = core.receipt.database().prepare(
                "SELECT json_extract(metadata,'$.reason') FROM events WHERE kind='park_overdue' ORDER BY seq",
            ).unwrap();
            query
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        assert_eq!(reasons(&core), ["capacity_rest", "session_unattached"]);
        core.tick().unwrap();
        assert_eq!(reasons(&core), ["capacity_rest", "session_unattached"]);
        assert!(not_delivered(&core));

        let r2 = worker_holder(&old, "R2", true);
        core.recover().unwrap();
        let mut row = json!({"native_id":"old","recipient":"worker","state":"requested",
            "park_boundary":"park-turn","park_instance":"R1","park_at_ms":NOW,"park_marker":"marker",
            "park_mail":"trigger","prior_spawn":"first","worker_notes":notes});
        // The fixture witnesses the kernel boundary. Production calls
        // refresh_quiescent and refresh_stop here.
        let kernel = json!({"fixture":"R2"});
        core.refresh_step_with_unit(
            &config,
            &mut row,
            |_, holder, pid, _, spec| {
                assert_eq!(holder, std::process::id());
                assert_eq!(pid, 42);
                assert_eq!(*spec, old);
                Ok(kernel.clone())
            },
            |_, _| unreachable!(),
        )
        .unwrap();
        assert!(r2.join().unwrap().is_empty());
        assert_eq!(row["state"], "stopping");
        assert_eq!(row["park_instance"], "R1");
        assert_eq!(row["retire_instance"], "R2");
        let archive = Path::new(row["notes_archive"]["path"].as_str().unwrap()).to_owned();
        assert_eq!(archive.parent(), Some(report.as_path()));
        assert_eq!(fs::read(&archive).unwrap(), full_notes.as_bytes());
        assert_eq!(
            fs::metadata(&archive).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::read_to_string(report.join("report.md")).unwrap(),
            "Original report"
        );
        assert_eq!(fs::read_to_string(&notes).unwrap(), full_notes);
        let excerpt = row["notes_body"].as_str().unwrap().to_owned();
        let durable = meta(core.receipt.database(), &key("old"), Value::Null).unwrap();
        assert_eq!(durable["notes_body"], excerpt);
        assert_eq!(durable["notes_archive"]["bytes"], 60 * 1024);
        assert!(excerpt.len() <= super::park_notes::MAX_NOTES);
        assert!(excerpt.starts_with(header));
        let (notice, tail) = excerpt[header.len()..]
            .trim_start()
            .split_once("\n\n")
            .unwrap();
        assert!(notice.starts_with("[Park note]"));
        assert!(notice.contains(archive.to_str().unwrap()));
        assert!(newest.ends_with(tail));
        assert!(!tail.contains('�'));
        assert!(tail.len() >= (16 * 1024) - 3);
        assert!(tail.len() <= 16 * 1024);
        assert!(!excerpt.contains(omitted));
        core.refresh_step_with_unit(
            &config,
            &mut row,
            |_, _, _, _, _| unreachable!(),
            |_, proof| {
                assert_eq!(*proof, kernel);
                Ok(true)
            },
        )
        .unwrap();
        assert_eq!(row["state"], "launching");
        core.maintain_lead_refresh(Some(&config)).unwrap();
        assert_eq!(reasons(&core), ["capacity_rest", "session_unattached"]);
        let request = row["spawn_request"].as_str().unwrap();
        let generation = row["next_generation"].as_str().unwrap();
        let db = core.receipt.database();
        let bootstrap: String = db
            .query_row(
                "SELECT json_extract(row,'$.text') FROM mail WHERE id=?",
                [row["bootstrap_id"].as_str().unwrap()],
                |r| r.get(0),
            )
            .unwrap();
        assert!(bootstrap.ends_with(&excerpt));
        let event: (i64, String, i64) = db
            .query_row(
                "SELECT count(*),json_extract(metadata,'$.path'),json_extract(metadata,'$.bytes')
             FROM events WHERE kind='park_notes_archived'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(event, (1, archive.to_str().unwrap().into(), 60 * 1024));
        let launch = meta(db, &format!("spawn:{request}"), Value::Null).unwrap();
        let agents = meta(db, "snapshot:agents.json", json!({})).unwrap();
        let live = crew_store::model_policy::live(state, db, &agents).unwrap();
        assert_eq!(launch["model"], "gpt-6.2-astra");
        assert_eq!(launch["effort"], "xhigh");
        assert_eq!(agents["worker"]["policy_revision"], 1);
        assert_eq!(live["worker"]["live"]["model"], "gpt-6.2-astra");
        assert_eq!(live["worker"]["live"]["effort"], "xhigh");
        assert_eq!(live["worker"]["live"]["switch_pending"], false);
        fs::create_dir(state.join("bin")).unwrap();
        for file in ["crew_native.py", "crew_output.py"] {
            fs::write(state.join("bin").join(file), "fixture").unwrap();
        }
        let (root, _) = core.prepare_native(&config, &launch, None).unwrap();
        let prepared: Value =
            serde_json::from_slice(&fs::read(root.join("launch.json")).unwrap()).unwrap();
        assert_eq!(prepared["model"], "gpt-6.2-astra");
        assert_eq!(prepared["effort"], "xhigh");
        let mut next = worker_spec(state, request, "next", generation, "codex");
        next.model = "gpt-6.2-astra".into();
        let mut native_config: Value =
            serde_json::from_str(&next.environment["CREW_NATIVE_CONFIG"]).unwrap();
        native_config["model"] = json!(next.model);
        next.environment
            .insert("CREW_NATIVE_CONFIG".into(), native_config.to_string());
        let successor = worker_holder(&next, "R3", false);
        // The fixture registers the started process without the launcher
        // that normally supplies its kernel unit membership witness.
        let db = core.receipt.database();
        db.execute(
            "UPDATE meta SET value=json_remove(value,'$.worker.start_deadline_ms')
            WHERE key='snapshot:agents.json'",
            [],
        )
        .unwrap();
        core.register_session(next, "helper").unwrap();
        assert_eq!(core.wake(false, &Default::default()).unwrap(), 1);
        let wake: (String, bool) = core
            .receipt
            .database()
            .query_row(
                "SELECT native_id,delivered_at IS NOT NULL FROM wakes WHERE id='wake:trigger'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(wake, ("next".into(), true));
        assert_eq!(core.wake(false, &Default::default()).unwrap(), 0);
        drop(core);
        assert_eq!(successor.join().unwrap(), ["wake:trigger"]);
    }

    #[test]
    fn park_resumes_for_mail_pending_at_handoff_even_with_old_wakes_and_fenced_pull() {
        let (_fixture, store) = parked_worker_with_fenced_pull("pending");
        let db = &store.connection;
        db.execute_batch(
            r#"
            INSERT INTO mail(id,recipient,row,body_hash,delivery) VALUES
                ('job:ready','worker','{}','result','admitted'),
                ('already-notified','worker','{}','body','admitted');
            INSERT INTO wakes VALUES
                ('wake:job:ready','worker','old','/old','earlier',NULL),
                ('wake:already-notified','worker','old','/old','earlier','confirmed');
        "#,
        )
        .unwrap();
        assert!(!refresh_work_unsettled(db, "old", true).unwrap());
        assert_eq!(
            super::parked_mail(db, "worker", "old").unwrap().as_deref(),
            Some("job:ready")
        );
    }

    #[test]
    fn park_resumes_for_new_mail_after_handoff_without_releasing_the_fenced_pull() {
        let (_fixture, store) = parked_worker_with_fenced_pull("later");
        let db = &store.connection;
        assert_eq!(super::parked_mail(db, "worker", "old").unwrap(), None);
        db.execute_batch(
            r#"
            INSERT INTO mail(id,recipient,row,body_hash,delivery)
                VALUES('later','worker','{}','later-body','admitted');
        "#,
        )
        .unwrap();
        assert_eq!(
            super::parked_mail(db, "worker", "old").unwrap().as_deref(),
            Some("later")
        );
        assert!(!refresh_work_unsettled(db, "old", true).unwrap());
    }

    #[test]
    fn unreadable_park_evidence_alarms_once_when_the_holder_is_parked_with_mail() {
        for (case, parked, corrupt, actionable, owned, expected) in [
            ("missing", true, false, true, true, 1),
            ("corrupt", true, true, true, true, 1),
            ("idle", true, true, false, true, 0),
            ("active", false, false, true, true, 0),
            ("unowned", true, true, true, false, 0),
        ] {
            let fixture = ParkFixture(
                std::env::temp_dir()
                    .join(format!("crew-park-evidence-{case}-{}", std::process::id())),
            );
            fs::create_dir(&fixture.0).unwrap();
            let spec = worker_spec(&fixture.0, "first", "old", "g1", "codex");
            let turn = json!({"kind":"turn","native_id":"old","turn_id":"park-turn",
                "runtime_instance":"R1","status":"completed","at_ms":NOW-1});
            fs::write(
                spec.endpoint.with_file_name("events.jsonl"),
                format!("{turn}\n"),
            )
            .unwrap();
            if corrupt {
                fs::write(
                    spec.endpoint.with_file_name("seat-events.jsonl"),
                    "broken\n",
                )
                .unwrap();
            }
            let holder = worker_holder(&spec, "R1", parked);
            let clock = Clock::manual(NOW);
            let mut core =
                Core::open_unticked(&fixture.0, clock.clone(), None, false, false).unwrap();
            core.register_session(spec, "helper").unwrap();
            super::put_meta(
                core.receipt.database(),
                "snapshot:agents.json",
                &json!({"worker":{
                "status":"running","native_id":"old","generation":if owned { "g1" } else { "g2" },
                "spawn_request":"first"}}),
            )
            .unwrap();
            if actionable {
                core.admit("action", "worker", "lead", "queued work", None)
                    .unwrap();
            }
            for now in [NOW, NOW + 1] {
                core.advance(now).unwrap();
                core.tick().unwrap();
                let db = core.receipt.database();
                let events = db.query_row(
                    "SELECT count(*) FROM events WHERE kind='park_resume_waiting'
                     AND json_extract(metadata,'$.id')='old' AND json_extract(metadata,'$.generation')='g1'
                     AND json_extract(metadata,'$.reason')='park_evidence_unreadable'",
                    [], |row| row.get::<_, i64>(0),
                ).unwrap();
                let notices = db
                    .query_row(
                        "SELECT count(*) FROM mail WHERE recipient='lead'
                     AND json_extract(row,'$.text') LIKE '%park_evidence_unreadable%'",
                        [],
                        |row| row.get::<_, i64>(0),
                    )
                    .unwrap();
                assert_eq!((events, notices), (expected, expected), "{case}");
                assert!(meta(db, &key("old"), Value::Null).unwrap().is_null());
            }
            drop(core);
            let wakes = holder.join().unwrap();
            if parked {
                assert!(wakes.is_empty(), "{case}");
            }
        }
    }

    #[test]
    fn parked_claude_keeps_incumbent_until_pinned_model_can_accept_input() {
        let fixture = ParkFixture(
            std::env::temp_dir().join(format!("crew-park-allowance-{}", std::process::id())),
        );
        let state = &fixture.0;
        let old = worker_spec(state, "first", "old", "g1", "claude");
        let control = old.endpoint.parent().unwrap();
        let notes = control.parent().unwrap().join("handoff-notes.md");
        fs::write(&notes, "Fixture handoff notes").unwrap();
        fs::create_dir(state.join("charters")).unwrap();
        for name in ["common.md", "lead.md"] {
            fs::write(state.join("charters").join(name), "").unwrap();
        }
        let config = Config {
            adapter_root: state.clone(),
            codex_package: state.join("package"),
            codex_sha256: "unused".into(),
            claude_runtime: state.join("claude"),
            claude_sha256: "fixture-pin".into(),
            lead_notes: state.join("lead-notes.md"),
        };
        let mut core = Core::open_unticked(state, Clock::manual(NOW), None, false, false).unwrap();
        let holder = worker_holder(&old, "R1", true);
        core.register_session(old.clone(), "helper").unwrap();
        let turn = json!({"kind":"turn","native_id":"old","turn_id":"park-turn",
            "runtime_instance":"R1","status":"completed","at_ms":NOW-1});
        let handoff = json!({"kind":"seat_handoff","native_id":"old","boundary":"park-turn",
            "runtime_instance":"R1","marker_stamp":"marker","at_ms":NOW});
        fs::write(control.join("events.jsonl"), format!("{turn}\n")).unwrap();
        fs::write(control.join("seat-events.jsonl"), format!("{handoff}\n")).unwrap();
        core.admit("trigger", "worker", "lead", "queued work", None)
            .unwrap();
        let db = core.receipt.database();
        let unit = format!("{}.service", old.unit);
        super::put_meta(
            db,
            &format!("unit:{unit}"),
            &json!({"name":unit,"recipient":"worker"}),
        )
        .unwrap();
        super::put_meta(
            db,
            "spawn:first",
            &json!({"name":"worker","generation":"g1",
            "kind":"claude","model":old.model}),
        )
        .unwrap();
        let sample = |fable| {
            json!({"source":"Claude Code /usage","observed_at":NOW / 1000,"buckets":{
                "session":{"used":10,"resets_at":NOW / 1000 + 3_600,"period_seconds":18_000},
                "weekly":{"used":20,"resets_at":NOW / 1000 + 453_600,"period_seconds":604_800},
                "fable":{"used":fable,"resets_at":NOW / 1000 + 151_200,"period_seconds":604_800}
            }})
        };
        crate::claude_admission::record(db, &sample(100), NOW).unwrap();
        let mut row = json!({"native_id":"old","recipient":"worker","state":"requested",
            "park_boundary":"park-turn","park_instance":"R1","park_at_ms":NOW,"park_marker":"marker",
            "park_mail":"trigger","prior_spawn":"first","worker_notes":notes});
        assert_eq!(
            core.refresh_step_with_unit(
                &config,
                &mut row,
                |_, _, _, _, _| Ok(json!({})),
                |_, _| unreachable!()
            )
            .unwrap_err()
            .reason,
            "park_claude_admission_held"
        );
        assert!(core.clients.contains_key("old"));
        assert!(
            meta(core.receipt.database(), &key("old"), Value::Null)
                .unwrap()
                .is_null()
        );
        assert!(!core.native_retired("old").unwrap());

        crate::claude_admission::record(core.receipt.database(), &sample(19), NOW).unwrap();
        core.refresh_step_with_unit(
            &config,
            &mut row,
            |_, _, _, _, _| Ok(json!({})),
            |_, _| unreachable!(),
        )
        .unwrap();
        assert_eq!(row["state"], "stopping");
        assert_eq!(row["model"], crate::claude_policy::MYTHOS);
        assert_eq!(row["park_mail"], "trigger");
        assert!(holder.join().unwrap().is_empty());
    }

    #[test]
    fn quota_and_healthy_turns_do_not_request_a_successor_or_overdue_mail() {
        let (fixture, store) = parked_worker_with_fenced_pull("quota-reset");
        let control = crate::native_lifecycle::spawn_root(&fixture.0, "first").join("control");
        std::fs::create_dir_all(&control).unwrap();
        let db = &store.connection;
        db.execute(
            "UPDATE sessions SET endpoint=? WHERE native_id='old'",
            [control.join("input.sock").to_str()],
        )
        .unwrap();
        super::put_meta(
            db,
            "snapshot:agents.json",
            &json!({"worker":{"status":"running","backend":"claude",
                "native_id":"old","generation":"g1","spawn_request":"first"}}),
        )
        .unwrap();
        db.execute_batch(
            "INSERT INTO mail(id,recipient,row,body_hash,delivery) VALUES
                ('after-quota','worker','{}','body','admitted')",
        )
        .unwrap();
        drop(store);
        let failed = json!({"kind":"turn","native_id":"old","turn_id":"quota-turn",
            "runtime_instance":"instance","status":"failed","at_ms":NOW-1});
        let quota = json!({"kind":"quota_limit","native_id":"old","boundary":"quota-turn",
            "runtime_instance":"instance","marker_stamp":null,"at_ms":NOW,
            "cooldown_until":(NOW+3*super::PARK_GRACE_MS)/1000});
        std::fs::write(control.join("events.jsonl"), format!("{failed}\n")).unwrap();
        std::fs::write(control.join("seat-events.jsonl"), format!("{quota}\n")).unwrap();
        let clock = Clock::manual(NOW + 2 * super::PARK_GRACE_MS);
        let mut core = Core::open_unticked(&fixture.0, clock.clone(), None, false, false).unwrap();
        let assert_unparked = |core: &Core| {
            let db = core.receipt.database();
            assert!(meta(db, &key("old"), Value::Null).unwrap().is_null());
            let notices: i64 = db
                .query_row(
                    "SELECT count(*) FROM mail WHERE id GLOB 'park-overdue:*'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(notices, 0);
            assert_eq!(
                super::parked_mail(db, "worker", "old").unwrap().as_deref(),
                Some("after-quota")
            );
        };
        core.reconcile_parked_workers(clock.now_ms()).unwrap();
        assert_unparked(&core);
        // The same identity completes a normal turn after the reset. Neither
        // the old quota advisory nor a healthy boundary is a handoff marker.
        let reset = NOW + 3 * super::PARK_GRACE_MS + 1;
        let healthy = json!({"kind":"turn","native_id":"old","turn_id":"healthy",
            "runtime_instance":"instance","status":"completed","at_ms":reset});
        std::fs::write(
            control.join("events.jsonl"),
            format!("{failed}\n{healthy}\n"),
        )
        .unwrap();
        core.advance(reset + super::PARK_GRACE_MS).unwrap();
        core.reconcile_parked_workers(clock.now_ms()).unwrap();
        assert_unparked(&core);
    }

    #[test]
    fn passive_mail_leaves_parked_worker_idle_without_overdue_alert() {
        let (fixture, store) = parked_worker_with_fenced_pull("passive");
        let control = crate::native_lifecycle::spawn_root(&fixture.0, "first").join("control");
        std::fs::create_dir_all(&control).unwrap();
        let turn = json!({"kind":"turn","native_id":"old","turn_id":"park-turn",
            "runtime_instance":"instance","status":"completed","at_ms":NOW-1});
        let handoff = json!({"kind":"seat_handoff","native_id":"old","boundary":"park-turn",
            "runtime_instance":"instance","marker_stamp":"marker","at_ms":NOW});
        std::fs::write(control.join("events.jsonl"), format!("{turn}\n")).unwrap();
        std::fs::write(control.join("seat-events.jsonl"), format!("{handoff}\n")).unwrap();
        let db = &store.connection;
        db.execute(
            "UPDATE sessions SET endpoint=? WHERE native_id='old'",
            [control.join("input.sock").to_str()],
        )
        .unwrap();
        super::put_meta(db, "snapshot:agents.json",
            &json!({"worker":{"status":"running","native_id":"old","generation":"g1","spawn_request":"first"}})).unwrap();
        db.execute("INSERT INTO mail(id,recipient,row,body_hash,delivery) VALUES('passive-fyi','worker','{}','fyi','passive')", []).unwrap();
        drop(store);

        let clock = Clock::manual(NOW + 3 * super::PARK_GRACE_MS);
        let open = || Core::open_unticked(&fixture.0, clock.clone(), None, false, false).unwrap();
        let mut core = open();
        core.reconcile_parked_workers(clock.now_ms()).unwrap();
        drop(core);
        let mut core = open();
        let later = clock.now_ms() + 3 * super::PARK_GRACE_MS;
        core.advance(later).unwrap();
        core.reconcile_parked_workers(later).unwrap();
        let db = core.receipt.database();
        assert!(meta(db, &key("old"), Value::Null).unwrap().is_null());
        assert_eq!(super::parked_mail(db, "worker", "old").unwrap(), None);
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM mail WHERE id GLOB 'park-overdue:*'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM events WHERE kind='park_overdue'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
        assert_eq!(
            db.query_row(
                "SELECT delivery FROM mail WHERE id='passive-fyi'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "passive"
        );

        // If actual work arrives, the missing fixture launcher becomes a
        // real wait, but it gets a new grace interval rather than the old
        // idle park age.
        db.execute("INSERT INTO mail(id,recipient,row,body_hash,delivery) VALUES('action','worker','{}','body','admitted')", []).unwrap();
        core.reconcile_parked_workers(later).unwrap();
        let notice_count = |core: &Core| {
            core.receipt
                .database()
                .query_row(
                    "SELECT count(*) FROM mail WHERE id GLOB 'park-overdue:*'",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap()
        };
        assert_eq!(notice_count(&core), 0);
        core.advance(later + super::PARK_GRACE_MS).unwrap();
        core.reconcile_parked_workers(clock.now_ms()).unwrap();
        assert_eq!(notice_count(&core), 1);
    }

    #[test]
    fn parked_worker_alert_waits_for_an_active_job_and_commits_once_after_restart() {
        let (fixture, store) = parked_worker_with_fenced_pull("alert");
        let control = crate::native_lifecycle::spawn_root(&fixture.0, "first").join("control");
        std::fs::create_dir_all(&control).unwrap();
        let turn = json!({"kind":"turn","native_id":"old","turn_id":"park-turn",
            "runtime_instance":"instance","status":"completed","at_ms":NOW-1});
        let handoff = json!({"kind":"seat_handoff","native_id":"old","boundary":"park-turn",
            "runtime_instance":"instance","marker_stamp":"marker","at_ms":NOW});
        std::fs::write(control.join("events.jsonl"), format!("{turn}\n")).unwrap();
        std::fs::write(control.join("seat-events.jsonl"), format!("{handoff}\n")).unwrap();
        let db = &store.connection;
        db.execute(
            "UPDATE sessions SET endpoint=? WHERE native_id='old'",
            [control.join("input.sock").to_str()],
        )
        .unwrap();
        super::put_meta(
            db,
            "snapshot:agents.json",
            &json!({"worker":{"status":"running",
            "native_id":"old","generation":"g1","spawn_request":"first"}}),
        )
        .unwrap();
        crate::jobs::apply(
            db,
            &fixture.0,
            "fixture-job",
            &json!({"op":"job_run","owner":"worker","name":"work",
                "worktree":fixture.0,"argv":["/usr/bin/true"]}),
            "2026-11-28T00:00:00Z",
            None,
        )
        .unwrap();
        db.execute("UPDATE meta SET value=json_set(value,'$.phase','running') WHERE key='detached-job:worker:work'", []).unwrap();
        drop(store);

        let clock = Clock::manual(NOW + 3 * super::PARK_GRACE_MS);
        let open = || Core::open_unticked(&fixture.0, clock.clone(), None, false, false).unwrap();
        let notices = |core: &Core| {
            let mut query = core.receipt.database().prepare(
                "SELECT json_extract(row,'$.text') FROM mail WHERE recipient='lead' AND id GLOB 'park-overdue:*'",
            ).unwrap();
            query
                .query_map([], |record| record.get::<_, String>(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        let mut core = open();
        core.reconcile_parked_workers(clock.now_ms()).unwrap();
        assert!(notices(&core).is_empty());
        let waiting: bool = core.receipt.database().query_row(
            "SELECT EXISTS(SELECT 1 FROM meta WHERE key GLOB 'park-intent:*' AND json_extract(value,'$.reason')='active_job')",
            [], |record| record.get(0),
        ).unwrap();
        assert!(waiting);
        drop(core);

        let mut core = open();
        core.hold(true).unwrap();
        let db = core.receipt.database();
        db.execute_batch(r#"
            UPDATE meta SET value=json_set(value,'$.phase','exited') WHERE key='detached-job:worker:work';
            INSERT INTO mail(id,recipient,row,body_hash,delivery)
                VALUES('job:finished','worker','{}','result','admitted');
        "#).unwrap();
        let ready = clock.now_ms();
        core.reconcile_parked_workers(ready).unwrap();
        core.advance(ready + super::PARK_GRACE_MS - 1).unwrap();
        core.reconcile_parked_workers(clock.now_ms()).unwrap();
        assert!(notices(&core).is_empty());
        core.advance(ready + super::PARK_GRACE_MS).unwrap();
        core.reconcile_parked_workers(clock.now_ms()).unwrap();
        core.receipt
            .database()
            .execute("DELETE FROM meta WHERE key GLOB 'park-overdue:*'", [])
            .unwrap();
        drop(core);

        let mut core = open();
        core.hold(false).unwrap();
        core.reconcile_parked_workers(clock.now_ms()).unwrap();
        drop(core);

        let mut core = open();
        core.reconcile_parked_workers(clock.now_ms()).unwrap();
        core.hold(true).unwrap();
        core.reconcile_parked_workers(clock.now_ms()).unwrap();
        let messages = notices(&core);
        assert_eq!(messages.len(), 2);
        assert!(
            messages
                .iter()
                .any(|msg| msg.contains("worker") && msg.contains("hold"))
        );
        assert!(messages.iter().any(|msg| msg.contains("worker") && msg.contains("refresh_native_config_required")));
        let alarms: i64 = core
            .receipt
            .database()
            .query_row(
                "SELECT count(*) FROM events WHERE kind='park_overdue'",
                [],
                |record| record.get(0),
            )
            .unwrap();
        assert_eq!(alarms, 2);
    }
}
