//! Bounded background maintenance. Slow browser work never runs on the Core loop.
use crate::{
    Core, Error, Result,
    commands::{meta, put_meta},
    hash, stamp,
};
use rusqlite::TransactionBehavior;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    os::unix::{
        fs::{DirBuilderExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

// Give the browser time to refresh live evidence before its 15-minute expiry.
const CHATGPT_WATCH_MS: i64 = 12 * 60_000;
const CHATGPT_MAIL_WATCH_MS: i64 = 5 * 60_000;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub enabled: bool,
    pub workspace_open: bool,
    pub adapter_root: PathBuf,
    pub storage_pool: PathBuf,
    #[serde(default)]
    pub edge_tabs: bool,
}
impl Config {
    pub fn validate(&self) -> Result<()> {
        for path in [&self.adapter_root, &self.storage_pool] {
            if !path.is_absolute() || fs::canonicalize(path).ok().as_ref() != Some(path) {
                return Err("maintenance_path".into());
            }
        }
        if !self.adapter_root.join("bin/crew_maintenance.py").is_file() {
            return Err("maintenance_adapter".into());
        }
        Ok(())
    }
}
pub(crate) struct Jobs {
    running: BTreeMap<String, (Child, Instant)>,
    next_governors: Instant,
    claude_runtime: Option<PathBuf>,
}
impl Jobs {
    pub(crate) fn new(native: Option<&crate::launch::Config>) -> Self {
        Self {
            running: BTreeMap::new(),
            next_governors: Instant::now(),
            claude_runtime: native.map(|config| config.claude_runtime.clone()),
        }
    }
    fn start(&mut self, core: &mut Core, config: &Config, kind: &str, interval: i64) -> Result<()> {
        if self.running.contains_key(kind) || self.running.len() >= 8 {
            return Ok(());
        }
        let now = core.clock.now_ms();
        let key = format!("maintenance-last:{}", hash(kind));
        let last = meta(core.receipt.database(), &key, json!(0))?
            .as_i64()
            .unwrap_or(0);
        if now.saturating_sub(last) < interval {
            return Ok(());
        }
        let id = hash(&format!("{kind}\0{now}"));
        let tx = core
            .receipt
            .database_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        put_meta(&tx, &key, &json!(now))?;
        put_meta(
            &tx,
            &format!("maintenance-job:{id}"),
            &json!({"kind":kind,"stage":"scheduled","at_ms":now}),
        )?;
        tx.commit()?;
        let log_dir = core.state.join("maintenance");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&log_dir)
            .map_err(|_| Error::from("maintenance_log"))?;
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(log_dir.join(format!("{}.log", hash(kind))))
            .map_err(|_| Error::from("maintenance_log"))?;
        let mut command = Command::new("/usr/bin/python3");
        command.env_remove("CREW_CLAUDE_USAGE_RUNTIME");
        if matches!(kind, "claude-usage" | "claude-login")
            && let Some(runtime) = &self.claude_runtime
        {
            command.env("CREW_CLAUDE_USAGE_RUNTIME", runtime);
        }
        let child = command
            .arg("-I")
            .arg(config.adapter_root.join("bin/crew_maintenance.py"))
            .arg(kind)
            .arg(&id)
            .env("CREW_STATE", &core.state)
            .env(
                "CREW_EXECUTABLE",
                std::env::current_exe().map_err(|_| Error::from("executable"))?,
            )
            .env("CREW_ADAPTER_ROOT", &config.adapter_root)
            .stdin(Stdio::null())
            .stdout(Stdio::from(
                log.try_clone()
                    .map_err(|_| Error::from("maintenance_log"))?,
            ))
            .stderr(Stdio::from(log))
            .process_group(0)
            .spawn()
            .map_err(|_| Error::from("maintenance_start"))?;
        self.running.insert(kind.into(), (child, Instant::now()));
        Ok(())
    }
    pub(crate) fn active_count(&self) -> usize {
        self.running.len()
    }
    pub(crate) fn tick(&mut self, core: &mut Core, config: &Config) -> Result<()> {
        let frozen = core.is_frozen()?;
        let mut finished = Vec::new();
        for (kind, (child, started)) in &mut self.running {
            if let Some(exit) = child
                .try_wait()
                .map_err(|_| Error::from("maintenance_wait"))?
            {
                finished.push((kind.clone(), exit.success()));
            } else if started.elapsed() > Duration::from_secs(1800) {
                let signal = if started.elapsed() > Duration::from_secs(1810) {
                    libc::SIGKILL
                } else {
                    libc::SIGTERM
                };
                unsafe {
                    libc::kill(-(child.id() as i32), signal);
                }
                // Keep ownership until wait observes exit; a timed-out worker
                // cannot overlap a replacement or leave an unreaped child.
            }
        }
        for (kind, ok) in finished {
            if let Some((mut child, _)) = self.running.remove(&kind) {
                let _ = child.try_wait();
            }
            if !ok && !frozen {
                core.alarm("maintenance_waiting", &kind, "worker_failed")?;
            }
        }
        if frozen || !config.enabled {
            return Ok(());
        }
        let ms = core.clock.now_ms();
        let at = stamp(ms)?;
        if Instant::now() >= self.next_governors {
            let path = std::ffi::CString::new(config.storage_pool.as_os_str().as_encoded_bytes())
                .map_err(|_| Error::from("storage_pool"))?;
            let mut data = std::mem::MaybeUninit::<libc::statvfs>::uninit();
            if unsafe { libc::statvfs(path.as_ptr(), data.as_mut_ptr()) } != 0 {
                return Err("storage_stat".into());
            }
            let data = unsafe { data.assume_init() };
            let bytes = data.f_bavail.saturating_mul(data.f_frsize);
            let tx = core
                .receipt
                .database_mut()
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            crate::governors::storage(&tx, bytes, &at, ms)?;
            if config.workspace_open {
                crate::governors::capacity(&tx, &at, ms)?;
            }
            tx.commit()?;
            self.next_governors = Instant::now() + Duration::from_secs(60);
        }
        self.start(core, config, "observe", 60_000)?;
        let held: bool = core.receipt.database().query_row(
            "SELECT EXISTS(SELECT 1 FROM meta WHERE key='hold' AND value='1')",
            [],
            |r| r.get(0),
        )?;
        if held || !config.workspace_open {
            return Ok(());
        }
        if self.claude_runtime.is_some() {
            self.start(core, config, "claude-login", 60_000)?;
        }
        if meta(core.receipt.database(), "snapshot:capacity.json", json!({}))?["paused"] == true {
            return Ok(());
        }
        let exists: bool = core.receipt.database().query_row(
            "SELECT EXISTS(SELECT 1 FROM task_policy WHERE NOT historical AND json_type(row,'$.step_back')='integer')",
            [],
            |r| r.get(0),
        )?;
        if !exists {
            let row = json!({"id":"timer:step-back","owner":"lead","status":"monitoring","project":"crew",
                "title":"Six-hour step-back","next_action":crate::step_back_body(0),"source_refs":[],
                "step_back":0,"sender":"crew-keep","interval_seconds":21600,"due_at":stamp(ms+21_600_000)?});
            let tx = core
                .receipt
                .database_mut()
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute("INSERT INTO tasks(row) VALUES(?)", [row.to_string()])?;
            tx.execute(
                "INSERT INTO timers(task_id,row,enabled) VALUES('timer:step-back',?,1)",
                [row.to_string()],
            )?;
            tx.commit()?;
        }
        let usage_interval =
            if crate::claude_admission::targets(core.receipt.database(), ms)?.is_empty() {
                3_600_000
            } else {
                1_000
            };
        self.start(core, config, "claude-usage", usage_interval)?;
        self.start(core, config, "packs", 60_000)?;
        self.start(core, config, "browser", 60_000)?;
        self.start(core, config, "daily", 60_000)?;
        if config.edge_tabs {
            self.start(core, config, "edge", 600_000)?;
        }
        let names = {
            let mut q = core.receipt.database().prepare(
                "SELECT name FROM streams s WHERE json_extract(s.row,'$.state')='unconfirmed'
                 OR (json_type(s.row,'$.url')='text' AND json_extract(s.row,'$.state') NOT IN ('closed','retired') AND
                     (json_extract(s.row,'$.state') IN ('working','unknown') OR
                      (json_extract(s.row,'$.state')='stopped' AND json_extract(s.row,'$.mode') IS NOT 'xhigh'
                       AND json_extract(s.row,'$.hold') IS NOT 1) OR
                      EXISTS(SELECT 1 FROM mail m WHERE m.recipient='chatgpt:'||s.name
                        AND m.read_at IS NULL AND json_extract(m.row,'$.delivery_route')='chatgpt_prompt'
                        AND json_extract(m.row,'$.stream_lifetime')=COALESCE(json_extract(s.row,'$.mail_lifetime'),json_extract(s.row,'$.tracking_id')))))
                 ORDER BY json_extract(s.row,'$.state')='unconfirmed' DESC, name",
            )?;
            q.query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for name in names {
            let mail_waiting: bool = core.receipt.database().query_row(
                "SELECT EXISTS(SELECT 1 FROM mail m JOIN streams s ON m.recipient='chatgpt:'||s.name
                 WHERE s.name=? AND m.read_at IS NULL AND json_extract(m.row,'$.delivery_route')='chatgpt_prompt'
                 AND json_extract(m.row,'$.stream_lifetime')=COALESCE(json_extract(s.row,'$.mail_lifetime'),json_extract(s.row,'$.tracking_id')))",
                [&name], |r| r.get(0))?;
            self.start(
                core,
                config,
                &format!("watch:{name}"),
                if mail_waiting {
                    CHATGPT_MAIL_WATCH_MS
                } else {
                    CHATGPT_WATCH_MS
                },
            )?;
        }
        Ok(())
    }
}
pub(super) fn authorize(
    c: &rusqlite::Connection,
    body: &Value,
    ms: i64,
    configured: bool,
) -> Result<Value> {
    let id = crate::commands::text(body, "id")?;
    let key = format!("maintenance-job:{id}");
    let mut job = meta(c, &key, Value::Null)?;
    if job["stage"] != "scheduled" {
        return Ok(json!({"outcome":"maintenance_permit","permit":false}));
    }
    let kind = job["kind"]
        .as_str()
        .ok_or_else(|| Error::from("maintenance_job"))?
        .to_owned();
    let settings = meta(c, "automation-config", json!({}))?;
    let held: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM meta WHERE key='hold' AND value='1')",
        [],
        |r| r.get(0),
    )?;
    let paused = meta(c, "snapshot:capacity.json", json!({}))?["paused"] == true;
    let permit = configured
        && settings["enabled"] == true
        && (kind == "observe"
            || (settings["workspace_open"] == true
                && !held
                && (!paused || kind == "claude-login")));
    if permit && kind == "claude-usage" {
        job["claude_wakes"] = json!(crate::claude_admission::targets(c, ms)?);
    }
    job["stage"] = json!(if permit { "dispatched" } else { "held" });
    job["dispatched_ms"] = json!(ms);
    put_meta(c, &key, &job)?;
    Ok(json!({"outcome":"maintenance_permit","permit":permit,"kind":kind,"instant_ms":ms}))
}
