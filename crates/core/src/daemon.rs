//! Explicit-state resident core. Session units remain outside this process.
use crate::{Core, Error};
use crew_session::LaunchSpec;
use crew_store::clock::Clock;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{
        fs::{MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub version: u32,
    pub sessions: Vec<PathBuf>,
    #[serde(default)]
    pub units: Vec<crate::units::Unit>,
    #[serde(default)]
    pub native: Option<crate::launch::Config>,
    #[serde(default)]
    pub automation: Option<crate::automation::Config>,
    #[serde(default)]
    pub lead_bootstrap_mail: Option<String>,
    #[serde(default)]
    pub owner_posts: bool,
    /// Authority to launch agent-owned system units for detached jobs.
    #[serde(default)]
    pub detached_jobs: bool,
    /// The lead runs in an external holder and reads mail with `crew inbox lead`.
    #[serde(default)]
    pub external_lead: bool,
    /// The concierge runs in an external holder and reads mail with `crew inbox concierge`.
    #[serde(default)]
    pub external_concierge: bool,
}
fn config(path: &Path, state: &Path) -> Result<Config, Error> {
    let bytes = fs::read(path).map_err(|_| Error::from("core_config"))?;
    if bytes.len() > 1024 * 1024 {
        return Err("core_config_size".into());
    }
    let value: Config = serde_json::from_slice(&bytes).map_err(|_| Error::from("core_config"))?;
    if value.version != 1
        || value.sessions.len() > 128
        || value.sessions.iter().any(|p| !p.is_absolute())
        || value.lead_bootstrap_mail.as_ref().is_some_and(|id| {
            id.is_empty()
                || id.len() >= 128
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_:".contains(&b))
                || value.native.is_some()
                || value.owner_posts
                || value.automation.as_ref().is_some_and(|a| a.workspace_open)
        })
    {
        return Err("core_config".into());
    }
    for unit in &value.units {
        unit.validate()?;
    }
    if let Some(native) = &value.native {
        native.validate_paths(state)?;
    }
    if let Some(automation) = &value.automation {
        automation.validate()?;
    }
    Ok(value)
}
fn private_state(state: &Path) -> Result<(), Error> {
    let metadata = fs::symlink_metadata(state).map_err(|_| Error::from("state"))?;
    if metadata.uid() != unsafe { libc::getuid() }
        || metadata.mode() & 0o077 != 0
        || !metadata.is_dir()
        || fs::canonicalize(state).ok().as_deref() != Some(state)
    {
        return Err("private_state".into());
    }
    Ok(())
}

pub fn serve(state: &Path, path: &Path) -> Result<(), Error> {
    let config = config(path, state)?;
    if !matches!(fs::symlink_metadata(state), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
    {
        private_state(state)?;
    }
    let mut core = Core::open_unticked(
        state,
        Clock::System,
        config.lead_bootstrap_mail,
        config.owner_posts,
        config.detached_jobs,
    )?;
    private_state(state)?;
    if let Some(native) = &config.native {
        let mut invalid = false;
        for pin in native.runtime_pins() {
            let failure = pin.validation_failure();
            core.report_runtime_pin(&pin, failure.as_deref(), false)?;
            invalid |= failure.is_some();
        }
        if invalid {
            return Err("native_pin".into());
        }
    }
    core.automations = config.automation.as_ref().is_some_and(|a| a.enabled);
    core.parked_config = config.native.clone();
    let mut configured = false;
    let mut jobs = crate::automation::Jobs::new(config.native.as_ref());
    let mut stream_closes = crate::stream_close::Worker::default();
    // The exclusive authority lock is already held, before removing or binding a socket.
    let endpoint = state.join("core.sock");
    if endpoint.exists() {
        fs::remove_file(&endpoint).map_err(|_| Error::from("core_socket"))?;
    }
    let listener = UnixListener::bind(&endpoint).map_err(|_| Error::from("core_socket"))?;
    fs::set_permissions(&endpoint, fs::Permissions::from_mode(0o600))
        .map_err(|_| Error::from("core_socket"))?;
    listener
        .set_nonblocking(true)
        .map_err(|_| Error::from("core_socket"))?;
    let mut next_tick = Instant::now();
    let mut next_units = Instant::now();
    let mut last_error = String::new();
    loop {
        if Instant::now() >= next_tick {
            let mut action = || -> Result<(), Error> {
                let frozen = core.is_frozen()?;
                if !frozen && !configured {
                    core.remember_units(&config.units)?;
                    crate::commands::put_meta(
                        core.receipt.database(),
                        "automation-config",
                        &json!({"enabled":config.automation.as_ref().is_some_and(|a| a.enabled),
                            "workspace_open":config.automation.as_ref().is_some_and(|a| a.workspace_open)}),
                    )?;
                    crate::commands::put_meta(
                        core.receipt.database(),
                        "lead-external",
                        &json!(config.external_lead),
                    )?;
                    crate::commands::put_meta(
                        core.receipt.database(),
                        "concierge-external",
                        &json!(config.external_concierge),
                    )?;
                    configured = true;
                }
                if !frozen && Instant::now() >= next_units {
                    core.maintain_lead_refresh(config.native.as_ref())?;
                    core.ensure_units(&config.units)?;
                    if let Some(native) = &config.native {
                        core.maintain_native(native)?;
                    }
                    next_units = Instant::now() + Duration::from_secs(1);
                    if config.detached_jobs {
                        core.maintain_detached_jobs()?;
                    }
                }
                for path in config.sessions.iter().filter(|_| !frozen) {
                    if !path.exists() {
                        continue;
                    }
                    let bytes = fs::read(path).map_err(|_| Error::from("launch_read"))?;
                    if bytes.len() > 1024 * 1024 {
                        return Err("launch_size".into());
                    }
                    let spec: LaunchSpec =
                        serde_json::from_slice(&bytes).map_err(|_| Error::from("launch_spec"))?;
                    if !core.clients.contains_key(&spec.native_id)
                        && let Err(error) = core.attach_resolved(spec)
                        && ["storage", "clock", "clock_regressed"].contains(&error.reason.as_str())
                    {
                        return Err(error);
                    }
                }
                core.tick()?;
                stream_closes.tick(
                    &mut core,
                    config.automation.as_ref().map(|a| a.adapter_root.as_path()),
                )?;
                if let Some(automation) = &config.automation {
                    jobs.tick(&mut core, automation)?;
                }
                Ok(())
            };
            match action() {
                Ok(()) => last_error.clear(),
                Err(error) => {
                    if last_error != error.reason {
                        eprintln!(
                            "{}",
                            json!({"outcome":"core_waiting","reason":error.reason})
                        );
                        last_error = error.reason;
                    }
                }
            }
            next_tick = Instant::now() + Duration::from_millis(250);
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                let read = std::io::Read::take(&mut stream, 65537).read_line(&mut line);
                if read.is_err() || line.len() > 65536 || !line.ends_with('\n') {
                    continue;
                }
                let Ok(request) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let Some(id) = request["request_id"]
                    .as_str()
                    .filter(|id| !id.is_empty() && id.len() < 160)
                else {
                    continue;
                };
                let body = &request["body"];
                let outcome = match body["op"].as_str() {
                    Some("status") => core.status(),
                    Some("worker_fuel") => core.worker_fuel_report(),
                    Some(op @ ("freeze" | "thaw")) => body["id"]
                        .as_str()
                        .ok_or_else(|| Error::from("freeze_identity"))
                        .and_then(|id| core.freeze(id, op == "thaw")),
                    Some("hold") => body["on"]
                        .as_bool()
                        .ok_or_else(|| Error::from("hold"))
                        .and_then(|on| core.hold(on)),
                    Some("interrupt") => body["native_id"]
                        .as_str()
                        .ok_or_else(|| Error::from("native_id"))
                        .and_then(|native| core.interrupt(native)),
                    Some("end") => body["native_id"]
                        .as_str()
                        .ok_or_else(|| Error::from("native_id"))
                        .and_then(|native| core.end(native)),
                    Some("tick") => core.tick(),
                    _ => Err("core_operation".into()),
                };
                let mut value = match outcome {
                    Ok(value) => value,
                    Err(error) => json!({"outcome":"refused","reason":error.reason}),
                };
                value["maintenance_running"] = json!(jobs.active_count());
                let response = json!({"request_id":id,"body":value}).to_string() + "\n";
                let _ = stream.get_mut().write_all(response.as_bytes());
                let _ = stream.get_mut().flush();
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(_) => return Err("core_socket".into()),
        }
    }
}
pub fn request(state: &Path, body: &Value) -> Result<Value, Error> {
    request_timeout(state, body, Duration::from_secs(30))
}
pub(crate) fn request_timeout(
    state: &Path,
    body: &Value,
    timeout: Duration,
) -> Result<Value, Error> {
    use std::io::Read;
    let mut nonce = [0_u8; 16];
    fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut nonce))
        .map_err(|_| Error::from("request_nonce"))?;
    let id: String = nonce.iter().map(|byte| format!("{byte:02x}")).collect();
    let stream = UnixStream::connect(state.join("core.sock"))
        .map_err(|_| Error::from("core_unavailable"))?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|_| Error::from("core_transport"))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .map_err(|_| Error::from("core_transport"))?;
    stream
        .set_nonblocking(true)
        .map_err(|_| Error::from("core_transport"))?;
    let mut stream = stream;
    let text = json!({"request_id":id,"body":body}).to_string() + "\n";
    let deadline = Instant::now() + timeout;
    let mut sent = 0;
    while sent < text.len() && Instant::now() < deadline {
        match stream.write(&text.as_bytes()[sent..]) {
            Ok(0) => return Err("core_transport".into()),
            Ok(n) => sent += n,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(2))
            }
            Err(_) => return Err("core_transport".into()),
        }
    }
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 8192];
    while sent == text.len() && bytes.len() <= 4 * 1024 * 1024 && Instant::now() < deadline {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => {
                bytes.extend_from_slice(&buffer[..n]);
                if bytes.contains(&b'\n') {
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(2))
            }
            Err(_) => return Err("core_transport".into()),
        }
    }
    if bytes.len() > 4 * 1024 * 1024 || !bytes.ends_with(b"\n") {
        return Err("core_transport".into());
    }
    let line = String::from_utf8(bytes).map_err(|_| Error::from("core_transport"))?;
    let result: Value = serde_json::from_str(&line).map_err(|_| Error::from("core_transport"))?;
    if result["request_id"] != id {
        return Err("core_reply_binding".into());
    }
    Ok(result["body"].clone())
}
