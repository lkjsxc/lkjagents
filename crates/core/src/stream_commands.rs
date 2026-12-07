//! Durable reservation before a browser can dispatch a new conversation.
use crate::{
    Result,
    commands::{meta, name, put_meta, put_stream, stream, text},
    hash,
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

fn conversation_id(url: &str) -> Option<&str> {
    fn lower_hex(b: u8) -> bool {
        b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
    }

    let id = if let Some(id) = url.strip_prefix("https://chatgpt.com/c/") {
        id
    } else if let Some((project, id)) = url
        .strip_prefix("https://chatgpt.com/g/g-p-")
        .and_then(|path| path.split_once("/c/"))
        && !project.contains('/')
        && project
            .as_bytes()
            .get(..32)
            .is_some_and(|key| key.iter().copied().all(lower_hex))
    {
        id
    } else {
        return None;
    };
    (id.len() >= 20 && id.bytes().all(|b| lower_hex(b) || b == b'-')).then_some(id)
}

pub(super) fn conversation_url(url: &str) -> bool {
    conversation_id(url).is_some()
}

pub(super) fn same_conversation(value: &Value, url: &str) -> bool {
    value
        .as_str()
        .and_then(conversation_id)
        .is_some_and(|id| Some(id) == conversation_id(url))
}

pub(super) fn conversation_owned_elsewhere(
    c: &Connection,
    n: &str,
    row: &Value,
    url: &str,
) -> Result<bool> {
    if row["history"].as_array().is_some_and(|history| {
        history
            .iter()
            .any(|old| same_conversation(&old["url"], url))
    }) {
        return Ok(true);
    }
    let mut query = c.prepare("SELECT row FROM streams WHERE name<>?")?;
    let mut rows = query.query([n])?;
    while let Some(record) = rows.next()? {
        let other: Value =
            serde_json::from_str(&record.get::<_, String>(0)?).map_err(|_| "stream_row")?;
        if same_conversation(&other["url"], url)
            || same_conversation(&other["pending_url"], url)
            || other["history"].as_array().is_some_and(|history| {
                history
                    .iter()
                    .any(|old| same_conversation(&old["url"], url))
            })
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn fenced(c: &Connection, n: &str, row: &Value) -> Result<bool> {
    if !row["continuation_pending"].is_null()
        || (!row["continuation_request"].is_null()
            && !["confirmed", "refused"]
                .contains(&row["continuation_request"]["stage"].as_str().unwrap_or("")))
    {
        return Ok(true);
    }
    if let Some(id) = row["launch_pending"].as_str() {
        let launch = meta(c, &format!("stream-launch:{id}"), Value::Null)?;
        if !["confirmed", "refused"].contains(&launch["stage"].as_str().unwrap_or("")) {
            return Ok(true);
        }
    }
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM meta WHERE (key GLOB 'stream-launch:*' OR key GLOB 'stream-continuation:*') AND json_extract(value,'$.name')=? AND COALESCE(json_extract(value,'$.stage'),'') NOT IN ('confirmed','refused'))",
        [n], |r| r.get(0))?)
}

// The reservation covers the command round trip before the browser can start.
// A granted browser effect gets the adapter's 400-second timeout plus cleanup.
pub(super) const RESERVATION_MS: i64 = 60_000;
const IN_FLIGHT_MS: i64 = 8 * 60_000;
const LIVENESS_MS: i64 = 15 * 60_000;

fn timestamp(value: &Value) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|at| at.timestamp_millis())
}

pub(super) fn reservation_expired(launch: &Value, ms: i64) -> bool {
    timestamp(&launch["reserved_at"]).is_none_or(|at| ms.saturating_sub(at) >= RESERVATION_MS)
}

fn working_until(row: &Value) -> Option<i64> {
    (row["url"].as_str().is_some_and(conversation_url)
        && row["liveness"]["url"] == row["url"]
        && !["done", "retired", "closed", "admitted", "unconfirmed"]
            .contains(&row["state"].as_str().unwrap_or("")))
    .then(|| row["liveness"]["until_ms"].as_i64())
    .flatten()
}

pub(super) fn verified_live(row: &Value, ms: i64) -> bool {
    working_until(row).is_some_and(|until| until > ms)
}

pub(super) fn working_blocker(
    c: &Connection,
    name: &str,
    row: &Value,
    ms: i64,
) -> Result<Option<&'static str>> {
    if let Some(until) = working_until(row) {
        return Ok(Some(if until > ms {
            "verified_live"
        } else {
            "suspect_working"
        }));
    }
    let (Some(url), Some(id)) = (row["url"].as_str(), row["tracking_id"].as_str()) else {
        return Ok(None);
    };
    if row["state"] != "working" || !conversation_url(url) {
        return Ok(None);
    }
    // A confirmed send establishes a working lifetime even before its first
    // positive watcher observation. Manual tracking alone does not.
    for kind in ["stream-launch", "stream-continuation"] {
        let attempt = meta(c, &format!("{kind}:{id}"), Value::Null)?;
        if attempt["name"] == name
            && attempt["stage"] == "confirmed"
            && [&attempt["readback"]["url"], &attempt["result"]["url"]]
                .into_iter()
                .any(|address| same_conversation(address, url))
        {
            return Ok(Some("suspect_working"));
        }
    }
    Ok(None)
}

pub(super) fn record_liveness(row: &mut Value, outcome: &str, observed_at: &Value, ms: i64) {
    let Some(at) = timestamp(observed_at).filter(|at| *at <= ms) else {
        return;
    };
    if !["working", "stopped"].contains(&outcome)
        || row["liveness"]["at_ms"]
            .as_i64()
            .is_some_and(|last| last > at)
    {
        return;
    }
    row["liveness"] = json!({"url":row["url"],"at_ms":at,
        "until_ms":if outcome=="working" { Some(at.saturating_add(LIVENESS_MS)) } else { None }});
}

pub(super) fn observe_liveness(row: &mut Value, result: &Value, ms: i64) {
    if result["ok"] != true
        || result["notices"]
            .as_array()
            .is_some_and(|items| !items.is_empty())
    {
        return;
    }
    if result["state"] == "working"
        && (result["stop_button"] == true
            || result["changing"] == true
            || result["turn_state"] == "in_progress")
    {
        record_liveness(row, "working", &result["observed_at"], ms);
    } else if result["state"] == "stopped"
        && result["turn_state"] == "complete"
        && result["stop_button"] != true
        && result["changing"] != true
        && result["recovering"] != true
    {
        record_liveness(row, "stopped", &result["observed_at"], ms);
    }
}

pub(super) fn capacity_refusal(
    c: &Connection,
    mode: &str,
    except: &str,
    ms: i64,
) -> Result<Option<Value>> {
    let xhigh = mode == "xhigh";
    let capacity = meta(c, "snapshot:capacity.json", json!({}))?;
    let limit = if xhigh {
        capacity["xhigh"].as_u64().unwrap_or(3).min(3)
    } else {
        capacity["pro"].as_u64().unwrap_or(2)
    };
    let mut blockers: Vec<Value> = Vec::new();
    let mut conversations = std::collections::BTreeMap::new();
    let mut query = c.prepare(
        "SELECT s.name,s.row,launch.value,continuation.value FROM streams s
         LEFT JOIN meta launch ON launch.key='stream-launch:' || json_extract(s.row,'$.launch_pending')
         LEFT JOIN meta continuation ON continuation.key='stream-continuation:' || json_extract(s.row,'$.continuation_request.id')
         WHERE (json_extract(s.row,'$.mode') IS 'xhigh')=?1 AND s.name<>?2
           AND COALESCE(json_extract(s.row,'$.state'),'unknown') NOT IN ('done','retired','closed')
         ORDER BY s.name")?;
    let mut rows = query.query(params![xhigh, except])?;
    while let Some(record) = rows.next()? {
        let name: String = record.get(0)?;
        let row: Value = crew_store::strict::parse(
            record
                .get_ref(1)?
                .as_str()
                .map_err(|_| "storage")?
                .as_bytes(),
        )?;
        if let Some(id) = row["url"].as_str().and_then(conversation_id)
            && let Some(reason) = working_blocker(c, &name, &row, ms)?
        {
            let blocker = if reason == "verified_live" {
                json!({"name":name,"reason":reason,"until_ms":row["liveness"]["until_ms"]})
            } else {
                json!({"name":name,"reason":reason})
            };
            let index = *conversations.entry(id.to_owned()).or_insert(blockers.len());
            if index == blockers.len() {
                blockers.push(blocker);
            } else if blockers[index]["reason"] == "suspect_working" && reason == "verified_live" {
                blockers[index] = blocker;
            }
            continue;
        }
        for column in [2, 3] {
            let Some(text) = record.get::<_, Option<String>>(column)? else {
                continue;
            };
            let pending = crew_store::strict::parse(text.as_bytes())?;
            if pending["name"] != name {
                continue;
            }
            let (field, duration, reason) = match pending["stage"].as_str() {
                Some("reserved") => ("reserved_at", RESERVATION_MS, "dispatch_reserved"),
                Some("attempted") => ("attempted_at", IN_FLIGHT_MS, "dispatch_in_flight"),
                _ => continue,
            };
            if let Some(until) = timestamp(&pending[field]).map(|at| at.saturating_add(duration))
                && until > ms
            {
                blockers.push(json!({"name":name,"reason":reason,"until_ms":until}));
                break;
            }
        }
    }
    Ok((blockers.len() as u64 >= limit).then(|| {
        json!({
            "outcome":"refused","reason":"chatgpt_capacity","mode":if xhigh {"xhigh"} else {"pro"},
            "limit":limit,"blockers":blockers
        })
    }))
}

pub(super) fn stream_refusal(name: &str, reason: &str) -> Value {
    json!({"outcome":"refused","reason":reason,"blockers":[{"name":name,"reason":reason}]})
}

pub(super) fn attempt_in_flight(attempt: &Value, ms: i64) -> bool {
    attempt["stage"] == "attempted"
        && timestamp(&attempt["attempted_at"])
            .is_some_and(|at| ms.saturating_sub(at) < IN_FLIGHT_MS)
}

pub(super) fn expire_reservations(c: &Connection, at: &str, ms: i64) -> Result<()> {
    let mut query = c.prepare(
        "SELECT m.value FROM streams s JOIN meta m
         ON m.key='stream-launch:' || json_extract(s.row,'$.launch_pending')
         WHERE json_extract(s.row,'$.state')='admitted' AND json_extract(m.value,'$.stage')='reserved'",
    )?;
    let values = query
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for value in values {
        let launch = crew_store::strict::parse(value.as_bytes())?;
        if reservation_expired(&launch, ms) {
            apply(
                c,
                "",
                &json!({"op":"stream_cancel","launch":launch["id"]}),
                at,
                ms,
            )?;
        }
    }
    Ok(())
}

fn binding(c: &Connection, name: &str, row: &Value) -> Result<Option<(String, Value)>> {
    for (kind, id) in [
        ("launch", &row["launch_pending"]),
        ("continuation", &row["continuation_request"]["id"]),
    ] {
        if let Some(id) = id.as_str() {
            let pending = meta(c, &format!("stream-{kind}:{id}"), Value::Null)?;
            if pending["id"] == id && pending["name"] == name {
                return Ok(Some((kind.to_owned(), pending)));
            }
        }
    }
    Ok(None)
}

pub fn probe(c: &Connection, name: &str, ms: i64) -> Result<Value> {
    let row = stream(c, name)?;
    if let Some(result) = super::stream_mail::probe(c, name, &row, ms)? {
        return Ok(result);
    }
    let Some((kind, pending)) = binding(c, name, &row)? else {
        return Ok(Value::Null);
    };
    if !(row["state"] == "unconfirmed"
        || (matches!(row["state"].as_str(), Some("closed" | "done")) && kind == "launch"))
        || !["attempted", "uncertain"].contains(&pending["stage"].as_str().unwrap_or(""))
        || (attempt_in_flight(&pending, ms) && pending["locator"].is_null())
    {
        return Ok(Value::Null);
    }
    let continuation = kind == "continuation";
    let previous = if continuation {
        &pending["url"]
    } else {
        &pending["previous"]["url"]
    };
    let seen = if pending["locator"].is_string() {
        &pending["locator"]
    } else if continuation {
        &row["pending_url"]
    } else {
        &row["url"]
    };
    Ok(
        json!({"kind":kind,"attempt":pending["id"],"mode":row["mode"],"browser":if continuation { &row["browser"] } else { &pending["browser"] },
        "url":if seen.as_str().is_some_and(|url|same_conversation(previous,url)) { &Value::Null } else { seen }, "previous_url":previous,
        "prompt":if continuation { &row["prompt"] } else { &pending["prompt"] },
        "prompt_sha256":pending["prompt_sha256"],"label":if continuation {
            format!("{name}-c{}", pending["count"].as_u64().unwrap_or(0)+1)
        } else { name.to_owned() }}),
    )
}

pub(super) fn settle_unsent(c: &Connection, name: &str, at: &str, reason: &str) -> Result<()> {
    // Completion or close cancels work that cannot have obtained a send grant.
    // Attempted and uncertain sends keep their durable fence and callback evidence.
    c.execute(
        "UPDATE meta SET value=json_set(value,'$.stage','refused','$.settled_at',?,'$.settled_by',?)
         WHERE json_extract(value,'$.name')=? AND (
             (key GLOB 'stream-launch:*' AND json_extract(value,'$.stage')='reserved') OR
             (key GLOB 'stream-continuation:*' AND json_extract(value,'$.stage') IN ('needs_stop','ready'))
         )",
        params![at, reason, name],
    )?;
    Ok(())
}

fn restore_previous(c: &Connection, name: &str, previous: &Value) -> Result<()> {
    if previous.as_object().is_some_and(|row| !row.is_empty()) {
        return put_stream(c, name, previous);
    }
    c.execute("DELETE FROM streams WHERE name=?", [name])?;
    c.execute(
        "DELETE FROM principals WHERE name=? AND kind='stream'",
        [format!("chatgpt:{name}")],
    )?;
    Ok(())
}

fn open(c: &Connection, ms: i64) -> Result<()> {
    let held: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM meta WHERE key='hold' AND value='1')",
        [],
        |r| r.get(0),
    )?;
    let capacity = meta(c, "snapshot:capacity.json", json!({}))?;
    if held {
        return Err("global_hold".into());
    }
    if capacity["paused"] == true {
        return Err("capacity_paused".into());
    }
    let limits = meta(c, "snapshot:claude-limits.json", json!({}))?;
    if ["weekly", "5-hour", "session"]
        .iter()
        .any(|key| limits[key]["until"].as_f64().unwrap_or(0.) * 1000. > ms as f64)
    {
        return Err("capacity_paused".into());
    }
    Ok(())
}

// A locator is not a send acknowledgement. Project only the address and
// original attempt binding, leaving the dispatch fence and capacity intact.
fn project_locator(row: &mut Value, launch: &Value, url: &str, at: &str) {
    if row["tracking_id"] == launch["id"] && same_conversation(&row["url"], url) {
        row["url"] = json!(url);
        return;
    }
    let previous = &launch["previous"];
    let mut history = previous["history"].as_array().cloned().unwrap_or_default();
    if previous["url"]
        .as_str()
        .is_some_and(|_| !same_conversation(&previous["url"], url))
    {
        let mut old = previous.clone();
        old.as_object_mut().unwrap().remove("history");
        history.push(old);
    }
    let mut watch = row["research_watch"].clone();
    *row = json!({"url":url,"prompt":launch["prompt"],"parent":launch["parent"],"browser":launch["browser"],
        "mode":launch["mode"],"task":launch["task"],"started":at,"state":"unconfirmed",
        "hold":true,"history":history,"tracking_id":launch["id"],"launch_pending":launch["id"]});
    if !watch["suspect_at"].is_null() {
        watch["url"] = json!(url);
        row["research_watch"] = watch;
    }
}

fn save_locator(c: &Connection, body: &Value, at: &str) -> Result<Value> {
    let id = text(body, "launch")?;
    let url = text(body, "url")?;
    if !conversation_url(url) {
        return Err("stream_url".into());
    }
    let (key, mut attempt, continuation) = {
        let key = format!("stream-launch:{id}");
        let launch = meta(c, &key, Value::Null)?;
        if launch.is_null() {
            let key = format!("stream-continuation:{id}");
            let pending = meta(c, &key, Value::Null)?;
            (key, pending, true)
        } else {
            (key, launch, false)
        }
    };
    let n = text(&attempt, "name")?.to_owned();
    let response = json!({"outcome":"stream_locator","launch":id,"url":url});
    if attempt["locator"].is_string() {
        return if same_conversation(&attempt["locator"], url) {
            Ok(response)
        } else {
            Err("stream_locator_conflict".into())
        };
    }
    if attempt["id"] != id || attempt["stage"] != "attempted" || attempt["purpose"] == "mail" {
        return Err("stream_locator_binding".into());
    }
    let mut row = stream(c, &n)?;
    let previous = if continuation {
        &attempt["url"]
    } else {
        &attempt["previous"]["url"]
    };
    let bound = if continuation {
        row["continuation_request"]["id"] == id && row["url"] == attempt["url"]
    } else {
        row["launch_pending"] == id
    };
    if !bound || same_conversation(previous, url) || conversation_owned_elsewhere(c, &n, &row, url)?
    {
        return Err("stream_locator_binding".into());
    }
    attempt["locator"] = json!(url);
    attempt["locator_at"] = json!(at);
    // A late checkpoint must not reopen a closed stream. Its own attempt
    // still retains the address for exact readback.
    if row["state"] != "closed" {
        if continuation {
            row["pending_url"] = json!(url);
        } else {
            project_locator(&mut row, &attempt, url, at);
        }
        put_stream(c, &n, &row)?;
    }
    put_meta(c, &key, &attempt)?;
    Ok(response)
}

pub(super) fn apply(c: &Connection, id: &str, body: &Value, at: &str, ms: i64) -> Result<Value> {
    match text(body, "op")? {
        "stream_begin" => {
            open(c, ms)?;
            let n = text(body, "name")?;
            name(n)?;
            let mode = text(body, "mode")?;
            if !["project", "xhigh"].contains(&mode) {
                return Err("stream_mode".into());
            }
            let browser = text(body, "browser")?;
            if !["local", "local-extension", "remote"].contains(&browser) {
                return Err("stream_browser".into());
            }
            let fingerprint = text(body, "prompt_sha256")?;
            if fingerprint.len() != 64 || !fingerprint.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err("prompt_hash".into());
            }
            let previous = match stream(c, n) {
                Ok(row) => row,
                Err(error) if error.reason == "stream_missing" => json!({}),
                Err(error) => return Err(error),
            };
            let mut row = previous.clone();
            if row["provider_close"]["pending"] == true {
                return Ok(stream_refusal(n, "stream_provider_stopping"));
            }
            if fenced(c, n, &row)? {
                return Ok(stream_refusal(n, "stream_dispatch_fenced"));
            }
            if super::stream_mail::waiting(c, n, &row)? {
                return Ok(stream_refusal(n, "stream_mail_pending"));
            }
            if let Some(reason) = working_blocker(c, n, &row, ms)? {
                return Ok(stream_refusal(n, reason));
            }
            if let Some(refusal) = capacity_refusal(c, mode, n, ms)? {
                return Ok(refusal);
            }
            let launch = json!({"id":id,"name":n,"stage":"reserved","previous":previous,"reserved_at":at,
                "prompt":text(body,"prompt")?,"prompt_sha256":fingerprint,"parent":text(body,"parent")?,
                "browser":browser,"mode":mode,
                "task":body["task"].as_str().and_then(|task| task.lines().find(|line| !line.trim().is_empty())).map(|task| task.chars().take(256).collect::<String>())});
            put_meta(c, &format!("stream-launch:{id}"), &launch)?;
            for field in [
                "research_watch",
                "liveness",
                "mail_user_message_id",
                "mail_turns",
                "mail_check",
                "mail_hold",
            ] {
                row.as_object_mut().unwrap().remove(field);
            }
            row["launch_pending"] = json!(id);
            row["state"] = json!("admitted");
            row["mode"] = json!(mode);
            if row["url"].is_null() {
                row["parent"] = body["parent"].clone();
                row["prompt"] = body["prompt"].clone();
                row["task"] = launch["task"].clone();
                row["browser"] = json!(browser);
                row["started"] = json!(at);
            }
            put_stream(c, n, &row)?;
            Ok(json!({"outcome":"stream_reserved","launch":id}))
        }
        "stream_dispatch" => {
            let launch_id = text(body, "launch")?;
            let key = format!("stream-launch:{launch_id}");
            let mut launch = meta(c, &key, Value::Null)?;
            if launch.is_null() {
                return Err("stream_launch_missing".into());
            }
            let first = launch["stage"] == "reserved";
            if first {
                open(c, ms)?;
                if reservation_expired(&launch, ms) {
                    return Err("stream_reservation_expired".into());
                }
                let n = text(&launch, "name")?.to_owned();
                let mut row = stream(c, &n)?;
                if row["launch_pending"] != launch_id || row["state"] != "admitted" {
                    return Err("stream_binding".into());
                }
                launch["stage"] = json!("attempted");
                launch["attempted_at"] = json!(at);
                row["state"] = json!("unconfirmed");
                put_stream(c, &n, &row)?;
                put_meta(c, &key, &launch)?;
                c.execute("INSERT INTO events(at,kind,metadata) VALUES(?,'stream_dispatch',?)",
                          params![at,json!({"launch":launch_id,"stream":launch["name"],"prompt_sha256":launch["prompt_sha256"]}).to_string()])?;
            }
            // Returning false after an uncertain reply prevents a second click.
            Ok(json!({"outcome":"stream_dispatch","launch":launch_id,"permit":first}))
        }
        "stream_cancel" => {
            let launch_id = text(body, "launch")?;
            let key = format!("stream-launch:{launch_id}");
            let mut launch = meta(c, &key, Value::Null)?;
            let mut response =
                json!({"outcome":"stream_cancel","launch":launch_id,"cancelled":false});
            if launch.is_null() {
                // The matching begin was not admitted or was refused.
                response["stage"] = json!("missing");
                return Ok(response);
            }
            if !launch["cancel_response"].is_null() {
                return Ok(launch["cancel_response"].clone());
            }
            if launch["stage"] != "reserved" {
                response["stage"] = launch["stage"].clone();
                return Ok(response);
            }
            let n = text(&launch, "name")?.to_owned();
            let row = stream(c, &n)?;
            if row["launch_pending"] != launch_id {
                return Err("stream_binding".into());
            }
            restore_previous(c, &n, &launch["previous"])?;
            response["cancelled"] = json!(true);
            response["stage"] = json!("refused");
            launch["stage"] = json!("refused");
            launch["settled_at"] = json!(at);
            launch["cancel_response"] = response.clone();
            put_meta(c, &key, &launch)?;
            Ok(response)
        }
        "stream_locator" => save_locator(c, body, at),
        "stream_result" => {
            let launch_id = text(body, "launch")?;
            let key = format!("stream-launch:{launch_id}");
            let mut launch = meta(c, &key, Value::Null)?;
            if launch.is_null() {
                return Err("stream_launch_missing".into());
            }
            let result = &body["result"];
            let n = text(&launch, "name")?.to_owned();
            let result_hash = hash(&result.to_string());
            if !launch["result_hash"].is_null() {
                if launch["result_hash"] != result_hash {
                    return Err("stream_result_conflict".into());
                }
                return Ok(launch["response"].clone());
            }
            if !launch["readback"].is_null() {
                super::governors::chatgpt_notices(
                    c,
                    &n,
                    &launch["mode"],
                    &result["provider_notices"],
                    at,
                    ms,
                )?;
                let response = json!({"outcome":"stream_result","stream":n,"state":launch["readback_response"]["state"],"stage":"confirmed"});
                launch["result_hash"] = json!(result_hash);
                launch["response"] = response.clone();
                put_meta(c, &key, &launch)?;
                return Ok(response);
            }
            let mut row = stream(c, &n)?;
            if row["launch_pending"] != launch_id {
                return Err("stream_binding".into());
            }
            if launch["stage"] != "attempted" {
                return Err("stream_not_attempted".into());
            }
            super::governors::chatgpt_notices(
                c,
                &n,
                &launch["mode"],
                &result["provider_notices"],
                at,
                ms,
            )?;
            let closed = row["state"] == "closed";
            let reported = result["url"].as_str().filter(|url| conversation_url(url));
            let locator = launch["locator"].as_str();
            if locator.is_some_and(|_| {
                reported.is_some_and(|url| !same_conversation(&launch["locator"], url))
            }) || (locator.is_some() && result["sent"] == false)
            {
                return Err("stream_locator_conflict".into());
            }
            let url = reported.or(locator);
            let confirmed = result["ok"] == true && result["sent"] != false && reported.is_some();
            let refused = result["sent"] == false && result["ok"] == false;
            if let Some(url) = url.filter(|_| !refused) {
                if same_conversation(&launch["previous"]["url"], url)
                    || conversation_owned_elsewhere(c, &n, &row, url)?
                {
                    return Err("stream_locator_binding".into());
                }
            }
            // Closing is final even if a previously granted browser send settles later.
            if let Some(url) = url.filter(|_| !refused && !closed) {
                let done = row["state"] == "done" && row["tracking_id"] == launch_id;
                project_locator(&mut row, &launch, url, at);
                if !done {
                    row["state"] = json!(if confirmed { "working" } else { "unconfirmed" });
                    row["hold"] = json!(!confirmed || launch["mode"] == "xhigh");
                    if confirmed {
                        record_liveness(
                            &mut row,
                            result["activity"].as_str().unwrap_or(""),
                            &result["observed_at"],
                            ms,
                        );
                    }
                }
            } else if refused && !closed {
                row = launch["previous"].clone();
            } else if !closed {
                row["state"] = json!("unconfirmed");
                row["hold"] = json!(true);
                row["check_error"] = json!("dispatch result requires owned readback");
            }
            launch["stage"] = json!(if confirmed {
                "confirmed"
            } else if refused {
                "refused"
            } else {
                "uncertain"
            });
            // Closed rows keep their original URL, so retain the returned locator with the attempt.
            launch["result"] = result.clone();
            launch["result_hash"] = json!(result_hash);
            launch["settled_at"] = json!(at);
            if confirmed && !closed {
                row.as_object_mut().unwrap().remove("launch_pending");
            }
            let response = json!({"outcome":"stream_result","stream":n,"state":row["state"],
                "stage":launch["stage"]});
            launch["response"] = response.clone();
            put_meta(c, &key, &launch)?;
            if refused && !closed {
                restore_previous(c, &n, &row)?;
            } else {
                put_stream(c, &n, &row)?;
            }
            Ok(response)
        }
        "stream_reconcile" => {
            let attempt = text(body, "launch")?;
            let kind = body["kind"].as_str().unwrap_or("launch");
            if !["launch", "continuation"].contains(&kind) {
                return Err("stream_readback_binding".into());
            }
            let key = format!("stream-{kind}:{attempt}");
            let mut pending = meta(c, &key, Value::Null)?;
            let n = text(body, "name")?;
            let readback = &body["readback"];
            let url = text(readback, "url")?;
            let user_id = text(readback, "user_message_id")?;
            let state = text(readback, "state")?;
            if pending["name"] != n
                || (kind == "launch" && pending["prompt_sha256"] != body["prompt_sha256"])
                || !conversation_url(url)
                || !["working", "stopped", "unknown"].contains(&state)
                || user_id.len() > 128
                || !user_id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
            {
                return Err("stream_readback_binding".into());
            }
            if !pending["readback_response"].is_null() {
                if !same_conversation(&pending["readback"]["url"], url)
                    || pending["readback"]["user_message_id"] != user_id
                {
                    return Err("stream_readback_conflict".into());
                }
                return Ok(pending["readback_response"].clone());
            }
            let proof = probe(c, n, ms)?;
            if proof["attempt"] != attempt
                || proof["kind"] != kind
                || same_conversation(&proof["previous_url"], url)
                || proof["url"]
                    .as_str()
                    .is_some_and(|_| !same_conversation(&proof["url"], url))
                || (kind == "launch"
                    && pending["result"]["url"].as_str().is_some_and(|reported| {
                        conversation_url(reported)
                            && !same_conversation(&pending["result"]["url"], url)
                    }))
            {
                return Err("stream_readback_binding".into());
            }
            let mut row = stream(c, n)?;
            if conversation_owned_elsewhere(c, n, &row, url)? {
                return Err("stream_readback_binding".into());
            }
            let closed = row["state"] == "closed";
            let done = row["state"] == "done" && row["tracking_id"] == attempt;
            let response = json!({"outcome":"stream_reconciled","launch":attempt,
                "state":if closed { "closed" } else if done { "done" } else { state }});
            // Exact send evidence and the acknowledgement of the original callback are independent.
            pending["stage"] = json!("confirmed");
            pending["readback"] = readback.clone();
            pending["readback_at"] = json!(at);
            pending["readback_response"] = response.clone();
            if closed {
                // Fill a missing locator without replacing an earlier closed
                // lifetime's URL, history, or tracking identity. The recovered
                // launch keeps its own locator in durable readback evidence.
                if row["url"].is_null() {
                    row["url"] = json!(url);
                }
                put_meta(c, &key, &pending)?;
                put_stream(c, n, &row)?;
                return Ok(response);
            }
            if kind == "continuation" {
                super::project_watch::adopt_continuation(&mut row, &pending, url, at)?;
            } else {
                if !same_conversation(&row["url"], url) {
                    let previous = &pending["previous"];
                    let mut history = previous["history"].as_array().cloned().unwrap_or_default();
                    if previous["url"].is_string() {
                        let mut old = previous.clone();
                        old.as_object_mut().unwrap().remove("history");
                        history.push(old);
                    }
                    row["history"] = json!(history);
                }
                // Reconciliation confirms a fresh assignment, unlike a continuation.
                if row["tracking_id"] != attempt {
                    super::checkouts::clear(&mut row);
                }
                row["url"] = json!(url);
                row["prompt"] = pending["prompt"].clone();
                row["task"] = pending["task"].clone();
                row["parent"] = pending["parent"].clone();
                row["browser"] = pending["browser"].clone();
                row["tracking_id"] = json!(attempt);
                if !done {
                    row["hold"] =
                        json!(row["mode"] == "xhigh" || pending["previous"]["hold"] == true);
                }
                let fields = row.as_object_mut().unwrap();
                fields.remove("mail_lifetime");
                fields.remove("legacy_report_tracking");
                fields.remove("launch_pending");
                fields.remove("check_error");
            }
            if row["research_watch"].is_object() {
                row["research_watch"]["url"] = json!(url);
            }
            if !done {
                row["state"] = json!(state);
                row["checked"] = json!(at);
                record_liveness(&mut row, state, &readback["observed_at"], ms);
            }
            put_meta(c, &key, &pending)?;
            put_stream(c, n, &row)?;
            Ok(response)
        }
        _ => Err("stream_operation".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::conversation_url;

    #[test]
    fn accepts_standalone_conversation() {
        assert!(conversation_url(
            "https://chatgpt.com/c/01234567-89ab-cdef-0123-456789abcdef"
        ));
    }

    #[test]
    fn accepts_project_conversations_with_and_without_slug() {
        for project in [
            "0123456789abcdef0123456789abcdef-example-project",
            "0123456789abcdef0123456789abcdef",
        ] {
            assert!(conversation_url(&format!(
                "https://chatgpt.com/g/g-p-{project}/c/0123456789abcdef0123"
            )));
        }
    }

    #[test]
    fn rejects_malformed_conversation_urls() {
        for url in [
            "http://chatgpt.com/c/0123456789abcdef0123",
            "https://chatgpt.com.example/c/0123456789abcdef0123",
            "https://chatgpt.com/c/0123456789abcdef012",
            "https://chatgpt.com/c/0123456789ABCDEF0123",
            "https://chatgpt.com/c/0123456789abcdef0123/",
            "https://chatgpt.com/c/0123456789abcdef0123?x=1",
            "https://chatgpt.com/g/g-p-0123456789abcdef0123456789abcde-example-project/c/0123456789abcdef0123",
            "https://chatgpt.com/g/g-p-0123456789abcdef0123456789abcdeg-example-project/c/0123456789abcdef0123",
            "https://chatgpt.com/g/g-p-0123456789abcdef0123456789abcdef/example-project/c/0123456789abcdef0123",
            "https://chatgpt.com/g/g-p-0123456789abcdef0123456789abcdef-example-project/project",
            "https://chatgpt.com/g/g-p-0123456789abcdef0123456789abcdef-example-project/c/0123456789abcdef0123#extra",
        ] {
            assert!(!conversation_url(url), "{url}");
        }
    }
}
