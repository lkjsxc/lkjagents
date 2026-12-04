//! Fresh lead conversations are a drained, durable native lifetime transition.
use super::{Core, Error, Result, hash, stamp};
use crate::{
    commands::{meta, put_meta, text},
    launch::Config,
    units::Unit,
};
use crew_session::LaunchSpec;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};

fn key(native: &str) -> String {
    format!("native-policy:refresh:{}", hash(native))
}

fn refresh_work_unsettled(c: &Connection, native: &str) -> rusqlite::Result<bool> {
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

impl Core {
    pub(crate) fn native_retired(&self, native: &str) -> Result<bool> {
        Ok(!meta(
            self.receipt.database(),
            &format!("native-retired:{}", hash(native)),
            Value::Null,
        )?
        .is_null())
    }

    // Old lifetimes may only finish work whose wake was already committed.
    // The new lifetime reads its durable bootstrap before any waiting work.
    pub(crate) fn refresh_gate(&self, native: &str) -> Result<(bool, Option<String>)> {
        let c = self.receipt.database();
        let old = !meta(c, &key(native), Value::Null)?.is_null();
        let generation: Option<String> = c
            .query_row(
                "SELECT generation FROM sessions WHERE native_id=?",
                [native],
                |r| r.get(0),
            )
            .optional()?;
        let plan: Option<String> = c.query_row(
            "SELECT value FROM meta WHERE key GLOB 'native-policy:refresh:*' AND json_extract(value,'$.next_generation')=? AND json_extract(value,'$.state') IN ('launching','bootstrapping')",
            [generation], |r| r.get(0)).optional()?;
        let bootstrap = if let Some(raw) = plan {
            let row: Value =
                serde_json::from_str(&raw).map_err(|_| Error::from("refresh_state"))?;
            let id = text(&row, "bootstrap_id")?;
            let consumed: bool = c.query_row(
                "SELECT EXISTS(SELECT 1 FROM attempts WHERE mail_id=? AND native_id=? AND state='consumed')",
                params![id, native], |r| r.get(0))?;
            if consumed { None } else { Some(id.to_owned()) }
        } else {
            None
        };
        Ok((old, bootstrap))
    }

    pub(crate) fn refresh_mail_allowed(&self, native: &str, mid: &str) -> Result<bool> {
        let (old, bootstrap) = self.refresh_gate(native)?;
        if bootstrap.as_deref().is_some_and(|id| id != mid) {
            return Ok(false);
        }
        if !old {
            return Ok(true);
        }
        Ok(self.receipt.database().query_row(
            "SELECT EXISTS(SELECT 1 FROM wakes WHERE id='wake:'||? AND native_id=?)",
            params![mid, native],
            |r| r.get(0),
        )?)
    }

    pub(crate) fn maintain_lead_refresh(&mut self, config: Option<&Config>) -> Result<()> {
        let c = self.receipt.database();
        let blocked: bool = c.query_row(
            "SELECT EXISTS(SELECT 1 FROM meta WHERE (key='hold' AND value='1') OR (key='snapshot:capacity.json' AND json_extract(value,'$.paused')=1) OR (key='automation-config' AND json_extract(value,'$.workspace_open')=0))",
            [], |r| r.get(0))?;
        if blocked || self.is_frozen()? {
            return Ok(());
        }
        let plans: Vec<String> = {
            let mut query = c.prepare("SELECT value FROM meta WHERE key GLOB 'native-policy:refresh:*' AND json_extract(value,'$.state')!='complete' ORDER BY key LIMIT 128")?;
            query
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        for raw in plans {
            let mut row: Value =
                serde_json::from_str(&raw).map_err(|_| Error::from("refresh_state"))?;
            let native = text(&row, "native_id")?.to_owned();
            let result = config
                .ok_or_else(|| Error::from("refresh_native_config_required"))
                .and_then(|config| self.refresh_step(config, &mut row));
            if let Err(error) = result {
                if ["storage", "clock", "clock_regressed"].contains(&error.reason.as_str()) {
                    return Err(error);
                }
                self.alarm("lead_refresh_waiting", &native, &error.reason)?;
            }
        }
        Ok(())
    }

    fn refresh_step(&mut self, config: &Config, row: &mut Value) -> Result<()> {
        let native = text(row, "native_id")?.to_owned();
        let phase = text(row, "state")?.to_owned();
        let ms = self.clock.now_ms();
        if phase == "requested" {
            let saved: String = self.receipt.database().query_row(
                "SELECT spec FROM sessions WHERE native_id=? AND recipient='lead' AND state='running'",
                [&native], |r| r.get(0)).optional()?.ok_or_else(|| Error::from("refresh_native_not_running"))?;
            let spec: LaunchSpec =
                serde_json::from_str(&saved).map_err(|_| Error::from("refresh_spec"))?;
            if spec.provider != "codex" || spec.mode != "never/danger-full-access" {
                return Err("refresh_provider".into());
            }
            let old_config: Value = serde_json::from_str(
                spec.environment
                    .get("CREW_NATIVE_CONFIG")
                    .ok_or_else(|| Error::from("refresh_runtime_pin"))?,
            )
            .map_err(|_| Error::from("refresh_runtime_pin"))?;
            if old_config["runtime_sha256"] != config.codex_sha256 {
                return Err("refresh_runtime_pin".into());
            }
            for name in ["common.md", "lead.md"] {
                if !config.adapter_root.join("charters").join(name).is_file() {
                    return Err("refresh_charter_missing".into());
                }
            }
            if !config.lead_notes.is_file()
                || std::fs::canonicalize(&config.lead_notes).ok().as_ref()
                    != Some(&config.lead_notes)
            {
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
            if refresh_work_unsettled(self.receipt.database(), &native)? {
                return Err("refresh_work_unsettled".into());
            }
            let unit_name = format!("{}.service", spec.unit);
            let unit: Unit = serde_json::from_value(meta(
                self.receipt.database(),
                &format!("unit:{unit_name}"),
                Value::Null,
            )?)
            .map_err(|_| Error::from("refresh_unit_config"))?;
            if unit.name != unit_name || unit.recipient != "lead" {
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
            let kernel =
                unit.refresh_quiescent(holder, native_pid, &health["mcp_worker"], &spec)?;
            let identity = hash(&json!([native, spec.generation]).to_string());
            let request = format!("lead-refresh:{identity}");
            let agents = meta(self.receipt.database(), "snapshot:agents.json", json!({}))?;
            let effort = agents["lead"]["effort"].as_str().unwrap_or("high");
            row["state"] = json!("stopping");
            row["old_generation"] = json!(spec.generation);
            row["old_spec_sha256"] = json!(spec.fingerprint());
            row["unit"] = json!({"name":unit.name,"recipient":unit.recipient,"system":unit.system});
            row["kernel"] = kernel;
            row["spawn_request"] = json!(request);
            row["next_generation"] = json!(format!("g-{}", &identity[..24]));
            row["bootstrap_id"] = json!(format!("{request}:bootstrap"));
            row["model"] = json!(spec.model);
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
            put_meta(
                &tx,
                &format!("unit-stop:{}", unit.name),
                &json!({"reason":"lead_refresh","native_id":native,"request":request}),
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
            if !unit.refresh_stop(&row["kernel"])? {
                return Ok(());
            }
            self.boundary(
                &native,
                &format!("refresh-end:{}", text(row, "spawn_request")?),
                "end",
            )?;
            let request = text(row, "spawn_request")?.to_owned();
            let bootstrap = text(row, "bootstrap_id")?.to_owned();
            let at = stamp(ms)?;
            let body = format!(
                "You are lead, the main orchestrator of this crew. Read {}/common.md and {}/lead.md and {}, then run crew board, pull your addressed mail with the native MCP inbox tool, and act. Use crew spawn for delegation and keep this main conversation. Core completed a refresh of the previous conversation. The lead notes, mailboxes, timers and board hold the state.",
                text(row, "charter_root")?,
                text(row, "charter_root")?,
                text(row, "lead_notes")?,
            );
            let launch = json!({"name":"lead","parent":"concierge","kind":"codex","model":row["model"],
                "cwd":row["cwd"],"effort":row["effort"],"generation":row["next_generation"],
                "status":"admitted","started":at,"spawn_request":request,"refresh_from":native});
            let tx = self
                .receipt
                .database_mut()
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            crew_store::freeze::require_open(&tx)?;
            let mut agents = meta(&tx, "snapshot:agents.json", json!({}))?;
            if !agents["lead"].is_null() {
                put_meta(
                    &tx,
                    &format!("agent-history:lead:{}", hash(&agents["lead"].to_string())),
                    &agents["lead"],
                )?;
            }
            agents["lead"] = launch.clone();
            put_meta(&tx, "snapshot:agents.json", &agents)?;
            put_meta(&tx, &format!("spawn:{request}"), &launch)?;
            let mail =
                json!({"id":bootstrap,"from":"crew-core","to":"lead","text":body,"admitted_at":at});
            tx.execute("INSERT INTO mail(id,recipient,row,body_hash,delivery) VALUES(?,'lead',?,?,'admitted') ON CONFLICT DO NOTHING",
                params![bootstrap, mail.to_string(), hash(&body)])?;
            row["state"] = json!("launching");
            row["stopped_ms"] = json!(ms);
            put_meta(&tx, &key(&native), row)?;
            tx.commit()?;
            return Ok(());
        }
        if !["launching", "bootstrapping"].contains(&phase.as_str()) {
            return Err("refresh_state".into());
        }
        let agents = meta(self.receipt.database(), "snapshot:agents.json", json!({}))?;
        let current = &agents["lead"];
        if current["spawn_request"] != row["spawn_request"] {
            return Err("refresh_spawn_binding".into());
        }
        let Some(next) = current["native_id"].as_str() else {
            return Ok(());
        };
        if next == native {
            return Err("refresh_identity_reused".into());
        }
        let saved: String = self.receipt.database().query_row(
            "SELECT spec FROM sessions WHERE native_id=? AND recipient='lead' AND state='running'", [next],
            |r| r.get(0)).optional()?.ok_or_else(|| Error::from("refresh_new_session"))?;
        let spec: LaunchSpec =
            serde_json::from_str(&saved).map_err(|_| Error::from("refresh_spec"))?;
        if spec.generation != text(row, "next_generation")?
            || spec.model != text(row, "model")?
            || spec.cwd.to_str() != row["cwd"].as_str()
            || spec.mode != "never/danger-full-access"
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
                &format!("lead-refreshed:{}", hash(&native)),
                "lead_refreshed",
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
    use super::{Connection, key, meta, observe, refresh_work_unsettled};
    use serde_json::{Value, json};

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
        assert!(!refresh_work_unsettled(&db, "lead").unwrap());

        db.execute_batch(
            r#"INSERT INTO mail VALUES ('capacity:ordinary','admitted','{"from":"owner"}');
             INSERT INTO wakes VALUES ('wake:capacity:ordinary','lead','sent');"#,
        )
        .unwrap();
        assert!(refresh_work_unsettled(&db, "lead").unwrap());
        db.execute_batch("UPDATE mail SET delivery='consumed' WHERE id='capacity:ordinary';")
            .unwrap();
        assert!(!refresh_work_unsettled(&db, "lead").unwrap());

        db.execute_batch("UPDATE wakes SET delivered_at=NULL WHERE id='wake:timer-notice';")
            .unwrap();
        assert!(refresh_work_unsettled(&db, "lead").unwrap());
        db.execute_batch("UPDATE wakes SET delivered_at='sent' WHERE id='wake:timer-notice';")
            .unwrap();
        for state in ["attempted", "accepted", "uncertain", "consumed"] {
            db.execute("INSERT INTO attempts VALUES ('lead',?)", [state])
                .unwrap();
            assert_eq!(
                refresh_work_unsettled(&db, "lead").unwrap(),
                state != "consumed"
            );
            db.execute("DELETE FROM attempts", []).unwrap();
        }
    }
}
