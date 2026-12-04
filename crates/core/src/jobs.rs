//! Durable job admission and terminal mail. Systemd owns the job process lifetime.
use crate::{
    Core, Error, Result,
    commands::{meta, name, post, put_meta, text},
    hash, stamp,
};
use crew_store::mail::Kind;
use rusqlite::{Connection, TransactionBehavior};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{DirBuilderExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// Systemd stores finite durations as microseconds below its infinity sentinel.
pub const MAX_TIMEOUT_SECONDS: u64 = (u64::MAX - 1) / 1_000_000;

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Queued,
    Starting,
    Running,
    Exited,
    Failed,
    Canceled,
    Unknown,
}
impl Phase {
    fn active(self) -> bool {
        matches!(self, Self::Queued | Self::Starting | Self::Running)
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Exit {
    result: String,
    cause: Option<String>,
    status: Option<String>,
    exit_code: Option<i32>,
    #[serde(default)]
    timed_out: bool,
    reason: Option<String>,
    timeout_seconds: Option<u64>,
}

impl Exit {
    fn reconcile(&mut self, stop_requested: Option<bool>, timeout_seconds: Option<u64>) {
        // Preserve systemd's evidence. Its timeout result also covers a requested
        // stop that exceeded TimeoutStopSec, not just a runtime budget.
        self.reason = (self.result == "timeout").then(|| {
            match stop_requested {
                Some(true) => "stop_timeout",
                Some(false) => "timed_out",
                None => "service_timeout",
            }
            .to_owned()
        });
        self.timed_out = self.reason.as_deref() == Some("timed_out");
        self.timeout_seconds = timeout_seconds;
    }
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Agent {
    Codex,
}

#[derive(Serialize, Deserialize)]
struct Invocation {
    owner: String,
    worktree: PathBuf,
    argv: Vec<String>,
    timeout_seconds: Option<u64>,
    agent: Option<Agent>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TimerJob {
    worktree: PathBuf,
    argv: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct Job {
    id: String,
    owner: String,
    name: String,
    unit: String,
    worktree: PathBuf,
    log_path: PathBuf,
    argv: Vec<String>,
    timeout_seconds: Option<u64>,
    agent: Option<Agent>,
    phase: Phase,
    stop_requested: bool,
    boot: Option<String>,
    admitted_at: String,
    finished_at: Option<String>,
    exit: Option<Exit>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    failure_only: bool,
}

fn key(owner: &str, job_name: &str) -> Result<String> {
    name(owner.strip_prefix("chatgpt:").unwrap_or(owner))?;
    name(job_name)?;
    if owner == "unknown" {
        return Err("job_caller_required".into());
    }
    Ok(format!("detached-job:{owner}:{job_name}"))
}

fn io_error(_: io::Error) -> Error {
    "job_io".into()
}

fn parse<T: DeserializeOwned>(value: Value) -> Result<T> {
    serde_json::from_value(value).map_err(|_| "job_record".into())
}

fn file<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let input = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(input) => input,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_error(e)),
    };
    let metadata = input.metadata().map_err(io_error)?;
    if !metadata.is_file() || metadata.len() > 1024 * 1024 {
        return Err("job_artifact".into());
    }
    serde_json::from_reader(input)
        .map(Some)
        .map_err(|_| "job_artifact".into())
}

fn write_file(path: &Path, value: &impl Serialize) -> Result<()> {
    let pending = path.with_extension(format!("pending-{}", std::process::id()));
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&pending)
        .map_err(io_error)?;
    let result = (|| {
        serde_json::to_writer(&mut output, value).map_err(|_| Error::from("job_artifact"))?;
        output.sync_all().map_err(io_error)?;
        fs::rename(&pending, path).map_err(io_error)?;
        File::open(path.parent().unwrap())
            .and_then(|dir| dir.sync_all())
            .map_err(io_error)
    })();
    if result.is_err() {
        let _ = fs::remove_file(pending);
    }
    result
}

impl Job {
    fn directory(&self) -> &Path {
        self.log_path.parent().unwrap()
    }

    fn view(&self) -> Value {
        // Read-only status also corrects older receipts using durable stop intent.
        let mut exit = self.exit.clone();
        if let Some(exit) = &mut exit {
            exit.reconcile(Some(self.stop_requested), self.timeout_seconds);
        }
        json!({
            "outcome": "job", "id": self.id, "name": self.name, "owner": self.owner,
            "phase": self.phase, "worktree": self.worktree, "log_path": self.log_path,
            "unit": self.unit, "stop_requested": self.stop_requested,
            "timeout_seconds": self.timeout_seconds,
            "agent": self.agent,
            "timed_out": exit.as_ref().is_some_and(|exit| exit.timed_out),
            "reason": exit.as_ref().and_then(|exit| exit.reason.as_deref()),
            "admitted_at": self.admitted_at, "finished_at": self.finished_at,
            "exit_code": exit.as_ref().and_then(|exit| exit.exit_code), "exit": exit,
        })
    }

    fn save(&self, db: &Connection, key: &str) -> Result<()> {
        let value = serde_json::to_value(self).map_err(|_| "job_record")?;
        put_meta(db, key, &value)
    }

    fn prepare(&self) -> Result<()> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(self.directory())
            .map_err(io_error)?;
        if fs::canonicalize(self.directory()).ok().as_deref() != Some(self.directory()) {
            return Err("job_path".into());
        }
        OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.log_path)
            .and_then(|log| log.sync_all())
            .map_err(io_error)?;
        write_file(
            &self.directory().join("invocation.json"),
            &Invocation {
                owner: self.owner.clone(),
                worktree: self.worktree.clone(),
                argv: self.argv.clone(),
                timeout_seconds: self.timeout_seconds,
                agent: self.agent,
            },
        )?;
        File::open(self.directory().parent().unwrap())
            .and_then(|dir| dir.sync_all())
            .map_err(io_error)
    }
}

/// The CLI can inspect its existing job while the daemon is unavailable.
pub fn status(db: &Connection, owner: &str, job_name: &str) -> Result<Value> {
    let row = read(db, &key(owner, job_name)?)?;
    Ok(row.ok_or("job_missing")?.view())
}

fn read(db: &Connection, key: &str) -> Result<Option<Job>> {
    let value = meta(db, key, Value::Null)?;
    if value.is_null() {
        return Ok(None);
    }
    parse(value).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recurring_job_coalesces_and_advances_atomically_across_restart() {
        use crew_store::{Store, clock::Clock, commands::admit};

        let path = std::env::temp_dir().join(format!("crew-timer-job-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        let result = std::panic::catch_unwind(|| {
            let start = 1_795_558_800_000;
            let clock = Clock::manual(start);
            let open =
                || Core::open_with_bootstrap(&path, clock.clone(), None, false, true).unwrap();
            let mut core = open();
            let timer = "timer:repeat:check";
            let owner = "fixture-owner";
            let submit = |id: &str, op: &str| {
                admit(&path, id, &json!({"op":op,"id":timer})).unwrap();
            };
            let schedule = json!({"op":"timer","id":timer,"from":owner,"interval_seconds":60,
                "due_at":stamp(start + 60_000).unwrap(),
                "job":{"worktree":path,"argv":["/usr/bin/printf","%s","$HOME",""]}});
            admit(&path, "schedule", &schedule).unwrap();
            core.tick().unwrap();
            let observer = Store::read(&path).unwrap();
            let timer_state = || {
                observer
                    .connection
                    .query_row(
                        "SELECT t.status, x.enabled, json_extract(t.row,'$.due_at')
                 FROM tasks t JOIN timers x ON x.task_id=t.id WHERE t.id=?",
                        [timer],
                        |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, bool>(1)?,
                                r.get::<_, String>(2)?,
                            ))
                        },
                    )
                    .unwrap()
            };
            let slot_events = || {
                let mut query = observer.connection.prepare(
                    "SELECT json_extract(metadata,'$.due_at'),json_extract(metadata,'$.outcome')
                     FROM events WHERE kind='timer_job' ORDER BY seq"
                ).unwrap();
                query
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                    .unwrap()
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .unwrap()
            };
            let key = key(owner, "check").unwrap();
            core.receipt.database().execute_batch(
                "CREATE TEMP TRIGGER reject_job_event BEFORE INSERT ON events WHEN NEW.kind='timer_job'
                 BEGIN SELECT RAISE(ABORT, 'fixture job event failure'); END;"
            ).unwrap();
            clock.advance(start + 250_000).unwrap();
            assert!(core.tick().is_err());
            assert_eq!(timer_state().2, stamp(start + 60_000).unwrap());
            assert!(read(&observer.connection, &key).unwrap().is_none());
            assert!(slot_events().is_empty());
            core.receipt
                .database()
                .execute_batch("DROP TRIGGER reject_job_event")
                .unwrap();
            core.tick().unwrap();
            let first = read(&observer.connection, &key).unwrap().unwrap();
            assert_eq!(first.argv, ["/usr/bin/printf", "%s", "$HOME", ""]);
            assert_eq!(timer_state().2, stamp(start + 300_000).unwrap());
            drop(core);
            let mut core = open();
            clock.advance(start + 310_000).unwrap();
            core.tick().unwrap();
            assert_eq!(
                read(&observer.connection, &key).unwrap().unwrap().id,
                first.id
            );
            assert_eq!(
                slot_events(),
                [
                    (stamp(start + 60_000).unwrap(), "queued".into()),
                    (stamp(start + 300_000).unwrap(), "skipped_active".into()),
                ]
            );

            submit("pause", "timer_pause");
            core.tick().unwrap();
            clock.advance(start + 500_000).unwrap();
            core.tick().unwrap();
            assert_eq!(
                timer_state(),
                ("paused".into(), false, stamp(start + 360_000).unwrap())
            );
            assert_eq!(slot_events().len(), 2);
            let mut success = no_exit("success");
            success.exit_code = Some(0);
            core.finish_job(&key, first, Phase::Exited, Some(success))
                .unwrap();
            let count = |table: &str| {
                observer
                    .connection
                    .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| {
                        r.get::<_, i64>(0)
                    })
                    .unwrap()
            };
            assert_eq!((count("mail"), count("wakes")), (0, 0));

            submit("resume", "timer_resume");
            core.tick().unwrap();
            let second = read(&observer.connection, &key).unwrap().unwrap();
            assert_eq!(timer_state().2, stamp(start + 540_000).unwrap());
            assert_eq!(
                slot_events()[2],
                (stamp(start + 360_000).unwrap(), "queued".into())
            );
            let failed_id = format!("job:{}", second.id);
            let mut failure = no_exit("exit-code");
            failure.exit_code = Some(37);
            core.finish_job(&key, second, Phase::Exited, Some(failure))
                .unwrap();
            assert_eq!(count("mail"), 1);
            let recipient: String = observer
                .connection
                .query_row("SELECT recipient FROM mail WHERE id=?", [failed_id], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(recipient, owner);

            submit("remove", "timer_remove");
            core.tick().unwrap();
            clock.advance(start + 610_000).unwrap();
            core.tick().unwrap();
            assert_eq!(
                timer_state(),
                ("done".into(), false, stamp(start + 540_000).unwrap())
            );
            assert_eq!(slot_events().len(), 3);
        });
        fs::remove_dir_all(&path).unwrap();
        if let Err(error) = result {
            std::panic::resume_unwind(error);
        }
    }

    #[test]
    fn chatgpt_job_admission_requires_a_registered_stream_name() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE principals(name TEXT PRIMARY KEY, kind TEXT, state TEXT);
             INSERT INTO principals VALUES ('chatgpt:fixture-pro','stream','working');
             INSERT INTO principals VALUES ('chatgpt:fixture-helper','helper','live');",
        )
        .unwrap();
        let worktree = std::env::current_dir().unwrap().canonicalize().unwrap();
        let submit = |owner| {
            apply(
                &db,
                &worktree,
                "fixture-command",
                &json!({"op":"job_run","owner":owner,"name":"check",
                        "worktree":worktree,"argv":["/usr/bin/true"]}),
                "2026-11-28T00:00:00Z",
            )
        };
        for (caller, reason) in [
            ("chatgpt:fixture-helper", "job_caller_unregistered"),
            ("chatgpt:missing", "job_caller_unregistered"),
            ("chatgpt:", "command_name"),
            ("chatgpt:fixture:pro", "command_name"),
            ("chatgpt:../fixture", "command_name"),
            ("other:fixture", "command_name"),
            ("unknown", "job_caller_required"),
        ] {
            assert_eq!(submit(caller).unwrap_err().reason, reason, "{caller}");
        }
        let job = submit("chatgpt:fixture-pro").unwrap();
        assert_eq!(job["owner"], "chatgpt:fixture-pro");
        assert_eq!(status(&db, "chatgpt:fixture-pro", "check").unwrap(), job);
    }
    #[test]
    fn timeout_and_agent_are_validated_and_part_of_job_identity() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);")
            .unwrap();
        let worktree = std::env::current_dir().unwrap().canonicalize().unwrap();
        let mut body = json!({"op":"job_run", "owner":"fixture", "name":"budget",
            "worktree":worktree, "argv":["/usr/bin/true"], "timeout_seconds":7,"agent":"codex"});
        let job = apply(&db, &worktree, "first", &body, "2026-11-28T00:00:00Z").unwrap();
        assert_eq!(job["timeout_seconds"], 7);
        assert_eq!(job["agent"], "codex");
        assert_eq!(
            apply(&db, &worktree, "repeat", &body, "2026-11-28T00:00:01Z").unwrap()["id"],
            job["id"]
        );
        body.as_object_mut().unwrap().remove("agent");
        assert_eq!(
            apply(&db, &worktree, "default", &body, "now")
                .unwrap_err()
                .reason,
            "job_name_in_use"
        );
        for invalid in [json!("claude"), json!(true), json!({"codex": null})] {
            body["agent"] = invalid;
            assert_eq!(
                apply(&db, &worktree, "invalid-agent", &body, "now")
                    .unwrap_err()
                    .reason,
                "job_agent"
            );
        }
        body["agent"] = json!("codex");
        body["timeout_seconds"] = json!(8);
        assert_eq!(
            apply(&db, &worktree, "other", &body, "now")
                .unwrap_err()
                .reason,
            "job_name_in_use"
        );
        for invalid in [json!(0), json!(-1), json!(1.5), json!("7"), json!(u64::MAX)] {
            body["timeout_seconds"] = invalid;
            assert_eq!(
                apply(&db, &worktree, "invalid", &body, "now")
                    .unwrap_err()
                    .reason,
                "job_timeout"
            );
        }
        body["name"] = json!("unlimited");
        body.as_object_mut().unwrap().remove("timeout_seconds");
        body.as_object_mut().unwrap().remove("agent");
        let default = apply(&db, &worktree, "unlimited", &body, "now").unwrap();
        assert!(default["timeout_seconds"].is_null());
        assert!(default["agent"].is_null());
    }

    #[test]
    fn timeout_receipt_and_mail_keep_native_exit_and_budget() {
        use crew_store::{Store, clock::Clock};
        let path = std::env::temp_dir().join(format!("crew-timeout-mail-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        let result = std::panic::catch_unwind(|| {
            let mut core = Core::open_with_bootstrap(
                &path,
                Clock::manual(1_795_558_800_000),
                None,
                false,
                false,
            )
            .unwrap();
            let body = json!({"op":"job_run","owner":"fixture","name":"budget",
                "worktree":path,"argv":["/usr/bin/true"],"timeout_seconds":7});
            apply(
                core.receipt.database(),
                &path,
                "first",
                &body,
                "2026-11-28T00:00:00Z",
            )
            .unwrap();
            let key = key("fixture", "budget").unwrap();
            let job = read(core.receipt.database(), &key).unwrap().unwrap();
            // An incumbent receipt can lack the additive metadata.
            let exit: Exit = serde_json::from_value(json!({"result":"timeout",
                "cause":"killed","status":"TERM","exit_code":143}))
            .unwrap();
            core.finish_job(&key, job, Phase::Exited, Some(exit))
                .unwrap();
            let observer = Store::read(&path).unwrap();
            let view = status(&observer.connection, "fixture", "budget").unwrap();
            assert_eq!(view["phase"], "exited");
            assert_eq!(view["timed_out"], true);
            assert_eq!(view["reason"], "timed_out");
            assert_eq!(view["timeout_seconds"], 7);
            assert_eq!(view["exit_code"], 143);
            assert_eq!(view["exit"]["timeout_seconds"], 7);
            assert_eq!(view["exit"]["timed_out"], true);
            assert_eq!(view["exit"]["result"], "timeout");
            let mail: String = observer
                .connection
                .query_row(
                    "SELECT json_extract(row,'$.text') FROM mail WHERE id=?",
                    [format!("job:{}", view["id"].as_str().unwrap())],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(
                mail.contains("timed_out: service timeout; configured wall budget 7s; exit 143"),
                "{mail}"
            );
            let job = read(core.receipt.database(), &key).unwrap().unwrap();
            let mut exit = no_exit("timeout");
            exit.exit_code = Some(143);
            core.finish_job(&key, job, Phase::Exited, Some(exit))
                .unwrap();
            let count: i64 = observer
                .connection
                .query_row("SELECT count(*) FROM mail", [], |row| row.get(0))
                .unwrap();
            assert_eq!(count, 1);
        });
        fs::remove_dir_all(&path).unwrap();
        if let Err(error) = result {
            std::panic::resume_unwind(error);
        }
    }

    #[test]
    fn stale_automatic_checkout_does_not_block_job_admission() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE principals(name TEXT PRIMARY KEY, kind TEXT, state TEXT);
             CREATE TABLE streams(name TEXT PRIMARY KEY, row TEXT NOT NULL);",
        )
        .unwrap();
        let worktree = std::env::current_dir().unwrap().canonicalize().unwrap();
        let current = json!({
            "name":"fixture-pro", "state":"working", "tracking_id":"current-lifetime",
            "checkout":worktree, "checkout_source":"explicit",
            "checkout_lifetime":{"field":"tracking_id","id":"current-lifetime"},
            "checkout_recorded_at":"2026-11-28T00:00:01Z"
        });
        crate::commands::put_stream(&db, "fixture-pro", &current).unwrap();
        let body = json!({
            "op":"job_run", "owner":"chatgpt:fixture-pro", "name":"after-continuation",
            "worktree":worktree, "argv":["/usr/bin/true"],
            "checkout":{
                "path":worktree, "source":"job_run",
                "lifetime":{"field":"tracking_id","id":"previous-lifetime"}
            }
        });
        let admitted = apply(
            &db,
            &worktree,
            "job-after-continuation",
            &body,
            "2026-11-28T00:00:02Z",
        )
        .unwrap();
        assert_eq!(admitted["phase"], "queued");
        assert_eq!(
            status(&db, "chatgpt:fixture-pro", "after-continuation").unwrap()["id"],
            admitted["id"]
        );
        assert_eq!(
            crate::commands::stream(&db, "fixture-pro").unwrap(),
            current
        );
    }

    #[test]
    fn requested_stop_timeout_preserves_native_receipt_without_wall_timeout() {
        use crew_store::{Store, clock::Clock};
        let path = std::env::temp_dir().join(format!("crew-stop-timeout-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        let result = std::panic::catch_unwind(|| {
            let mut core = Core::open_with_bootstrap(
                &path,
                Clock::manual(1_795_558_800_000),
                None,
                false,
                false,
            )
            .unwrap();
            for (name, budget) in [("unlimited", None), ("bounded", Some(30))] {
                apply(
                    core.receipt.database(),
                    &path,
                    name,
                    &json!({"op":"job_run","owner":"fixture","name":name,
                        "worktree":path,"argv":["/usr/bin/true"],"timeout_seconds":budget}),
                    "2026-11-28T00:00:00Z",
                )
                .unwrap();
                apply(
                    core.receipt.database(),
                    &path,
                    "stop",
                    &json!({"op":"job_stop","owner":"fixture","name":name}),
                    "2026-11-28T00:00:01Z",
                )
                .unwrap();
                let key = key("fixture", name).unwrap();
                let mut job = read(core.receipt.database(), &key).unwrap().unwrap();
                assert!(job.stop_requested);
                // Correct a receipt produced before stop intent was available,
                // including read-only status before a reconciliation tick.
                let old_exit: Exit = serde_json::from_value(json!({
                    "result":"timeout","cause":"killed","status":"KILL","exit_code":137,
                    "timed_out":true,"reason":"timed_out"
                }))
                .unwrap();
                job.phase = Phase::Exited;
                job.exit = Some(old_exit.clone());
                job.save(core.receipt.database(), &key).unwrap();
                let view = status(core.receipt.database(), "fixture", name).unwrap();
                assert_eq!(view["timed_out"], false);
                assert_eq!(view["reason"], "stop_timeout");
                assert_eq!(view["exit"]["timed_out"], false);
                assert_eq!(view["exit"]["reason"], "stop_timeout");

                core.finish_job(&key, job, Phase::Exited, Some(old_exit))
                    .unwrap();
                let observer = Store::read(&path).unwrap();
                let view = status(&observer.connection, "fixture", name).unwrap();
                assert_eq!(view["phase"], "exited");
                assert_eq!(view["stop_requested"], true);
                assert_eq!(view["timed_out"], false);
                assert_eq!(view["reason"], "stop_timeout");
                assert_eq!(view["exit_code"], 137);
                assert_eq!(view["exit"]["result"], "timeout");
                assert_eq!(view["exit"]["cause"], "killed");
                assert_eq!(view["exit"]["status"], "KILL");
                assert_eq!(view["exit"]["timeout_seconds"], json!(budget));
                let mail: String = observer
                    .connection
                    .query_row(
                        "SELECT json_extract(row,'$.text') FROM mail WHERE id=?",
                        [format!("job:{}", view["id"].as_str().unwrap())],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert!(
                    mail.contains("stop_timeout: requested stop exceeded service grace; exit 137"),
                    "{mail}"
                );
                assert!(!mail.contains("timed_out"), "{mail}");
            }
            drop(core);
            let observer = Store::read(&path).unwrap();
            assert_eq!(
                status(&observer.connection, "fixture", "unlimited").unwrap()["reason"],
                "stop_timeout"
            );
            assert_eq!(
                observer
                    .connection
                    .query_row("SELECT count(*) FROM mail", [], |row| row.get::<_, i64>(0))
                    .unwrap(),
                2
            );
        });
        fs::remove_dir_all(&path).unwrap();
        if let Err(error) = result {
            std::panic::resume_unwind(error);
        }
    }
}

pub(super) fn apply(
    db: &Connection,
    state: &Path,
    request: &str,
    body: &Value,
    at: &str,
) -> Result<Value> {
    let owner = text(body, "owner")?;
    let job_name = text(body, "name")?;
    let key = key(owner, job_name)?;
    let previous = read(db, &key)?;
    if body["op"] == "job_stop" {
        let mut job = previous.ok_or("job_missing")?;
        if job.phase.active() {
            job.stop_requested = true;
            job.save(db, &key)?;
        }
        return Ok(job.view());
    }
    validate_owner(db, owner)?;
    let worktree = PathBuf::from(text(body, "worktree")?);
    let argv: Vec<String> = parse(body["argv"].clone())?;
    validate_command(&worktree, &argv)?;
    let agent = match &body["agent"] {
        Value::Null => None,
        Value::String(value) if value == "codex" => Some(Agent::Codex),
        _ => return Err("job_agent".into()),
    };
    let timeout_seconds = match body.get("timeout_seconds") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .filter(|value| (1..=MAX_TIMEOUT_SECONDS).contains(value))
                .ok_or("job_timeout")?,
        ),
    };
    if let Some(job) = previous.filter(|job| job.phase.active()) {
        if job.worktree == worktree
            && job.argv == argv
            && job.timeout_seconds == timeout_seconds
            && job.agent == agent
            && !job.stop_requested
        {
            return Ok(job.view());
        }
        return Err("job_name_in_use".into());
    }
    let invocation = Invocation {
        owner: owner.into(),
        worktree,
        argv,
        timeout_seconds,
        agent,
    };
    let job = queued(state, request, job_name, invocation, at, false);
    if body["checkout"].is_object() {
        super::checkouts::apply_automatic(db, owner, &body["checkout"], at)?;
    }
    job.save(db, &key)?;
    Ok(job.view())
}

fn validate_owner(db: &Connection, owner: &str) -> Result<()> {
    if owner.starts_with("chatgpt:")
        && !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM principals WHERE name=? AND kind='stream')",
            [owner],
            |row| row.get::<_, bool>(0),
        )?
    {
        return Err("job_caller_unregistered".into());
    }
    Ok(())
}

fn validate_command(worktree: &Path, argv: &[String]) -> Result<()> {
    if fs::canonicalize(worktree).ok().as_deref() != Some(worktree) || !worktree.is_dir() {
        return Err("job_worktree".into());
    }
    if argv.first().is_none_or(String::is_empty) || argv.iter().any(|arg| arg.contains('\0')) {
        return Err("job_argv".into());
    }
    Ok(())
}

impl TimerJob {
    pub(super) fn validate(
        db: &Connection,
        owner: &str,
        job_name: &str,
        value: &Value,
    ) -> Result<()> {
        key(owner, job_name)?;
        validate_owner(db, owner)?;
        let job: Self = parse(value.clone())?;
        validate_command(&job.worktree, &job.argv)
    }

    /// The timer calls this inside the transaction that advances its slot.
    pub(super) fn fire(
        db: &Connection,
        state: &Path,
        timer_id: &str,
        due: &str,
        row: &Value,
        at: &str,
    ) -> Result<()> {
        let owner = text(row, "owner")?;
        let name = text(row, "repeat_name")?;
        let key = key(owner, name)?;
        let active = read(db, &key)?.filter(|job| job.phase.active());
        let (outcome, job_id) = if let Some(job) = active {
            ("skipped_active", job.id)
        } else {
            let Self { worktree, argv } = parse(row["job"].clone())?;
            let invocation = Invocation {
                owner: owner.into(),
                worktree,
                argv,
                timeout_seconds: None,
                agent: None,
            };
            let job = queued(
                state,
                &format!("timer-job\0{timer_id}\0{due}"),
                name,
                invocation,
                at,
                true,
            );
            job.save(db, &key)?;
            ("queued", job.id)
        };
        crate::commands::event(
            db,
            at,
            "timer_job",
            &json!({
                "timer_id":timer_id,"due_at":due,"job_id":job_id,"outcome":outcome
            }),
        )
    }
}

fn queued(
    state: &Path,
    request: &str,
    name: &str,
    invocation: Invocation,
    at: &str,
    failure_only: bool,
) -> Job {
    let id = hash(&format!("{}\0{request}", state.display()));
    Job {
        log_path: state.join("jobs").join(&id).join("output.log"),
        unit: format!("crew-job-{id}.service"),
        id,
        owner: invocation.owner,
        name: name.into(),
        worktree: invocation.worktree,
        argv: invocation.argv,
        timeout_seconds: invocation.timeout_seconds,
        agent: invocation.agent,
        phase: Phase::Queued,
        stop_requested: false,
        boot: None,
        admitted_at: at.into(),
        finished_at: None,
        exit: None,
        failure_only,
    }
}

fn command(program: &str, sudo: bool) -> Command {
    let mut command = Command::new("/usr/bin/timeout");
    command.arg("10s");
    if sudo {
        command.args(["/usr/bin/sudo", "-n"]);
    }
    command
        .arg(program)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    command
}

fn launch(job: &Job) -> Result<bool> {
    let binary = std::env::current_exe().map_err(io_error)?;
    let path = job
        .directory()
        .as_os_str()
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    // ExecStopPost is an INI command line. Quote the release path separately
    // from the job argv, and disable both environment and unit specifier expansion.
    let binary_for_unit = binary
        .to_str()
        .ok_or("job_executable")?
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
        .replace('\n', "\\n")
        .replace('\r', "\\r");
    let stop =
        format!("--property=ExecStopPost=:/usr/bin/env -- \"{binary_for_unit}\" job-exit {path}");
    let wall_budget = job
        .timeout_seconds
        .map_or_else(|| "infinity".to_owned(), |seconds| format!("{seconds}s"));
    let inaccessible_paths = match job.agent {
        Some(Agent::Codex) => "-/home/agent/.claude -/home/agent/.claude.json",
        None => "-/home/agent/.codex -/home/agent/.claude -/home/agent/.claude.json",
    };
    let output = command("/usr/bin/systemd-run", true)
        .args([
            "--quiet",
            "--collect",
            "--service-type=exec",
            "--uid=agent",
            "--gid=agent",
            "--expand-environment=no",
            "--property=KillMode=control-group",
            "--property=TimeoutStopSec=8",
            "--property=UMask=0077",
            "--property=PrivateTmp=yes",
            "--setenv=PATH=/home/agent/.local/bin:/home/agent/.cargo/bin:/usr/local/bin:/usr/bin:/bin",
        ])
        .arg(format!("--property=InaccessiblePaths={inaccessible_paths}"))
        .arg(format!("--property=RuntimeMaxSec={wall_budget}"))
        .args(["--unit", &job.unit, &stop, "--"])
        .args(["/usr/bin/setpriv", "--no-new-privs", "--"])
        .arg(binary)
        .args(["job-exec", &path])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(io_error)?;
    if !output.status.success() {
        eprintln!(
            "Detached job {} launch: {}",
            job.id,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.status.success())
}

fn active_state(unit: &str) -> Result<Option<String>> {
    let output = command("/usr/bin/systemctl", false)
        .args([
            "show",
            "--property=LoadState",
            "--property=ActiveState",
            unit,
        ])
        .output()
        .map_err(io_error)?;
    if !output.status.success() {
        return Err("job_unit_status".into());
    }
    let output = String::from_utf8_lossy(&output.stdout);
    match output
        .lines()
        .find_map(|line| line.strip_prefix("LoadState="))
    {
        Some("not-found") => Ok(None),
        Some("loaded") => output
            .lines()
            .find_map(|line| line.strip_prefix("ActiveState="))
            .map(|state| Some(state.to_owned()))
            .ok_or_else(|| "job_unit_status".into()),
        _ => Err("job_unit_status".into()),
    }
}

fn stop(unit: &str) -> Result<()> {
    let status = command("/usr/bin/systemctl", true)
        .args(["stop", "--no-block", unit])
        .stdout(Stdio::null())
        .status()
        .map_err(io_error)?;
    if status.success() || active_state(unit)?.is_none() {
        return Ok(());
    }
    Err("job_unit_stop".into())
}

impl Core {
    pub(super) fn maintain_detached_jobs(&mut self) -> Result<()> {
        let jobs = {
            let mut query = self.receipt.database().prepare(
                "SELECT key,value FROM meta WHERE key GLOB 'detached-job:*'
                 AND json_extract(value,'$.phase') IN ('queued','starting','running') ORDER BY key",
            )?;
            query
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        if jobs.is_empty() {
            return Ok(());
        }
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").map_err(io_error)?;
        let mut failure = Ok(());
        for (key, row) in jobs {
            let job = serde_json::from_str(&row).map_err(|_| "job_record")?;
            if let Err(error) = self.maintain_job(&key, job, boot.trim()) {
                failure = Err(error);
            }
        }
        failure
    }

    fn maintain_job(&mut self, key: &str, mut job: Job, boot: &str) -> Result<()> {
        if job.phase == Phase::Queued {
            if job.prepare().is_err() {
                return self.finish_job(key, job, Phase::Failed, Some(no_exit("artifacts")));
            }
            if job.stop_requested {
                return self.finish_job(key, job, Phase::Canceled, None);
            }
            job.phase = Phase::Starting;
            job.boot = Some(boot.into());
            // Committed before asking systemd. Once fenced, no restart reissues it.
            job.save(self.receipt.database(), key)?;
            if launch(&job)? {
                job.phase = Phase::Running;
                return job.save(self.receipt.database(), key);
            }
        }
        let exit_path = job.directory().join("exit.json");
        if let Some(exit) = file(&exit_path)? {
            return self.finish_job(key, job, Phase::Exited, Some(exit));
        }
        if job.boot.as_deref() != Some(boot) {
            return self.finish_job(key, job, Phase::Unknown, Some(no_exit("host_reboot")));
        }
        match active_state(&job.unit)? {
            Some(state) => {
                if job.phase == Phase::Starting {
                    job.phase = Phase::Running;
                    job.save(self.receipt.database(), key)?;
                }
                if job.stop_requested && state != "deactivating" {
                    stop(&job.unit)?;
                }
                Ok(())
            }
            None => {
                // Systemd collects a finished service only after ExecStopPost.
                // Re-read after observing collection, in case it completed during show.
                if let Some(exit) = file(&exit_path)? {
                    return self.finish_job(key, job, Phase::Exited, Some(exit));
                }
                self.finish_job(key, job, Phase::Unknown, Some(no_exit("no_exit_receipt")))
            }
        }
    }

    fn finish_job(
        &mut self,
        key: &str,
        mut job: Job,
        phase: Phase,
        mut exit: Option<Exit>,
    ) -> Result<()> {
        if let Some(exit) = &mut exit {
            exit.reconcile(Some(job.stop_requested), job.timeout_seconds);
        }
        let notify = !job.failure_only
            || (phase != Phase::Canceled
                && !exit
                    .as_ref()
                    .is_some_and(|exit| exit.exit_code == Some(0) && exit.result == "success"));
        let at = stamp(self.clock.now_ms())?;
        let detail = match &exit {
            Some(exit) if exit.timed_out => {
                let budget = job.timeout_seconds.map_or_else(
                    || "no finite wall budget".to_owned(),
                    |seconds| format!("configured wall budget {seconds}s"),
                );
                let code = exit
                    .exit_code
                    .map_or_else(String::new, |code| format!("; exit {code}"));
                format!("timed_out: service timeout; {budget}{code}")
            }
            Some(exit) if exit.reason.as_deref() == Some("stop_timeout") => {
                let code = exit
                    .exit_code
                    .map_or_else(String::new, |code| format!("; exit {code}"));
                format!("stop_timeout: requested stop exceeded service grace{code}")
            }
            Some(exit) => exit
                .exit_code
                .map_or_else(|| exit.result.clone(), |code| format!("exit {code}")),
            None => "canceled before launch".into(),
        };
        job.phase = phase;
        job.exit = exit;
        job.finished_at = Some(at.clone());
        let tx = self
            .receipt
            .database_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        crew_store::freeze::require_open(&tx)?;
        job.save(&tx, key)?;
        if notify {
            post(
                &tx,
                &format!("job:{}", job.id),
                &job.owner,
                "core",
                &format!(
                    "Detached job {} finished ({detail}). Log: {}",
                    job.name,
                    job.log_path.display()
                ),
                &at,
                Kind::Done,
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

fn no_exit(result: &str) -> Exit {
    Exit {
        result: result.into(),
        cause: None,
        status: None,
        exit_code: None,
        timed_out: false,
        reason: None,
        timeout_seconds: None,
    }
}

fn directory(encoded: &str) -> Result<PathBuf> {
    if encoded.len() > 8192 || encoded.len() % 2 != 0 || !encoded.is_ascii() {
        return Err("job_path".into());
    }
    let bytes = (0..encoded.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&encoded[index..index + 2], 16))
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|_| "job_path")?;
    let path = PathBuf::from(OsString::from_vec(bytes));
    if fs::canonicalize(&path).ok().as_ref() != Some(&path) {
        return Err("job_path".into());
    }
    Ok(path)
}

/// Entered by the transient unit after systemd switches to agent.
pub fn execute<L>(
    encoded_directory: &str,
    admit: impl FnOnce() -> std::result::Result<L, (i32, String)>,
) -> Result<i32> {
    let directory = directory(encoded_directory)?;
    let invocation: Invocation = file(&directory.join("invocation.json"))?.ok_or("job_artifact")?;
    let (program, args) = invocation.argv.split_first().ok_or("job_argv")?;
    let state = directory
        .parent()
        .and_then(Path::parent)
        .ok_or("job_path")?;
    let mut output = OpenOptions::new()
        .append(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(directory.join("output.log"))
        .map_err(io_error)?;
    // The actual service, not the RPC submitter, owns host admission. Preserve
    // the descriptor through exec and write a normal exit/log on refusal.
    let _lease = match admit() {
        Ok(lease) => lease,
        Err((code, reason)) => {
            writeln!(output, "crew job: {reason}").map_err(io_error)?;
            return Ok(code);
        }
    };
    let error = Command::new(program)
        .args(args)
        .current_dir(invocation.worktree)
        .env("CREW_STATE", state)
        .env("CREW_NAME", invocation.owner)
        .stdin(Stdio::null())
        .stdout(output.try_clone().map_err(io_error)?)
        .stderr(output.try_clone().map_err(io_error)?)
        .exec();
    let _ = writeln!(output, "crew job: {program}: {error}");
    Ok(if error.kind() == io::ErrorKind::NotFound {
        127
    } else {
        126
    })
}

// ExecStopPost may run while Core is absent. Read only the matching durable
// job's stop intent, with a short busy wait; missing/corrupt Store evidence is
// unknown and must never prevent writing the native terminal receipt.
fn recorded_stop_requested(directory: &Path) -> Option<bool> {
    let jobs = directory.parent()?;
    if jobs.file_name()? != "jobs" {
        return None;
    }
    let state = jobs.parent()?;
    let id = directory.file_name()?.to_str()?;
    let store = crew_store::Store::read(state).ok()?;
    store
        .connection
        .busy_timeout(std::time::Duration::from_millis(100))
        .ok()?;
    store
        .connection
        .query_row(
            "SELECT json_extract(value,'$.stop_requested') FROM meta
             WHERE key GLOB 'detached-job:*' AND json_extract(value,'$.id')=? LIMIT 1",
            [id],
            |row| row.get::<_, bool>(0),
        )
        .ok()
}

/// Entered by ExecStopPost after systemd has observed the main process exit.
pub fn record_exit(encoded_directory: &str) -> Result<()> {
    let directory = directory(encoded_directory)?;
    let result = std::env::var("SERVICE_RESULT").map_err(|_| "job_exit_context")?;
    let cause = std::env::var("EXIT_CODE").ok();
    let status = std::env::var("EXIT_STATUS").ok();
    let exit_code = match (cause.as_deref(), status.as_deref()) {
        (Some("exited"), Some(code)) => code.parse().ok(),
        (Some("killed" | "dumped"), Some(signal)) => Command::new("/usr/bin/kill")
            .args(["-l", signal])
            .output()
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| String::from_utf8(output.stdout).ok())
            .and_then(|number| number.trim().parse::<i32>().ok())
            .map(|number| 128 + number),
        _ => None,
    };
    // Always retain terminal evidence, even if the optional budget cannot be recovered.
    let timeout_seconds = file::<Invocation>(&directory.join("invocation.json"))
        .ok()
        .flatten()
        .and_then(|invocation| invocation.timeout_seconds);
    let mut exit = Exit {
        result,
        cause,
        status,
        exit_code,
        timed_out: false,
        reason: None,
        timeout_seconds,
    };
    exit.reconcile(recorded_stop_requested(&directory), timeout_seconds);
    write_file(&directory.join("exit.json"), &exit)
}
