//! Small, explicit provider roster projections. Never serialize a persisted
//! stream row wholesale: its continuation history is recursively source-sized.
use crate::inventory::prefix;
use chrono::DateTime;
use serde_json::{Value, json};

pub(crate) fn bounded(value: &Value, max: usize) -> Value {
    value
        .as_str()
        .map(|s| json!(prefix(s, max)))
        .unwrap_or(Value::Null)
}

pub(crate) fn time(value: &Value) -> Value {
    value
        .as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|t| json!(t.to_rfc3339()))
        .unwrap_or(Value::Null)
}

fn latest(values: &[&Value]) -> Value {
    values
        .iter()
        .filter_map(|v| {
            v.as_str()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        })
        .max()
        .map(|t| json!(t.to_rfc3339()))
        .unwrap_or(Value::Null)
}

pub(crate) fn stream(name: &str, row: &Value) -> Value {
    let mode = row["mode"]
        .as_str()
        .filter(|m| matches!(*m, "project" | "xhigh"));
    let model = match mode {
        Some("project") => Some("pro"),
        Some("xhigh") => Some("xhigh"),
        _ => None,
    };
    // Observation timestamps are not necessarily activity. Keep both distinct:
    // a heartbeat is positive worker activity, a check may be a refusal.
    let observed = row["last_observed_ms"]
        .as_i64()
        .and_then(DateTime::from_timestamp_millis)
        .map(|at| json!(at.to_rfc3339()))
        .unwrap_or(Value::Null);
    let positive = row["liveness"]["at_ms"]
        .as_i64()
        .filter(|_| row["liveness"]["url"] == row["url"])
        .and_then(DateTime::from_timestamp_millis)
        .map(|at| json!(at.to_rfc3339()))
        .unwrap_or(Value::Null);
    let task_ref = row["prompt"]
        .as_str()
        .and_then(|path| path.rsplit('/').next())
        .map(|path| prefix(path, 128));
    let url = row["url"].as_str().filter(|url| {
        url.len() <= 384
            && (url.starts_with("https://chatgpt.com/")
                || url.starts_with("https://chat.openai.com/"))
    });
    json!({
        "name": name,
        "agent_name": format!("chatgpt:{name}"),
        "provider": "chatgpt", "model": model, "mode": mode,
        "state": bounded(&row["state"], 48),
        "parent": bounded(&row["parent"], 128),
        "started": if matches!(row["state"].as_str(), Some("admitted" | "unconfirmed")) { Value::Null } else { time(&row["started"]) },
        "wait_started": if matches!(row["state"].as_str(), Some("admitted" | "unconfirmed")) { time(&row["started"]) } else { Value::Null },
        "closed": time(&row["closed"]),
        "beat": time(&row["beat"]),
        "last_activity": latest(&[&row["beat"], &positive]),
        "last_observed": latest(&[&observed, &row["checked"]]),
        "task": bounded(&row["task"], 256),
        "task_ref": task_ref,
        "url": url, "hold": row["hold"].as_bool(),
    })
}

pub(crate) fn job(row: &Value) -> Option<Value> {
    let argv = row["argv"].as_array()?;
    let failure_only = match row.get("failure_only") {
        Some(value) => value.as_bool()?,
        None => false,
    };
    let gemini = argv
        .first()
        .and_then(Value::as_str)
        .and_then(|s| s.rsplit('/').next())
        == Some("crew")
        && argv.get(1).and_then(Value::as_str) == Some("gemini")
        && argv
            .get(2)
            .and_then(Value::as_str)
            .is_some_and(|s| matches!(s, "ask" | "brief" | "pack-summary"));
    let provider = if row["agent"] == "codex" {
        "codex"
    } else if gemini {
        "gemini"
    } else {
        "shell"
    };
    let id = row["id"].as_str()?;
    if id.len() > 92 || !crew_web::dto::valid_name(id) {
        return None;
    }
    let label = |key: &str| row[key].as_str().filter(|s| crew_web::dto::valid_name(s));
    let owner = label("owner");
    let job_name = label("name").unwrap_or(id);
    let phase = match row["phase"].as_str()? {
        phase @ ("queued" | "starting" | "running" | "exited" | "failed" | "canceled"
        | "unknown") => phase,
        _ => return None,
    };
    let model = if provider == "gemini" {
        argv.windows(2)
            .find_map(|pair| (pair[0] == "--model").then(|| pair[1].as_str()).flatten())
            .filter(|m| matches!(*m, "neon" | "hydrogen" | "argon"))
    } else {
        None
    };
    let route = if gemini {
        match argv
            .windows(2)
            .find_map(|pair| (pair[0] == "--app").then(|| pair[1].as_str()).flatten())
        {
            Some("studio" | "aistudio") => "AI Studio",
            Some("web") => "Gemini Web",
            _ => "Gemini",
        }
    } else if provider == "codex" {
        "Codex"
    } else {
        "Shell"
    };
    let exit_code = row["exit"]["exit_code"].as_i64();
    let state = match (phase, row["exit"]["result"].as_str(), exit_code) {
        ("exited", Some("success"), Some(0)) => "exited",
        ("exited", Some(result), _) if result != "success" => "failed",
        ("exited", _, Some(code)) if code != 0 => "failed",
        ("exited", _, _) => "unknown",
        _ => phase,
    };
    Some(json!({
        "name": format!("job:{id}"), "agent_name": format!("job:{id}"),
        "job_name": job_name,
        "provider": provider, "model": model,
        "state": state, "route": route,
        "parent": owner, "failure_only": failure_only,
        "started": if matches!(row["phase"].as_str(), Some("queued" | "starting")) { Value::Null } else { time(&row["started_at"]) },
        "wait_started": if matches!(row["phase"].as_str(), Some("queued" | "starting")) { time(&row["admitted_at"]) } else { Value::Null },
        "last_activity": time(&row["finished_at"]),
        "finished_at": time(&row["finished_at"]), "exit_code": exit_code,
        "task": format!("job {}", id.get(..8).unwrap_or(id)), "url": null,
    }))
}

// All roster pages use the same row projection as the live patches. The
// per-list encoded limits sum to 232 KiB, leaving 24 KiB for the envelope,
// source states, cursors, totals and separators. Cursor ordering is stable
// within a metadata cut; activity changes can move a row between groups.
const LISTS: [(&str, usize); 4] = [
    ("agents", 36 * 1024),
    ("streams", 168 * 1024),
    ("jobs", 16 * 1024),
    ("closed_recent", 12 * 1024),
];

fn roster_key(field: &str, row: &Value) -> String {
    let terminal = match field {
        "streams" => matches!(
            row["state"].as_str(),
            Some("done" | "closed" | "retired" | "stopped")
        ),
        "jobs" => !matches!(
            row["state"].as_str(),
            Some("queued" | "starting" | "running" | "lock-waiting")
        ),
        _ => false,
    };
    let name = row["name"].as_str().unwrap_or("");
    let rank = match (field, name) {
        ("agents", "concierge") => 3,
        ("agents", "lead") => 2,
        ("jobs", _) if !terminal => 2,
        ("jobs", _) if row["state"] == "failed" => 1,
        _ if terminal => 0,
        _ => 1,
    };
    format!("{rank}:{name}")
}

pub(crate) fn roster_page(
    snapshot: &mut crew_web::dto::Snapshot,
    before: Option<&str>,
    limit: usize,
) -> Result<(), crew_web::dto::Failure> {
    use crew_web::dto::Failure;
    let selected = before
        .map(|cursor| {
            let (field, key) = cursor
                .split_once(':')
                .ok_or_else(|| Failure::new(400, "invalid roster cursor"))?;
            let (rank, name) = key
                .split_once(':')
                .ok_or_else(|| Failure::new(400, "invalid roster cursor"))?;
            if !LISTS.iter().any(|(f, _)| *f == field)
                || !matches!(rank, "0" | "1" | "2" | "3")
                || !crew_web::dto::valid_name(name)
            {
                return Err(Failure::new(400, "invalid roster cursor"));
            }
            Ok((field, key))
        })
        .transpose()?;
    // The agent detail view owns per-journal health. An unpaged set of source
    // IDs in the roster would independently exceed the body limit.
    snapshot
        .sources
        .retain(|source, _| matches!(source.as_str(), "registry" | "streams" | "provider-jobs"));
    for source in snapshot.sources.values_mut() {
        source.label = prefix(&source.label, 256);
        source.error = source.error.as_ref().map(|s| prefix(s, 256));
    }
    let mut cursors = serde_json::Map::new();
    let mut totals = serde_json::Map::new();
    for (field, max_bytes) in LISTS {
        let mut rows = std::mem::take(&mut snapshot.data[field])
            .as_array()
            .cloned()
            .unwrap_or_default();
        totals.insert(field.into(), json!(rows.len()));
        rows.sort_by_cached_key(|row| std::cmp::Reverse(roster_key(field, row)));
        if selected.is_some_and(|(f, _)| f != field) {
            snapshot.data[field] = json!([]);
            cursors.insert(field.into(), Value::Null);
            continue;
        }
        let mut page = Vec::new();
        let mut bytes = 2usize;
        let mut more = false;
        for row in rows {
            if selected.is_some_and(|(_, key)| roster_key(field, &row).as_str() >= key) {
                continue;
            }
            let len = row.to_string().len() + usize::from(!page.is_empty());
            if len + 2 > max_bytes {
                return Err(Failure::new(500, "roster row exceeds its encoded budget"));
            }
            if bytes + len > max_bytes || (selected.is_some() && page.len() >= limit) {
                more = true;
                break;
            }
            bytes += len;
            page.push(row);
        }
        let cursor = if more {
            page.last()
                .map(|row| format!("{field}:{}", roster_key(field, row)))
        } else {
            None
        };
        cursors.insert(field.into(), json!(cursor));
        snapshot.data[field] = json!(page);
    }
    snapshot.data["before"] = Value::Object(cursors);
    snapshot.data["totals"] = Value::Object(totals);
    Ok(())
}

// The native row is generated by the observer, but strings in its nested
// state can still be provided by a runtime. Bound them before roster encoding.
pub(crate) fn native_list(mut row: Value) -> Value {
    row.as_object_mut().unwrap().remove("cwd");
    for (field, limit) in [("model", 256), ("effort", 64), ("parent", 128)] {
        row[field] = bounded(&row[field], limit);
    }
    if row["native"].is_object() {
        for (field, limit) in [("native_id", 256), ("unit", 256)] {
            row["native"][field] = bounded(&row["native"][field], limit);
        }
        if row["native"]["generation"].is_string() {
            row["native"]["generation"] = bounded(&row["native"]["generation"], 64);
        }
    }
    if row["record"].is_object() {
        // The agent detail header shares these patches and needs a file label.
        row["record"]["file"] = json!(
            row["record"]["file"]
                .as_str()
                .and_then(|path| path.rsplit('/').next())
                .map(|name| prefix(name, 128))
                .unwrap_or_default()
        );
        for (field, limit) in [("version", 128), ("last_line_at", 64)] {
            row["record"][field] = bounded(&row["record"][field], limit);
        }
        if row["record"]["open_tool"].is_object() {
            row["record"]["open_tool"]
                .as_object_mut()
                .unwrap()
                .remove("input");
            for (field, limit) in [("name", 128), ("since", 64)] {
                row["record"]["open_tool"][field] =
                    bounded(&row["record"]["open_tool"][field], limit);
            }
        }
        if row["record"]["mode"].is_object() {
            row["record"]["mode"]["value"] = bounded(&row["record"]["mode"]["value"], 128);
            row["record"]["mode"]["at"] = bounded(&row["record"]["mode"]["at"], 64);
        }
        row["record"]["turn"]["since"] = bounded(&row["record"]["turn"]["since"], 64);
    }
    if let Some(model) = row["model_state"].as_object_mut() {
        for value in model.values_mut() {
            if value.is_string() {
                *value = bounded(value, 256);
            } else if value.is_array() || value.is_object() {
                *value = Value::Null;
            }
        }
    }
    row["last_activity"] = time(&row["last_activity"]);
    row["seat_started"] = time(&row["seat_started"]);
    for field in ["started", "closed"] {
        if row["registry"].is_object() {
            row["registry"][field] = time(&row["registry"][field]);
        }
    }
    row
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_projection_has_no_recursive_history_and_preserves_evidence() {
        let row = json!({"state":"unconfirmed","mode":"xhigh","parent":"lead",
            "started":"2026-12-02T01:00:00Z","checked":"2026-12-02T01:03:00Z",
            "prompt":"/tmp/brief.md","task":"fix receipt","url":"https://chatgpt.com/c/fixture",
            "history":[{"tail":"x".repeat(500_000)}],"summary":"private","pending_url":"not evidence"});
        let actual = stream("fixture", &row);
        assert_eq!(actual["agent_name"], "chatgpt:fixture");
        assert_eq!(actual["model"], "xhigh");
        assert_eq!(actual["state"], "unconfirmed");
        assert_eq!(actual["task"], "fix receipt");
        assert_eq!(actual["parent"], "lead");
        assert_eq!(actual["task_ref"], "brief.md");
        assert!(actual["last_activity"].is_null());
        assert!(actual["started"].is_null());
        assert_eq!(actual["wait_started"], "2026-12-02T01:00:00+00:00");
        assert_eq!(actual["last_observed"], "2026-12-02T01:03:00+00:00");
        assert_eq!(actual["url"], "https://chatgpt.com/c/fixture");
        assert!(actual.get("history").is_none() && actual.get("summary").is_none());
        assert!(actual.to_string().len() < 1024);
        assert_eq!(
            stream("old", &json!({"state":"done","mode":"project"}))["model"],
            "pro"
        );
        assert!(stream("old", &json!({}))["model"].is_null());
    }

    #[test]
    fn oversized_stream_inventory_pages_without_losing_active_rows_or_history() {
        use crew_web::dto::Snapshot;
        use std::collections::{BTreeMap, BTreeSet};
        let streams = (0..1400).map(|i| stream(&format!("fixture-{i:04}"),
            &json!({"state":if i<5 {"working"} else {"done"},"mode":"xhigh","task":"\u{0001}".repeat(600),
                "history":[{"tail":"large".repeat(5000)}],"url":"https://chatgpt.com/c/fixture"})))
            .collect::<Vec<_>>();
        let snapshot = Snapshot {
            generation: "fixture".into(),
            seq: 1,
            taken_at: "2026-12-02T01:00:00Z".into(),
            view: "agents".into(),
            name: None,
            sources: BTreeMap::new(),
            data: json!({"agents":[],"streams":streams,"jobs":[],"closed_recent":[]}),
        };
        let mut before = None::<String>;
        let mut seen = BTreeSet::new();
        loop {
            let mut page = Snapshot {
                generation: snapshot.generation.clone(),
                seq: snapshot.seq,
                taken_at: snapshot.taken_at.clone(),
                view: snapshot.view.clone(),
                name: None,
                sources: BTreeMap::new(),
                data: snapshot.data.clone(),
            };
            roster_page(&mut page, before.as_deref(), 200).unwrap();
            assert!(serde_json::to_vec(&page).unwrap().len() < 256 * 1024);
            assert_eq!(page.data["totals"]["streams"], 1400);
            let rows = page.data["streams"].as_array().unwrap();
            if before.is_none() {
                assert!(rows.iter().take(5).all(|r| r["state"] == "working"));
            }
            for row in rows {
                assert!(seen.insert(row["name"].as_str().unwrap().to_owned()));
            }
            before = page.data["before"]["streams"].as_str().map(str::to_owned);
            if before.is_none() {
                break;
            }
        }
        assert_eq!(seen.len(), 1400);
    }

    #[test]
    fn shell_projection_uses_only_public_evidence() {
        let mut row = json!({"id":"unit","name":"/not/public","owner":"/private/seat","argv":["/private/bin","TOKEN=private"],
            "phase":"running","admitted_at":"2026-12-02T01:01:00Z","log_path":"/private/log","worktree":"/private"});
        let projected = job(&row).unwrap();
        assert_eq!(projected["provider"], "shell");
        assert_eq!(projected["job_name"], "unit");
        assert!(projected["parent"].is_null() && projected["started"].is_null());
        assert!(!projected.to_string().contains("private"));
        row["phase"] = json!("exited");
        for (exit, expected) in [
            (json!({}), "unknown"),
            (json!({"exit_code":0,"result":"success"}), "exited"),
            (json!({"exit_code":0,"result":"timeout"}), "failed"),
            (json!({"exit_code":13}), "failed"),
        ] {
            row["exit"] = exit;
            assert_eq!(job(&row).unwrap()["state"], expected);
        }
    }

    #[test]
    fn detached_provider_job_state_is_not_inferred_from_admission() {
        let row = json!({"id":"fixture", "name":"ask-one","owner":"chatgpt:parent",
            "argv":["/home/agent/.local/bin/crew","gemini","ask","--model","argon"],
            "phase":"queued","admitted_at":"2026-12-02T01:00:00Z"});
        let actual = job(&row).unwrap();
        assert_eq!(actual["provider"], "gemini");
        assert_eq!(actual["model"], "argon");
        assert_eq!(actual["state"], "queued");
        assert_eq!(actual["parent"], "chatgpt:parent");
        assert!(actual["last_activity"].is_null());
        assert!(actual["started"].is_null());
        assert_eq!(actual["wait_started"], "2026-12-02T01:00:00+00:00");
        let running = job(&json!({"id":"fixture-run", "name":"ask-two","owner":"lead",
            "argv":["codex","exec"],"agent":"codex","phase":"running","admitted_at":"2026-12-02T01:00:00Z"})).unwrap();
        assert!(running["started"].is_null());
        assert!(running["wait_started"].is_null());
        assert!(job(&json!({"id":"fixture","argv":["echo","gemini","ask"]})).is_none());
        assert_eq!(
            job(&json!({"id":"codex","argv":["codex"],"agent":"codex","phase":"unknown"})).unwrap()
                ["state"],
            "unknown"
        );
    }
}
