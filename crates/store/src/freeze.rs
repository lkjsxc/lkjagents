//! Persisted writer barrier. The fence and every admission/read-mark check share
//! SQLite's immediate write transaction, including when Core is not running.
use crate::{AuthorityRead, Store, clock::Clock, mail::Error};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use std::path::Path;

type Result<T> = std::result::Result<T, Error>;
const KEY: &str = "writer-fence";
fn db<T>(value: rusqlite::Result<T>) -> Result<T> {
    value.map_err(|_| Error::new("storage"))
}
fn saved(c: &Connection) -> Result<Option<Value>> {
    let text: Option<String> = db(c
        .query_row("SELECT value FROM meta WHERE key=?", [KEY], |r| r.get(0))
        .optional())?;
    text.map(|text| {
        let value =
            crate::strict::parse(text.as_bytes()).map_err(|_| Error::new("freeze_corrupt"))?;
        if value["version"] != 1 || !value["active"].is_boolean() || !value["id"].is_string() {
            return Err(Error::new("freeze_corrupt"));
        }
        Ok(value)
    })
    .transpose()
}
pub fn active(c: &Connection) -> Result<bool> {
    Ok(saved(c)?.is_some_and(|value| value["active"] == true))
}
/// Call inside the transaction that would write, before its first mutation.
pub fn require_open(c: &Connection) -> Result<()> {
    if active(c)? {
        Err(Error::new("state_frozen"))
    } else {
        Ok(())
    }
}
fn inflight(c: &Connection) -> Result<Value> {
    let count = |sql: &str| db(c.query_row(sql, [], |r| r.get::<_, i64>(0)));
    Ok(json!({
        "commands_pending":count("SELECT count(*) FROM commands WHERE result IS NULL")?,
        "attempts_unresolved":count("SELECT count(*) FROM attempts WHERE state IN ('attempted','accepted','uncertain')")?,
        "output_unconfirmed":count("SELECT count(*) FROM meta WHERE key GLOB 'mail-output:*' AND json_extract(value,'$.state')='claimed'")?,
        "wakes_pending":count("SELECT count(*) FROM wakes WHERE delivered_at IS NULL")?
    }))
}
pub fn status(c: &Connection) -> Result<Value> {
    Ok(json!({"outcome":"freeze_status","fence":saved(c)?,"inflight":inflight(c)?}))
}
/// The resident Core calls this at its serialized control boundary. An offline
/// caller must first exclude Core with AuthorityRead, as offline() does below.
/// Existing external attempts are retained; this is not an external-effect drain.
pub fn change(c: &mut Connection, id: &str, thaw: bool, ms: i64) -> Result<Value> {
    if id.is_empty()
        || id.len() > 160
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_:.".contains(&b))
        || ms < 0
    {
        return Err(Error::new("freeze_identity"));
    }
    let at = chrono::DateTime::from_timestamp_millis(ms)
        .ok_or_else(|| Error::new("clock"))?
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let tx = db(c.transaction_with_behavior(TransactionBehavior::Immediate))?;
    let old = saved(&tx)?;
    let history_key = format!("freeze-history:{id}");
    if thaw {
        let mut value = old.ok_or_else(|| Error::new("freeze_missing"))?;
        if value["id"] != id {
            return Err(Error::new("freeze_id_conflict"));
        }
        if value["active"] == false {
            return Ok(json!({"outcome":"thawed","replay":true,"fence":value}));
        }
        value["active"] = false.into();
        value["thawed_ms"] = ms.into();
        db(tx.execute("INSERT INTO meta(key,value) VALUES('hold',?) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [if value["hold_before"] == true { "1" } else { "0" }]))?;
        for key in [KEY, history_key.as_str()] {
            db(tx.execute("INSERT INTO meta(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value", params![key,value.to_string()]))?;
        }
        db(tx.execute(
            "INSERT INTO events(at,kind,metadata) VALUES(?,'writer_thawed',?)",
            params![at, json!({"id":id}).to_string()],
        ))?;
        db(tx.commit())?;
        return Ok(json!({"outcome":"thawed","replay":false,"fence":value}));
    }
    if let Some(value) = &old
        && value["active"] == true
    {
        if value["id"] != id {
            return Err(Error::new("freeze_id_conflict"));
        }
        return Ok(json!({"outcome":"frozen","replay":true,"fence":value}));
    }
    let retired: bool = db(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM meta WHERE key=?)",
        [&history_key],
        |r| r.get(0),
    ))?;
    if retired {
        return Err(Error::new("freeze_id_retired"));
    }
    let held: bool = db(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM meta WHERE key='hold' AND value='1')",
        [],
        |r| r.get(0),
    ))?;
    let maximum = |sql: &str| db(tx.query_row(sql, [], |r| r.get::<_, i64>(0)));
    let boundary = json!({
        "commands_seq":maximum("SELECT COALESCE(max(seq),0) FROM commands")?,
        "mail_rowid":maximum("SELECT COALESCE(max(rowid),0) FROM mail")?,
        "event_seq":maximum("SELECT COALESCE(max(seq),0) FROM events")?
    });
    let value = json!({"version":1,"id":id,"active":true,"at_ms":ms,"hold_before":held,
        "boundary":boundary,"inflight_at_boundary":inflight(&tx)?});
    for key in [KEY, history_key.as_str()] {
        db(tx.execute("INSERT INTO meta(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",params![key,value.to_string()]))?;
    }
    db(tx.execute(
        "INSERT INTO meta(key,value) VALUES('hold','1') ON CONFLICT(key) DO UPDATE SET value='1'",
        [],
    ))?;
    db(tx.execute(
        "INSERT INTO events(at,kind,metadata) VALUES(?,'writer_frozen',?)",
        params![at, json!({"id":id,"boundary":boundary}).to_string()],
    ))?;
    db(tx.commit())?;
    Ok(json!({"outcome":"frozen","replay":false,"fence":value}))
}
pub fn inspect(state: &Path) -> Result<Value> {
    let store = Store::read(state).map_err(|_| Error::new("store_read"))?;
    status(&store.connection)
}
pub fn offline(state: &Path, id: &str, thaw: bool) -> Result<Value> {
    if !state.is_absolute() {
        return Err(Error::new("state_path"));
    }
    let _guard = AuthorityRead::acquire(state)
        .map_err(|r| Error::new(r.refused.as_deref().unwrap_or("storage")))?;
    Store::read(state).map_err(|_| Error::new("store_read"))?;
    let mut store =
        Store::open(state).map_err(|r| Error::new(r.refused.as_deref().unwrap_or("storage")))?;
    change(&mut store.connection, id, thaw, Clock::System.now_ms())
}
