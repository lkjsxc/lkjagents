//! Reuse the strict decoding of the current agents snapshot during polling.
use crate::{Error, Result};
use rusqlite::{Connection, OptionalExtension, types::ValueRef};
use serde_json::{Value, json};
use std::sync::Arc;

#[derive(Default)]
pub(super) struct AgentSnapshot {
    decoded: Option<(String, Arc<Value>)>,
}

impl AgentSnapshot {
    pub(super) fn read(&mut self, db: &Connection) -> Result<Arc<Value>> {
        // Read at every original call site, including after Core's own writes.
        // Exact bytes (not a timestamp, hash or data_version) witness that the
        // already strictly parsed value is identical to the current Store row.
        let result = db
            .query_row(
                "SELECT value FROM meta WHERE key='snapshot:agents.json'",
                [],
                |row| -> rusqlite::Result<Result<Arc<Value>>> {
                    if let Some((raw, parsed)) = &self.decoded
                        && row.get_ref(0)? == ValueRef::Text(raw.as_bytes())
                    {
                        return Ok(Ok(Arc::clone(parsed)));
                    }
                    let raw: String = row.get(0)?;
                    let parsed = match crew_store::strict::parse(raw.as_bytes()) {
                        Ok(value) => Arc::new(value),
                        Err(error) => return Ok(Err(Error::from(error))),
                    };
                    self.decoded = Some((raw, Arc::clone(&parsed)));
                    Ok(Ok(parsed))
                },
            )
            .optional()?;
        match result {
            Some(result) => result,
            None => {
                self.decoded = None;
                Ok(Arc::new(json!({})))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_reads_reuse_decoding_but_each_read_observes_current_bytes() {
        let db = Connection::open_in_memory().unwrap();
        db.execute("CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT)", [])
            .unwrap();
        let mut snapshot = AgentSnapshot::default();
        assert_eq!(*snapshot.read(&db).unwrap(), json!({}));
        let write = |raw: &str| {
            db.execute(
                "INSERT INTO meta(key,value) VALUES('snapshot:agents.json',?)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                [raw],
            )
            .unwrap();
        };
        let mut agents = serde_json::Map::new();
        for i in 0..1235 {
            agents.insert(
                format!("fixture-agent-{i:04}"),
                json!({"status":"closed","description":"a".repeat(2170)}),
            );
        }
        let raw = Value::Object(agents).to_string();
        write(&raw);
        let first = snapshot.read(&db).unwrap();
        // Three poll consumers per tick; no additional full decode when bytes
        // have not changed, even across ticks.
        for _ in 0..30 {
            assert!(Arc::ptr_eq(&first, &snapshot.read(&db).unwrap()));
        }
        // A write through this very connection (not data_version) must be visible.
        let updated = raw.replacen("\"closed\"", "\"running\"", 1);
        write(&updated);
        let second = snapshot.read(&db).unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
        assert_eq!(second["fixture-agent-0000"]["status"], "running");
        assert_eq!(first["fixture-agent-0000"]["status"], "closed");
        // Never fall back to a previously valid parse on malformed current data.
        write(r#"{"a":1,"a":2}"#);
        assert_eq!(snapshot.read(&db).unwrap_err().reason, "dup_key");
        db.execute("DELETE FROM meta", []).unwrap();
        assert_eq!(*snapshot.read(&db).unwrap(), json!({}));
        write(&updated);
        assert_eq!(*snapshot.read(&db).unwrap(), *second);
        assert!(!Arc::ptr_eq(&second, &snapshot.read(&db).unwrap()));
    }
}
