//! Durable CLI admission. Only the resident Core applies these requests.
use crate::{Store, clock::Clock, mail::Error};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use std::{fs::DirBuilder, os::unix::fs::DirBuilderExt, path::Path};

type Result<T> = std::result::Result<T, Error>;

fn db<T>(value: rusqlite::Result<T>) -> Result<T> {
    value.map_err(|_| Error::new("storage"))
}

pub fn lookup(connection: &Connection, id: &str) -> Result<Option<Value>> {
    let row: Option<Option<String>> = db(connection
        .query_row("SELECT result FROM commands WHERE id=?", [id], |row| {
            row.get(0)
        })
        .optional())?;
    row.map(|result| match result {
        Some(text) => crate::strict::parse(text.as_bytes()).map_err(Error::new),
        None => Ok(json!({"outcome":"admitted","request_id":id})),
    })
    .transpose()
}

pub fn read(state: &Path, id: &str) -> Result<Value> {
    let store = Store::read(state).map_err(|_| Error::new("store_read"))?;
    lookup(&store.connection, id)?.ok_or_else(|| Error::new("request_missing"))
}

/// Reusing a request id is a read of the original result, never a second effect.
pub fn admit(state: &Path, id: &str, body: &Value) -> Result<Value> {
    if !state.is_absolute()
        || id.is_empty()
        || id.len() > 200
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_:.".contains(&b))
    {
        return Err(Error::new("command_identity"));
    }
    let op = body["op"]
        .as_str()
        .ok_or_else(|| Error::new("command_operation"))?;
    if ![
        "timer",
        "timer_remove",
        "timer_pause",
        "timer_resume",
        "queue_add",
        "queue_next",
        "queue_done",
        "done",
        "checkout",
        "job_run",
        "job_stop",
        "handoff",
        "ledger_archive",
        "close",
        "spawn",
        "meta",
        "model",
        "stream_track",
        "stream_control",
        "stream_observe",
        "stream_mail_send",
        "stream_mail_prepare",
        "stream_mail_dispatch",
        "stream_mail_result",
        "stream_mail_reconcile",
        "stream_continue",
        "stream_stop_result",
        "stream_continue_result",
        "stream_begin",
        "stream_dispatch",
        "stream_cancel",
        "stream_result",
        "stream_locator",
        "stream_reconcile",
        "limits_observe",
        "maintenance_observe",
        "claude_usage",
        "claude_spawn_preflight",
        "maintenance_authorize",
        "edge_observe",
        crate::owner_posts::OPERATION,
        crate::owner_posts::REPLY,
    ]
    .contains(&op)
    {
        return Err(Error::new("command_operation"));
    }
    let text = body.to_string();
    if text.len() > 1024 * 1024 {
        return Err(Error::new("command_size"));
    }
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(state)
        .map_err(|_| Error::new("storage"))?;
    let mut store =
        Store::open(state).map_err(|r| Error::new(r.refused.as_deref().unwrap_or("storage")))?;
    let tx = db(store
        .connection
        .transaction_with_behavior(TransactionBehavior::Immediate))?;
    crate::freeze::require_open(&tx)?;
    let previous: Option<String> = db(tx
        .query_row("SELECT body FROM commands WHERE id=?", [id], |row| {
            row.get(0)
        })
        .optional())?;
    if let Some(previous) = previous {
        if previous != text {
            return Err(Error::new("command_id_conflict"));
        }
        return lookup(&tx, id)?.ok_or_else(|| Error::new("request_missing"));
    }
    db(tx.execute(
        "INSERT INTO commands(id,body,admitted_ms) VALUES(?,?,?)",
        params![id, text, Clock::System.now_ms()],
    ))?;
    db(tx.commit())?;
    Ok(json!({"outcome":"admitted","request_id":id}))
}
