//! SQLite snapshots and native display journals.
use crate::{
    files::{Document, DocumentKind, Tail, now, read_bounded},
    journals::{ArchiveCatalog, Beat, Journal, Journals, LIVE_SLICE},
    model::{AgentMetadata, Model, budget, full_agent_text},
    owner_posts::OwnerPosts,
};
use crew_records::Vendor;
use crew_web::{
    dto::{Config, Failure, Snapshot, Source, SourceState, View},
    hub::Hub,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

const LEAD: &str = "lead";
const LEAD_AGY_STREAM: &str = "lead-agy/stream.ndjson";
const CONCIERGE: &str = "concierge";
const CONCIERGE_CLAUDE_STREAM: &str = "concierge-claude/stream.ndjson";
const EXTERNAL_STREAMS: [(&str, &str, Vendor); 2] = [
    (LEAD, LEAD_AGY_STREAM, Vendor::Antigravity),
    (CONCIERGE, CONCIERGE_CLAUDE_STREAM, Vendor::ClaudeStream),
];

#[cfg(test)]
#[path = "external_stream_tests.rs"]
mod external_stream_tests;

pub struct StoreObserver {
    model: Mutex<Model>,
    hub: Arc<Hub>,
    state: PathBuf,
    journals: Mutex<Journals>,
    health: Mutex<Health>,
    metadata_ready: Condvar,
    mail: Mutex<BTreeMap<String, MailSignatures>>,
    posts: Option<OwnerPosts>,
    lock_waits: fn(&Path) -> LockWaits,
    lock_wait_cache: Mutex<Option<(Instant, LockWaits)>>,
}
#[derive(Clone)]
pub struct LockWait {
    pub reason: String,
    pub since: String,
}
pub type LockWaits = BTreeMap<String, LockWait>;
// A parent may have several outstanding jobs without being blocked on any
// particular one. Failure-only recurring work creates no success dependency.
fn delegation_owner<'a>(
    job: &'a Value,
    raw: &Value,
    streams: &Map<String, Value>,
) -> Option<&'a str> {
    if job["failure_only"] != false
        || !matches!(
            job["state"].as_str(),
            Some("queued" | "starting" | "running")
        )
    {
        return None;
    }
    let owner = job["parent"].as_str()?;
    if let Some(name) = owner.strip_prefix("chatgpt:") {
        let stream = streams.get(name)?;
        let conversation = raw["conversation"].as_str().filter(|id| !id.is_empty())?;
        if crew_store::mail::conversation(stream) != Some(conversation)
            || crew_store::mail::replacing_conversation(stream)
            || matches!(stream["state"].as_str(), Some("closed" | "retired"))
        {
            return None;
        }
    }
    Some(owner)
}

fn observe_job_locks(jobs: &mut [Value], lock_waits: &LockWaits) {
    for job in jobs {
        if job["state"] == "running"
            && let Some(key) = job["name"].as_str()
            && let Some(wait) = lock_waits.get(key)
        {
            job["state"] = json!("lock-waiting");
            job["wait_reason"] = json!(wait.reason);
            job["wait_started"] = json!(wait.since);
        }
    }
}

struct Cut {
    docs: BTreeMap<String, Value>,
    inventory_identity_error: Option<&'static str>,
    native: BTreeMap<String, Value>,
    records: BTreeMap<String, Journal>,
    archive: ArchiveCatalog,
    seat_models: BTreeMap<String, (String, String)>,
    holder_evidence: BTreeMap<String, Value>,
    delegated: BTreeMap<String, usize>,
    wait_reasons: BTreeMap<String, String>,
    model_states: BTreeMap<String, Value>,
    mail_counts: BTreeMap<String, (u64, u64)>,
    feed: Vec<Value>,
    feed_total: u64,
}
#[derive(Default)]
struct Health {
    store: Option<bool>,
    installed: bool,
    sources: BTreeMap<String, u64>,
    archives: BTreeMap<String, u64>,
    journals: Value,
}

type MailSignatures = BTreeMap<i64, (String, Option<String>, String)>;

pub(crate) fn failure(_: impl std::fmt::Display) -> Failure {
    Failure::new(503, "store_unavailable")
}
pub(crate) fn connection(state: &Path) -> Result<Connection, Failure> {
    let db = Connection::open_with_flags(
        state.join("crew.db"),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(failure)?;
    db.busy_timeout(Duration::from_millis(100))
        .map_err(failure)?;
    db.execute_batch("PRAGMA query_only=ON;").map_err(failure)?;
    Ok(db)
}
fn parse(text: String) -> Result<Value, Failure> {
    serde_json::from_str(&text).map_err(failure)
}
fn setting(db: &Connection, key: &str) -> Result<Value, Failure> {
    db.query_row("SELECT value FROM meta WHERE key=?", [key], |r| {
        r.get::<_, String>(0)
    })
    .optional()
    .map_err(failure)?
    .map(parse)
    .transpose()
    .map(|v| v.unwrap_or(json!({})))
}
fn active_seat_model(stream: &Path) -> Option<(String, String)> {
    let bytes = read_bounded(&stream.with_file_name("model-state.json"), 64 * 1024).ok()?;
    let state: Value = serde_json::from_slice(&bytes).ok()?;
    let (backend, model) = state["active"].as_str()?.split_once(':')?;
    if !matches!(backend, "agy" | "claude" | "claude-api" | "codex")
        || model.is_empty()
        || model.len() > 128
        || !model
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b".-".contains(&b))
    {
        return None;
    }
    Some((backend.into(), model.into()))
}
// The holder writes its own heartbeat cadence and positive delivery observation.
fn seat_evidence(stream: &Path, now: f64) -> (Value, Option<String>) {
    let read = |name: &str| {
        read_bounded(&stream.with_file_name(name), 64 * 1024)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .unwrap_or(Value::Null)
    };
    let sample = read("holder-observation.json");
    let number = |key: &str| sample[key].as_f64().filter(|v| v.is_finite() && *v > 0.0);
    let interval = number("interval_seconds").filter(|v| *v <= 60.0);
    let heartbeat = number("heartbeat").filter(|v| *v <= now);
    let since = number("since").filter(|v| heartbeat.is_some_and(|h| *v <= h));
    let observed =
        sample["version"] == 1 && interval.is_some() && heartbeat.is_some() && since.is_some();
    // Legacy observations have no holder-instance start. Do not substitute the
    // mutable state-transition timestamp or infer a lifetime from a journal.
    let started = number("started").filter(|v| observed && since.is_some_and(|s| *v <= s));
    let fresh = observed && now - heartbeat.unwrap() <= 3.0 * interval.unwrap();
    let state = if !observed {
        "unobserved"
    } else if !fresh {
        "stale"
    } else {
        match sample["state"].as_str() {
            Some("running") => "running",
            Some("idle") => "idle",
            Some("waiting") => "waiting",
            Some("stopped") => "stopped",
            _ => "unobserved",
        }
    };
    let stamp = |value: Option<f64>| {
        value
            .and_then(|v| chrono::DateTime::from_timestamp_millis((v * 1000.0) as i64))
            .map(|at| at.to_rfc3339())
    };
    let model = read("model-state.json");
    let quota = model["waiting"]
        .as_f64()
        .filter(|v| fresh && v.is_finite() && *v > now && matches!(state, "idle" | "waiting"));
    let reason = quota
        .and_then(|v| chrono::DateTime::from_timestamp((v as i64).max(0), 0))
        .map(|at| format!("waiting for quota until {}", at.to_rfc3339()))
        .or_else(|| {
            (fresh && sample["state"] == "dispatch")
                .then(|| "waiting for delivery confirmation".to_string())
        })
        .or_else(|| (state == "waiting").then(|| "waiting for provider availability".to_string()));
    (
        json!({"state":state,"started":stamp(started),"since":stamp(since),"heartbeat":stamp(heartbeat),"interval_seconds":interval}),
        reason,
    )
}
#[cfg(test)]
mod holder_evidence_tests {
    use super::*;
    #[test]
    fn holder_state_requires_fresh_positive_evidence() {
        let root =
            std::env::temp_dir().join(format!("crew-holder-evidence-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let stream = root.join("stream.ndjson");
        let evidence = root.join("holder-observation.json");
        let model = root.join("model-state.json");
        assert_eq!(seat_evidence(&stream, 100.0).0["state"], "unobserved");
        std::fs::write(
            &evidence,
            r#"{"version":1,"state":"running","since":80,"heartbeat":99,"interval_seconds":2}"#,
        )
        .unwrap();
        let (legacy, _) = seat_evidence(&stream, 100.0);
        assert_eq!(legacy["state"], "running");
        assert!(legacy["started"].is_null());
        assert_eq!(seat_evidence(&stream, 106.0).0["state"], "stale");
        let instance_start = "1970-01-01T00:01:10+00:00";
        for (state, since) in [
            ("idle", 75),
            ("running", 80),
            ("waiting", 90),
            ("stopped", 98),
        ] {
            std::fs::write(
                &evidence,
                json!({"version":1,"state":state,"started":70,"since":since,
                "heartbeat":99,"interval_seconds":2})
                .to_string(),
            )
            .unwrap();
            let (sample, _) = seat_evidence(&stream, 100.0);
            assert_eq!(sample["state"], state);
            assert_eq!(sample["started"], instance_start);
            assert_eq!(seat_evidence(&stream, 106.0).0["started"], instance_start);
        }
        std::fs::write(&evidence, r#"{"version":1,"state":"idle","started":90,"since":80,"heartbeat":99,"interval_seconds":2}"#).unwrap();
        assert!(seat_evidence(&stream, 100.0).0["started"].is_null());
        std::fs::write(
            &evidence,
            r#"{"version":1,"state":"dispatch","since":98,"heartbeat":99,"interval_seconds":2}"#,
        )
        .unwrap();
        let (state, reason) = seat_evidence(&stream, 100.0);
        assert_eq!(state["state"], "unobserved");
        assert_eq!(reason.as_deref(), Some("waiting for delivery confirmation"));
        std::fs::write(
            &evidence,
            r#"{"version":1,"state":"idle","since":80,"heartbeat":99,"interval_seconds":2}"#,
        )
        .unwrap();
        std::fs::write(&model, r#"{"waiting":200,"last_quota":{"until":200}}"#).unwrap();
        let (state, reason) = seat_evidence(&stream, 100.0);
        assert_eq!(state["state"], "idle");
        assert!(reason.unwrap().starts_with("waiting for quota until"));
        assert!(seat_evidence(&stream, 110.0).1.is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn delegation_counts_all_active_completion_jobs_and_preserves_job_waits() {
        let raw: Vec<Value> = [
            ("a", "lead", "running", false, None),
            ("b", "lead", "queued", false, None),
            ("c", "lead", "running", true, None),
            ("d", "lead", "exited", false, None),
            ("e", "chatgpt:review", "starting", false, Some("current")),
            ("f", "recurring-only", "running", true, None),
            ("g", "chatgpt:review", "queued", false, Some("old")),
            ("h", "chatgpt:review", "running", false, None),
            (
                "i",
                "chatgpt:legacy",
                "running",
                false,
                Some("legacy-track"),
            ),
            ("j", "chatgpt:closed", "running", false, Some("closed")),
            (
                "k",
                "chatgpt:replacing",
                "running",
                false,
                Some("replacing"),
            ),
            ("l", "chatgpt:missing", "running", false, Some("missing")),
            (
                "m",
                "chatgpt:review",
                "running",
                false,
                Some("follow-up-track"),
            ),
        ]
        .into_iter()
        .map(|(id, owner, phase, failure_only, conversation)| {
            json!({"id":id,"owner":owner,"name":id,"phase":phase,
                "argv":["/bin/true"],"failure_only":failure_only,"conversation":conversation})
        })
        .collect();
        let streams = json!({
            "review":{"mail_lifetime":"current","tracking_id":"follow-up-track"},
            "legacy":{"tracking_id":"legacy-track"},
            "closed":{"tracking_id":"closed","state":"closed"},
            "replacing":{"tracking_id":"replacing","launch_pending":"next"},
        });
        let mut jobs: Vec<_> = raw.iter().filter_map(crate::provider_agents::job).collect();
        assert_eq!(jobs.len(), raw.len());
        let owners: Vec<_> = jobs
            .iter()
            .zip(&raw)
            .filter_map(|(job, raw)| delegation_owner(job, raw, streams.as_object().unwrap()))
            .collect();
        assert_eq!(owners, ["lead", "lead", "chatgpt:review", "chatgpt:legacy"]);

        let waits = BTreeMap::from([(
            "job:a".to_owned(),
            LockWait {
                reason: "fixture lock".into(),
                since: "2026-12-04T01:00:00Z".into(),
            },
        )]);
        observe_job_locks(&mut jobs, &waits);
        assert_eq!(jobs[0]["state"], "lock-waiting");
        assert_eq!(jobs[0]["wait_reason"], "fixture lock");
        assert_eq!(jobs[2]["state"], "running");
        assert_eq!(jobs[2]["failure_only"], true);
    }

    #[test]
    fn seat_started_follows_verified_refresh_chain_only() {
        let db = Connection::open_in_memory().unwrap();
        db.execute(
            "CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL)",
            [],
        )
        .unwrap();
        let put = |k: &str, v: Value| {
            db.execute(
                "INSERT INTO meta(key,value) VALUES(?,?)",
                params![k, v.to_string()],
            )
            .unwrap();
        };
        put(
            "agent-history:worker:1",
            json!({"native_id":"n1","started":"2026-12-04T01:00:00Z"}),
        );
        put(
            "agent-history:worker:2",
            json!({"native_id":"n2","refresh_from":"n1","started":"2026-12-04T02:00:00Z"}),
        );
        // Ordinary worker (no refresh_from) has no seat_started.
        assert!(
            seat_started_for(&db, "worker", &json!({"started":"2026-12-04T03:00:00Z"}))
                .unwrap()
                .is_null()
        );
        // Multi-hop successor resolves to the original root start.
        assert_eq!(
            seat_started_for(
                &db,
                "worker",
                &json!({"refresh_from":"n2","started":"2026-12-04T03:00:00Z"})
            )
            .unwrap(),
            "2026-12-04T01:00:00+00:00"
        );
        // Broken chain returns null rather than guessing.
        assert!(
            seat_started_for(
                &db,
                "worker",
                &json!({"refresh_from":"missing","started":"2026-12-04T03:00:00Z"})
            )
            .unwrap()
            .is_null()
        );
        // Cyclic history returns null.
        put(
            "agent-history:loop:1",
            json!({"native_id":"a","refresh_from":"b","started":"2026-12-04T01:00:00Z"}),
        );
        put(
            "agent-history:loop:2",
            json!({"native_id":"b","refresh_from":"a","started":"2026-12-04T02:00:00Z"}),
        );
        assert!(
            seat_started_for(
                &db,
                "loop",
                &json!({"refresh_from":"a","started":"2026-12-04T03:00:00Z"})
            )
            .unwrap()
            .is_null()
        );
    }
}

// Index lookups for an archived view use the session native-id primary key
// and the registry snapshot's meta key. Closed assignment/report text stays
// in SQLite until a request names its owner.
const SESSION_FIELDS: &str = "native_id,state,json_extract(spec,'$.recipient'),
    json_extract(spec,'$.provider'),json_extract(spec,'$.model'),
    json_extract(spec,'$.cwd'),json_extract(spec,'$.generation'),
    json_extract(spec,'$.environment.CREW_NATIVE_CONFIG')";

struct NativeDisplay {
    name: String,
    id: String,
    status: String,
    vendor: Vendor,
    provider: String,
    model: Option<String>,
    cwd: Value,
    generation: Option<String>,
    unit: Value,
    path: PathBuf,
}

impl NativeDisplay {
    fn from_row(row: &rusqlite::Row<'_>) -> Result<Option<Self>, Failure> {
        let Some(name) = row.get::<_, Option<String>>(2).map_err(failure)? else {
            return Ok(None);
        };
        let provider: String = row
            .get::<_, Option<String>>(3)
            .map_err(failure)?
            .unwrap_or_default();
        let vendor = match provider.as_str() {
            "codex" => Vendor::Codex,
            "claude" => Vendor::Claude,
            _ => return Ok(None),
        };
        let mut config = row
            .get::<_, Option<String>>(7)
            .map_err(failure)?
            .map(parse)
            .transpose()?
            .ok_or_else(|| failure("config"))?;
        let vendor = if vendor == Vendor::Claude && config["claude_api"] == true {
            Vendor::ClaudeApi
        } else {
            vendor
        };
        let control = config["control_dir"]
            .as_str()
            .ok_or_else(|| failure("control"))?;
        let path = Path::new(control).join("view.jsonl");
        let cwd = if vendor == Vendor::ClaudeApi && config["workspace"].is_string() {
            config["workspace"].take()
        } else {
            row.get::<_, Option<String>>(5).map_err(failure)?.into()
        };
        Ok(Some(Self {
            name,
            provider,
            vendor,
            cwd,
            path,
            id: row.get(0).map_err(failure)?,
            status: row.get(1).map_err(failure)?,
            model: row.get(4).map_err(failure)?,
            generation: row.get(6).map_err(failure)?,
            unit: config["unit"].take(),
        }))
    }

    fn register(&self, registry: &mut Value) -> Value {
        if !registry.is_object() {
            *registry = json!({});
        }
        registry["kind"] = json!(self.provider);
        registry["model"] = json!(self.model);
        registry["cwd"] = self.cwd.clone();
        registry["status"] = json!(self.status);
        json!({"native_id":self.id,"provider":self.provider,"state":self.status,
            "unit":self.unit,"generation":self.generation})
    }
}

fn closed_within(row: &Value, seconds: i64) -> bool {
    row["closed"]
        .as_str()
        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
        .is_some_and(|closed| {
            (0..seconds).contains(
                &chrono::Utc::now()
                    .signed_duration_since(closed)
                    .num_seconds(),
            )
        })
}

fn seat_started_for(db: &Connection, name: &str, row: &Value) -> Result<Value, Failure> {
    let Some(mut prior) = row["refresh_from"].as_str().filter(|s| !s.is_empty()) else {
        return Ok(Value::Null);
    };
    if !crew_web::dto::valid_name(name) {
        return Ok(Value::Null);
    }
    let mut query = db
        .prepare("SELECT value FROM meta WHERE key GLOB ?")
        .map_err(failure)?;
    let history: Vec<Value> = query
        .query_map([format!("agent-history:{name}:*")], |r| {
            r.get::<_, String>(0)
        })
        .map_err(failure)?
        .filter_map(|r| r.ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()))
        .collect();
    let mut seen = BTreeSet::new();
    let mut root: Option<&Value> = None;
    for _ in 0..64 {
        if !seen.insert(prior) {
            return Ok(Value::Null);
        }
        let Some(prev) = history
            .iter()
            .find(|h| h["native_id"].as_str() == Some(prior))
        else {
            return Ok(Value::Null);
        };
        match prev["refresh_from"].as_str().filter(|s| !s.is_empty()) {
            Some(next) => prior = next,
            None => {
                root = Some(prev);
                break;
            }
        }
    }
    Ok(root
        .map(|r| crate::provider_agents::time(&r["started"]))
        .unwrap_or(Value::Null))
}

fn roster(db: &Connection) -> Result<Value, Failure> {
    let mut result = Map::new();
    let mut rows = db.prepare(
        "SELECT agent.key, CASE
            WHEN agent.value ->> '$.status' IN ('closed','done','failed','stopped')
                AND julianday(agent.value ->> '$.closed') < julianday('now','-5 minutes')
            THEN json_object('closed',agent.value ->> '$.closed','started',agent.value ->> '$.started','status',agent.value ->> '$.status')
            ELSE agent.value END
         FROM meta JOIN json_each(meta.value) AS agent
         WHERE meta.key='snapshot:agents.json'",
    ).map_err(failure)?;
    for row in rows
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(failure)?
    {
        let (key, row) = row.map_err(failure)?;
        let mut parsed = parse(row)?;
        if parsed["refresh_from"].is_string() {
            let seat = seat_started_for(db, &key, &parsed)?;
            if !seat.is_null() {
                parsed["seat_started"] = seat;
            }
        }
        result.insert(key, parsed);
    }
    Ok(result.into())
}

fn archived_metadata(state: &Path, name: &str, id: Option<&str>) -> Result<AgentMetadata, Failure> {
    let db = connection(state)?;
    let tx = db.unchecked_transaction().map_err(failure)?;
    // HTTP validates the name before this lookup. Quoted JSON path segments
    // keep literal dots and other name delimiters.
    let mut registry = tx
        .query_row(
            "SELECT json_extract(value,?) FROM meta WHERE key='snapshot:agents.json'",
            [format!(r#"$."{name}""#)],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(failure)?
        .flatten()
        .map(parse)
        .transpose()?;
    if let Some(reg) = registry.as_mut()
        && reg["refresh_from"].is_string()
    {
        let seat = seat_started_for(&tx, name, reg)?;
        if !seat.is_null() {
            reg["seat_started"] = seat;
        }
    }
    let mut native = None;
    if let Some(id) = id {
        let mut query = tx
            .prepare(&format!(
                "SELECT {SESSION_FIELDS} FROM sessions WHERE native_id=?"
            ))
            .map_err(failure)?;
        let mut rows = query.query([id]).map_err(failure)?;
        if let Some(row) = rows.next().map_err(failure)?
            && let Some(display) = NativeDisplay::from_row(row)?
        {
            native = Some(display.register(registry.get_or_insert_with(|| json!({}))));
        }
    }
    Ok(AgentMetadata { registry, native })
}

fn cut(state: &Path) -> Result<Cut, Failure> {
    let mut db = connection(state)?;
    let tx = db.transaction().map_err(failure)?;
    let mut docs = BTreeMap::new();
    let mut registry = roster(&tx)?;
    let external: BTreeMap<_, _> = EXTERNAL_STREAMS
        .into_iter()
        .filter(|(name, _, _)| {
            matches!(registry[*name]["kind"].as_str(), Some("agy" | "claude"))
                && registry[*name]["status"] == "running"
        })
        .map(|(name, path, vendor)| (name, (path, vendor)))
        .collect();
    let mut streams = Map::new();
    for row in tx
        .prepare("SELECT name,row FROM streams")
        .map_err(failure)?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(failure)?
    {
        let (name, row) = row.map_err(failure)?;
        streams.insert(name, parse(row)?);
    }
    // Read all active jobs and only the latest 32 terminal receipts. Do not load
    // commands, paths or output for the unbounded historical inventory.
    let mut jobs = Vec::new();
    let mut delegated = BTreeMap::new();
    let mut query = tx
        .prepare(
            "WITH jobs AS NOT MATERIALIZED (
        SELECT value, CASE WHEN json_valid(value) THEN json_extract(value,'$.phase') IN ('queued','starting','running') END AS active
        FROM meta WHERE key GLOB 'detached-job:*')
        SELECT value FROM jobs WHERE active UNION ALL SELECT value FROM (
        SELECT value FROM jobs WHERE NOT active
        ORDER BY CASE WHEN json_valid(value) THEN json_extract(value,'$.finished_at') END DESC,
        CASE WHEN json_valid(value) THEN json_extract(value,'$.id') END DESC LIMIT 32)",
        )
        .map_err(failure)?;
    for row in query
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(failure)?
    {
        let Ok(raw) = row else { continue };
        let Ok(raw) = crew_store::strict::parse(raw.as_bytes()) else {
            continue;
        };
        if let Some(mut job) = crate::provider_agents::job(&raw) {
            if let Some(owner) = delegation_owner(&job, &raw, &streams) {
                *delegated.entry(owner.to_owned()).or_insert(0) += 1;
            }
            let id = raw["id"].as_str().unwrap();
            if job["state"] == "running" {
                // The observed byte count and last write refer only to the canonical
                // job output. An empty file is created before launch and proves no activity.
                let path = state.join("jobs").join(id).join("output.log");
                if let Ok(meta) = path.symlink_metadata()
                    && meta.is_file()
                    && meta.len() > 0
                {
                    job["output_bytes"] = meta.len().into();
                    job["last_activity"] = meta
                        .modified()
                        .ok()
                        .map(chrono::DateTime::<chrono::Utc>::from)
                        .map(|t| json!(t.to_rfc3339()))
                        .unwrap_or_default();
                }
            }
            jobs.push(job);
        }
    }
    drop(query);
    docs.insert("streams".into(), Value::Object(streams));
    docs.insert("provider-jobs".into(), Value::Array(jobs));

    docs.insert("capacity".into(), setting(&tx, "snapshot:capacity.json")?);
    let held: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM meta WHERE key='hold' AND value='1')",
            [],
            |r| r.get(0),
        )
        .map_err(failure)?;
    docs.insert("hold".into(), held.into());
    let raw: Option<Vec<u8>> = tx
        .query_row(
            "SELECT raw FROM imports WHERE outcome='applied' ORDER BY seq DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(failure)?;
    let mut ledger: Value = raw
        .map(|b| serde_json::from_slice(&b).map_err(failure))
        .transpose()?
        .unwrap_or(json!({"schema_version":1}));
    let mut tasks = Vec::new();
    let mut inventory_tasks = Vec::new();
    let mut inventory_identity_error = None;
    for row in tx
        .prepare("SELECT id,row FROM tasks ORDER BY id")
        .map_err(failure)?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(failure)?
    {
        let (source_id, wire) = row.map_err(failure)?;
        let task = parse(wire)?;
        let id = task["id"].as_str().unwrap_or("");
        let in_inventory = |id: &str| id.starts_with("queue:") || id.starts_with("timer:");
        if in_inventory(&source_id) || in_inventory(id) {
            // SQLite's generated ID and the decoded task must agree. Duplicate
            // JSON keys can otherwise hide a relevant malformed row from a filter.
            if task["id"].as_str() != Some(source_id.as_str()) {
                inventory_identity_error = Some("task ID disagrees with SQLite identity");
            }
            inventory_tasks.push(task.clone());
        }
        tasks.push(task);
    }
    ledger["tasks"] = tasks.into();
    docs.insert("ledger".into(), ledger);
    docs.insert("task-inventory".into(), json!({"tasks":inventory_tasks}));
    let mut native = BTreeMap::new();
    let mut holder_evidence = BTreeMap::new();
    let mut wait_reasons = BTreeMap::new();
    let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;

    let mut records = BTreeMap::new();
    let mut archive = ArchiveCatalog::open()?;
    let mut sessions = tx
        .prepare(&format!(
            "WITH ranked AS (
            SELECT rowid AS session_row,
                row_number() OVER (
                    PARTITION BY coalesce(recipient,json_extract(spec,'$.recipient'))
                    ORDER BY (state='running') DESC,rowid DESC
                ) AS newest
            FROM sessions
        )
        SELECT {SESSION_FIELDS}
        FROM ranked JOIN sessions ON sessions.rowid=ranked.session_row WHERE newest=1",
        ))
        .map_err(failure)?;
    let mut rows = sessions.query([]).map_err(failure)?;
    while let Some(row) = rows.next().map_err(failure)? {
        let Some(display) = NativeDisplay::from_row(row)? else {
            continue;
        };
        let name = &display.name;
        if display.status != "running" && external.contains_key(name.as_str()) {
            continue;
        }
        let live = display.status == "running" || closed_within(&registry[name], 300);
        if live {
            native.insert(name.clone(), display.register(&mut registry[name]));
            if display.status == "running"
                && let Some(control) = display.path.parent()
                && let Some(park) = crew_store::parked::evidence(control, &display.id)
            {
                let since = park["at_ms"]
                    .as_i64()
                    .and_then(chrono::DateTime::from_timestamp_millis)
                    .map(|v| v.to_rfc3339());
                holder_evidence.insert(name.clone(), json!({"state":"parked","started":null,"since":since,"heartbeat":null,"interval_seconds":null}));
                wait_reasons.insert(name.clone(), "parked, handoff ready".into());
            }
        } else {
            let closed = &registry[name]["closed"];
            let started = &registry[name]["started"];
            if closed.is_string() {
                registry[name] = json!({"closed":closed,"started":started,"status":if registry[name]["status"] == "failed" { "failed" } else { display.status.as_str() }});
            } else {
                registry.as_object_mut().unwrap().remove(name);
            }
        }
        let journal = Journal {
            id: display.id,
            path: display.path,
            vendor: display.vendor,
            live,
        };
        if live {
            records.insert(display.name, journal);
        } else {
            archive.insert(&display.name, &journal)?;
        }
    }
    drop(rows);
    drop(sessions);
    let mut seat_models = BTreeMap::new();
    for (name, (path, vendor)) in external {
        if !native.contains_key(name) {
            let stream = state.join(path);
            let (observation, reason) = seat_evidence(&stream, now);
            holder_evidence.insert(name.into(), observation);
            if let Some(reason) = reason {
                wait_reasons.insert(name.into(), reason);
            }
            if let Some(active) = active_seat_model(&stream) {
                seat_models.insert(name.into(), active);
            }
            records.insert(
                name.into(),
                Journal {
                    id: path.into(),
                    path: stream,
                    vendor,
                    live: true,
                },
            );
        }
    }
    {
        let mut pending = tx.prepare(
            "SELECT json_extract(e.metadata,'$.from'), json_extract(e.metadata,'$.to')
             FROM events e JOIN mail m ON m.id=json_extract(e.metadata,'$.mail_id')
             JOIN task_policy t ON t.id=json_extract(e.metadata,'$.next_task')
             WHERE e.kind='direct_handoff' AND m.read_at IS NULL AND json_extract(t.row,'$.status')='active'
             ORDER BY e.seq DESC LIMIT 200").map_err(failure)?;
        for row in pending
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(failure)?
        {
            let (from, to) = row.map_err(failure)?;
            if crew_web::dto::valid_name(&from) && crew_web::dto::valid_name(&to) {
                wait_reasons
                    .entry(from)
                    .or_insert_with(|| "handed off, successor pending".into());
                wait_reasons
                    .entry(to)
                    .or_insert_with(|| "waiting for handoff delivery confirmation".into());
            }
        }
    }
    let model_states = crew_store::model_policy::live(state, &tx, &registry)
        .map_err(failure)?
        .iter()
        .map(|(name, entry)| (name.clone(), crew_store::model_policy::summary(entry)))
        .collect();
    docs.insert("registry".into(), registry);
    let mut mail_counts = BTreeMap::new();
    for row in tx
        .prepare("SELECT recipient,count(*),sum(read_at IS NULL) FROM mail GROUP BY recipient")
        .map_err(failure)?
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)? as u64,
                r.get::<_, i64>(2)? as u64,
            ))
        })
        .map_err(failure)?
    {
        let (name, total, unread) = row.map_err(failure)?;
        docs.insert(format!("mail:{name}"), json!([]));
        mail_counts.insert(name, (total, unread));
    }
    let feed_total = tx
        .query_row("SELECT coalesce(max(seq),0) FROM events", [], |r| {
            r.get::<_, i64>(0).map(|n| n as u64)
        })
        .map_err(failure)?;
    let feed = feed_rows(&tx, i64::MAX, 200, None)?;
    tx.commit().map_err(failure)?;
    Ok(Cut {
        docs,
        inventory_identity_error,
        native,
        records,
        archive,
        seat_models,
        holder_evidence,
        delegated,
        wait_reasons,
        model_states,
        mail_counts,
        feed,
        feed_total,
    })
}
fn mail_rows(
    db: &Connection,
    name: &str,
    before: i64,
    limit: usize,
    item: Option<i64>,
) -> Result<Vec<Value>, Failure> {
    let mut s=db.prepare("SELECT rowid,id,row,read_at,delivery FROM mail WHERE recipient=?1 AND rowid<?2 AND (?3 IS NULL OR rowid=?3) ORDER BY rowid DESC LIMIT ?4").map_err(failure)?;
    let mut out = VecDeque::new();
    let mut bytes = 0;
    for row in s
        .query_map(params![name, before, item, limit as i64], |r| {
            Ok((
                r.get::<_, i64>(0)? as u64,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, String>(4)?,
            ))
        })
        .map_err(failure)?
    {
        let (line, id, text, read, delivery) = row.map_err(failure)?;
        let mut row = parse(text)?;
        row["id"] = line.into();
        row["line"] = line.into();
        row["mail_id"] = id.into();
        row["read"] = read.is_some().into();
        row["read_at"] = read.into();
        row["delivery"] = delivery.into();
        push_sql_row(&mut out, &mut bytes, row, item.is_some());
    }
    Ok(out.into_iter().rev().collect())
}
fn feed_rows(
    db: &Connection,
    before: i64,
    limit: usize,
    item: Option<i64>,
) -> Result<Vec<Value>, Failure> {
    let mut s=db.prepare("SELECT seq,at,kind,metadata FROM events WHERE seq<?1 AND (?2 IS NULL OR seq=?2) ORDER BY seq DESC LIMIT ?3").map_err(failure)?;
    let mut out = VecDeque::new();
    let mut bytes = 0;
    for row in s
        .query_map(params![before, item, limit as i64], |r| {
            Ok((
                r.get::<_, i64>(0)? as u64,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })
        .map_err(failure)?
    {
        let (line, at, kind, text) = row.map_err(failure)?;
        let mut value = json!({"line":line,"ts":at,"text":format!("{at} {kind} {text}"),"metadata":parse(text)?,"truncated":false});
        value["bytes"] = value.to_string().len().into();
        push_sql_row(&mut out, &mut bytes, value, item.is_some());
    }
    Ok(out.into_iter().rev().collect())
}
fn push_sql_row(out: &mut VecDeque<Value>, bytes: &mut usize, value: Value, full: bool) {
    if full {
        out.push_back(value);
    } else if *bytes <= 256 * 1024 {
        let value = crate::files::bounded(&value);
        *bytes += value.to_string().len() + 1;
        if *bytes <= 256 * 1024 {
            out.push_back(value);
        }
    }
}

impl StoreObserver {
    pub fn open(config: Config, run: bool) -> Result<Arc<Self>, Failure> {
        Self::open_with_lock_waits(config, run, |_| BTreeMap::new())
    }

    pub fn open_with_lock_waits(
        config: Config,
        run: bool,
        lock_waits: fn(&Path) -> LockWaits,
    ) -> Result<Arc<Self>, Failure> {
        let hub = Arc::new(Hub::new());
        let mut model = Model::new(config.clone(), hub.clone());
        model.store_mode = true;
        let posts = config
            .owner_post
            .map(|post| OwnerPosts::new(config.state_dir.clone(), post.owner, hub.clone()));
        let source = Arc::new(Self {
            model: Mutex::new(model),
            hub,
            state: config.state_dir,
            journals: Mutex::new(Journals::default()),
            mail: Mutex::default(),
            health: Mutex::default(),
            metadata_ready: Condvar::new(),
            posts,
            lock_waits,
            lock_wait_cache: Mutex::new(None),
        });
        if run {
            // Validate the SQLite entry point before binding. The first complete
            // metadata cut and journal reads belong to the background observer.
            connection(&source.state)?
                .prepare("SELECT native_id FROM sessions LIMIT 0")
                .map_err(failure)?;
            let reader = source.clone();
            std::thread::Builder::new()
                .name("crew-store-view".into())
                .spawn(move || reader.observe())
                .map_err(failure)?;
        } else {
            source.install(cut(&source.state)?)?;
        }
        Ok(source)
    }

    fn wait_for_metadata(&self) -> Result<(), Failure> {
        let health = self.health.lock().unwrap();
        let (health, _) = self
            .metadata_ready
            .wait_timeout_while(health, Duration::from_secs(2), |health| {
                health.store.is_none()
            })
            .unwrap();
        if health.installed {
            Ok(())
        } else {
            Err(Failure::new(503, "Store metadata unavailable"))
        }
    }

    fn posts(&self, view: &View) -> Result<&OwnerPosts, Failure> {
        self.posts
            .as_ref()
            .filter(|_| view.name.is_none())
            .ok_or_else(|| Failure::new(404, "not found"))
    }

    fn observe(&self) {
        let mut metadata_at = None::<Instant>;
        let mut cursor = 0;
        loop {
            if metadata_at.is_none_or(|at| at.elapsed() >= Duration::from_millis(500)) {
                match cut(&self.state).and_then(|cut| self.install(cut)) {
                    Ok(()) => {}
                    Err(_) => {
                        let mut m = self.model.lock().unwrap();
                        for doc in m.docs.values_mut() {
                            doc.state.state = "unavailable".into();
                            doc.state.error = Some("store_unavailable".into());
                        }
                        self.health.lock().unwrap().store = Some(false);
                        self.metadata_ready.notify_all();
                    }
                }
                metadata_at = Some(Instant::now());
            }
            self.poll_journals(LIVE_SLICE, &mut cursor);
            let _ = self.poll_mail();
            self.finish_poll();
            if let Some(posts) = &self.posts {
                let _ = posts.poll();
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    fn install(&self, mut cut: Cut) -> Result<(), Failure> {
        let lock_waits = {
            let mut cache = self.lock_wait_cache.lock().unwrap();
            if cache
                .as_ref()
                .is_none_or(|(at, _)| at.elapsed() >= Duration::from_secs(2))
            {
                *cache = Some((Instant::now(), (self.lock_waits)(&self.state)));
            }
            cache
                .as_ref()
                .map(|(_, rows)| rows.clone())
                .unwrap_or_default()
        };
        if let Some(jobs) = cut
            .docs
            .get_mut("provider-jobs")
            .and_then(Value::as_array_mut)
        {
            observe_job_locks(jobs, &lock_waits);
        }
        let mut journals = self.journals.lock().unwrap();
        let changed = journals.install(
            cut.records,
            cut.archive,
            self.hub.agents().into_iter().chain(self.hub.screens()),
        )?;
        let mut m = self.model.lock().unwrap();
        let at = now();
        m.docs.retain(|id, _| cut.docs.contains_key(id));
        for (id, value) in cut.docs {
            let doc = m.docs.entry(id.clone()).or_insert_with(|| {
                Document::new(
                    self.state.join("crew.db"),
                    format!("crew.db/{id}"),
                    DocumentKind::Json,
                )
            });
            if doc.value != value {
                doc.state.changed_at = Some(at.clone());
            }
            doc.value = value;
            doc.state.state = "ok".into();
            doc.state.read_at = Some(at.clone());
            doc.state.error = None;
            doc.state.label = format!("crew.db/{id}");
            if let Some(name) = id.strip_prefix("mail:") {
                let (total, unread) = cut.mail_counts[name];
                doc.total = total;
                doc.unread = unread;
            }
        }
        m.refresh_ledger();
        m.refresh_task_inventory(cut.inventory_identity_error);
        m.native = cut.native;
        m.seat_models = cut.seat_models;
        m.holder_evidence = cut.holder_evidence;
        m.wait_reasons = cut.wait_reasons;
        m.wait_reasons.extend(
            lock_waits
                .into_iter()
                .filter(|(key, _)| !key.starts_with("job:"))
                .map(|(key, wait)| (key, wait.reason)),
        );
        m.delegated = cut.delegated;
        m.model_states = cut.model_states;

        for name in changed {
            m.journal_heads.remove(&name);
            m.journal_sources.remove(&name);
            m.screens.remove(&name);
            m.screen_sources.remove(&name);
            self.hub.replaced(&format!("record:{name}"));
            self.hub.replaced(&format!("screen:{name}"));
        }
        for (name, record) in journals.catalog.iter().filter(|(_, record)| record.live) {
            m.journal_sources
                .entry(name.clone())
                .or_insert_with(|| record.source());
        }
        if m.feed.total > 0
            && cut
                .feed
                .first()
                .and_then(|r| r["line"].as_u64())
                .is_some_and(|first| first > m.feed.total + 1)
        {
            self.hub.replaced("feed");
        }
        for row in &cut.feed {
            if row["line"].as_u64().unwrap_or(0) > m.feed.total {
                self.hub
                    .publish("feed", "append", &row["line"].to_string(), row.clone());
            }
        }
        m.feed.rows = cut.feed.into();
        m.feed.total = cut.feed_total;
        m.feed.source = SourceState {
            label: "crew.db/events".into(),
            state: "ok".into(),
            read_at: Some(at.clone()),
            changed_at: Some(at),
            error: None,
        };

        self.update_health(&m, &journals);
        let mut health = self.health.lock().unwrap();
        health.store = Some(true);
        health.installed = true;
        self.metadata_ready.notify_all();
        Ok(())
    }

    // Lock order is journal residency -> model -> health. Journal parsing
    // never takes the model lock. One slice per live source gives every source
    // a chance to observe an append without draining a large cold journal first.
    fn poll_journals(&self, limit: u64, cursor: &mut usize) {
        let start = Instant::now();
        let names: Vec<_> = self
            .journals
            .lock()
            .unwrap()
            .catalog
            .iter()
            .filter(|(_, record)| record.live)
            .map(|(name, _)| name.clone())
            .collect();
        let screens: BTreeSet<_> = self.hub.screens().into_iter().collect();
        let last = names.len();
        for _ in 0..last {
            let name = &names[*cursor % last];
            *cursor = (*cursor + 1) % last;
            self.poll_journal(name, limit, screens.contains(name));
            if limit != u64::MAX && start.elapsed() >= Duration::from_millis(40) {
                break;
            }
        }
        let mut m = self.model.lock().unwrap();
        m.screens.retain(|name, _| screens.contains(name));
        m.screen_sources.retain(|name, _| screens.contains(name));
    }

    fn poll_journal(&self, name: &str, limit: u64, screen: bool) {
        let mut journals = self.journals.lock().unwrap();
        let beat = match journals.pulse(name, limit, screen) {
            Ok(beat) => beat,
            Err(error) => {
                let mut source = journals.catalog[name].source();
                source.state = "unavailable".into();
                source.error = Some(error.message);
                Beat {
                    source,
                    head: None,
                    rows: Vec::new(),
                    reset: false,
                    screen: None,
                }
            }
        };
        let mut m = self.model.lock().unwrap();
        if beat.reset {
            self.hub.replaced(&format!("record:{name}"));
            m.screens.remove(name);
        }
        if let Some(head) = beat.head {
            m.journal_heads.insert(name.to_owned(), head);
        }
        m.journal_sources
            .insert(name.to_owned(), beat.source.clone());
        if let Some(output) = beat.screen {
            let mut source = beat.source;
            source.label = format!("session:{name}/output");
            m.screen_sources.insert(name.to_owned(), source);
            if !output.is_empty() && m.screens.get(name).is_none_or(|v| v["ansi"] != output) {
                let frame = screen_frame(name, output);
                self.hub.screen(name, frame.clone());
                m.screens.insert(name.to_owned(), frame);
            }
        }
        if !beat.reset {
            let source = format!("record:{name}");
            for row in beat.rows {
                self.hub
                    .publish(&source, "append", &crate::model::key(&row["line"]), row);
            }
        }
    }

    fn poll_mail(&self) -> Result<(), Failure> {
        let names = self.hub.mailboxes();
        let mut tracked = self.mail.lock().unwrap();
        tracked.retain(|name, _| names.binary_search(name).is_ok());
        if names.is_empty() {
            return Ok(());
        }
        let mut db = connection(&self.state)?;
        let tx = db.transaction().map_err(failure)?;
        for name in names {
            let mut query = tx
                .prepare(
                    "SELECT rowid,id,read_at,delivery FROM mail WHERE recipient=?
                 ORDER BY rowid DESC LIMIT 200",
                )
                .map_err(failure)?;
            let fresh: MailSignatures = query
                .query_map([&name], |row| {
                    Ok((row.get(0)?, (row.get(1)?, row.get(2)?, row.get(3)?)))
                })
                .map_err(failure)?
                .collect::<Result<_, _>>()
                .map_err(failure)?;
            let source = format!("mail:{name}");
            let previous = tracked.get(&name);
            if previous != Some(&fresh) {
                let rows = mail_rows(&tx, &name, i64::MAX, 200, None)?;
                let _m = self.model.lock().unwrap();
                // A reconnect can replay an append between its snapshot and
                // attachment. Upserts are keyed by the durable SQLite rowid.
                for row in rows {
                    let id = row["id"].as_i64().unwrap();
                    if previous.and_then(|rows| rows.get(&id)) != fresh.get(&id) {
                        self.hub.publish(&source, "upsert", &id.to_string(), row);
                    }
                }
                if let Some(previous) = previous {
                    for id in previous.keys().filter(|id| !fresh.contains_key(id)) {
                        self.hub
                            .publish(&source, "remove", &id.to_string(), Value::Null);
                    }
                }
            }
            tracked.insert(name, fresh);
        }
        Ok(())
    }

    fn finish_poll(&self) {
        let journals = self.journals.lock().unwrap();
        let mut m = self.model.lock().unwrap();
        m.emit_derived();
        self.update_health(&m, &journals);
    }

    fn update_health(&self, model: &Model, journals: &Journals) {
        let mut counts = BTreeMap::<String, u64>::new();
        for source in model.sources().values() {
            *counts.entry(source.state.clone()).or_default() += 1;
        }
        let mut health = self.health.lock().unwrap();
        health.sources = counts;
        health.archives = journals.archive_counts();
        health.journals = journals.stats();
    }

    fn update_history_health(&self, journals: &Journals) {
        let mut health = self.health.lock().unwrap();
        health.archives = journals.archive_counts();
        health.journals = journals.stats();
    }

    #[cfg(test)]
    fn poll(&self) -> Result<(), Failure> {
        self.install(cut(&self.state)?)?;
        self.poll_journals(u64::MAX, &mut 0);
        self.poll_mail()?;
        self.finish_poll();
        Ok(())
    }

    fn journal_snapshot(
        &self,
        view: &View,
        page: Option<(u64, usize)>,
    ) -> Result<Snapshot, Failure> {
        let name = view.name.as_deref().unwrap_or("");
        let mut journals = self.journals.lock().unwrap();
        let journal = journals.descriptor(name)?;
        let descriptor = journal.as_ref().map(Journal::source);
        let archived = if journal.as_ref().is_some_and(|journal| journal.live) {
            None
        } else {
            Some(archived_metadata(
                &self.state,
                name,
                journal.as_ref().map(|journal| journal.id.as_str()),
            )?)
        };
        let result = journals.read(name, journal.as_ref(), |tail| {
            let output = if view.kind == "screen" {
                tail.map(Tail::screen).transpose()?
            } else {
                None
            };
            let rows = match (tail, page) {
                _ if view.kind == "screen" => Vec::new(),
                (Some(tail), None) => tail.latest()?,
                (Some(tail), Some((before, limit))) => tail.page(before, limit)?,
                _ => Vec::new(),
            };
            let m = self.model.lock().unwrap();
            if view.kind == "screen" {
                return m.screen_snapshot(
                    view,
                    archived.as_ref().is_some_and(|a| a.native.is_some()),
                    tail.map(|tail| tail.source.clone()).or(descriptor),
                    output,
                );
            }
            let head = tail.and_then(Tail::head);
            let total = tail.map_or(0, |tail| tail.total);
            let source = tail.map(|tail| tail.source.clone()).or(descriptor);
            m.journal_snapshot(view, archived.as_ref(), head.as_ref(), total, source, rows)
        });
        self.update_history_health(&journals);
        drop(journals);
        let mut snapshot = result?;
        budget(&mut snapshot)?;
        Ok(snapshot)
    }
}

fn screen_frame(name: &str, ansi: String) -> Value {
    json!({"name":name,"captured_at":now(),"ansi":ansi,"source":"native_output"})
}
impl Source for StoreObserver {
    fn inventory(
        &self,
        view: &View,
        query: &crew_web::dto::InventoryRead,
    ) -> Result<Snapshot, Failure> {
        self.wait_for_metadata()?;
        self.model.lock().unwrap().inventory_read(view, query)
    }
    fn ledger(&self, query: &crew_web::dto::LedgerRead) -> Result<Snapshot, Failure> {
        self.wait_for_metadata()?;
        self.model.lock().unwrap().ledger_read(query)
    }
    fn ledger_owners(&self, query: &crew_web::dto::LedgerOwners) -> Result<Value, Failure> {
        self.wait_for_metadata()?;
        self.model.lock().unwrap().ledger_owners(query)
    }
    fn snapshot(&self, view: &View) -> Result<Snapshot, Failure> {
        self.wait_for_metadata()?;
        if view.kind == "posts" {
            return self.posts(view)?.snapshot(None, 50);
        }
        match view.kind.as_str() {
            "agent" | "screen" => self.journal_snapshot(view, None),
            "mailbox" => self.sql_page(view, i64::MAX, 200),
            _ => self.model.lock().unwrap().snapshot(view),
        }
    }
    fn page(&self, view: &View, before: &str, limit: usize) -> Result<Snapshot, Failure> {
        self.wait_for_metadata()?;
        if view.kind == "posts" {
            let before = before
                .parse()
                .map_err(|_| Failure::new(400, "invalid Post cursor"))?;
            return self.posts(view)?.snapshot(Some(before), limit);
        }
        if view.kind == "agent" {
            let before = before
                .parse()
                .map_err(|_| Failure::new(400, "invalid before"))?;
            return self.journal_snapshot(view, Some((before, limit)));
        }
        if !["mailbox", "feed"].contains(&view.kind.as_str()) {
            return self.model.lock().unwrap().page(view, before, limit);
        }
        let before = before
            .parse::<i64>()
            .map_err(|_| Failure::new(400, "invalid before"))?;
        self.sql_page(view, before, limit)
    }
    fn item(&self, view: &View, key: &str) -> Result<Value, Failure> {
        self.wait_for_metadata()?;
        if view.kind == "posts" {
            let id = key.parse().map_err(|_| Failure::new(404, "not found"))?;
            return self.posts(view)?.item(id);
        }
        if view.kind == "agent" && matches!(key, "assignment" | "done_report") {
            let name = view.name.as_deref().unwrap_or("");
            let metadata = archived_metadata(&self.state, name, None)?;
            return full_agent_text(metadata.registry.as_ref(), key);
        }
        if view.kind == "agent" {
            let number = key.parse().map_err(|_| Failure::new(404, "not found"))?;
            let mut journals = self.journals.lock().unwrap();
            let name = view.name.as_deref().unwrap_or("");
            let journal = journals.descriptor(name)?;
            let result = journals.read(name, journal.as_ref(), |tail| {
                tail.ok_or_else(|| Failure::new(404, "not found"))?
                    .item(number)
            });
            self.update_history_health(&journals);
            return result;
        }
        if !["mailbox", "feed"].contains(&view.kind.as_str()) {
            return self.model.lock().unwrap().item(view, key);
        }
        let item = key
            .parse::<i64>()
            .map_err(|_| Failure::new(404, "not found"))?;
        let db = connection(&self.state)?;
        let rows = if view.kind == "feed" {
            feed_rows(&db, i64::MAX, 1, Some(item))?
        } else {
            mail_rows(
                &db,
                view.name.as_deref().unwrap_or(""),
                i64::MAX,
                1,
                Some(item),
            )?
        };
        let mut row = rows
            .into_iter()
            .next()
            .ok_or_else(|| Failure::new(404, "not found"))?;
        if row.to_string().len() > crate::files::ITEM_LIMIT {
            return Err(Failure::new(413, "item exceeds 8 MB"));
        }
        row["truncated"] = false.into();
        Ok(row)
    }
    fn health(&self) -> Value {
        let health = self.health.lock().unwrap();
        let store = match health.store {
            None => "initializing",
            Some(true) => "ok",
            Some(false) => "unavailable",
        };
        let mut sources = health.sources.clone();
        for (status, count) in &health.archives {
            *sources.entry(status.clone()).or_default() += count;
        }
        json!({"generation":self.hub.generation,"seq":self.hub.seq(),"source":"crew.db",
            "store":store,"sources":sources,"journal_cache":health.journals})
    }
    fn hub(&self) -> Arc<Hub> {
        self.hub.clone()
    }
}

impl StoreObserver {
    fn sql_page(&self, view: &View, before: i64, limit: usize) -> Result<Snapshot, Failure> {
        // Read the floor before SQL so a concurrent append is either in the
        // snapshot or can be replayed as an idempotent patch.
        let mut result = self.model.lock().unwrap().snapshot_unbudgeted(view)?;
        let db = connection(&self.state)?;
        if view.kind == "feed" {
            let rows = feed_rows(&db, before, limit, None)?;
            result.data["first_line"] = rows.first().map(|r| r["line"].clone()).unwrap_or(json!(1));
            result.data["lines"] = rows.into();
        } else {
            let name = view.name.as_deref().unwrap_or("");
            let tx = db.unchecked_transaction().map_err(failure)?;
            let count: i64 = tx
                .query_row(
                    "SELECT count(*) FROM mail WHERE recipient=?",
                    [name],
                    |row| row.get(0),
                )
                .map_err(failure)?;
            let rows = mail_rows(&tx, name, before, limit, None)?;
            result.data["total"] = count.into();
            result.data["messages"] = rows.into();
        }
        budget(&mut result)?;
        Ok(result)
    }
}

#[cfg(test)]
#[path = "task_inventory_store_tests.rs"]
mod task_inventory_store_tests;
