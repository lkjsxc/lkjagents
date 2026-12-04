//! Per-lifetime fuel from the native provider's own JSONL records.
pub(crate) mod breaker;
pub use breaker::report_name;
mod trace;

use crate::{Error, Result, checkouts, commands::meta};
use chrono::DateTime;
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};
use trace::Trace;

#[derive(Default)]
pub(crate) struct Meter {
    traces: BTreeMap<String, Trace>,
    pub(crate) next_sample_ms: i64,
}

struct Worker {
    name: String,
    provider: String,
    model: Option<String>,
    lifetime: String,
    spawned: Option<i64>,
    checkout: Option<PathBuf>,
    report_dir: Option<String>,
    done_at: Option<i64>,
    native: Option<String>,
    root: Option<PathBuf>,
}

fn timestamp(value: &Value) -> Option<i64> {
    Some(
        DateTime::parse_from_rfc3339(value.as_str()?)
            .ok()?
            .timestamp_millis(),
    )
}

fn checkout(row: &Value, field: &str) -> Option<PathBuf> {
    if row["checkout_lifetime"]["field"] == field && row["checkout_lifetime"]["id"] == row[field] {
        row["checkout"].as_str().map(PathBuf::from)
    } else {
        None
    }
}

fn workers(db: &Connection, state: &Path, browsers: bool) -> Result<Vec<Worker>> {
    let agents = meta(db, "snapshot:agents.json", json!({}))?;
    let mut sessions = db.prepare(
        "SELECT s.native_id,s.recipient,s.record_root,
                json_extract(s.spec,'$.model'),json_extract(s.spec,'$.unit'),
                json_extract(s.spec,'$.provider')
         FROM sessions s WHERE s.state='running' AND s.recipient IS NOT NULL",
    )?;
    let sessions = sessions
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(1)?,
                (
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ),
            ))
        })?
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
    let mut workers = Vec::new();
    for (name, row) in agents.as_object().into_iter().flatten() {
        if matches!(name.as_str(), "lead" | "concierge") || row["status"] == "closed" {
            continue;
        }
        let (Some(provider), Some(lifetime)) =
            (row["kind"].as_str(), row["spawn_request"].as_str())
        else {
            continue;
        };
        let unit = super::native_lifecycle::spawn_unit(&super::native_lifecycle::spawn_root(
            state, lifetime,
        ));
        let session = sessions
            .get(name)
            .filter(|(native, _, _, saved_unit, saved_provider)| {
                saved_provider.as_deref() == Some(provider)
                    && (row["native_id"] == *native
                        || saved_unit.as_deref() == unit.strip_suffix(".service"))
            });
        workers.push(Worker {
            name: name.clone(),
            provider: provider.into(),
            model: session
                .and_then(|(_, _, model, _, _)| model.clone())
                .or_else(|| row["model"].as_str().map(str::to_owned)),
            lifetime: lifetime.into(),
            spawned: timestamp(&row["started"]),
            checkout: checkout(row, "spawn_request"),
            report_dir: Some(row["report_dir"].as_str().unwrap_or(name).into()),
            done_at: timestamp(&row["ended"]),
            native: session.map(|(native, _, _, _, _)| native.clone()),
            root: session.and_then(|(_, root, _, _, _)| root.as_ref().map(PathBuf::from)),
        });
    }
    if browsers {
        let mut query = db.prepare(
            "SELECT name,row FROM streams
             WHERE json_extract(row,'$.state') IN ('admitted','working','unknown','unconfirmed')
             ORDER BY name",
        )?;
        for row in query.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })? {
            let (name, row) = row?;
            let row: Value = serde_json::from_str(&row).map_err(|_| Error::from("stream_row"))?;
            workers.push(Worker {
                name: format!("chatgpt:{name}"),
                provider: "chatgpt".into(),
                model: row["mode"].as_str().map(str::to_owned),
                lifetime: row["tracking_id"].as_str().unwrap_or("").into(),
                spawned: timestamp(&row["started"]),
                checkout: checkout(&row, "tracking_id"),
                report_dir: None,
                done_at: None,
                native: None,
                root: None,
            });
        }
    }
    workers.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(workers)
}

#[derive(Default)]
struct Fuel {
    context: Option<u64>,
    cache_read: Option<u64>,
    input: Option<u64>,
    output: Option<u64>,
    turns: Option<u64>,
    active_ms: Option<u64>,
    active_turn: bool,
    commits: Option<u64>,
}

impl Meter {
    fn sample(&mut self, worker: &Worker, now: i64) -> Fuel {
        let mut fuel = self.sample_trace(worker, now);
        if let (Some(path), Some(spawned)) = (&worker.checkout, worker.spawned) {
            fuel.commits = recent_commits(path, spawned);
        }
        fuel
    }

    fn sample_trace(&mut self, worker: &Worker, now: i64) -> Fuel {
        match (&worker.native, &worker.root, worker.spawned) {
            (Some(native), Some(root), Some(spawned)) => self
                .traces
                .entry(native.clone())
                .or_default()
                .sample(&worker.provider, native, root, spawned, now),
            _ => Fuel::default(),
        }
    }
}

fn recent_commits(path: &Path, spawned: i64) -> Option<u64> {
    if checkouts::resolve(path).ok()?.as_path() != path {
        return None;
    }
    let since = format!("--since-as-filter=@{}", spawned.div_euclid(1000));
    let output = checkouts::git(path)
        .args(["rev-list", "--first-parent", "--count", &since, "HEAD"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    std::str::from_utf8(&output.stdout)
        .ok()?
        .trim()
        .parse()
        .ok()
}

pub fn report(state: &Path, now: i64) -> Result<Value> {
    let store = crew_store::Store::read(state).map_err(|_| Error::from("fuel_store"))?;
    let workers = workers(&store.connection, state, true)?;
    Ok(report_rows(&mut Meter::default(), workers, now, |_| false))
}

impl crate::Core {
    pub(crate) fn worker_fuel_report(&mut self) -> Result<Value> {
        let workers = workers(self.receipt.database(), &self.state, true)?;
        let now = self.clock.now_ms();
        let mut meter = std::mem::take(&mut self.worker_fuel);
        let report = report_rows(&mut meter, workers, now, |native| {
            self.session_call(native, json!({"op":"health"}))
                .is_ok_and(|health| {
                    health["native_id"] == native
                        && health["outcome"] == "alive"
                        && health["busy"] == true
                })
        });
        self.worker_fuel = meter;
        Ok(report)
    }
}

fn report_rows(
    meter: &mut Meter,
    workers: Vec<Worker>,
    now: i64,
    mut busy: impl FnMut(&str) -> bool,
) -> Value {
    let mut rows = Vec::new();
    for worker in workers {
        let mut fuel = meter.sample(&worker, now);
        if fuel.active_turn && !worker.native.as_deref().is_some_and(&mut busy) {
            fuel.active_ms = None;
        }
        rows.push(json!({
            "name":worker.name,"provider":worker.provider,"model":worker.model,
            "age_ms":worker.spawned.and_then(|start| now.checked_sub(start)).filter(|age| *age >= 0),
            "context":fuel.context,"cache_read":fuel.cache_read,"uncached_input":fuel.input,
            "output":fuel.output,"turns":fuel.turns,"active_ms":fuel.active_ms,"commits":fuel.commits,
        }));
    }
    json!({"outcome":"worker_fuel","workers":rows})
}
