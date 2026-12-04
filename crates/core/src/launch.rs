//! Native launch decisions remain durable in Core; each holder has its own unit.
use super::{Core, Error, Result, hash, stamp};
use crate::commands::{meta, put_meta, text};
use crate::native_lifecycle::{spawn_root, spawn_unit};
use crate::units::Unit;
use crew_session::LaunchSpec;
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub adapter_root: PathBuf,
    pub codex_package: PathBuf,
    pub codex_sha256: String,
    pub claude_runtime: PathBuf,
    pub claude_sha256: String,
    pub lead_notes: PathBuf,
}
fn digest(path: &Path) -> Result<String> {
    let mut input = fs::File::open(path).map_err(|_| Error::from("native_pin"))?;
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 65536];
    loop {
        let n = input
            .read(&mut buffer)
            .map_err(|_| Error::from("native_pin"))?;
        if n == 0 {
            break;
        }
        digest.update(&buffer[..n]);
    }
    Ok(format!("{:x}", digest.finalize()))
}
impl Config {
    pub fn validate(&self, state: &Path) -> Result<()> {
        if self.lead_notes != state.join("lead-notes.md") {
            return Err("native_lead_notes_state".into());
        }
        for path in [
            &self.adapter_root,
            &self.codex_package,
            &self.claude_runtime,
            &self.lead_notes,
        ] {
            if !path.is_absolute() || fs::canonicalize(path).ok().as_ref() != Some(path) {
                return Err("native_path".into());
            }
        }
        if !self.lead_notes.is_file() {
            return Err("native_lead_notes".into());
        }
        if digest(&self.codex_package.join("bin/codex"))? != self.codex_sha256
            || digest(&self.claude_runtime)? != self.claude_sha256
        {
            return Err("native_pin".into());
        }
        for name in [
            "crew_claude_login.py",
            "crew_native.py",
            "crew_output.py",
            "crew_runtime.py",
            "crew_runtime_isolate.sh",
        ] {
            if !self.adapter_root.join("bin").join(name).is_file() {
                return Err("native_adapter_missing".into());
            }
        }
        Ok(())
    }
}
fn directory(path: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|_| Error::from("native_directory"))?;
    if fs::canonicalize(path).ok().as_deref() != Some(path) {
        return Err("native_directory".into());
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|_| Error::from("native_directory"))
}
fn immutable(path: &Path, bytes: &[u8]) -> Result<()> {
    if path.exists() {
        if fs::read(path).map_err(|_| Error::from("native_template"))? != bytes {
            return Err("native_template_changed".into());
        }
        return Ok(());
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|_| Error::from("native_template"))?;
    file.write_all(bytes)
        .and_then(|_| file.sync_all())
        .map_err(|_| Error::from("native_template"))?;
    fs::File::open(path.parent().unwrap())
        .and_then(|f| f.sync_all())
        .map_err(|_| Error::from("native_template"))
}
fn read_launch(path: &Path) -> Result<Value> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| Error::from("native_template"))?;
    if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Err("native_template".into());
    }
    let mut bytes = Vec::new();
    file.take(1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Error::from("native_template"))?;
    if bytes.len() > 1024 * 1024 {
        return Err("native_template".into());
    }
    let row = crew_store::strict::parse(&bytes).map_err(Error::from)?;
    if !row.is_object() {
        return Err("native_template".into());
    }
    Ok(row)
}

impl Core {
    pub(crate) fn remember_units(&mut self, units: &[Unit]) -> Result<()> {
        for unit in units {
            put_meta(
                self.receipt.database(),
                &format!("unit:{}", unit.name),
                &json!({"name":unit.name,"recipient":unit.recipient,"system":unit.system}),
            )?;
        }
        Ok(())
    }
    pub(super) fn prepare_native(
        &mut self,
        config: &Config,
        row: &Value,
        browser_dir: Option<&str>,
    ) -> Result<(PathBuf, Unit)> {
        let request = text(row, "spawn_request")?;
        let root = spawn_root(&self.state, request);
        let endpoint = root.join("control/input.sock");
        if endpoint.as_os_str().as_encoded_bytes().len() >= 104 {
            return Err("native_endpoint_length".into());
        }
        for name in [
            "",
            "control",
            "package",
            "codex-home/sessions",
            "claude-home/projects",
        ] {
            directory(&root.join(name))?;
        }
        for name in ["codex-home/auth.json", "claude-home/.credentials.json"] {
            immutable(&root.join(name), b"")?;
        }
        if !root.join("claude-config.json").exists() {
            immutable(
                &root.join("claude-config.json"),
                b"{\"hasCompletedOnboarding\":true}",
            )?;
        }
        let unit = Unit {
            name: spawn_unit(&root),
            recipient: text(row, "name")?.into(),
            system: true,
        };
        unit.validate()?;
        let mut value = row.clone();
        value["state"] = json!(self.state);
        value["unit"] = json!(unit.name);
        let launch = root.join("launch.json");
        // An existing generation owns its installed executable and adapter pins.
        // A Core package switch only selects assets for generations prepared afterward.
        if launch.exists() {
            let prepared = read_launch(&launch)?;
            for key in [
                "binary",
                "adapter_root",
                "browser_dir",
                "codex_sha256",
                "claude_sha256",
                "claude_runtime",
                "claude_access_only",
                "adapter_sha256",
            ] {
                // Match the first write's field order for the immutable byte check.
                if !matches!(key, "browser_dir" | "claude_access_only")
                    || prepared.get(key).is_some()
                {
                    value[key] = prepared[key].clone();
                }
            }
            if text(&prepared, "codex_sha256")? != config.codex_sha256 {
                return Err("native_runtime_pin_changed".into());
            }
        } else {
            value["binary"] =
                json!(std::env::current_exe().map_err(|_| Error::from("executable"))?);
            value["adapter_root"] = json!(config.adapter_root);
            // The native unit scrubs the host environment and runs the pinned
            // binary directly, bypassing the operator wrapper's browser setting.
            if let Some(directory) = browser_dir {
                value["browser_dir"] = json!(directory);
            }
            value["codex_sha256"] = json!(config.codex_sha256);
            value["claude_sha256"] = json!(config.claude_sha256);
            value["claude_runtime"] = json!(config.claude_runtime);
            if row["kind"] == "claude" && row["claude_api"] != true {
                value["claude_access_only"] = json!(true);
            }
            value["adapter_sha256"] = json!({
                "crew_native.py":digest(&config.adapter_root.join("bin/crew_native.py"))?,
                "crew_output.py":digest(&config.adapter_root.join("bin/crew_output.py"))?
            });
        }
        // The admitted row, not a mutable registry projection, defines this lifetime.
        immutable(&launch, value.to_string().as_bytes())?;
        self.remember_units(std::slice::from_ref(&unit))?;
        Ok((root, unit))
    }
    fn start_native(
        &mut self,
        config: &Config,
        row: &Value,
        root: &Path,
        unit: &Unit,
    ) -> Result<()> {
        let key = format!("native-start:{}", unit.name);
        let previous = meta(self.receipt.database(), &key, json!(0))?
            .as_i64()
            .unwrap_or(0);
        let now = self.clock.now_ms();
        if now.saturating_sub(previous) < 5000 {
            return Ok(());
        }
        put_meta(self.receipt.database(), &key, &json!(now))?;
        let launch = read_launch(&root.join("launch.json"))?;
        if row["kind"] == "claude"
            && row["claude_api"] != true
            && launch["claude_access_only"] != true
        {
            return Err("claude_login_adapter_retired".into());
        }
        let load = unit
            .command()
            .args(["show", &unit.name, "--property=LoadState", "--value"])
            .output()
            .map_err(|_| Error::from("unit_status"))?;
        if !load.status.success() {
            return Err("unit_status".into());
        }
        if String::from_utf8_lossy(&load.stdout).trim() == "loaded" {
            return if unit.active()? { Ok(()) } else { unit.start() };
        }
        let adapter = Path::new(text(&launch, "adapter_root")?);
        if !adapter.is_absolute() || fs::canonicalize(adapter).ok().as_deref() != Some(adapter) {
            return Err("native_path".into());
        }
        let output = Command::new("/usr/bin/sudo")
            .args([
                "-n",
                "/usr/bin/systemd-run",
                "--quiet",
                "--collect",
                "--unit",
            ])
            .arg(&unit.name)
            .arg("--property=Restart=always")
            .arg(format!(
                "--property=RestartPreventExitStatus={} {}",
                crew_session::LAUNCH_CONFIG_EXIT,
                crew_session::CODEX_AUTH_EXIT
            ))
            .args([
                "--property=RestartSec=2",
                "--property=KillMode=control-group",
                "--property=TimeoutStopSec=8",
                "--property=UMask=0077",
                "--property=StartLimitIntervalSec=0",
                "--",
                "/usr/bin/unshare",
                "-m",
                "-p",
                "--fork",
                "--mount-proc",
                "/bin/sh",
            ])
            .arg(adapter.join("bin/crew_runtime_isolate.sh"))
            .arg(root)
            .arg(&config.codex_package)
            .arg(adapter.join("bin/crew_runtime.py"))
            .arg(text(row, "kind")?)
            .arg(if row["claude_api"] == true {
                "api"
            } else {
                "included"
            })
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|_| Error::from("unit_start"))?;
        if !output.success() {
            return Err("unit_start".into());
        }
        Ok(())
    }
    pub(crate) fn maintain_native(&mut self, config: &Config) -> Result<()> {
        let agents = meta(self.receipt.database(), "snapshot:agents.json", json!({}))?;
        let capacity = meta(self.receipt.database(), "snapshot:capacity.json", json!({}))?;
        let held: bool = self.receipt.database().query_row(
            "SELECT EXISTS(SELECT 1 FROM meta WHERE key='hold' AND value='1')",
            [],
            |r| r.get(0),
        )?;
        let resting = capacity["paused"] == true;
        let browser_dir = std::env::var("CREW_BROWSER_DIR")
            .ok()
            .filter(|directory| !directory.is_empty());
        for (name, current) in agents
            .as_object()
            .ok_or_else(|| Error::from("agents_snapshot"))?
        {
            let Some(request) = current["spawn_request"].as_str() else {
                continue;
            };
            if !matches!(
                current["status"].as_str(),
                Some("admitted" | "running" | "done")
            ) {
                continue;
            }
            let row = meta(
                self.receipt.database(),
                &format!("spawn:{request}"),
                Value::Null,
            )?;
            if row["name"] != *name {
                return Err("spawn_binding".into());
            }
            let root = spawn_root(&self.state, request);
            let unit_name = spawn_unit(&root);
            if Unit::stop_fenced(self.receipt.database(), &unit_name)? {
                continue;
            }
            if let Some(reason) = self.observe_launch_exit(
                &root,
                request,
                text(&row, "generation")?,
                &unit_name,
                name,
                text(&row, "kind")?,
            )? {
                if reason == "launch_spec" {
                    self.alarm("spawn_waiting", request, &reason)?;
                }
                continue;
            }
            if current["status"] == "done" {
                continue;
            }
            // Admission is immutable even after the public row gains runtime metadata.
            let (root, unit) = match self.prepare_native(config, &row, browser_dir.as_deref()) {
                Ok(value) => value,
                Err(error) => {
                    if error.reason == "storage" {
                        return Err(error);
                    }
                    self.alarm("spawn_waiting", request, &error.reason)?;
                    continue;
                }
            };
            let may_start = !held
                && !crate::worker_fuel::breaker::pending(self.receipt.database(), request)?
                && (!resting
                    || row["claude_api"] == true
                        && crate::claude_admission::subscription_rest(&capacity));
            if may_start && let Err(error) = self.start_native(config, &row, &root, &unit) {
                self.alarm("spawn_waiting", request, &error.reason)?;
                if error.reason == "unit_start" && row["start_deadline_ms"].is_i64() {
                    self.receipt.database().execute(
                        "UPDATE native_lifecycle SET state='failed',failure='unit_start'
                         WHERE spawn_request=? AND generation=? AND started_at_ms IS NULL
                           AND last_seen_ms IS NULL",
                        params![request, text(&row, "generation")?],
                    )?;
                }
            }
            let saved = root.join(if row["kind"] == "codex" {
                "codex-home/sessions/launch-spec.json"
            } else {
                "claude-home/projects/launch-spec.json"
            });
            if saved.exists() {
                let bytes = fs::read(&saved).map_err(|_| Error::from("launch_read"))?;
                if bytes.len() > 1024 * 1024 {
                    return Err("launch_size".into());
                }
                let spec: LaunchSpec =
                    serde_json::from_slice(&bytes).map_err(|_| Error::from("launch_spec"))?;
                if spec.recipient != *name
                    || spec.unit != unit.name.trim_end_matches(".service")
                    || spec.model != text(&row, "model")?
                    || spec.generation != text(&row, "generation")?
                    || spec.claude_api() != (row["claude_api"] == true)
                {
                    self.alarm("spawn_waiting", request, "launch_binding")?;
                    continue;
                }
                let native = spec.native_id.clone();
                let mode = spec.mode.clone();
                let attached = if self.clients.contains_key(&native) {
                    true
                } else {
                    match self.attach_resolved(spec) {
                        Ok(_) => true,
                        Err(error)
                            if ["storage", "clock", "clock_regressed"]
                                .contains(&error.reason.as_str()) =>
                        {
                            return Err(error);
                        }
                        Err(_) => false,
                    }
                };
                if attached {
                    let mut agents =
                        meta(self.receipt.database(), "snapshot:agents.json", json!({}))?;
                    let active = &mut agents[name];
                    active["status"] = json!("running");
                    active["native_id"] = json!(native);
                    active["unit"] = json!(unit.name);
                    active["native_root"] = json!(root);
                    active["effective_mode"] = json!(mode);
                    put_meta(self.receipt.database(), "snapshot:agents.json", &agents)?;
                }
            }
        }
        Ok(())
    }
    pub(crate) fn watch_spawn_deadlines(&mut self, ms: i64) -> Result<()> {
        let agents = meta(self.receipt.database(), "snapshot:agents.json", json!({}))?;
        for (name, row) in agents
            .as_object()
            .ok_or_else(|| Error::from("agents_snapshot"))?
        {
            let Some(request) = row["spawn_request"].as_str() else {
                continue;
            };
            if !["admitted", "running"].contains(&row["status"].as_str().unwrap_or(""))
                || row["start_deadline_ms"].as_i64().unwrap_or(i64::MAX) > ms
            {
                continue;
            }
            let stopped = format!(
                "unit-stop:{}",
                spawn_unit(&spawn_root(&self.state, request))
            );
            let failure: Option<String> = self
                .receipt
                .database()
                .query_row(
                    "SELECT failure FROM native_lifecycle WHERE spawn_request=? AND generation=?
                 AND started_at_ms IS NULL AND failure IS NOT NULL AND failure<>'codex_auth_expired'
                 AND NOT EXISTS(SELECT 1 FROM meta WHERE key=?)",
                    params![request, text(row, "generation")?, stopped],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(failure) = failure else {
                self.receipt.database().execute(
                    "UPDATE native_lifecycle SET state='unreachable'
                     WHERE spawn_request=? AND generation=? AND state='starting' AND last_seen_ms IS NULL",
                    params![request, text(row, "generation")?],
                )?;
                continue;
            };
            let key = format!("spawn-not-started:{}", hash(request));
            let at = stamp(ms)?;
            let parent = row["parent"].as_str().unwrap_or("lead");
            let cause = match failure.as_str() {
                "native_exit" => "the provider process exited",
                "holder_exit" => "the session holder exited",
                "unit_start" => "the unit manager refused a launch",
                "launch_spec" => "the holder refused the launch specification",
                "effective_mode" => "the provider reported unexpected launch settings",
                "startup_protocol_stall" => {
                    "the holder repeatedly reported a closed provider protocol"
                }
                _ => return Err("native_startup_failure".into()),
            };
            let body = format!(
                "Worker {name} did not become ready within 90 seconds, and {cause}. Inspect its native unit."
            );
            let tx = self
                .receipt
                .database_mut()
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            super::commands::post(
                &tx,
                &key,
                parent,
                "crew-core",
                &body,
                &at,
                crew_store::mail::Kind::Blocked,
            )?;
            crew_store::mail::alarm_once(
                &tx,
                &key,
                "spawn_not_started",
                &json!({"name":name,"request_id":request,"reason":failure}),
                &at,
            )?;
            tx.commit()?;
        }
        Ok(())
    }
}
