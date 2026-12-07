//! Explicit close revokes local authority first. The daemon confirms the
//! provider effect outside its command loop and persists the result.
use crate::{
    Core, Result,
    commands::{meta, put_meta, put_stream, stream},
    stream_commands::{conversation_url, fenced, same_conversation},
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use std::{
    path::Path,
    process::{Command, Stdio},
    thread::{self, JoinHandle},
};

pub(super) fn prepare(
    db: &Connection,
    request: &str,
    name: &str,
    previous: &Value,
    row: &mut Value,
) -> Result<Option<Value>> {
    if row["provider_close"]["pending"] == true && row["provider_close"]["request_id"] != request {
        return Ok(Some(json!({
            "name":format!("chatgpt:{name}"), "url":row["provider_close"]["url"],
            "outcome":"still_running", "why":"an earlier close is still checking the provider",
        })));
    }
    let unresolved_send =
        row["provider_close"]["unresolved_send"] == true || fenced(db, name, row)?;
    if !matches!(
        previous.as_str(),
        Some("working" | "unknown" | "unconfirmed")
    ) && row["provider_close"]["outcome"] != "still_running"
        && !unresolved_send
    {
        return Ok(None);
    }
    let address = row["url"].as_str().filter(|url| conversation_url(url));
    let pending = address.is_some();
    let stop = json!({
        "name": format!("chatgpt:{name}"), "url": address, "outcome": "still_running",
        "why": if pending { "provider stop has not been confirmed" } else { "no recorded conversation URL" },
        "pending": pending,
    });
    row["provider_close"] = json!({
        "request_id":request, "outcome":stop["outcome"], "pending":pending,
        "url":stop["url"], "why":stop["why"], "unresolved_send":unresolved_send,
    });
    Ok(Some(stop))
}

pub(super) fn receipt(name: &str, id: &str, stops: &[Value]) -> Value {
    let outcome = if stops.iter().any(|stop| stop["pending"] == true) {
        "stopping"
    } else if stops.iter().any(|stop| stop["outcome"] == "still_running") {
        "still_running"
    } else {
        "closed"
    };
    let mut result = json!({"outcome":outcome,"name":name,"request_id":id});
    if !stops.is_empty() {
        result["provider_stops"] = json!(stops);
        if let [stop] = stops {
            result["url"] = stop["url"].clone();
        }
    }
    result
}

pub(super) fn schedule(db: &Connection, id: &str, result: &Value) -> Result<()> {
    if result["outcome"] == "stopping" {
        put_meta(db, &format!("stream-close:{id}"), result)?;
    }
    Ok(())
}

pub(super) fn pending_at(db: &Connection, url: &str) -> Result<bool> {
    let mut query = db.prepare(
        "SELECT json_extract(row,'$.provider_close.url') FROM streams
         WHERE json_extract(row,'$.state')='closed' AND json_extract(row,'$.provider_close.pending')=1",
    )?;
    for address in query.query_map([], |row| row.get::<_, String>(0))? {
        if same_conversation(&json!(address?), url) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[derive(Default)]
pub(super) struct Worker {
    active: Option<Active>,
}

struct Active {
    key: String,
    name: String,
    job: JoinHandle<Value>,
}

fn browser_stop(root: &Path, state: &Path, name: &str, row: &Value) -> Value {
    let Ok(executable) = std::env::current_exe() else {
        return failure("provider stop executable is unavailable");
    };
    let output = Command::new("/usr/bin/timeout")
        .args(["--kill-after=5s", "240s", "/usr/bin/python3", "-I"])
        .arg(root.join("bin/crew-adapters"))
        .args(["_stop-stream", name])
        .arg(
            row["provider_close"]["request_id"]
                .as_str()
                .unwrap_or_default(),
        )
        .arg(row["url"].as_str().unwrap_or_default())
        .arg(row["browser"].as_str().unwrap_or(""))
        .env("CREW_STATE", state)
        .env("CREW_EXECUTABLE", executable)
        .env("CREW_ADAPTER_ROOT", root)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    match output {
        Ok(output) if output.status.success() => serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|_| failure("provider stop response was unreadable")),
        _ => failure("provider stop adapter failed or timed out"),
    }
}

fn failure(why: &str) -> Value {
    json!({"ok":false,"why":why})
}

fn current_stream(db: &Connection, name: &str) -> Result<Value> {
    match stream(db, name) {
        Err(error) if error.reason == "stream_missing" => Ok(Value::Null),
        result => result,
    }
}

impl Worker {
    pub(super) fn tick(&mut self, core: &mut Core, root: Option<&Path>) -> Result<()> {
        if core.is_frozen()? {
            return Ok(());
        }
        if let Some(active) = &self.active {
            if !active.job.is_finished() {
                return Ok(());
            }
            let active = self.active.take().unwrap();
            let result = active
                .job
                .join()
                .unwrap_or_else(|_| failure("provider stop worker failed"));
            settle(core, &active.key, &active.name, &result)?;
        }
        let db = core.receipt.database();
        let key: Option<String> = db
            .query_row(
                "SELECT key FROM meta WHERE key GLOB 'stream-close:*' ORDER BY key LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let Some(key) = key else { return Ok(()) };
        let request = meta(db, &key, Value::Null)?;
        let target = request["provider_stops"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|stop| stop["pending"] == true)
            .ok_or("stream_close_target")?;
        let name = target["name"]
            .as_str()
            .and_then(|name| name.strip_prefix("chatgpt:"))
            .ok_or("stream_close_target")?
            .to_owned();
        let row = current_stream(db, &name)?;
        let Some(root) = root else {
            return settle(
                core,
                &key,
                &name,
                &failure("provider stop adapter is unavailable"),
            );
        };
        if !bound(&request, &row, &target["url"]) {
            return settle(
                core,
                &key,
                &name,
                &failure("closed conversation binding changed"),
            );
        }
        let root = root.to_path_buf();
        let state = core.state.clone();
        let target = name.clone();
        let job = thread::Builder::new()
            .name("chatgpt-close".into())
            .spawn(move || browser_stop(&root, &state, &target, &row));
        match job {
            Ok(job) => self.active = Some(Active { key, name, job }),
            Err(_) => settle(
                core,
                &key,
                &name,
                &failure("could not start provider stop worker"),
            )?,
        }
        Ok(())
    }
}

fn bound(request: &Value, row: &Value, url: &Value) -> bool {
    row["state"] == "closed"
        && row["provider_close"]["request_id"] == request["request_id"]
        && row["provider_close"]["pending"] == true
        && row["url"] == *url
}

fn settle(core: &mut Core, key: &str, name: &str, result: &Value) -> Result<()> {
    let tx = core
        .receipt
        .database_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut request = meta(&tx, key, Value::Null)?;
    let mut row = current_stream(&tx, name)?;
    let id = request["request_id"].clone();
    let matches = bound(&request, &row, &row["url"]);
    let stops = request["provider_stops"]
        .as_array_mut()
        .ok_or("stream_close_target")?;
    let stop = stops
        .iter_mut()
        .find(|stop| stop["name"] == format!("chatgpt:{name}"))
        .ok_or("stream_close_target")?;
    let why = if !matches || stop["url"] != row["url"] {
        Some("closed conversation binding changed")
    } else if row["provider_close"]["unresolved_send"] == true || fenced(&tx, name, &row)? {
        Some("a send overlapped close and its provider stop is unverified")
    } else if result["ok"] != true || result["stopped"] != true || result["url"] != stop["url"] {
        Some(
            result["why"]
                .as_str()
                .unwrap_or("provider stop has not been confirmed"),
        )
    } else {
        None
    };
    stop["outcome"] = json!(if why.is_some() {
        "still_running"
    } else {
        "stopped"
    });
    stop["why"] = json!(why);
    stop.as_object_mut().unwrap().remove("pending");
    if matches {
        let closure = &mut row["provider_close"];
        closure["outcome"] = stop["outcome"].clone();
        closure["why"] = stop["why"].clone();
        closure.as_object_mut().unwrap().remove("pending");
        put_stream(&tx, name, &row)?;
    }
    let response = receipt(
        request["name"].as_str().ok_or("stream_close_target")?,
        id.as_str().ok_or("stream_close_target")?,
        request["provider_stops"].as_array().unwrap(),
    );
    if response["outcome"] == "stopping" {
        put_meta(&tx, key, &response)?;
    } else {
        tx.execute("DELETE FROM meta WHERE key=?", [key])?;
    }
    tx.execute(
        "UPDATE commands SET result=? WHERE id=? AND json_extract(result,'$.outcome')='stopping'",
        params![response.to_string(), id.as_str()],
    )?;
    tx.commit()?;
    Ok(())
}
