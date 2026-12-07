//! Durable per-turn Claude admission. A usage read sends no model prompt.
use crate::{
    Error, Result, claude_policy,
    commands::{meta, put_meta, text},
    hash,
};
use rusqlite::{Connection, TransactionBehavior};
use serde_json::{Value, json};
use std::collections::BTreeSet;

pub(super) const SAMPLE: &str = "snapshot:claude-usage.json";
pub(super) fn subscription_rest(capacity: &Value) -> bool {
    matches!(
        capacity["paused_reason"].as_str(),
        Some("Claude weekly limit" | "Claude 5-hour limit" | "Claude session limit")
    )
}

fn key(mail: &str, native: &str) -> String {
    format!("claude-wake:{}", hash(&json!([mail, native]).to_string()))
}
fn epoch_key(native: &str) -> String {
    format!("claude-wake-epoch:{}", hash(native))
}
fn epoch(c: &Connection, native: &str) -> Result<u64> {
    Ok(meta(c, &epoch_key(native), json!(0))?.as_u64().unwrap_or(0))
}
fn limits(c: &Connection) -> Result<Value> {
    meta(c, "snapshot:claude-limits.json", json!({}))
}
fn open(c: &Connection) -> Result<bool> {
    crew_store::freeze::require_open(c)?;
    let held: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM meta WHERE key='hold' AND value='1')",
        [],
        |r| r.get(0),
    )?;
    Ok(!held && meta(c, "snapshot:capacity.json", json!({}))?["paused"] != true)
}
pub(super) fn record(c: &Connection, sample: &Value, ms: i64) -> Result<()> {
    if !claude_policy::valid_sample(sample, ms) {
        return Err("claude_usage_observation".into());
    }
    let previous = meta(c, SAMPLE, Value::Null)?;
    if sample["observed_at"].as_f64().unwrap() >= previous["observed_at"].as_f64().unwrap_or(0.) {
        put_meta(c, SAMPLE, sample)?;
        put_meta(
            c,
            "claude-usage-refresh",
            &json!({"at_ms":ms,"ok":true,"observed_at":sample["observed_at"]}),
        )?;
    }
    Ok(())
}
pub(super) fn decision(c: &Connection, ms: i64) -> Result<Value> {
    Ok(claude_policy::evaluate_observation(
        &meta(c, SAMPLE, Value::Null)?,
        &limits(c)?,
        &meta(c, "claude-usage-refresh", Value::Null)?,
        ms,
    ))
}

pub(super) fn spawn_model(
    c: &Connection,
    spawn: &Value,
    explicit: Option<&str>,
    ms: i64,
) -> Result<Value> {
    let sample = meta(c, SAMPLE, Value::Null)?;
    if spawn["claude_sample_sha256"] != hash(&sample.to_string()) {
        return Err("claude_usage_required".into());
    }
    let limits = limits(c)?;
    let policy = claude_policy::evaluate_observation(
        &sample,
        &limits,
        &meta(c, "claude-usage-refresh", Value::Null)?,
        ms,
    );
    if let Some(model) = explicit
        && let Some(block) = claude_policy::native_block(
            &sample,
            &limits,
            model,
            policy["refresh_failed"] == true,
            ms,
        )
    {
        let message = format!("Claude subscription model {model} cannot start. {block}.");
        crate::native_lifecycle::spawn_notice(c, spawn, &message, ms)?;
        return Ok(json!({"outcome":"refused","reason":"claude_admission_held",
            "model":model,"message":message,"spawn_request":spawn["spawn_request"]}));
    }
    let selected = if explicit == Some(claude_policy::SONNET) {
        claude_policy::SONNET
    } else {
        let governed = policy["model"]
            .as_str()
            .ok_or_else(|| Error::from("claude_admission_held"))?;
        explicit.unwrap_or(governed)
    };
    Ok(json!({"outcome":"claude_spawn_ready","model":selected,"policy":policy}))
}

// The trigger has yet to be routed to a successor for its own usage read.
// Only an observed exhaustion or provider limit can block retirement here.
pub(super) fn park_model_blocked(c: &Connection, model: &str, ms: i64) -> Result<bool> {
    Ok(
        claude_policy::outage_block(&meta(c, SAMPLE, Value::Null)?, &limits(c)?, model, ms)
            .is_some(),
    )
}

/// Refuse before writing the launch brief. Core applies the same policy again
/// in the transaction that admits the spawn.
pub(super) fn preflight_claude_spawn(
    c: &Connection,
    id: &str,
    body: &Value,
    ms: i64,
) -> Result<Value> {
    let name = text(body, "name")?;
    let parent = text(body, "parent")?;
    crate::commands::name(name)?;
    crate::commands::name(parent)?;
    let request = text(body, "spawn_request")?;
    if id.strip_prefix("preflight:") != Some(request)
        || request.strip_prefix("spawn:").is_none_or(str::is_empty)
    {
        return Err("spawn_request".into());
    }
    if !open(c)? {
        return Err("claude_admission_held".into());
    }
    let policy = meta(c, &crew_store::model_policy::key(name), Value::Null)?;
    let explicit = crate::commands::native_policy_model(&policy, "claude")?;
    if explicit.is_some_and(|(backend, _)| backend != "claude") {
        return Err("spawn_model_policy_changed".into());
    }
    spawn_model(c, body, explicit.map(|(_, model)| model), ms)
}
fn permit(c: &Connection, row: &Value, native: &str, model: &str, ms: i64) -> Result<bool> {
    if row["native_id"] != native || row["model"] != model {
        return Ok(false);
    }
    // A claimed id stays fenced, and its possible first input still checks
    // for applicable quota limits. Receipt readback is independent.
    let bound = row["stage"] == "claimed"
        || (row["stage"] == "ready" && row["epoch"].as_u64() == Some(epoch(c, native)?));
    if !bound {
        return Ok(false);
    }
    let failed = meta(c, "claude-usage-refresh", Value::Null)?["ok"] == false;
    let limits = limits(c)?;
    Ok(
        claude_policy::native_block(&meta(c, SAMPLE, Value::Null)?, &limits, model, failed, ms)
            .is_none()
            && (failed
                || (row["usage_failed"] != true
                    && claude_policy::native_block(&row["sample"], &limits, model, false, ms)
                        .is_none())),
    )
}
/// Payload release belongs to the already admitted turn. Do not replace its
/// exact actionable mail with another queued item. A parked successor's
/// bootstrap is context for its exact triggering mail, not another task;
/// refresh::RefreshGate binds it to that mail's admission.
pub(super) fn body_claimed(c: &Connection, mail: &str, native: &str, model: &str) -> Result<bool> {
    let row = meta(c, &key(mail, native), Value::Null)?;
    Ok(row["stage"] == "claimed"
        && row["mail_id"] == mail
        && row["native_id"] == native
        && row["model"] == model)
}

pub(super) fn ready(
    c: &Connection,
    mail: &str,
    native: &str,
    model: &str,
    ms: i64,
) -> Result<bool> {
    Ok(open(c)?
        && permit(
            c,
            &meta(c, &key(mail, native), Value::Null)?,
            native,
            model,
            ms,
        )?)
}
/// Select one mail needing an observation per native generation. Claims and
/// backoff for older mail leave later mail eligible for an observation.
pub(super) fn targets(c: &Connection, ms: i64) -> Result<Vec<Value>> {
    let mut q = c.prepare(
        "SELECT m.id,s.native_id,json_extract(s.spec,'$.model') FROM mail m
         JOIN mail_routes r ON r.recipient=m.recipient
         JOIN sessions s ON s.native_id=r.native_id AND s.endpoint=r.endpoint AND s.state='running'
         LEFT JOIN task_policy t ON t.id=m.task_id
         LEFT JOIN wakes w ON w.id='wake:'||m.id AND w.native_id=s.native_id AND w.endpoint=s.endpoint
         WHERE json_extract(s.spec,'$.provider')='claude'
           AND coalesce(json_extract(json_extract(s.spec,'$.environment.CREW_NATIVE_CONFIG'),'$.claude_api'),0)=0
           AND m.recipient!='concierge' AND m.delivery='admitted' AND m.read_at IS NULL
           AND NOT EXISTS(SELECT 1 FROM meta WHERE key='mail-output:'||m.id)
           AND (m.task_id IS NULL OR t.mail_eligible)
           AND w.delivered_at IS NULL
         ORDER BY m.rowid",
    )?;
    let rows = q.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for row in rows {
        let (mail, native, model) = row?;
        if seen.contains(&native)
            || !crate::refresh::refresh_gate(c, &native)?.wake_allowed(c, &native, &mail)?
        {
            continue;
        }
        let row = meta(c, &key(&mail, &native), Value::Null)?;
        if permit(c, &row, &native, &model, ms)? || row["retry_after_ms"].as_i64().unwrap_or(0) > ms
        {
            continue;
        }
        seen.insert(native.clone());
        out.push(
            json!({"mail_id":mail,"native_id":native,"model":model,"epoch":epoch(c,&native)?}),
        );
        if out.len() == 128 {
            break;
        }
    }
    Ok(out)
}
pub(super) fn claim(
    c: &mut Connection,
    mail: &str,
    native: &str,
    model: &str,
    ms: i64,
) -> Result<bool> {
    let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !open(&tx)? {
        return Ok(false);
    }
    let identity = key(mail, native);
    let mut row = meta(&tx, &identity, Value::Null)?;
    if !permit(&tx, &row, native, model, ms)? {
        return Ok(false);
    }
    if row["stage"] != "claimed" {
        let next = epoch(&tx, native)?
            .checked_add(1)
            .ok_or_else(|| Error::from("claude_epoch"))?;
        put_meta(&tx, &epoch_key(native), &json!(next))?;
        row["stage"] = json!("claimed");
        row["claimed_ms"] = json!(ms);
        put_meta(&tx, &identity, &row)?;
    }
    tx.commit()?;
    Ok(true)
}
pub(super) fn observed(c: &Connection, body: &Value, at: &str, ms: i64) -> Result<Value> {
    let mut job = Value::Null;
    let mut job_key = None;
    if let Some(identity) = body["job_id"].as_str() {
        let name = format!("maintenance-job:{identity}");
        job = meta(c, &name, Value::Null)?;
        if job["kind"] != "claude-usage" || job["stage"] != "dispatched" {
            return Err("claude_usage_job".into());
        }
        if !job["usage_complete_ms"].is_null() {
            return Ok(json!({"outcome":"claude_usage","replay":true,"policy":decision(c,ms)?}));
        }
        job_key = Some(name);
    }
    let sample = &body["sample"];
    let before_job = job["dispatched_ms"].as_i64().is_some_and(|started| {
        sample["observed_at"]
            .as_f64()
            .is_none_or(|v| v * 1000. + 999. < started as f64)
    });
    let failed =
        body["error"] == "refresh_failed" || before_job || !claude_policy::valid_sample(sample, ms);
    if !failed {
        record(c, sample, ms)?;
    }
    let sample = meta(c, SAMPLE, Value::Null)?;
    let isolated_failure =
        failed && !sample.is_null() && meta(c, "claude-usage-refresh", Value::Null)?["ok"] == true;
    put_meta(
        c,
        "claude-usage-refresh",
        &json!({"at_ms":ms,"ok":!failed,"observed_at":sample["observed_at"]}),
    )?;
    let policy = decision(c, ms)?;
    if let Some(rows) = job["claude_wakes"].as_array() {
        let limits = limits(c)?;
        for target in rows {
            let mail = text(target, "mail_id")?;
            let native = text(target, "native_id")?;
            let model = text(target, "model")?;
            let identity = key(mail, native);
            let existing = meta(c, &identity, Value::Null)?;
            let claimed = existing["stage"] == "claimed";
            let block = claude_policy::native_block(&sample, &limits, model, failed, ms);
            let ready = block.is_none() && target["epoch"].as_u64() == Some(epoch(c, native)?);
            let mut row = if claimed { existing } else { target.clone() };
            row["stage"] = json!(if claimed {
                "claimed"
            } else if ready {
                "ready"
            } else {
                "waiting"
            });
            row["sample"] = sample.clone();
            row["checked_ms"] = json!(ms);
            row["usage_failed"] = json!(failed);
            row["reason"] = json!(block.as_deref().unwrap_or("admitted"));
            row["retry_after_ms"] = json!(ms + 60_000);
            put_meta(c, &identity, &row)?;
        }
    }
    if let Some(key) = job_key {
        job["usage_complete_ms"] = json!(ms);
        job["usage_failed"] = json!(failed);
        put_meta(c, &key, &job)?;
    }
    if body["admit"] == true && !open(c)? {
        return Err("claude_admission_held".into());
    }
    // One missed reading after a good one is common during startup. Keep the
    // failure visible in limits and admission, and notify if the next read also fails.
    if !isolated_failure {
        crate::governors::claude_pace(c, at, ms)?;
    }
    Ok(
        json!({"outcome":"claude_usage","policy":policy,"sample_sha256":hash(&sample.to_string()),"refresh_failed":failed}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use claude_policy::{MYTHOS, OPUS, SONNET};

    #[test]
    fn hourly_capture_flaps_do_not_mail_lead() {
        let mut c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE meta(key TEXT PRIMARY KEY,value TEXT);
             CREATE TABLE mail(id TEXT PRIMARY KEY,recipient TEXT,row TEXT,body_hash TEXT,delivery TEXT);
             CREATE TABLE events(seq INTEGER PRIMARY KEY,at TEXT,kind TEXT,metadata TEXT);",
        )
        .unwrap();
        let start = 1_700_000_000_000;
        // Establish a baseline, replay three hourly ticks, then check sustained failure and recovery.
        for (hour, failed, expected_mails) in [
            (0, false, 1),
            (1, true, 1),
            (2, false, 1),
            (3, true, 1),
            (4, true, 2),
            (5, false, 3),
        ] {
            let ms = start + hour * 3_600_000;
            let now = ms / 1000;
            let job_id = format!("usage-{hour}");
            let tx = c.transaction().unwrap();
            put_meta(
                &tx,
                &format!("maintenance-job:{job_id}"),
                &json!({"kind":"claude-usage","stage":"dispatched","dispatched_ms":ms}),
            )
            .unwrap();
            let body = if failed {
                json!({"job_id":job_id,"error":"refresh_failed"})
            } else {
                json!({"job_id":job_id,"sample":{"source":"Claude Code /usage","observed_at":now,"buckets":{
                    "session":{"used":10,"resets_at":now+4*3600,"period_seconds":18000},
                    "weekly":{"used":20,"resets_at":now+3*86400,"period_seconds":604800},
                    "fable":{"used":22,"resets_at":now+3*86400,"period_seconds":604800}
                }}})
            };
            let at = crate::stamp(ms).unwrap();
            let result = observed(&tx, &body, &at, ms).unwrap();
            assert_eq!(result["refresh_failed"], failed);
            tx.commit().unwrap();
            let mails: i64 = c
                .query_row(
                    "SELECT count(*) FROM mail WHERE recipient='lead'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(mails, expected_mails, "hour {hour}");
            println!("hour +{hour} refresh_failed={failed} total_lead_mail={mails}");
        }
    }

    #[test]
    fn sonnet_wake_uses_shared_allowance_and_keeps_the_exact_claim() {
        let mut c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE meta(key TEXT PRIMARY KEY,value TEXT);
             CREATE TABLE mail(id TEXT PRIMARY KEY,recipient TEXT,row TEXT,body_hash TEXT,delivery TEXT);
             CREATE TABLE events(seq INTEGER PRIMARY KEY,at TEXT,kind TEXT,metadata TEXT);",
        ).unwrap();
        let ms = 1_700_000_000_000;
        let now = ms / 1000;
        let sample = json!({"source":"Claude Code /usage","observed_at":now,"buckets":{
            "session":{"used":0,"resets_at":now+300,"period_seconds":18000},
            "weekly":{"used":10,"resets_at":now+3600,"period_seconds":604800},
            "fable":{"used":15,"resets_at":now+3600,"period_seconds":604800}
        }});
        put_meta(
            &c,
            "maintenance-job:sonnet",
            &json!({"kind":"claude-usage","stage":"dispatched","dispatched_ms":ms,
                "claude_wakes":[{"mail_id":"addressed","native_id":"native-sonnet","model":SONNET,"epoch":0}]}),
        ).unwrap();
        let result = observed(
            &c,
            &json!({"job_id":"sonnet","sample":sample}),
            "2023-11-14T22:13:20Z",
            ms,
        )
        .unwrap();
        assert_eq!(result["policy"]["model"], OPUS);
        assert!(!claim(&mut c, "addressed", "native-sonnet", OPUS, ms).unwrap());
        assert!(claim(&mut c, "addressed", "native-sonnet", SONNET, ms).unwrap());
        put_meta(
            &c,
            "snapshot:claude-limits.json",
            &json!({"opus":{"until":now+60}}),
        )
        .unwrap();
        assert!(ready(&c, "addressed", "native-sonnet", SONNET, ms).unwrap());
        put_meta(
            &c,
            "snapshot:claude-limits.json",
            &json!({"weekly":{"until":now+60}}),
        )
        .unwrap();
        assert!(!ready(&c, "addressed", "native-sonnet", SONNET, ms).unwrap());
        assert!(body_claimed(&c, "addressed", "native-sonnet", SONNET).unwrap());
        assert!(!body_claimed(&c, "other", "native-sonnet", SONNET).unwrap());
    }

    #[test]
    fn failed_maintenance_read_allows_a_bound_native_wake_until_a_real_limit() {
        let mut c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE meta(key TEXT PRIMARY KEY,value TEXT);
             CREATE TABLE mail(id TEXT PRIMARY KEY,recipient TEXT,row TEXT,body_hash TEXT,delivery TEXT);
             CREATE TABLE events(seq INTEGER PRIMARY KEY,at TEXT,kind TEXT,metadata TEXT);",
        ).unwrap();
        let ms = 1_700_000_000_000;
        put_meta(
            &c,
            "maintenance-job:fixture",
            &json!({
                "kind":"claude-usage","stage":"dispatched","dispatched_ms":ms,
                "claude_wakes":[
                    {"mail_id":"bound","native_id":"native","model":MYTHOS,"epoch":0},
                    {"mail_id":"wrong-epoch","native_id":"native","model":MYTHOS,"epoch":1}
                ]
            }),
        )
        .unwrap();
        let result = observed(
            &c,
            &json!({"job_id":"fixture","error":"refresh_failed"}),
            "2023-11-14T22:13:20Z",
            ms,
        )
        .unwrap();
        assert_eq!(result["policy"]["model"], OPUS);
        assert_eq!(result["refresh_failed"], true);
        assert!(!ready(&c, "wrong-epoch", "native", MYTHOS, ms).unwrap());
        assert!(!claim(&mut c, "bound", "native", OPUS, ms).unwrap());
        assert!(claim(&mut c, "bound", "native", MYTHOS, ms).unwrap());
        assert!(body_claimed(&c, "bound", "native", MYTHOS).unwrap());
        assert_eq!(epoch(&c, "native").unwrap(), 1);
        assert!(!ready(&c, "wrong-epoch", "native", MYTHOS, ms).unwrap());

        put_meta(
            &c,
            "snapshot:claude-limits.json",
            &json!({"mythos":{"until":ms / 1000 + 60}}),
        )
        .unwrap();
        assert!(!ready(&c, "bound", "native", MYTHOS, ms).unwrap());
        assert!(body_claimed(&c, "bound", "native", MYTHOS).unwrap());
    }
}
