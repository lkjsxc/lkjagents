//! Addressed ChatGPT mail becomes one fenced prompt in its existing conversation.
//! The continuation journal owns effects; inbox output and provider acceptance are distinct.
use crate::{
    Result,
    commands::{meta, name, put_meta, put_stream, stream, text},
    hash, stream_commands,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

const MAX_BODY: usize = 16 * 1024;
const MAX_PROMPT: usize = 24 * 1024;

fn lifetime(row: &Value) -> &Value {
    row.get("mail_lifetime").unwrap_or(&row["tracking_id"])
}

fn bind_prompt(mail: &mut Value, row: &Value) {
    mail["delivery_route"] = json!("chatgpt_prompt");
    mail["stream_lifetime"] = lifetime(row).clone();
    mail["stream_url"] = row["url"].clone();
}

// Detached jobs can wake an unfinished stream that is waiting for their
// result, but neither a job receipt nor passive mail authorizes new work
// after the stream reports completion. Match the Core job envelope, not
// arbitrary "done" mail (a child completion can itself be actionable).
fn notification(mail: &Value) -> bool {
    matches!(mail["kind"].as_str(), Some("fyi" | "meta"))
        || (mail["from"] == "core"
            && mail["kind"] == "done"
            && mail["id"].as_str().is_some_and(|id| id.starts_with("job:")))
}

pub(super) fn address(c: &Connection, recipient: &str, mail: &mut Value) -> Result<()> {
    if let Some(n) = recipient.strip_prefix("chatgpt:")
        && mail["text"]
            .as_str()
            .is_some_and(|body| body.len() <= MAX_BODY)
    {
        match stream(c, n) {
            Ok(row) if row["state"] == "done" && notification(mail) => {
                mail["delivery_route"] = json!("inbox");
            }
            Ok(row) if route(c, &row).is_ok() => bind_prompt(mail, &row),
            Ok(_) => {}
            Err(error) if error.reason == "stream_missing" => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn route(c: &Connection, row: &Value) -> Result<()> {
    if ["closed", "retired"].contains(&row["state"].as_str().unwrap_or("")) {
        return Err("stream_closed".into());
    }
    if !row["url"]
        .as_str()
        .is_some_and(stream_commands::conversation_url)
        || !row["tracking_id"].is_string()
        || !["project", "xhigh"].contains(&row["mode"].as_str().unwrap_or(""))
        || !["local", "local-extension", "remote"].contains(&row["browser"].as_str().unwrap_or(""))
    {
        return Err("stream_mail_route_unavailable".into());
    }
    let config = meta(c, "automation-config", Value::Null)?;
    if config["enabled"] != true || config["workspace_open"] != true {
        return Err("stream_mail_automation_unavailable".into());
    }
    Ok(())
}

fn held(c: &Connection, row: &Value) -> Result<bool> {
    let global: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM meta WHERE key='hold' AND value='1')",
        [],
        |r| r.get(0),
    )?;
    // Historically every xhigh launch set hold=true to disable automatic recovery.
    // Addressed mail authorizes another turn; only an explicit operator mail hold
    // or a global pause delays that requested work.
    Ok(global
        || row["mail_hold"] == true
        || (row["mode"] != "xhigh" && row["hold"] == true)
        || meta(c, "snapshot:capacity.json", json!({}))?["paused"] == true)
}

fn pending(c: &Connection, n: &str, row: &Value) -> Result<Option<Value>> {
    // Find the durable attempt even if done cleared its replaceable projection.
    let saved: Option<String> = c
        .query_row(
            "SELECT value FROM meta WHERE key GLOB 'stream-continuation:*'
         AND json_extract(value,'$.name')=? AND json_extract(value,'$.purpose')='mail'
         AND json_extract(value,'$.lifetime')=?
         AND json_extract(value,'$.stage') NOT IN ('confirmed','refused') ORDER BY key LIMIT 1",
            params![n, lifetime(row).as_str()],
            |r| r.get(0),
        )
        .optional()?;
    saved
        .map(|s| crew_store::strict::parse(s.as_bytes()).map_err(Into::into))
        .transpose()
}

pub(super) fn probe(c: &Connection, n: &str, row: &Value, ms: i64) -> Result<Option<Value>> {
    let Some(p) = pending(c, n, row)? else {
        return Ok(None);
    };
    if ["closed", "retired"].contains(&row["state"].as_str().unwrap_or(""))
        || !["attempted", "uncertain"].contains(&p["stage"].as_str().unwrap_or(""))
        || stream_commands::attempt_in_flight(&p, ms)
    {
        return Ok(Some(Value::Null));
    }
    let mut response = payload(&p, "mail_reconcile");
    response["kind"] = json!("mail");
    response["attempt"] = p["id"].clone();
    Ok(Some(response))
}

pub(super) fn waiting(c: &Connection, n: &str, row: &Value) -> Result<bool> {
    if ["closed", "retired"].contains(&row["state"].as_str().unwrap_or("")) {
        return Ok(false);
    }
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM mail WHERE recipient=? AND read_at IS NULL
         AND json_extract(row,'$.delivery_route')='chatgpt_prompt' AND json_extract(row,'$.stream_lifetime')=?)",
        params![format!("chatgpt:{n}"), lifetime(row).as_str()], |r| r.get(0))?)
}

// A job may have finished just before done, or been queued by a previous
// Core release. Keep its body and unread status in the inbox, but retire its
// prompt route. Never move mail that already owns an output/attempt fence.
pub(super) fn defer_notifications(c: &Connection, n: &str, row: &Value) -> Result<()> {
    if row["state"] != "done" {
        return Ok(());
    }
    let mut q = c.prepare(
        "SELECT m.row FROM mail m WHERE m.recipient=? AND m.read_at IS NULL
         AND m.task_id IS NULL AND json_extract(m.row,'$.delivery_route')='chatgpt_prompt'
         AND json_extract(m.row,'$.stream_lifetime')=?
         AND NOT EXISTS(SELECT 1 FROM meta WHERE key='mail-output:'||m.id)
         AND NOT EXISTS(SELECT 1 FROM attempts WHERE mail_id=m.id)",
    )?;
    let rows = q
        .query_map(
            params![format!("chatgpt:{n}"), lifetime(row).as_str()],
            |r| r.get::<_, String>(0),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for saved in rows {
        let mail = crew_store::strict::parse(saved.as_bytes())?;
        if notification(&mail) {
            c.execute(
                "UPDATE mail SET row=json_set(row,'$.delivery_route','inbox') WHERE id=?",
                [text(&mail, "id")?],
            )?;
        }
    }
    Ok(())
}

fn notification_batch(c: &Connection, p: &Value) -> Result<bool> {
    let items = p["mail"].as_array().ok_or("stream_mail_batch")?;
    if items.is_empty() {
        return Ok(false);
    }
    for item in items {
        let (saved, task): (String, Option<String>) = c.query_row(
            "SELECT row,task_id FROM mail WHERE id=?",
            [text(item, "id")?],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if task.is_some() || !notification(&crew_store::strict::parse(saved.as_bytes())?) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn queued(c: &Connection, n: &str, row: &Value) -> Result<Vec<Value>> {
    let mut q = c.prepare(
        "SELECT m.row FROM mail m LEFT JOIN task_policy t ON t.id=m.task_id
         WHERE m.recipient=? AND m.delivery='admitted' AND m.read_at IS NULL
         AND json_extract(m.row,'$.delivery_route')='chatgpt_prompt'
         AND json_extract(m.row,'$.stream_lifetime')=?
         AND json_extract(m.row,'$.stream_url')=?
         AND NOT EXISTS(SELECT 1 FROM meta WHERE key='mail-output:'||m.id)
         AND NOT EXISTS(SELECT 1 FROM attempts WHERE mail_id=m.id)
         AND (m.task_id IS NULL OR t.mail_eligible)
         ORDER BY m.rowid LIMIT 16",
    )?;
    let rows = q
        .query_map(
            params![
                format!("chatgpt:{n}"),
                lifetime(row).as_str(),
                row["url"].as_str()
            ],
            |r| r.get::<_, String>(0),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter()
        .map(|s| crew_store::strict::parse(s.as_bytes()).map_err(Into::into))
        .collect()
}

fn available(c: &Connection, item: &Value) -> Result<bool> {
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM mail m LEFT JOIN task_policy t ON t.id=m.task_id
         WHERE m.id=? AND m.read_at IS NULL AND m.delivery='admitted' AND m.body_hash=?
         AND json_extract(m.row,'$.delivery_route')='chatgpt_prompt'
         AND NOT EXISTS(SELECT 1 FROM meta WHERE key='mail-output:'||m.id)
         AND NOT EXISTS(SELECT 1 FROM attempts WHERE mail_id=m.id)
         AND (m.task_id IS NULL OR t.mail_eligible))",
        params![text(item, "id")?, text(item, "body_hash")?],
        |r| r.get(0),
    )?)
}

fn batch_available(c: &Connection, p: &Value) -> Result<bool> {
    for item in p["mail"].as_array().ok_or("stream_mail_batch")? {
        if !available(c, item)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn retire_ready(c: &Connection, p: &mut Value, row: &mut Value, at: &str) -> Result<()> {
    p["stage"] = json!("refused");
    p["settled_by"] = json!("mail_batch_changed");
    p["settled_at"] = json!(at);
    put_meta(c, &format!("stream-continuation:{}", text(p, "id")?), p)?;
    if row["continuation_request"]["id"] == p["id"] {
        row.as_object_mut().unwrap().remove("continuation_request");
        put_stream(c, text(p, "name")?, row)?;
    }
    Ok(())
}

fn payload(p: &Value, action: &str) -> Value {
    json!({"outcome":"stream_mail_waiting","handled":true,"action":action,
        "action_id":p["id"],"url":p["url"],"mode":p["mode"],"browser":p["browser"],
        "message":p["message"],"prompt_sha256":p["prompt_sha256"],"label":p["name"]})
}

fn wait(reason: &str) -> Value {
    json!({"outcome":"stream_mail_waiting","handled":true,"action":null,"reason":reason})
}

pub(super) fn send(c: &Connection, body: &Value, at: &str) -> Result<Value> {
    let to = text(body, "to")?;
    let n = to.strip_prefix("chatgpt:").ok_or("stream_mail_recipient")?;
    name(n)?;
    if n.len() > 32
        || !n.as_bytes()[0].is_ascii_lowercase()
        || !n
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_".contains(&b))
    {
        return Err("stream_mail_route_unavailable".into());
    }
    let id = text(body, "mail_id")?;
    let from = text(body, "from")?;
    let message = text(body, "text")?;
    if [id, from]
        .iter()
        .any(|s| s.len() > 1024 || s.chars().any(char::is_control))
    {
        return Err("address".into());
    }
    if message.len() > MAX_BODY {
        return Err("stream_mail_size".into());
    }
    let kind: crew_store::mail::Kind =
        serde_json::from_value(body["kind"].clone()).map_err(|_| "stream_mail_kind")?;
    let expected_route = if kind.delivery() == "passive" {
        "inbox"
    } else {
        "chatgpt_prompt"
    };
    if kind.delivery() == "passive" && body["task_id"].is_string() {
        return Err("passive_task_mail".into());
    }
    let saved: Option<(String, Option<String>)> = c
        .query_row("SELECT row,task_id FROM mail WHERE id=?", [id], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()?;
    if let Some((saved, task)) = saved {
        let saved = crew_store::strict::parse(saved.as_bytes())?;
        if saved["to"] != to
            || saved["from"] != from
            || saved["sender_conversation"] != body["sender_conversation"]
            || crew_store::mail::original_text(&saved) != Some(message)
            || saved["kind"] != body["kind"]
            || task.as_deref() != body["task_id"].as_str()
        {
            return Err("mail_id_conflict".into());
        }
        let route = if saved["late"] == true {
            "inbox"
        } else {
            expected_route
        };
        if saved["delivery_route"] != route {
            return Err("stream_mail_existing_inbox_route".into());
        }
        return Ok(json!({"outcome":"noop","mail_id":id,"delivery":route}));
    }
    let row = stream(c, n)?;
    let mut mail = json!({"id":id,"to":to,"from":from,"text":message,"kind":kind,"admitted_at":at});
    if body["sender_conversation"].is_string() {
        mail["sender_conversation"] = body["sender_conversation"].clone();
    }
    let delivery = crew_store::mail::classify_delivery(c, &mut mail, kind)?;
    if mail["late"] != true {
        route(c, &row)?;
    }
    if delivery == "passive" {
        mail["delivery_route"] = json!("inbox");
        c.execute(
            "INSERT INTO mail(id,recipient,row,body_hash,delivery,task_id) VALUES(?,?,?,?,?,?)",
            params![
                id,
                to,
                mail.to_string(),
                hash(text(&mail, "text")?),
                delivery,
                body["task_id"].as_str()
            ],
        )?;
        return Ok(json!({"outcome":"queued","mail_id":id,"delivery":"inbox","reason":"passive"}));
    }
    let other_effect: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM meta WHERE (key GLOB 'stream-launch:*' OR key GLOB 'stream-continuation:*')
         AND json_extract(value,'$.name')=? AND json_extract(value,'$.purpose') IS NOT 'mail'
         AND COALESCE(json_extract(value,'$.stage'),'') NOT IN ('confirmed','refused'))",
        [n], |r| r.get(0))?;
    if other_effect {
        return Err("stream_dispatch_fenced".into());
    }
    if let Some(task) = body["task_id"].as_str() {
        let eligible: bool = c.query_row(
            "SELECT EXISTS(SELECT 1 FROM task_policy WHERE id=? AND mail_eligible)",
            [task],
            |r| r.get(0),
        )?;
        if !eligible {
            return Err("stream_mail_task_ineligible".into());
        }
    }
    bind_prompt(&mut mail, &row);
    c.execute("INSERT INTO mail(id,recipient,row,body_hash,delivery,task_id) VALUES(?,?,?,?, 'admitted',?)",
        params![id,to,mail.to_string(),hash(message),body["task_id"].as_str()])?;
    Ok(
        json!({"outcome":"queued","mail_id":id,"delivery":"chatgpt_prompt",
        "reason":if held(c,&row)? {"held"} else {"after_current_turn"},"url":row["url"]}),
    )
}

fn complete(observed: &Value, row: &Value, ms: i64) -> bool {
    let time = observed["observed_at"]
        .as_str()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.timestamp_millis());
    observed["url"] == row["url"]
        && observed["ok"] == true
        && observed["state"] == "stopped"
        && observed["turn_state"] == "complete"
        && observed["stop_button"] != true
        && observed["changing"] != true
        && observed["recovering"] != true
        && observed["notices"].as_array().is_none_or(|a| a.is_empty())
        && time.is_some_and(|t| t <= ms && ms.saturating_sub(t) < 5 * 60_000)
        && (row["mail_user_message_id"].is_null()
            || observed["user_message_id"] == row["mail_user_message_id"])
}

pub(super) fn prepare(c: &Connection, id: &str, body: &Value, at: &str, ms: i64) -> Result<Value> {
    let n = text(body, "name")?;
    let mut row = stream(c, n)?;
    if body["tracking_id"] != row["tracking_id"] {
        return Err("stream_binding".into());
    }
    if ["closed", "retired"].contains(&row["state"].as_str().unwrap_or("")) {
        return Ok(wait("stream_closed"));
    }
    if crew_store::mail::replacing_conversation(&row) {
        return Ok(json!({"outcome":"stream_mail_idle","handled":false}));
    }
    defer_notifications(c, n, &row)?;
    if body["observation"].is_object() {
        let observed_ms = body["observation"]["observed_at"]
            .as_str()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|t| t.timestamp_millis())
            .unwrap_or(ms);
        if row["mail_check"]["observed_ms"]
            .as_i64()
            .is_some_and(|last| last > observed_ms)
        {
            return Ok(wait("stale_observation"));
        }
        super::governors::chatgpt_notices(
            c,
            n,
            &row["mode"],
            &body["observation"]["provider_notices"],
            at,
            ms,
        )?;
        row["mail_check"] = json!({"complete":complete(&body["observation"],&row,ms),"at_ms":ms,"observed_ms":observed_ms});
        put_stream(c, n, &row)?;
    }
    if let Some(mut p) = pending(c, n, &row)? {
        if ["attempted", "uncertain"].contains(&p["stage"].as_str().unwrap_or("")) {
            if stream_commands::attempt_in_flight(&p, ms) {
                return Ok(wait("dispatch_in_flight"));
            }
            return Ok(payload(&p, "mail_reconcile"));
        }
        // A worker may pull an answer while its turn is still active. Before a
        // browser grant, inbox output can win ownership and shrink this batch.
        if !batch_available(c, &p)? {
            retire_ready(c, &mut p, &mut row, at)?;
        } else {
            // Ready reserves a batch, never a browser effect. Recheck completion.
            if body["observation"].is_null() {
                return Ok(payload(&p, "check"));
            }
            return Ok(if row["mail_check"]["complete"] == true {
                payload(&p, "mail")
            } else {
                wait("turn_not_complete")
            });
        }
    }
    let mail = queued(c, n, &row)?;
    if mail.is_empty() {
        return Ok(if waiting(c, n, &row)? {
            wait("mail_not_eligible")
        } else {
            json!({"outcome":"stream_mail_idle","handled":false})
        });
    }
    route(c, &row)?;
    if stream_commands::fenced(c, n, &row)? {
        return Ok(wait("stream_dispatch_fenced"));
    }
    if held(c, &row)? {
        return Ok(wait("held"));
    }
    if body["observation"].is_null() {
        return Ok(json!({"outcome":"stream_mail_waiting","handled":true,"action":"check"}));
    }
    if !complete(&body["observation"], &row, ms) {
        return Ok(wait("turn_not_complete"));
    }
    let identity = hash(id);
    let conversation = crew_store::mail::conversation(&row).ok_or("stream_binding")?;
    let mut message = format!(
        "Crew mail batch {identity} for chatgpt:{n}.\nUse --conversation with the value {conversation} on crew send, done, meta, queue and job run commands from this conversation.\nContinue in this conversation and act on the following addressed messages.\n"
    );
    let mut batch = Vec::new();
    for mail in mail {
        let block = format!(
            "\n[crew mail {} from {}]\n{}\n",
            text(&mail, "id")?,
            text(&mail, "from")?,
            text(&mail, "text")?
        );
        if message.len() + block.len() + 96 > MAX_PROMPT {
            break;
        }
        message.push_str(&block);
        batch.push(json!({"id":mail["id"],"body_hash":hash(text(&mail,"text")?)}));
    }
    if batch.is_empty() {
        return Err("stream_mail_size".into());
    }
    message.push_str(&format!("\n[End of crew mail batch {identity}]"));
    let p = json!({"id":identity,"name":n,"purpose":"mail","stage":"ready","url":row["url"],
        "tracking_id":row["tracking_id"],"lifetime":lifetime(&row),"mode":row["mode"],"browser":row["browser"],
        "message":message,"prompt_sha256":hash(&message),"mail":batch,"requested_at":at});
    put_meta(c, &format!("stream-continuation:{identity}"), &p)?;
    row["continuation_request"] = p.clone();
    put_stream(c, n, &row)?;
    Ok(payload(&p, "mail"))
}

fn journal(c: &Connection, body: &Value) -> Result<(String, Value)> {
    let action = text(body, "action_id")?;
    let key = format!("stream-continuation:{action}");
    let p = meta(c, &key, Value::Null)?;
    if p["id"] != action || p["name"] != body["name"] || p["purpose"] != "mail" {
        return Err("stream_action_binding".into());
    }
    Ok((key, p))
}

pub(super) fn dispatch(c: &Connection, body: &Value, at: &str, ms: i64) -> Result<Value> {
    let (key, mut p) = journal(c, body)?;
    let mut response = payload(&p, "mail");
    response["outcome"] = json!("stream_mail_dispatch");
    response["permit"] = json!(false);
    if p["stage"] != "ready" {
        return Ok(response);
    }
    let n = text(body, "name")?;
    let mut row = stream(c, n)?;
    if row["tracking_id"] != p["tracking_id"] || row["url"] != p["url"] {
        return Err("stream_binding".into());
    }
    route(c, &row)?;
    defer_notifications(c, n, &row)?;
    if !batch_available(c, &p)? {
        retire_ready(c, &mut p, &mut row, at)?;
        return Ok(response);
    }
    if held(c, &row)? {
        return Ok(response);
    }
    if row["mail_check"]["complete"] != true
        || row["mail_check"]["at_ms"]
            .as_i64()
            .is_none_or(|t| ms.saturating_sub(t) > 60_000)
    {
        return Ok(response);
    }
    if let Some(refusal) =
        stream_commands::capacity_refusal(c, row["mode"].as_str().unwrap_or("project"), n, ms)?
    {
        return Ok(refusal);
    }
    for item in p["mail"].as_array().ok_or("stream_mail_batch")? {
        let mid = text(item, "id")?;
        put_meta(
            c,
            &format!("mail-output:{mid}"),
            &json!({"state":"claimed","route":"chatgpt_prompt",
            "mail_id":mid,"recipient":format!("chatgpt:{n}"),"action_id":p["id"],"body_hash":item["body_hash"],"claimed_at":at}),
        )?;
    }
    p["stage"] = json!("attempted");
    p["attempted_at"] = json!(at);
    p["previous_state"] = row["state"].clone();
    row["state"] = json!("unconfirmed");
    row["continuation_request"] = p.clone();
    put_meta(c, &key, &p)?;
    put_stream(c, n, &row)?;
    response["permit"] = json!(true);
    Ok(response)
}

fn confirmed(p: &Value, proof: &Value) -> bool {
    proof["url"] == p["url"]
        && proof["prompt_sha256"] == p["prompt_sha256"]
        && proof["user_message_id"].as_str().is_some_and(|id| {
            !id.is_empty()
                && id.len() <= 128
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        })
}

fn accept(c: &Connection, p: &Value, proof: &Value, at: &str, ms: i64) -> Result<()> {
    let n = text(p, "name")?;
    for item in p["mail"].as_array().ok_or("stream_mail_batch")? {
        let mid = text(item, "id")?;
        let key = format!("mail-output:{mid}");
        let mut claim = meta(c, &key, Value::Null)?;
        if claim["action_id"] != p["id"] || claim["body_hash"] != item["body_hash"] {
            return Err("stream_mail_claimed".into());
        }
        claim["state"] = json!("printed");
        claim["confirmed_at"] = json!(at);
        claim["user_message_id"] = proof["user_message_id"].clone();
        put_meta(c, &key, &claim)?;
        c.execute(
            "UPDATE mail SET read_at=COALESCE(read_at,?) WHERE id=?",
            params![at, mid],
        )?;
    }
    let mut row = stream(c, n)?;
    if ["closed", "retired"].contains(&row["state"].as_str().unwrap_or(""))
        || row["tracking_id"] != p["tracking_id"]
        || row["url"] != p["url"]
    {
        return Ok(());
    }
    // Same conversation, fresh turn identity. Keep the assignment lifetime for
    // mail that arrived after this batch while invalidating stale status replies.
    row["mail_lifetime"] = p["lifetime"].clone();
    if row["checkout_lifetime"]["field"] == "tracking_id"
        && row["checkout_lifetime"]["id"] == row["tracking_id"]
    {
        row["checkout_inherited_from"] = row["tracking_id"].clone();
        row["checkout_lifetime"]["id"] = p["id"].clone();
    }
    row["tracking_id"] = p["id"].clone();
    row["mail_user_message_id"] = proof["user_message_id"].clone();
    row["mail_turns"] = json!(row["mail_turns"].as_u64().unwrap_or(0) + 1);
    // A fast new turn can report done before the browser callback arrives.
    // Also settle job-only sends granted by an older Core without forgetting
    // the done state that preceded the grant's temporary "unconfirmed" state.
    let already_done =
        row["state"] == "done" || (p["previous_state"] == "done" && notification_batch(c, p)?);
    let activity = proof["activity"]
        .as_str()
        .or_else(|| proof["state"].as_str())
        .unwrap_or("unknown");
    row["state"] = json!(if already_done {
        "done"
    } else if activity == "stopped" {
        "stopped"
    } else if activity == "working" {
        "working"
    } else {
        "unknown"
    });
    row["started"] = p["attempted_at"].clone();
    for field in [
        "beat",
        "checked",
        "last_check",
        "last_check_complete",
        "last_observed_ms",
        "liveness",
        "research_watch",
        "continuation_request",
        "continuation_pending",
        "pending_url",
        "mail_check",
        "legacy_report_tracking",
    ] {
        row.as_object_mut().unwrap().remove(field);
    }
    if !already_done {
        row.as_object_mut().unwrap().remove("summary");
    }
    stream_commands::record_liveness(&mut row, activity, &proof["observed_at"], ms);
    defer_notifications(c, n, &row)?;
    put_stream(c, n, &row)?;
    Ok(())
}

pub(super) fn result(
    c: &Connection,
    body: &Value,
    at: &str,
    ms: i64,
    reconcile: bool,
) -> Result<Value> {
    let (key, mut p) = journal(c, body)?;
    let proof = &body[if reconcile { "readback" } else { "result" }];
    if !reconcile && !p["result_hash"].is_null() {
        if p["result_hash"] != hash(&proof.to_string()) {
            return Err("stream_result_conflict".into());
        }
        return Ok(p["response"].clone());
    }
    if reconcile && !p["readback"].is_null() {
        if p["readback"] != *proof {
            return Err("stream_readback_conflict".into());
        }
        return Ok(p["readback_response"].clone());
    }
    if reconcile
        && !["working", "stopped", "unknown"].contains(&proof["state"].as_str().unwrap_or(""))
    {
        return Err("stream_readback_binding".into());
    }
    if !["attempted", "uncertain"].contains(&p["stage"].as_str().unwrap_or("")) {
        // Exact readback can precede a delayed original callback. Keep its own acknowledgement.
        if !reconcile && p["stage"] == "confirmed" {
            super::governors::chatgpt_notices(
                c,
                text(&p, "name")?,
                &p["mode"],
                &proof["provider_notices"],
                at,
                ms,
            )?;
            let response = json!({"outcome":"stream_mail_result","stage":"confirmed"});
            p["result_hash"] = json!(hash(&proof.to_string()));
            p["response"] = response.clone();
            put_meta(c, &key, &p)?;
            return Ok(response);
        }
        return Err("stream_action_stage".into());
    }
    if !reconcile {
        super::governors::chatgpt_notices(
            c,
            text(&p, "name")?,
            &p["mode"],
            &proof["provider_notices"],
            at,
            ms,
        )?;
    }
    let ok = confirmed(&p, proof) && (reconcile || (proof["ok"] == true && proof["sent"] != false));
    if reconcile && !ok {
        return Err("stream_readback_binding".into());
    }
    let refused = !reconcile && !ok && proof["ok"] == false && proof["sent"] == false;
    p["stage"] = json!(if ok {
        "confirmed"
    } else if refused {
        "refused"
    } else {
        "uncertain"
    });
    p["settled_at"] = json!(at);
    if ok {
        accept(c, &p, proof, at, ms)?;
    } else if refused {
        for item in p["mail"].as_array().ok_or("stream_mail_batch")? {
            c.execute(
                "DELETE FROM meta WHERE key=? AND json_extract(value,'$.action_id')=?",
                params![
                    format!("mail-output:{}", text(item, "id")?),
                    p["id"].as_str()
                ],
            )?;
        }
        let n = text(body, "name")?;
        let mut row = stream(c, n)?;
        if !["closed", "retired"].contains(&row["state"].as_str().unwrap_or(""))
            && row["tracking_id"] == p["tracking_id"]
        {
            if row["state"] != "done" {
                row["state"] = p["previous_state"].clone();
            }
            row.as_object_mut().unwrap().remove("continuation_request");
            defer_notifications(c, n, &row)?;
            put_stream(c, n, &row)?;
        }
    }
    let response = json!({"outcome":"stream_mail_result","stage":p["stage"]});
    if reconcile {
        p["readback"] = proof.clone();
        p["readback_response"] = response.clone();
    } else {
        p["result_hash"] = json!(hash(&proof.to_string()));
        p["response"] = response.clone();
        p["result"] = proof.clone();
    }
    let n = text(body, "name")?;
    let mut row = stream(c, n)?;
    if row["continuation_request"]["id"] == p["id"] {
        row["continuation_request"] = p.clone();
        put_stream(c, n, &row)?;
    }
    put_meta(c, &key, &p)?;
    Ok(response)
}
