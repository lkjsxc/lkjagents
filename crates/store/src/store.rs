use crate::{
    ledger::{self, Ledger, Reject, Report},
    sources::Sources,
    strict,
};
use chrono::Utc;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, OpenOptionsExt},
    },
    path::Path,
    time::Duration,
};
const SCHEMA: &str = r#"
CREATE TABLE meta(key TEXT PRIMARY KEY,value TEXT NOT NULL);
CREATE TABLE tasks(
 row TEXT NOT NULL CHECK(json_valid(row)),
 id TEXT GENERATED ALWAYS AS (json_extract(row,'$.id')) STORED NOT NULL COLLATE BINARY UNIQUE,
 owner TEXT GENERATED ALWAYS AS (json_extract(row,'$.owner')) STORED NOT NULL COLLATE BINARY,
 status TEXT GENERATED ALWAYS AS (json_extract(row,'$.status')) STORED NOT NULL COLLATE BINARY
);
CREATE TABLE imports(
 seq INTEGER PRIMARY KEY,sha256 TEXT NOT NULL,generated_at TEXT NOT NULL,outcome TEXT NOT NULL,
 imported_at TEXT NOT NULL,raw BLOB NOT NULL,report TEXT NOT NULL
);
CREATE INDEX imports_sha ON imports(sha256);
CREATE TABLE mail(
 id TEXT PRIMARY KEY,legacy_ref TEXT UNIQUE,recipient TEXT NOT NULL,row TEXT NOT NULL CHECK(json_valid(row)),
 body_hash TEXT NOT NULL,delivery TEXT NOT NULL,read_at TEXT,consuming_native_id TEXT,consuming_turn_id TEXT
);
CREATE TABLE attempts(
 id TEXT PRIMARY KEY,task_id TEXT REFERENCES tasks(id),mail_id TEXT REFERENCES mail(id),state TEXT NOT NULL,
 provider TEXT,receipt_ref TEXT,owner TEXT NOT NULL,native_id TEXT,endpoint TEXT,core_generation TEXT,
 body_hash TEXT,provider_id TEXT,turn_id TEXT,attempted_at TEXT,accepted_at TEXT,consumed_at TEXT,
 CHECK(state IN ('attempted','accepted','consumed','uncertain','refused'))
);
CREATE UNIQUE INDEX task_fence ON attempts(task_id) WHERE task_id IS NOT NULL;
CREATE TABLE streams(name TEXT PRIMARY KEY,row TEXT NOT NULL CHECK(json_valid(row)));
CREATE TABLE timers(task_id TEXT PRIMARY KEY REFERENCES tasks(id),row TEXT NOT NULL CHECK(json_valid(row)),enabled INTEGER NOT NULL);
CREATE TABLE sessions(native_id TEXT PRIMARY KEY,spec TEXT NOT NULL,driver TEXT,state TEXT NOT NULL,event_offset INTEGER NOT NULL DEFAULT 0);
CREATE TABLE events(seq INTEGER PRIMARY KEY,at TEXT NOT NULL,kind TEXT NOT NULL,metadata TEXT NOT NULL);
PRAGMA application_id=0x43524557;
PRAGMA user_version=1;
"#;
const SCHEMA_V2: &str = r#"
CREATE TABLE mail_routes(recipient TEXT PRIMARY KEY,native_id TEXT NOT NULL UNIQUE,endpoint TEXT NOT NULL);
CREATE TABLE wakes(id TEXT PRIMARY KEY,recipient TEXT NOT NULL,native_id TEXT NOT NULL,endpoint TEXT NOT NULL,created_at TEXT NOT NULL,delivered_at TEXT);
CREATE UNIQUE INDEX mail_attempt ON attempts(mail_id) WHERE mail_id IS NOT NULL;
CREATE TABLE turn_completions(native_id TEXT NOT NULL,turn_id TEXT NOT NULL,completed_ms INTEGER NOT NULL,PRIMARY KEY(native_id,turn_id));
CREATE TABLE receipt_boundaries(attempt_id TEXT PRIMARY KEY REFERENCES attempts(id),deadline_ms INTEGER NOT NULL);
PRAGMA user_version=2;
"#;
const SCHEMA_V3: &str = r#"
DROP INDEX task_fence;
CREATE UNIQUE INDEX task_fence ON attempts(task_id)
 WHERE task_id IS NOT NULL AND state IN ('attempted','accepted','uncertain');
CREATE UNIQUE INDEX provider_call ON attempts(provider,native_id,provider_id)
 WHERE provider_id IS NOT NULL;
CREATE TABLE principals(name TEXT PRIMARY KEY,kind TEXT NOT NULL,state TEXT NOT NULL);
ALTER TABLE mail ADD COLUMN task_id TEXT REFERENCES tasks(id);
ALTER TABLE sessions ADD COLUMN recipient TEXT;
ALTER TABLE sessions ADD COLUMN endpoint TEXT;
ALTER TABLE sessions ADD COLUMN generation TEXT;
ALTER TABLE sessions ADD COLUMN record_root TEXT;
ALTER TABLE sessions ADD COLUMN effective_spec TEXT;
CREATE UNIQUE INDEX session_recipient ON sessions(recipient) WHERE state='running';
CREATE UNIQUE INDEX session_root ON sessions(record_root) WHERE record_root IS NOT NULL;
CREATE TABLE timer_occurrences(timer_id TEXT NOT NULL REFERENCES tasks(id),due_at TEXT NOT NULL,
 mail_id TEXT NOT NULL UNIQUE REFERENCES mail(id),PRIMARY KEY(timer_id,due_at));
CREATE TABLE session_boundaries(native_id TEXT NOT NULL,event_id TEXT NOT NULL,kind TEXT NOT NULL,
 at_ms INTEGER NOT NULL,PRIMARY KEY(native_id,event_id));
PRAGMA user_version=3;
"#;
const SCHEMA_V4: &str = r#"
CREATE TABLE commands(
 seq INTEGER PRIMARY KEY,id TEXT NOT NULL UNIQUE,
 body TEXT NOT NULL CHECK(json_valid(body)),admitted_ms INTEGER NOT NULL,
 result TEXT CHECK(result IS NULL OR json_valid(result)),applied_ms INTEGER
);
CREATE INDEX commands_pending ON commands(seq) WHERE result IS NULL;
PRAGMA user_version=4;
"#;
const SCHEMA_V5: &str = r#"
CREATE TABLE native_lifecycle(
 spawn_request TEXT PRIMARY KEY,
 generation TEXT NOT NULL,
 native_id TEXT,
 runtime_instance TEXT,
 started_at_ms INTEGER,
 last_seen_ms INTEGER,
 last_progress_seq INTEGER,
 last_progress_ms INTEGER,
 stall_since_ms INTEGER,
 stall_observations INTEGER NOT NULL DEFAULT 0,
 state TEXT NOT NULL CHECK(state IN ('starting','online','unreachable','failed','exited')),
 failure TEXT
);
CREATE UNIQUE INDEX native_lifecycle_owner ON native_lifecycle(native_id,generation) WHERE native_id IS NOT NULL;
CREATE INDEX native_lifecycle_heartbeat ON native_lifecycle(last_seen_ms) WHERE state IN ('online','starting');
INSERT INTO native_lifecycle(spawn_request,generation,state)
 SELECT substr(key,7),json_extract(value,'$.generation'),'starting'
 FROM meta WHERE key GLOB 'spawn:*' AND json_type(value,'$.start_deadline_ms')='integer';
CREATE TABLE archive_batches(
 batch_id TEXT PRIMARY KEY, plan_sha256 TEXT NOT NULL, receipt TEXT NOT NULL CHECK(json_valid(receipt))
);
CREATE TABLE archived_tasks(
 task_id TEXT PRIMARY KEY REFERENCES tasks(id),
 batch_id TEXT NOT NULL REFERENCES archive_batches(batch_id),
 original_row TEXT NOT NULL CHECK(json_valid(original_row))
);
CREATE TABLE fuel_invocations(
 id TEXT PRIMARY KEY, at_ms INTEGER NOT NULL, recipient TEXT NOT NULL, provider TEXT NOT NULL,
 cause TEXT NOT NULL, observed INTEGER NOT NULL DEFAULT 0 CHECK(observed IN (0,1)),
 session_id TEXT, turn_id TEXT, usage TEXT CHECK(usage IS NULL OR json_valid(usage)),
 CHECK(turn_id IS NULL OR session_id IS NOT NULL)
);
CREATE INDEX fuel_invocations_time ON fuel_invocations(at_ms);
CREATE INDEX fuel_native_turn ON fuel_invocations(session_id,turn_id) WHERE observed=1;
CREATE INDEX fuel_event_time ON events(kind,at);
CREATE INDEX mail_task ON mail(task_id) WHERE task_id IS NOT NULL;
CREATE INDEX attempts_task ON attempts(task_id) WHERE task_id IS NOT NULL;
CREATE VIEW task_policy AS
 SELECT rowid, id, row, owner, status, archived, recipient, pending_delivery,
        status='done' OR archived AS historical,
        NOT archived AND status NOT IN ('paused','blocked') AND NOT row_fence AS mail_eligible,
        NOT row_fence AND NOT attempt_fence AS unfenced,
        dependencies_met,
        NOT archived AND status='ready' AND NOT row_fence AND NOT attempt_fence
          AND dependencies_met AND NOT pending_delivery AS actionable
 FROM (
   SELECT t.rowid, t.id, t.row, t.owner, t.status,
          json_type(t.row,'$.archive') IS NOT NULL AS archived,
          json_type(t.row,'$.fence') IS NOT NULL AS row_fence,
          CASE coalesce(json_type(t.row,'$.execution_owner'),'null')
            WHEN 'null' THEN t.owner
            WHEN 'text' THEN json_extract(t.row,'$.execution_owner') END AS recipient,
          EXISTS(SELECT 1 FROM attempts a WHERE a.task_id=t.id
                   AND a.state IN ('attempted','accepted','uncertain')) AS attempt_fence,
          EXISTS(SELECT 1 FROM mail m WHERE m.task_id=t.id AND (
              (m.read_at IS NULL AND m.delivery NOT IN ('consumed','refused'))
              OR EXISTS(SELECT 1 FROM attempts a WHERE a.mail_id=m.id
                        AND a.state IN ('attempted','accepted','uncertain'))
              OR EXISTS(SELECT 1 FROM meta f WHERE f.key='mail-output:'||m.id
                        AND json_extract(f.value,'$.state')='claimed')
              OR EXISTS(SELECT 1 FROM wakes w WHERE w.id='wake:'||m.id
                        AND w.delivered_at IS NULL)
          )) AS pending_delivery,
          (json_type(t.row,'$.depends_on') IS NULL OR json_type(t.row,'$.depends_on')='array')
            AND NOT EXISTS(
              SELECT 1 FROM json_each(t.row,'$.depends_on') d
              LEFT JOIN tasks p ON p.id=d.value AND d.type='text'
              WHERE p.id IS NULL OR p.status!='done' OR json_type(p.row,'$.archive') IS NOT NULL
            ) AS dependencies_met
   FROM tasks t
 );
CREATE VIEW task_dispatch AS
 SELECT t.* FROM task_policy t JOIN principals p ON p.name=t.recipient
 WHERE t.actionable AND (t.id GLOB 'task:*' OR t.id GLOB 'queue:*')
   AND NOT (t.id GLOB 'task:*' AND t.owner='lead'
            AND json_type(t.row,'$.capacity_provider') IS NOT NULL
            AND coalesce(json_type(t.row,'$.execution_owner'),'null')='null')
   AND ((p.kind='helper' AND p.state='running') OR (p.kind='stream' AND p.state='working')
        OR (p.kind='resident' AND p.state='live'));
DELETE FROM meta WHERE key='snapshot:capacity.state';
PRAGMA user_version=5;
"#;
const SCHEMA_VERSION: i64 = 5;
fn storage_error(_: impl std::fmt::Display) -> Report {
    Report::refused("storage")
}
fn now() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
/// Copy the SQLite snapshot, including committed WAL frames, and verify the persisted image.
pub(crate) fn verified_backup(
    source: &Connection,
    state: &Path,
    label: &str,
    version: i64,
) -> Result<std::path::PathBuf, Report> {
    let directory = state.join("backups");
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)
        .map_err(storage_error)?;
    let target = directory.join(format!(
        "{label}-{}-{}.db",
        Utc::now().timestamp_micros(),
        std::process::id()
    ));
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&target)
        .map_err(storage_error)?;
    source
        .backup("main", &target, None::<fn(rusqlite::backup::Progress)>)
        .map_err(storage_error)?;
    let backup = Connection::open_with_flags(
        &target,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(storage_error)?;
    let integrity: String = backup
        .pragma_query_value(None, "integrity_check", |row| row.get(0))
        .map_err(storage_error)?;
    let saved_version: i64 = backup
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(storage_error)?;
    if integrity != "ok" || saved_version != version {
        return Err(Report::refused("schema_backup"));
    }
    File::open(&target)
        .and_then(|file| file.sync_all())
        .and_then(|_| File::open(&directory)?.sync_all())
        .map_err(storage_error)?;
    Ok(target)
}

pub struct AuthorityRead {
    _file: File,
}
impl AuthorityRead {
    pub fn acquire(state: &Path) -> Result<Self, Report> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(state)
            .map_err(storage_error)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(state.join("core.lock"))
            .map_err(storage_error)?;
        // The descriptor is owned by file until this guard drops.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0 {
            return Err(Report::refused("core_running"));
        }
        Ok(Self { _file: file })
    }
}
pub struct Store {
    pub connection: Connection,
}
impl Store {
    pub(crate) fn require_current(c: &Connection) -> Result<(), Report> {
        let version: i64 = c
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .map_err(storage_error)?;
        let app: i64 = c
            .pragma_query_value(None, "application_id", |r| r.get(0))
            .map_err(storage_error)?;
        if version != SCHEMA_VERSION || app != 0x43524557 {
            return Err(Report::refused("current_schema_required"));
        }
        Ok(())
    }

    pub(crate) fn write_current(state: &Path) -> Result<Connection, Report> {
        let c = Connection::open_with_flags(
            state.join("crew.db"),
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(storage_error)?;
        c.busy_timeout(Duration::from_secs(10))
            .map_err(storage_error)?;
        Self::require_current(&c)?;
        c.pragma_update(None, "foreign_keys", "ON")
            .map_err(storage_error)?;
        c.pragma_update(None, "synchronous", "FULL")
            .map_err(storage_error)?;
        Ok(c)
    }

    pub fn open(state: &Path) -> Result<Self, Report> {
        // Serialize first-open pragmas and schema migration. SQLite serializes the
        // later import transaction; this lock cannot authorize core transitions.
        let bootstrap = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(state.join("schema.lock"))
            .map_err(storage_error)?;
        if unsafe { libc::flock(bootstrap.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(Report::refused("storage"));
        }

        let path = state.join("crew.db");
        let existed = path.exists();
        if !existed {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .or_else(|e| {
                    if e.kind() == std::io::ErrorKind::AlreadyExists {
                        OpenOptions::new().read(true).open(&path)
                    } else {
                        Err(e)
                    }
                })
                .map_err(storage_error)?;
        }
        if !fs::symlink_metadata(&path)
            .map_err(storage_error)?
            .is_file()
        {
            return Err(Report::refused("storage_file"));
        }
        let mut connection = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(storage_error)?;
        connection
            .busy_timeout(Duration::from_secs(10))
            .map_err(storage_error)?;
        let version: i64 = connection
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .map_err(storage_error)?;
        if version > SCHEMA_VERSION {
            return Err(Report::refused("schema_newer"));
        }
        // Reject unrelated databases before any journal or schema mutation.
        let app: i64 = connection
            .pragma_query_value(None, "application_id", |r| r.get(0))
            .map_err(storage_error)?;
        if version > 0 && app != 0x43524557 {
            return Err(Report::refused("schema_unknown"));
        }
        if version == 0 {
            let tables: i64 = connection
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE type='table'",
                    [],
                    |r| r.get(0),
                )
                .map_err(storage_error)?;
            if tables != 0 || app != 0 {
                return Err(Report::refused("schema_unknown"));
            }
        }
        if version < SCHEMA_VERSION && existed {
            verified_backup(
                &connection,
                state,
                &format!("before-v{SCHEMA_VERSION}"),
                version,
            )?;
        }
        connection
            .pragma_update(None, "journal_mode", "WAL")
            .map_err(storage_error)?;
        connection
            .pragma_update(None, "synchronous", "FULL")
            .map_err(storage_error)?;
        connection
            .pragma_update(None, "foreign_keys", "ON")
            .map_err(storage_error)?;
        {
            let tx = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(storage_error)?;
            let version: i64 = tx
                .pragma_query_value(None, "user_version", |r| r.get(0))
                .map_err(storage_error)?;
            if version == 0 {
                let existing: i64 = tx
                    .query_row(
                        "SELECT count(*) FROM sqlite_master WHERE type='table'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(storage_error)?;
                if existing != 0 {
                    return Err(Report::refused("schema_unknown"));
                }
                tx.execute_batch(SCHEMA).map_err(storage_error)?;
            } else if !(1..=SCHEMA_VERSION).contains(&version) {
                return Err(Report::refused("schema_newer"));
            }
            if version < 2 {
                tx.execute_batch(SCHEMA_V2).map_err(storage_error)?;
            }
            if version < 3 {
                tx.execute_batch(SCHEMA_V3).map_err(storage_error)?;
            }
            if version < 4 {
                tx.execute_batch(SCHEMA_V4).map_err(storage_error)?;
            }
            if version < 5 {
                tx.execute_batch(SCHEMA_V5).map_err(storage_error)?;
            }
            let app: i64 = tx
                .pragma_query_value(None, "application_id", |r| r.get(0))
                .map_err(storage_error)?;
            if app != 0x43524557 {
                return Err(Report::refused("schema_unknown"));
            }
            tx.commit().map_err(storage_error)?;
        }
        Ok(Self { connection })
    }
    pub fn read(state: &Path) -> Result<Self, Report> {
        let connection = Connection::open_with_flags(
            state.join("crew.db"),
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(storage_error)?;
        connection
            .busy_timeout(Duration::from_secs(10))
            .map_err(storage_error)?;
        Ok(Self { connection })
    }
    pub fn import(
        &mut self,
        ledger: &Ledger,
        source_state: &Path,
        previous: Option<&Ledger>,
        seal: bool,
    ) -> Result<Report, Report> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage_error)?;
        let sealed: Option<String> = tx
            .query_row(
                "SELECT value FROM meta WHERE key='sealed_sha256'",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(storage_error)?;
        if let Some(sha) = sealed {
            return Err(Report {
                sealed_sha256: Some(sha),
                ..Report::refused("sealed")
            });
        }
        let replay: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM imports WHERE sha256=? AND outcome='applied')",
                [&ledger.sha256],
                |r| r.get(0),
            )
            .map_err(storage_error)?;
        if replay {
            if seal {
                return Err(Report::refused("store_not_empty"));
            }
            let source_sha256: Option<String> = tx.query_row(
                "SELECT json_extract(report,'$.source_sha256') FROM imports WHERE sha256=? AND outcome='applied' ORDER BY seq DESC LIMIT 1",
                [&ledger.sha256], |r| r.get(0)).map_err(storage_error)?;
            let source_sha256 =
                source_sha256.ok_or_else(|| Report::refused("source_provenance_unavailable"))?;
            let report = Report {
                outcome: "noop".into(),
                source_sha256: Some(source_sha256),
                ..ledger.base_report()
            };
            tx.execute("INSERT INTO imports(sha256,generated_at,outcome,imported_at,raw,report) VALUES(?,?,?,?,?,?)",
                params![ledger.sha256,ledger.generated_at,"noop",now(),ledger.raw,serde_json::to_string(&report).map_err(storage_error)?]).map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            return Ok(report);
        }
        let existing:i64=tx.query_row("SELECT (SELECT count(*) FROM tasks)+(SELECT count(*) FROM mail)+(SELECT count(*) FROM attempts)+(SELECT count(*) FROM streams)+(SELECT count(*) FROM timers)+(SELECT count(*) FROM sessions)+(SELECT count(*) FROM imports)+(SELECT count(*) FROM events)+(SELECT count(*) FROM meta)+(SELECT count(*) FROM mail_routes)+(SELECT count(*) FROM wakes)+(SELECT count(*) FROM principals)+(SELECT count(*) FROM timer_occurrences)+(SELECT count(*) FROM session_boundaries)+(SELECT count(*) FROM commands)",[],|r|r.get(0)).map_err(storage_error)?;
        if existing != 0 {
            return Err(Report::refused("store_not_empty"));
        }
        let mut source = Sources::load(source_state).map_err(|rejects| Report {
            outcome: "rejected".into(),
            rejects,
            ..ledger.base_report()
        })?;
        let mut rejects = ledger.structural_rejects();
        rejects.extend(source.validate(ledger));
        if rejects.is_empty() {
            rejects.extend(source.joins(ledger));
        }
        if !rejects.is_empty() {
            return Err(Report {
                outcome: "rejected".into(),
                rejects,
                ..ledger.base_report()
            });
        }
        let mut report = match previous {
            Some(previous) => ledger::diff(previous, ledger)?,
            None => ledger::initial(ledger),
        };
        if !source.unchanged() {
            return Err(Report::refused("source_changed"));
        }
        for row in &ledger.tasks {
            let name = ledger::id(row);
            tx.execute("INSERT INTO tasks(row) VALUES(?)", [row.to_string()])
                .map_err(storage_error)?;
            if let Some(fence) = row.get("fence") {
                tx.execute("INSERT INTO attempts(id,task_id,state,provider,receipt_ref,owner) VALUES(?,?,?,?,?,?)",
                    params![format!("task-fence:{name}"),name,fence["delivery"].as_str(),fence["provider"].as_str(),fence["receipt_ref"].as_str(),row["owner"].as_str()]).map_err(storage_error)?;
            }
            if name.starts_with("timer:") {
                for timer in &source.timers {
                    if row["owner"] == timer["to"]
                        && row["due_at"] == timer["due"]
                        && row["next_action"] == timer["text"]
                        && row["interval_seconds"] == timer["interval"]
                        && row.get("sender") == timer.get("from")
                        && row.get("step_back") == timer.get("step_back")
                        && let Some(repeat) = timer["repeat"].as_str()
                    {
                        tx.execute(
                            "INSERT INTO meta(key,value) VALUES(?,?)",
                            params![format!("timer-name:{repeat}"), json!(name).to_string()],
                        )
                        .map_err(storage_error)?;
                    }
                }
                let enabled = row["status"] != "paused"
                    && row["status"] != "done"
                    && row["status"] != "blocked"
                    && row.get("fence").is_none();
                tx.execute(
                    "INSERT INTO timers(task_id,row,enabled) VALUES(?,?,?)",
                    params![name, row.to_string(), enabled],
                )
                .map_err(storage_error)?;
            }
        }
        for (name, row) in source.streams.as_object().unwrap() {
            tx.execute(
                "INSERT INTO streams(name,row) VALUES(?,?)",
                params![name, row.to_string()],
            )
            .map_err(storage_error)?;
        }
        for name in ["lead", "concierge"] {
            tx.execute(
                "INSERT INTO principals(name,kind,state) VALUES(?,'resident','live')",
                [name],
            )
            .map_err(storage_error)?;
        }
        for (name, row) in source.streams.as_object().unwrap() {
            tx.execute(
                "INSERT INTO principals(name,kind,state) VALUES(?,'stream',?)",
                params![
                    format!("chatgpt:{name}"),
                    row["state"].as_str().unwrap_or("unknown")
                ],
            )
            .map_err(storage_error)?;
        }
        for (name, row) in source.agents.as_object().unwrap() {
            if name == "lead" || name == "concierge" {
                continue;
            }
            tx.execute(
                "INSERT INTO principals(name,kind,state) VALUES(?,'helper',?)",
                params![name, row["status"].as_str().unwrap_or("unknown")],
            )
            .map_err(storage_error)?;
        }
        tx.execute(
            "INSERT INTO meta(key,value) VALUES('snapshot:agents.json',?)",
            [source.agents.to_string()],
        )
        .map_err(storage_error)?;
        tx.execute(
            "INSERT INTO meta(key,value) VALUES('snapshot:queues',?)",
            [serde_json::to_string(&source.queues).map_err(storage_error)?],
        )
        .map_err(storage_error)?;
        tx.execute(
            "INSERT INTO meta(key,value) VALUES('snapshot:timers.json',?)",
            [serde_json::to_string(&source.timers).map_err(storage_error)?],
        )
        .map_err(storage_error)?;
        for (name, value) in &source.settings {
            tx.execute(
                "INSERT INTO meta(key,value) VALUES(?,?)",
                params![format!("snapshot:{name}"), value.to_string()],
            )
            .map_err(storage_error)?;
        }
        if source.held {
            tx.execute("INSERT INTO meta(key,value) VALUES('hold','1')", [])
                .map_err(storage_error)?;
        }
        for message in &source.mail {
            let name = format!("legacy:{}", message.legacy_ref);
            tx.execute("INSERT INTO mail(id,legacy_ref,recipient,row,body_hash,delivery,task_id) VALUES(?,?,?,?,?,?,?)",
                params![name,message.legacy_ref,message.recipient,message.row.to_string(),message.body_hash,if message.uncertain{"uncertain"}else{"admitted"},message.row["task_id"].as_str()]).map_err(storage_error)?;
            if message.uncertain {
                tx.execute(
                    "INSERT INTO attempts(id,mail_id,state,owner,body_hash) VALUES(?,?,?,?,?)",
                    params![
                        format!("mail-fence:{}", message.legacy_ref),
                        name,
                        "uncertain",
                        "lead",
                        message.body_hash
                    ],
                )
                .map_err(storage_error)?;
            }
        }
        if !source.unchanged() {
            return Err(Report::refused("source_changed"));
        }
        report.source_sha256 = Some(
            source
                .source_sha256(&ledger.sha256)
                .map_err(Report::refused)?,
        );
        report.outcome = "applied".into();
        report.task_rows_written = ledger.tasks.len();
        if seal {
            report.sealed_sha256 = Some(ledger.sha256.clone());
            tx.execute(
                "INSERT INTO meta(key,value) VALUES('sealed_sha256',?)",
                [&ledger.sha256],
            )
            .map_err(storage_error)?;
            tx.execute(
                "INSERT INTO meta(key,value) VALUES('sealed_source_sha256',?)",
                [report.source_sha256.as_deref().unwrap()],
            )
            .map_err(storage_error)?;
            tx.execute("INSERT INTO meta(key,value) VALUES('sealed_at',?)", [now()])
                .map_err(storage_error)?;
        }
        tx.execute("INSERT INTO imports(sha256,generated_at,outcome,imported_at,raw,report) VALUES(?,?,?,?,?,?)",
            params![ledger.sha256,ledger.generated_at,"applied",now(),ledger.raw,serde_json::to_string(&report).map_err(storage_error)?]).map_err(storage_error)?;
        tx.commit().map_err(storage_error)?;
        Ok(report)
    }
    pub fn export(&self) -> Result<Vec<u8>, Report> {
        let tx = self
            .connection
            .unchecked_transaction()
            .map_err(storage_error)?;
        let raw: Option<Vec<u8>> = tx
            .query_row(
                "SELECT raw FROM imports WHERE outcome='applied' ORDER BY seq DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(storage_error)?;
        let mut value = raw
            .map(|raw| strict::parse(&raw).map_err(storage_error))
            .transpose()?
            .unwrap_or_else(|| json!({"schema_version":1,"generated_at":now(),"tasks":[]}));
        let mut rows = Vec::new();
        {
            let mut statement = tx
                .prepare("SELECT row FROM tasks ORDER BY id COLLATE BINARY")
                .map_err(storage_error)?;
            let saved = statement
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(storage_error)?;
            for row in saved {
                rows.push(
                    strict::parse(row.map_err(storage_error)?.as_bytes()).map_err(storage_error)?,
                );
            }
        }
        value["tasks"] = Value::Array(rows);
        let mut bytes = serde_json::to_vec(&value).map_err(storage_error)?;
        bytes.push(b'\n');
        tx.commit().map_err(storage_error)?;
        Ok(bytes)
    }
    pub fn status(&self) -> Result<Value, Report> {
        let mut statement = self
            .connection
            .prepare("SELECT sha256,generated_at,outcome,json_extract(report,'$.source_sha256') FROM imports ORDER BY seq")
            .map_err(storage_error)?;
        let rows=statement.query_map([],|r|Ok(json!({"sha256":r.get::<_,String>(0)?,"generated_at":r.get::<_,String>(1)?,"outcome":r.get::<_,String>(2)?,"source_sha256":r.get::<_,Option<String>>(3)?}))).map_err(storage_error)?;
        let imports = rows
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)?;
        let sealed: Option<String> = self
            .connection
            .query_row(
                "SELECT value FROM meta WHERE key='sealed_sha256'",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(storage_error)?;
        let sealed_source: Option<String> = self
            .connection
            .query_row(
                "SELECT value FROM meta WHERE key='sealed_source_sha256'",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(storage_error)?;
        let held: bool = self
            .connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM meta WHERE key='hold' AND value='1')",
                [],
                |r| r.get(0),
            )
            .map_err(storage_error)?;
        let capacity: Option<String> = self
            .connection
            .query_row(
                "SELECT value FROM meta WHERE key='snapshot:capacity.json'",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(storage_error)?;
        Ok(
            json!({"imports":imports,"sealed_sha256":sealed,"sealed_source_sha256":sealed_source,
            "freeze":crate::freeze::status(&self.connection).map_err(|_| Report::refused("freeze_corrupt"))?,"hold":held,"capacity":capacity.and_then(|s|serde_json::from_str::<Value>(&s).ok())}),
        )
    }
    /// The dispatcher must use this selection; pauses and every unresolved fence survive reopen.
    pub fn dispatchable(&self) -> Result<Vec<String>, Report> {
        let mut statement = self
            .connection
            .prepare("SELECT id FROM task_dispatch ORDER BY id")
            .map_err(storage_error)?;
        statement
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(storage_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)
    }
}
pub fn import(
    state: &Path,
    bytes: &[u8],
    source_state: &Path,
    previous: Option<&[u8]>,
    seal: bool,
) -> Report {
    let run = || -> Result<Report, Report> {
        let _authority = AuthorityRead::acquire(state)?;
        let mut store = Store::open(state)?;
        // A sealed store refuses every attempt before examining its candidate bytes.
        let sealed = store.status()?;
        if let Some(sha) = sealed["sealed_sha256"].as_str() {
            return Err(Report {
                sealed_sha256: Some(sha.into()),
                ..Report::refused("sealed")
            });
        }
        let ledger = Ledger::parse(bytes)?;
        let previous = previous.map(Ledger::parse).transpose()?;
        store.import(&ledger, source_state, previous.as_ref(), seal)
    };
    match run() {
        Ok(report) | Err(report) => report,
    }
}
pub fn diff(old: &[u8], new: &[u8]) -> Report {
    let run = || {
        let old = Ledger::parse(old)?;
        let new = Ledger::parse(new)?;
        ledger::diff(&old, &new)
    };
    match run() {
        Ok(report) | Err(report) => report,
    }
}
pub fn file_error() -> Report {
    Report::rejected(vec![Reject::new("-", "input_read")])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_migration_uses_worker_admissions_and_retains_verified_backup() {
        let state = std::env::temp_dir().join(format!("crew-startup-v4-{}", std::process::id()));
        fs::create_dir(&state).unwrap();
        let old = Connection::open(state.join("crew.db")).unwrap();
        for schema in [SCHEMA, SCHEMA_V2, SCHEMA_V3, SCHEMA_V4] {
            old.execute_batch(schema).unwrap();
        }
        for (request, generation, watched) in [
            ("first", "g1", true),
            ("second", "g2", true),
            ("lead-refresh", "g-refresh", false),
        ] {
            let mut admission = json!({"spawn_request":request,"generation":generation});
            if watched {
                admission["start_deadline_ms"] = json!(90_000);
            }
            old.execute(
                "INSERT INTO meta VALUES(?,?)",
                params![format!("spawn:{request}"), admission.to_string()],
            )
            .unwrap();
        }
        let capture = |db: &Connection| -> Vec<String> {
            db.prepare("SELECT value FROM meta WHERE key GLOB 'spawn:*' ORDER BY key")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        let source = capture(&old);
        let expected: Vec<_> = source
            .iter()
            .map(|row| serde_json::from_str::<Value>(row).unwrap())
            .filter(|row| row["start_deadline_ms"].is_i64())
            .map(|row| {
                (
                    row["spawn_request"].as_str().unwrap().to_owned(),
                    row["generation"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        drop(old);

        let store = Store::open(&state).unwrap();
        let joined = store
            .connection
            .prepare(
                "SELECT spawn_request,generation FROM native_lifecycle
             WHERE state='starting' AND started_at_ms IS NULL ORDER BY spawn_request",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<(String, String)>>>()
            .unwrap();
        assert_eq!(joined, expected);
        drop(store);
        drop(Store::open(&state).unwrap());

        let backups: Vec<_> = fs::read_dir(state.join("backups"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "db"))
            .collect();
        assert_eq!(backups.len(), 1);
        let restored = state.join("restored.db");
        fs::copy(&backups[0], &restored).unwrap();
        let backup = Connection::open(&restored).unwrap();
        assert_eq!(
            backup
                .pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
                .unwrap(),
            4
        );
        assert_eq!(capture(&backup), source);
        drop(backup);
        fs::remove_dir_all(state).unwrap();
    }
}
