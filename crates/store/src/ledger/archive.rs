use crate::{AuthorityRead, Store, mail::Error, store::verified_backup};
use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::Path;

type Result<T> = std::result::Result<T, Error>;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveManifest {
    reason: String,
    tasks: Vec<Candidate>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Candidate {
    id: String,
    expected_row_sha256: String,
    superseded_by: String,
}

fn hash(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

fn sha256(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn db<T>(result: rusqlite::Result<T>) -> Result<T> {
    result.map_err(|_| Error::new("archive_storage"))
}

fn store_error(report: super::Report) -> Error {
    Error::new(report.refused.as_deref().unwrap_or("storage"))
}

impl ArchiveManifest {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        Self::from_value(crate::strict::parse(bytes).map_err(Error::new)?)
    }

    pub fn from_value(value: Value) -> Result<Self> {
        let mut manifest: Self =
            serde_json::from_value(value).map_err(|_| Error::new("archive_manifest"))?;
        if !matches!(
            manifest.reason.as_str(),
            "retired_proof_gate" | "retired_migration_gate"
        ) || manifest.tasks.is_empty()
            || manifest.tasks.iter().any(|task| {
                task.id.strip_prefix("task:").is_none_or(|id| {
                    id.is_empty() || id.chars().any(|c| c.is_whitespace() || c.is_control())
                }) || !sha256(&task.expected_row_sha256)
                    || task.superseded_by.trim().is_empty()
                    || task.superseded_by == task.id
            })
        {
            return Err(Error::new("archive_manifest"));
        }
        manifest.tasks.sort_by(|a, b| a.id.cmp(&b.id));
        if manifest
            .tasks
            .windows(2)
            .any(|pair| pair[0].id == pair[1].id)
        {
            return Err(Error::new("archive_duplicate_task"));
        }
        Ok(manifest)
    }

    fn id(&self) -> String {
        hash(&serde_json::to_string(self).expect("serializable archive manifest"))
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct References {
    attempts: i64,
    mail: i64,
    timers: i64,
    occurrences: i64,
}

struct Row {
    raw: String,
    owner: String,
    status: String,
    references: References,
    protected: bool,
}

fn rows(c: &Connection, manifest: &ArchiveManifest, command: &str) -> Result<Vec<Option<Row>>> {
    let ids = json!(
        manifest
            .tasks
            .iter()
            .map(|task| &task.id)
            .collect::<Vec<_>>()
    );
    let mut query = db(c.prepare(
        "WITH candidates AS MATERIALIZED (SELECT value AS id, key FROM json_each(?1)),
         active_refs AS MATERIALIZED (
             SELECT DISTINCT i.id FROM task_policy t, json_tree(t.row) j,
               json_each(json_array(j.atom,j.key)) ref JOIN candidates i ON ref.value=i.id
             WHERE NOT t.historical AND t.id!=i.id AND ref.type='text'
         ),
         pending_refs AS MATERIALIZED (
             SELECT DISTINCT i.id FROM commands c, json_tree(c.body) j,
               json_each(json_array(j.atom,j.key)) ref JOIN candidates i ON ref.value=i.id
             WHERE c.result IS NULL AND c.id!=?2 AND ref.type='text'
         )
         SELECT t.row, t.owner, t.status,
             (SELECT count(*) FROM attempts a WHERE a.task_id=t.id),
             (SELECT count(*) FROM mail m WHERE m.task_id=t.id),
             (SELECT count(*) FROM timers x WHERE x.task_id=t.id),
             (SELECT count(*) FROM timer_occurrences o WHERE o.timer_id=t.id),
             NOT t.unfenced OR t.archived OR t.status IN ('active','monitoring')
             OR (json_type(t.row,'$.execution_owner') IS NOT NULL
                 AND json_type(t.row,'$.execution_owner')!='null'
                 AND (json_type(t.row,'$.execution_owner')!='text'
                      OR NOT EXISTS(SELECT 1 FROM principals p
                          WHERE p.name=json_extract(t.row,'$.execution_owner')
                            AND p.state IN ('closed','done','stopped'))))
             OR EXISTS(SELECT 1 FROM principals p WHERE p.name=t.owner
                       AND p.kind IN ('helper','stream') AND p.state NOT IN ('closed','done','stopped'))
             OR EXISTS(SELECT 1 FROM sessions s WHERE s.state='running'
                       AND s.recipient=json_extract(t.row,'$.execution_owner'))
             OR EXISTS(SELECT 1 FROM timers x WHERE x.task_id=t.id AND x.enabled)
             OR t.pending_delivery
             OR EXISTS(SELECT 1 FROM active_refs r WHERE r.id=t.id)
             OR EXISTS(SELECT 1 FROM pending_refs r WHERE r.id=t.id)
         FROM candidates i LEFT JOIN task_policy t ON t.id=i.id ORDER BY i.key",
    ))?;
    let mapped = db(query.query_map(params![ids.to_string(), command], |r| {
        let Some(raw) = r.get::<_, Option<String>>(0)? else {
            return Ok(None);
        };
        Ok(Some(Row {
            raw,
            owner: r.get(1)?,
            status: r.get(2)?,
            references: References {
                attempts: r.get(3)?,
                mail: r.get(4)?,
                timers: r.get(5)?,
                occurrences: r.get(6)?,
            },
            protected: r.get(7)?,
        }))
    }))?;
    db(mapped.collect())
}

fn receipt(c: &Connection, id: &str) -> Result<Option<Value>> {
    let text: Option<String> = db(c
        .query_row(
            "SELECT receipt FROM archive_batches WHERE batch_id=?",
            [id],
            |r| r.get(0),
        )
        .optional())?;
    text.map(|s| crate::strict::parse(s.as_bytes()).map_err(Error::new))
        .transpose()
}

fn plan(manifest: &ArchiveManifest, id: &str, rows: &[Option<Row>]) -> Value {
    let tasks: Vec<_> = manifest
        .tasks
        .iter()
        .zip(rows)
        .map(|(task, row)| {
            let Some(row) = row else {
                return json!({"id":task.id,"hold":"task_missing"});
            };
            let sha = hash(&row.raw);
            let hold = if sha != task.expected_row_sha256 {
                Some("row_changed")
            } else if row.protected {
                Some("task_protected")
            } else {
                None
            };
            json!({"id":task.id,"row_sha256":sha,"owner":row.owner,"previous_status":row.status,
               "references":row.references,"superseded_by":task.superseded_by,"hold":hold})
        })
        .collect();
    let mut plan = json!({"batch_id":id,"reason":manifest.reason,"tasks":tasks});
    plan["plan_sha256"] = json!(hash(&plan.to_string()));
    if tasks.iter().any(|row| !row["hold"].is_null()) {
        plan["outcome"] = json!("refused");
        plan["reason_code"] = json!("archive_hold");
    } else {
        plan["outcome"] = json!("archive_plan");
    }
    plan
}

pub fn plan_archive(state: &Path, manifest: &ArchiveManifest) -> Result<Value> {
    let mut store = Store::read(state).map_err(store_error)?;
    Store::require_current(&store.connection).map_err(store_error)?;
    let tx = db(store.connection.transaction())?;
    let id = manifest.id();
    match receipt(&tx, &id)? {
        Some(receipt) => Ok(receipt),
        None => Ok(plan(manifest, &id, &rows(&tx, manifest, "")?)),
    }
}

/// Core application owns the running scheduler. Only use this path when its
/// lifetime lock can be held through the commit.
pub fn try_archive_offline(
    state: &Path,
    manifest: &ArchiveManifest,
    expected: &str,
) -> Result<Option<Value>> {
    if !sha256(expected) {
        return Err(Error::new("archive_plan_hash"));
    }
    let store = Store::read(state).map_err(store_error)?;
    Store::require_current(&store.connection).map_err(store_error)?;
    if let Some(saved) = receipt(&store.connection, &manifest.id())? {
        if saved["plan_sha256"] != expected {
            return Err(Error::new("archive_plan_hash"));
        }
        return Ok(Some(saved));
    }
    drop(store);
    let _authority = match AuthorityRead::acquire(state) {
        Ok(guard) => guard,
        Err(report) if report.refused.as_deref() == Some("core_running") => return Ok(None),
        Err(report) => return Err(store_error(report)),
    };
    let mut c = Store::write_current(state).map_err(store_error)?;
    let tx = db(c.transaction_with_behavior(TransactionBehavior::Immediate))?;
    let at = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let result = apply_archive(&tx, state, manifest, expected, "", &at)?;
    db(tx.commit())?;
    Ok(Some(result))
}

pub fn apply_archive(
    tx: &Transaction<'_>,
    state: &Path,
    manifest: &ArchiveManifest,
    expected: &str,
    command: &str,
    at: &str,
) -> Result<Value> {
    if !sha256(expected) {
        return Err(Error::new("archive_plan_hash"));
    }
    let id = manifest.id();
    if let Some(receipt) = receipt(tx, &id)? {
        if receipt["plan_sha256"] != expected {
            return Err(Error::new("archive_plan_hash"));
        }
        return Ok(receipt);
    }
    crate::freeze::require_open(tx)?;
    let before = rows(tx, manifest, command)?;
    let plan = plan(manifest, &id, &before);
    if plan["outcome"] != "archive_plan" {
        return Err(Error::new("archive_hold"));
    }
    if plan["plan_sha256"] != expected {
        return Err(Error::new("archive_plan_hash"));
    }

    // BEGIN IMMEDIATE holds the only writer slot. A separate read connection
    // copies the same pre-mutation snapshot, including its committed WAL frames.
    let source = Store::read(state).map_err(store_error)?;
    let version = db(tx.pragma_query_value(None, "user_version", |r| r.get(0)))?;
    let backup = verified_backup(
        &source.connection,
        state,
        &format!("before-archive-{id}"),
        version,
    )
    .map_err(store_error)?;
    let receipt = json!({"outcome":"archived","batch_id":id,"plan_sha256":expected,
                        "archived_at":at,"count":before.len(),"backup":backup});
    db(tx.execute(
        "INSERT INTO archive_batches(batch_id,plan_sha256,receipt) VALUES(?,?,?)",
        params![id, expected, receipt.to_string()],
    ))?;
    for (task, old) in manifest.tasks.iter().zip(&before) {
        let old = old.as_ref().ok_or_else(|| Error::new("archive_hold"))?;
        let mut row = crate::strict::parse(old.raw.as_bytes()).map_err(Error::new)?;
        row["status"] = json!("done");
        row["archive"] = json!({
            "at":at,"reason":manifest.reason,"previous_status":old.status,"batch_id":id,
            "resolution":if old.status == "done" {"previously_completed"} else {"cancelled"},
            "superseded_by":task.superseded_by
        });
        db(tx.execute(
            "INSERT INTO archived_tasks(task_id,batch_id,original_row) VALUES(?,?,?)",
            params![task.id, id, old.raw],
        ))?;
        if db(tx.execute(
            "UPDATE tasks SET row=? WHERE id=? AND row=?",
            params![row.to_string(), task.id, old.raw],
        ))? != 1
        {
            return Err(Error::new("archive_row_changed"));
        }
    }
    let after = rows(tx, manifest, command)?;
    if before.iter().zip(&after).any(|(a, b)| match (a, b) {
        (Some(a), Some(b)) => {
            a.owner != b.owner || a.references != b.references || b.status != "done"
        }
        _ => true,
    }) {
        return Err(Error::new("archive_references_changed"));
    }
    let violations: bool = db(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_foreign_key_check)",
        [],
        |r| r.get(0),
    ))?;
    if violations {
        return Err(Error::new("archive_foreign_keys"));
    }
    Ok(receipt)
}

pub fn archived(state: &Path) -> Result<Value> {
    let store = Store::read(state).map_err(store_error)?;
    let mut q = db(store.connection.prepare(
        "SELECT t.row FROM archived_tasks a JOIN tasks t ON t.id=a.task_id ORDER BY a.task_id",
    ))?;
    let mapped = db(q.query_map([], |r| r.get::<_, String>(0)))?;
    let rows = db(mapped.collect::<rusqlite::Result<Vec<_>>>())?;
    let rows = rows
        .iter()
        .map(|row| crate::strict::parse(row.as_bytes()).map_err(Error::new))
        .collect::<Result<Vec<_>>>()?;
    Ok(json!({"outcome":"archive_inventory","tasks":rows}))
}
