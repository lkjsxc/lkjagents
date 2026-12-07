//! Project-stream continuation decisions. Browser workers only execute owned actions.
use crate::{
    Result,
    commands::{meta, put_meta, put_stream, stream, text},
    hash,
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

const MAX_AUTO: u64 = 2;

fn active_evidence(row: &Value, ms: i64) -> bool {
    super::stream_commands::verified_live(row, ms)
        || row["beat"]
            .as_str()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .is_some_and(|t| ms.saturating_sub(t.timestamp_millis()) < 20 * 60_000)
}

fn completed(observed: &Value) -> bool {
    observed["ok"] == true
        && observed["state"] == "stopped"
        && observed["turn_state"] == "complete"
        && observed["stop_button"] != true
        && observed["changing"] != true
        && observed["recovering"] != true
        && observed["notices"]
            .as_array()
            .is_none_or(|items| items.is_empty())
}

fn retire(pending: &mut Value, at: &str) {
    if ["needs_stop", "ready"].contains(&pending["stage"].as_str().unwrap_or("")) {
        pending["stage"] = json!("refused");
        pending["settled_at"] = json!(at);
        pending["settled_by"] = json!("completion_not_confirmed");
    }
}

fn held(c: &Connection, row: &Value) -> Result<bool> {
    let global: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM meta WHERE key='hold' AND value='1')",
        [],
        |r| r.get(0),
    )?;
    Ok(global
        || row["hold"] == true
        || meta(c, "snapshot:capacity.json", json!({}))?["paused"] == true)
}
fn notice(
    c: &Connection,
    name: &str,
    row: &Value,
    reason: &str,
    body: &str,
    at: &str,
) -> Result<()> {
    let count = row["continuations"].as_u64().unwrap_or(0);
    let identity = format!(
        "{name}\0{}\0{count}\0{reason}",
        row["url"].as_str().unwrap_or("")
    );
    let id = format!("chatgpt-auto:{}", hash(&identity));
    let parent = row["parent"].as_str().unwrap_or("lead");
    let message = json!({"id":id,"from":"chatgpt-watch","to":parent,"text":body,"admitted_at":at});
    let inserted=c.execute("INSERT INTO mail(id,recipient,row,body_hash,delivery) VALUES(?,?,?,?,'admitted') ON CONFLICT(id) DO NOTHING",
        params![id,parent,message.to_string(),hash(body)])?;
    if inserted == 1 {
        c.execute(
            "INSERT INTO events(at,kind,metadata) VALUES(?,'stream_watch',?)",
            params![
                at,
                json!({"stream":name,"reason":reason,"mail_id":id}).to_string()
            ],
        )?;
    }
    Ok(())
}
pub(super) fn observe(c: &Connection, body: &Value, at: &str, ms: i64) -> Result<Value> {
    let n = text(body, "name")?;
    let mut row = stream(c, n)?;
    let observed = &body["observation"];
    if observed["url"] != row["url"] || body["tracking_id"] != row["tracking_id"] {
        return Err("stream_binding".into());
    }
    if row["state"] != "closed" && crew_store::mail::replacing_conversation(&row) {
        return Ok(
            json!({"outcome":"stream_observed","stream":n,"state":row["state"],"action":null}),
        );
    }
    let observed_ms = observed["observed_at"]
        .as_str()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.timestamp_millis())
        .filter(|t| *t <= ms)
        .unwrap_or(ms);
    // Recovery notices need ordering even when they are not capacity evidence.
    // An older callback cannot overwrite a newer active/recovering observation.
    if row["last_observed_ms"]
        .as_i64()
        .is_some_and(|last| last > observed_ms)
    {
        return Ok(
            json!({"outcome":"stream_observed","stream":n,"state":row["state"],"action":null}),
        );
    }
    if !["closed", "retired"].contains(&row["state"].as_str().unwrap_or("")) {
        super::governors::chatgpt_notices(
            c,
            n,
            &row["mode"],
            &observed["provider_notices"],
            at,
            ms,
        )?;
    }
    row["last_observed_ms"] = json!(observed_ms);
    let watching = body["watch"] == true;
    let previous = row.clone();
    let frozen = ["done", "retired", "closed", "admitted", "unconfirmed"]
        .contains(&previous["state"].as_str().unwrap_or(""))
        || !previous["launch_pending"].is_null();
    let status = if observed["ok"] == true {
        observed["state"].as_str().unwrap_or("unknown")
    } else {
        "unknown"
    };
    row["checked"] = json!(at);
    row["last_check"] = json!(status);
    let complete = completed(observed);
    if !frozen && (status == "working" || complete) {
        row["state"] = json!(status);
    }
    row["check_error"] = json!(
        observed["why"]
            .as_str()
            .unwrap_or("")
            .chars()
            .take(300)
            .collect::<String>()
    );
    if !frozen {
        super::stream_commands::observe_liveness(&mut row, observed, ms);
    }
    row["last_check_complete"] = json!(complete && !active_evidence(&row, ms));
    // Cancel only pre-send reservations, including those left by the retired
    // timeout/unreachable policy. A failed read cannot prove a turn has ended.
    // Do this even on a held stream or a non-watch observation, before admission.
    if !frozen && !row["continuation_request"].is_null() {
        let pending = &row["continuation_request"];
        let key = format!("stream-continuation:{}", text(pending, "id")?);
        let mut saved = meta(c, &key, Value::Null)?;
        if saved["name"] != n || saved["id"] != pending["id"] || saved["url"] != row["url"] {
            return Err("stream_action_binding".into());
        }
        if saved["stage"] == "needs_stop"
            || saved["spent"] == true
            || saved["isolated"] == true
            || row["last_check_complete"] != true
        {
            retire(&mut saved, at);
            put_meta(c, &key, &saved)?;
        }
        row["continuation_request"] = saved;
    }
    let mut action = Value::Null;
    if watching
        && !frozen
        && !held(c, &row)?
        && row["last_check_complete"] == true
        && !super::stream_mail::waiting(c, n, &row)?
    {
        let pending = &row["continuation_request"];
        if !pending.is_null()
            && !["confirmed", "refused"].contains(&pending["stage"].as_str().unwrap_or(""))
        {
            if pending["stage"] == "ready" {
                action = json!("continue");
            }
        } else if previous["last_check"] == "stopped" && previous["last_check_complete"] == true {
            if super::stream_commands::fenced(c, n, &row)? {
                return Err("stream_dispatch_fenced".into());
            }
            let count = row["continuations"].as_u64().unwrap_or(0);
            if row["prompt"].as_str().is_none_or(|s| s.is_empty()) || count >= MAX_AUTO {
                notice(
                    c,
                    n,
                    &row,
                    "blocked",
                    &format!(
                        "ChatGPT stream {n} stopped and was not continued. Check its prompt or rearm its continuation limit."
                    ),
                    at,
                )?;
            } else {
                let mut serial = row["continuation_request"]["serial"].as_u64().unwrap_or(0);
                // A retrack can revisit the same URL after clearing the old projection.
                // Keep the historical attempt key permanently bound to its first action.
                row["continuation_request"] = loop {
                    let identity = hash(&json!([n, row["url"], count, serial]).to_string());
                    let pending = json!({"id":identity,"name":n,"url":row["url"],"count":count,
                        "stage":"ready","serial":serial,"requested_at":at});
                    let inserted = c.execute(
                        "INSERT INTO meta(key,value) VALUES(?,?) ON CONFLICT(key) DO NOTHING",
                        params![
                            format!("stream-continuation:{identity}"),
                            pending.to_string()
                        ],
                    )?;
                    if inserted == 1 {
                        break pending;
                    }
                    serial = serial.checked_add(1).ok_or("stream_action_serial")?;
                };
                action = json!("continue");
            }
        }
    }
    put_stream(c, n, &row)?;
    Ok(
        json!({"outcome":"stream_observed","stream":n,"state":row["state"],"action":action,
        "action_id":row["continuation_request"]["id"]}),
    )
}

pub(super) fn adopt_continuation(
    row: &mut Value,
    pending: &Value,
    url: &str,
    at: &str,
) -> Result<()> {
    text(row, "url")?;
    let mut old = row.clone();
    old.as_object_mut().unwrap().remove("history");
    let mut history = row["history"].as_array().cloned().unwrap_or_default();
    history.push(old);
    // A continuation carries the same assignment into a new provider tracking
    // lifetime. Retain the original row and make the inherited checkout explicit.
    if row["checkout_lifetime"]["field"] == "tracking_id"
        && row["checkout_lifetime"]["id"] == row["tracking_id"]
        && row["checkout"].is_string()
    {
        row["checkout_inherited_from"] = row["tracking_id"].clone();
        row["checkout_lifetime"]["id"] = pending["id"].clone();
    } else {
        for field in [
            "checkout",
            "checkout_lifetime",
            "checkout_source",
            "checkout_recorded_at",
            "checkout_inherited_from",
        ] {
            row.as_object_mut().unwrap().remove(field);
        }
    }
    row["history"] = json!(history);
    row["url"] = json!(url);
    row["state"] = json!("working");
    row["continuations"] = json!(pending["count"].as_u64().unwrap_or(0) + 1);
    row["started"] = json!(at);
    row["tracking_id"] = pending["id"].clone();
    row["checked"] = Value::Null;
    row["last_check"] = Value::Null;
    row["last_check_complete"] = Value::Null;
    row["check_error"] = json!("");
    for field in [
        "beat",
        "liveness",
        "last_observed_ms",
        "continuation_request",
        "pending_url",
        "mail_lifetime",
        "mail_user_message_id",
        "mail_turns",
        "mail_check",
    ] {
        row.as_object_mut().unwrap().remove(field);
    }
    Ok(())
}

pub(super) fn apply(c: &Connection, body: &Value, at: &str, ms: i64) -> Result<Value> {
    let n = text(body, "name")?;
    let action_id = text(body, "action_id")?;
    let key = format!("stream-continuation:{action_id}");
    let mut pending = meta(c, &key, Value::Null)?;
    if pending["name"] != n || pending["id"] != action_id {
        return Err("stream_action_binding".into());
    }
    let op = text(body, "op")?;
    let cache = match op {
        "stream_stop_result" => Some(("stop_result_hash", "stop_response")),
        "stream_continue_result" => Some(("result_hash", "response")),
        _ => None,
    };
    if let Some((fingerprint, response)) = cache
        && !pending[fingerprint].is_null()
    {
        if pending[fingerprint] != hash(&body["result"].to_string()) {
            return Err("stream_result_conflict".into());
        }
        return Ok(pending[response].clone());
    }
    if op == "stream_continue_result" && !pending["readback"].is_null() {
        let response = json!({"outcome":"continuation_result","state":pending["readback"]["state"],"stage":"confirmed"});
        pending["result_hash"] = json!(hash(&body["result"].to_string()));
        pending["response"] = response.clone();
        put_meta(c, &key, &pending)?;
        return Ok(response);
    }
    if op == "stream_continue"
        && ["attempted", "uncertain", "confirmed", "refused"]
            .contains(&pending["stage"].as_str().unwrap_or(""))
    {
        // A historical grant is never a second authorization to click.
        return Ok(
            json!({"outcome":"continuation_dispatch","permit":false,"action_id":action_id,"name":n}),
        );
    }
    let mut row = stream(c, n)?;
    if row["continuation_request"]["id"] != action_id || pending["url"] != row["url"] {
        return Err("stream_action_binding".into());
    }
    let response = match op {
        "stream_stop_result" => {
            if !["needs_stop", "refused"].contains(&pending["stage"].as_str().unwrap_or("")) {
                return Err("stream_action_stage".into());
            }
            // Late pre-cutover stop callbacks retain their acknowledgement but
            // cannot turn an unreachable or recovering conversation into a send.
            retire(&mut pending, at);
            json!({"outcome":"stream_stopped","action":null,"action_id":action_id})
        }
        "stream_continue" => {
            if held(c, &row)? {
                return Err("stream_hold".into());
            }
            if pending["stage"] != "ready" {
                return Err("stream_action_stage".into());
            }
            if row["state"] != "stopped"
                || row["last_check"] != "stopped"
                || row["last_check_complete"] != true
                || pending["spent"] == true
                || pending["isolated"] == true
                || active_evidence(&row, ms)
            {
                retire(&mut pending, at);
                json!({"outcome":"continuation_dispatch","permit":false,"action_id":action_id,"name":n})
            } else {
                let count = row["continuations"].as_u64().unwrap_or(0);
                if count >= MAX_AUTO || pending["count"] != count {
                    return Err("stream_continuation_limit".into());
                }
                if let Some(refusal) =
                    super::stream_commands::capacity_refusal(c, "project", n, ms)?
                {
                    return Ok(refusal);
                }
                pending["stage"] = json!("attempted");
                pending["attempted_at"] = json!(at);
                pending["previous_state"] = json!("stopped");
                row["state"] = json!("unconfirmed");
                json!({"outcome":"continuation_dispatch","permit":true,"action_id":action_id,
                    "name":n,"url":row["url"],"prompt":row["prompt"],"number":count+1,
                    "browser":row["browser"]})
            }
        }
        "stream_continue_result" => {
            let closed = row["state"] == "closed";
            if pending["stage"] != "attempted" || (!closed && row["state"] != "unconfirmed") {
                return Err("stream_action_stage".into());
            }
            let result = &body["result"];
            super::governors::chatgpt_notices(
                c,
                n,
                &row["mode"],
                &result["provider_notices"],
                at,
                ms,
            )?;
            let old = text(&row, "url")?.to_owned();
            let reported = result["url"]
                .as_str()
                .filter(|url| super::stream_commands::conversation_url(url));
            let locator = pending["locator"].as_str().map(str::to_owned);
            if locator.as_deref().is_some_and(|_| {
                reported.is_some_and(|url| {
                    !super::stream_commands::same_conversation(&pending["locator"], url)
                })
            }) || (locator.is_some() && result["sent"] == false)
            {
                return Err("stream_locator_conflict".into());
            }
            let url = reported.or(locator.as_deref());
            if let Some(url) = url.filter(|_| result["sent"] != false) {
                if super::stream_commands::same_conversation(&json!(old), url)
                    || super::stream_commands::conversation_owned_elsewhere(c, n, &row, url)?
                {
                    return Err("stream_locator_binding".into());
                }
            }
            let confirmed = reported.is_some()
                && result["sent"] != false
                && (result["ok"] == true || result["already_submitted"] == true);
            let refused = !confirmed && result["sent"] == false && result["ok"] == false;
            pending["stage"] = json!(if confirmed {
                "confirmed"
            } else if refused {
                "refused"
            } else {
                "uncertain"
            });
            pending["result"] = result.clone();
            pending["settled_at"] = json!(at);
            // A late result settles send evidence without reopening a closed stream.
            if confirmed && !closed {
                let url = url.unwrap();
                adopt_continuation(&mut row, &pending, url, at)?;
                super::stream_commands::record_liveness(
                    &mut row,
                    result["activity"].as_str().unwrap_or(""),
                    &result["observed_at"],
                    ms,
                );
                notice(
                    c,
                    n,
                    &row,
                    "continued",
                    &format!(
                        "ChatGPT stream {n} was continued automatically in a new conversation: {url}."
                    ),
                    at,
                )?;
            } else if refused && !closed {
                row["state"] = json!("stopped");
                notice(
                    c,
                    n,
                    &row,
                    "submit-failed",
                    &format!(
                        "ChatGPT stream {n} stopped; the automatic continuation failed before confirmation."
                    ),
                    at,
                )?;
            } else if !closed {
                row["state"] = json!("unconfirmed");
                row["pending_url"] = json!(url);
                row["check_error"] = json!("automatic send unresolved");
                notice(
                    c,
                    n,
                    &row,
                    "unconfirmed",
                    &format!(
                        "ChatGPT stream {n} has an unresolved continuation. Verify it before sending again."
                    ),
                    at,
                )?;
            }
            json!({"outcome":"continuation_result","state":row["state"],"stage":pending["stage"]})
        }
        _ => return Err("stream_action".into()),
    };
    if let Some((fingerprint, cached)) = cache {
        pending[fingerprint] = json!(hash(&body["result"].to_string()));
        pending[cached] = response.clone();
    }
    if !row["continuation_request"].is_null() {
        row["continuation_request"] = pending.clone();
    }
    put_meta(c, &key, &pending)?;
    put_stream(c, n, &row)?;
    Ok(response)
}
