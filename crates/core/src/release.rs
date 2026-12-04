//! Owned core deployment supervisor. Native session units are never its children.
use crate::{Error, Result};
use crew_store::{Store, mail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicI32, Ordering},
    thread,
    time::{Duration, Instant},
};

static STOP: AtomicI32 = AtomicI32::new(0);
extern "C" fn stop(number: i32) {
    STOP.store(number, Ordering::SeqCst);
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Slot {
    path: PathBuf,
    sha256: String,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Probe {
    id: String,
    recipient: String,
    body: String,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Release {
    version: u32,
    current: Slot,
    previous: Slot,
    core_config: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous_core_config: Option<PathBuf>,
    probe: Probe,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_failed: Option<Slot>,
}
impl Release {
    fn previous_config(&self) -> &Path {
        self.previous_core_config
            .as_deref()
            .unwrap_or(&self.core_config)
    }

    fn save_rollback(&mut self, path: &Path, original: &[u8]) -> Result<()> {
        if io(fs::read(path))? != original {
            return Err("release_manifest_changed".into());
        }
        self.last_failed = Some(self.current.clone());
        self.current = self.previous.clone();
        if let Some(config) = self.previous_core_config.take() {
            self.core_config = config;
        }
        atomic(
            path,
            &serde_json::to_vec_pretty(self).map_err(|_| Error::from("release_json"))?,
        )
    }
}

fn io<T>(result: std::io::Result<T>) -> Result<T> {
    result.map_err(|_| Error::from("release_io"))
}
fn private(path: &Path, directory: bool) -> Result<()> {
    let m = io(fs::symlink_metadata(path))?;
    if m.uid() != unsafe { libc::getuid() }
        || m.mode() & 0o077 != 0
        || (if directory { !m.is_dir() } else { !m.is_file() })
        || io(fs::canonicalize(path))? != path
    {
        return Err("release_private_path".into());
    }
    Ok(())
}
fn pin(slot: &Slot) -> Result<()> {
    if !slot.path.is_absolute() || slot.sha256.len() != 64 {
        return Err("release_pin".into());
    }
    let mut f = io(OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&slot.path))?;
    let m = io(f.metadata())?;
    if !m.is_file()
        || m.uid() != unsafe { libc::getuid() }
        || m.mode() & 0o022 != 0
        || m.mode() & 0o111 == 0
        || m.len() > 512 * 1024 * 1024
    {
        return Err("release_binary".into());
    }
    let mut digest = Sha256::new();
    let mut bytes = [0_u8; 65536];
    loop {
        let n = io(f.read(&mut bytes))?;
        if n == 0 {
            break;
        }
        digest.update(&bytes[..n]);
    }
    let after = io(f.metadata())?;
    if format!("{:x}", digest.finalize()) != slot.sha256
        || m.len() != after.len()
        || m.mtime() != after.mtime()
        || m.mtime_nsec() != after.mtime_nsec()
        || m.ctime() != after.ctime()
        || m.ctime_nsec() != after.ctime_nsec()
    {
        return Err("release_binary_changed".into());
    }
    Ok(())
}
fn atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let temporary = path.with_extension(format!("tmp-{}", std::process::id()));
    let result = (|| {
        let mut f = io(OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&temporary))?;
        io(f.write_all(bytes))?;
        io(f.sync_all())?;
        io(fs::rename(&temporary, path))?;
        io(File::open(path.parent().ok_or("release_parent")?))?
            .sync_all()
            .map_err(|_| Error::from("release_fsync"))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}
struct Running(Child);
impl Running {
    fn spawn(slot: &Slot, config: &Path, state: &Path) -> Result<Self> {
        pin(slot)?;
        let child = io(Command::new(&slot.path)
            .args(["core", "--config"])
            .arg(config)
            .env("CREW_STATE", state)
            .stdin(Stdio::null())
            .spawn())?;
        Ok(Self(child))
    }
    fn alive(&mut self) -> Result<bool> {
        Ok(io(self.0.try_wait())?.is_none())
    }
    fn close(&mut self) {
        if self.0.try_wait().ok().flatten().is_some() {
            return;
        }
        unsafe {
            libc::kill(self.0.id() as i32, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if self.0.try_wait().ok().flatten().is_some() {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
impl Drop for Running {
    fn drop(&mut self) {
        self.close();
    }
}

fn probe_state(state: &Path, id: &str) -> Result<&'static str> {
    let store = Store::read(state).map_err(|_| Error::from("release_store"))?;
    store.connection.busy_timeout(Duration::from_millis(100))?;
    let consumed: bool = store.connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM attempts WHERE mail_id=? AND state='consumed')",
        [id],
        |r| r.get(0),
    )?;
    if consumed {
        return Ok("consumed");
    }
    let held: bool = store.connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM meta WHERE (key='hold' AND value='1') OR (key='snapshot:capacity.json' AND json_extract(value,'$.paused')=1))",
        [],|r|r.get(0))?;
    Ok(if held { "deferred_hold" } else { "pending" })
}
fn healthy(
    child: &mut Running,
    state: &Path,
    probe: &str,
    deadline: Instant,
) -> Result<Option<Value>> {
    while Instant::now() < deadline && STOP.load(Ordering::SeqCst) == 0 && child.alive()? {
        if let Ok(value) = crate::daemon::request_timeout(
            state,
            &json!({"op":"status"}),
            Duration::from_millis(200),
        ) && value["outcome"] == "core_ready"
            && value["core_pid"].as_u64() == Some(child.0.id().into())
        {
            let probe_state = probe_state(state, probe)?;
            if probe_state != "pending" {
                return Ok(Some(
                    json!({"core_pid":child.0.id(),"core_generation":value["core_generation"],
                    "probe_state":probe_state}),
                ));
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
    Ok(None)
}
fn report(state: &Path, phase: &str, slot: &Slot, start: Instant, info: Value) -> Result<()> {
    atomic(
        &state.join("release-status.json"),
        serde_json::to_vec(&json!({
            "phase":phase,"active_sha256":slot.sha256,"active_path":slot.path,
            "elapsed_ms":start.elapsed().as_millis(),"details":info,
        }))
        .map_err(|_| Error::from("release_json"))?
        .as_slice(),
    )
}
pub fn serve(state: &Path, path: &Path) -> Result<()> {
    private(state, true)?;
    private(path, false)?;
    let lock = io(OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(state.join("release.lock")))?;
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err("release_already_running".into());
    }
    let original = io(fs::read(path))?;
    if original.len() > 65536 {
        return Err("release_manifest_size".into());
    }
    let mut release: Release =
        serde_json::from_slice(&original).map_err(|_| Error::from("release_manifest"))?;
    if release.version != 1
        || !release.core_config.is_absolute()
        || !release.previous_config().is_absolute()
        || release.probe.body.len() > 65536
        || release.current.path == release.previous.path
            && release.current.sha256 != release.previous.sha256
    {
        return Err("release_manifest".into());
    }
    pin(&release.previous)?;
    STOP.store(0, Ordering::SeqCst);
    for number in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        unsafe {
            libc::signal(number, stop as *const () as libc::sighandler_t);
        }
    }
    let start = Instant::now();
    let final_deadline = start + Duration::from_secs(55);
    // A consumed probe cannot qualify another deployment that reuses its id.
    // The original candidate remains named after an automatic rollback.
    {
        let mut store = Store::open(state).map_err(|_| Error::from("release_store"))?;
        let tx = store
            .connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let key = format!("release-probe:{}", crate::hash(&release.probe.id));
        let owner = release.last_failed.as_ref().unwrap_or(&release.current);
        let binding = json!({"sha256":owner.sha256,"recipient":release.probe.recipient,
            "body_sha256":crate::hash(&release.probe.body)})
        .to_string();
        tx.execute(
            "INSERT INTO meta(key,value) VALUES(?,?) ON CONFLICT DO NOTHING",
            rusqlite::params![key, binding],
        )?;
        let saved: String =
            tx.query_row("SELECT value FROM meta WHERE key=?", [&key], |r| r.get(0))?;
        if saved != binding {
            return Err("release_probe_reused".into());
        }
        tx.commit()?;
    }
    // The probe is committed independently before starting either core. Both
    // versions see one id, one body hash and the same existing attempt fences.
    mail::admit(
        state,
        &release.probe.id,
        &release.probe.recipient,
        "crew-release",
        &release.probe.body,
    )?;
    let mut child = Running::spawn(&release.current, &release.core_config, state).ok();
    let current_deadline = (start + Duration::from_secs(20)).min(final_deadline);
    let ready = match child.as_mut() {
        Some(child) => healthy(child, state, &release.probe.id, current_deadline).unwrap_or(None),
        None => None,
    };
    if STOP.load(Ordering::SeqCst) != 0 {
        return Ok(());
    }
    let mut rolled_back = false;
    if let Some(info) = ready {
        report(state, "running", &release.current, start, info)?;
    } else {
        child.take();
        report(
            state,
            "rollback_pending",
            &release.previous,
            start,
            json!({}),
        )?;
        child = Some(Running::spawn(
            &release.previous,
            release.previous_config(),
            state,
        )?);
        let info = healthy(
            child.as_mut().unwrap(),
            state,
            &release.probe.id,
            final_deadline,
        )?
        .ok_or("release_recovery_failed")?;
        release.save_rollback(path, &original)?;
        report(state, "rolled_back", &release.current, start, info)?;
        rolled_back = true;
    }
    while STOP.load(Ordering::SeqCst) == 0 {
        if !child.as_mut().unwrap().alive()? {
            if rolled_back {
                return Err("release_previous_exited".into());
            }
            child.take();
            let recovery = Instant::now();
            report(
                state,
                "rollback_pending",
                &release.previous,
                recovery,
                json!({}),
            )?;
            child = Some(Running::spawn(
                &release.previous,
                release.previous_config(),
                state,
            )?);
            let info = healthy(
                child.as_mut().unwrap(),
                state,
                &release.probe.id,
                recovery + Duration::from_secs(55),
            )?
            .ok_or("release_recovery_failed")?;
            release.save_rollback(path, &original)?;
            report(state, "rolled_back", &release.current, recovery, info)?;
            rolled_back = true;
        }
        thread::sleep(Duration::from_millis(100));
    }
    drop(child);
    Ok(())
}
