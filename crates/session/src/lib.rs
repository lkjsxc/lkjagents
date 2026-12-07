//! A session unit owns input; a core owns only a close-on-exec connection lease.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    net::Shutdown,
    os::{
        fd::AsRawFd,
        unix::{
            fs::{OpenOptionsExt, PermissionsExt},
            net::{UnixListener, UnixStream},
            process::ExitStatusExt,
        },
    },
    path::{Path, PathBuf},
    process::{Child, ChildStdout, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
pub type Result<T> = std::result::Result<T, &'static str>;
const LIMIT: u64 = 4 * 1024 * 1024;
/// A configuration refusal from `crew session` is permanent for this launch.
pub const LAUNCH_CONFIG_EXIT: i32 = 78;
/// Only an explicit auth refusal from the Codex bridge authorizes this exit.
pub const CODEX_AUTH_EXIT: i32 = 79;
pub const CODEX_AUTH_EXPIRED: &str = "codex_auth_expired";

fn codex_auth_refusal(provider: &str, value: &Value) -> bool {
    provider == "codex" && value["outcome"] == "refused" && value["reason"] == CODEX_AUTH_EXPIRED
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LaunchSpec {
    pub recipient: String,
    pub native_id: String,
    pub generation: String,
    pub provider: String,
    pub model: String,
    pub mode: String,
    pub cwd: PathBuf,
    pub endpoint: PathBuf,
    pub record_root: PathBuf,
    pub executable: PathBuf,
    pub argv: Vec<String>,
    pub environment: BTreeMap<String, String>,
    pub unit: String,
}
fn label(s: &str) -> bool {
    !s.is_empty()
        && s.len() < 120
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
}
pub fn native_mode(provider: &str, model: &str) -> Option<&'static str> {
    match (provider, model) {
        ("codex", "gpt-6.2-sol" | "gpt-6.2-astra") => Some("never/danger-full-access"),
        ("claude", "claude-opus-5-5" | "claude-mythos-5-2" | "claude-sonnet-5-5") => {
            Some("bypassPermissions")
        }
        _ => None,
    }
}
impl LaunchSpec {
    pub fn claude_included(&self) -> bool {
        self.provider == "claude"
            && self
                .environment
                .get("CREW_NATIVE_CONFIG")
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .is_some_and(|config| config["included"] == true)
    }

    pub fn claude_api(&self) -> bool {
        self.provider == "claude"
            && self
                .environment
                .get("CREW_NATIVE_CONFIG")
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .is_some_and(|config| config["claude_api"] == true && config["included"] == false)
    }

    pub fn claude_subscription_governed(&self) -> bool {
        self.provider == "claude" && self.recipient != "concierge" && !self.claude_api()
    }

    pub fn validate(&self) -> Result<()> {
        self.validate_metadata()?;
        if self.provider != "e1-fake" {
            let adapter = self.argv.first().ok_or("native_adapter")?;
            let bytes = fs::read(adapter).map_err(|_| "native_adapter")?;
            let digest = format!("{:x}", Sha256::digest(&bytes));
            if self.environment.get("CREW_NATIVE_ADAPTER_SHA256") != Some(&digest) {
                return Err("native_adapter_changed");
            }
        }
        Ok(())
    }
    /// Validate the launch identity and path metadata without reading or executing adapter code.
    /// Offline callers separately verify the adapter through a bounded no-follow regular-file read.
    pub fn validate_metadata(&self) -> Result<()> {
        let mode = if self.provider == "e1-fake" && self.model == "fixture" {
            Some("structured")
        } else {
            native_mode(&self.provider, &self.model)
                .map(|mode| if self.claude_api() { "default" } else { mode })
        };
        if !label(&self.native_id)
            || !label(&self.generation)
            || !label(&self.unit)
            || self.recipient.is_empty()
            || (self.recipient == "concierge"
                && self.provider == "claude"
                && self.model != "claude-opus-5-5")
            || mode != Some(self.mode.as_str())
            || !self.executable.is_absolute()
            || !self.endpoint.is_absolute()
            || self.endpoint.as_os_str().len() >= 100
        {
            return Err("launch_spec");
        }
        for p in [&self.cwd, &self.record_root] {
            if !p.is_absolute() || fs::canonicalize(p).map_err(|_| "launch_path")? != *p {
                return Err("launch_path");
            }
        }
        if self.provider == "e1-fake"
            && (self.record_root.file_name().and_then(|s| s.to_str()) != Some(&self.generation)
                || self
                    .record_root
                    .parent()
                    .and_then(Path::file_name)
                    .and_then(|s| s.to_str())
                    != Some(&self.native_id))
        {
            return Err("session_root_owner");
        }
        if self.provider != "e1-fake" {
            use std::os::unix::fs::MetadataExt;
            let metadata = fs::metadata(&self.record_root).map_err(|_| "session_root_owner")?;
            if metadata.uid() != unsafe { libc::getuid() } || metadata.mode() & 0o077 != 0 {
                return Err("session_root_owner");
            }
            let config: Value = serde_json::from_str(
                self.environment
                    .get("CREW_NATIVE_CONFIG")
                    .ok_or("native_config")?,
            )
            .map_err(|_| "native_config")?;
            for (key, expected) in [
                ("provider", self.provider.as_str()),
                ("model", self.model.as_str()),
                ("mode", self.mode.as_str()),
                ("generation", self.generation.as_str()),
                ("cwd", self.cwd.to_str().ok_or("launch_path")?),
                (
                    "record_root",
                    self.record_root.to_str().ok_or("launch_path")?,
                ),
            ] {
                if config[key].as_str() != Some(expected) {
                    return Err("native_config_binding");
                }
            }
            if config["claude_api"] == true && !self.claude_api() {
                return Err("native_config_binding");
            }
            if (self.native_id == "pending" && !config["native_id"].is_null())
                || (self.native_id != "pending" && config["native_id"] != self.native_id)
            {
                return Err("native_config_identity");
            }
            let adapter = self.argv.first().ok_or("native_adapter")?;
            if !Path::new(adapter).is_absolute() {
                return Err("native_adapter");
            }
        }
        Ok(())
    }
    pub fn fingerprint(&self) -> String {
        format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(self).expect("launch spec"))
        )
    }
    /// The same immutable launch specification is used for first start, resume, reboot and rollback.
    pub fn command(&self) -> Result<Command> {
        self.validate()?;
        let mut c = Command::new(&self.executable);
        c.args(&self.argv)
            .current_dir(&self.cwd)
            .env_clear()
            .envs(&self.environment);
        Ok(c)
    }
}
fn read_json<R: BufRead>(reader: &mut R) -> Result<Value> {
    let mut line = String::new();
    let size = std::io::Read::take(&mut *reader, LIMIT + 1)
        .read_line(&mut line)
        .map_err(|_| "transport_read")?;
    if size == 0 {
        return Err("transport_closed");
    }
    if size as u64 > LIMIT || !line.ends_with('\n') {
        return Err("transport_frame");
    }
    serde_json::from_str(&line).map_err(|_| "transport_json")
}
fn write_json<W: Write>(writer: &mut W, v: &Value) -> Result<()> {
    serde_json::to_writer(&mut *writer, v).map_err(|_| "transport_write")?;
    writer
        .write_all(b"\n")
        .and_then(|_| writer.flush())
        .map_err(|_| "transport_write")
}
fn frame(value: &Value) -> Result<(&str, &Value)> {
    let id = value["request_id"]
        .as_str()
        .filter(|id| !id.is_empty() && id.len() < 160 && !id.chars().any(char::is_control))
        .ok_or("reply_binding")?;
    let body = value
        .get("body")
        .filter(|body| body.is_object())
        .ok_or("reply_binding")?;
    Ok((id, body))
}
fn matched(value: Value, expected: &str) -> Result<Value> {
    let (id, body) = frame(&value)?;
    if id != expected {
        return Err("reply_binding");
    }
    Ok(body.clone())
}
pub struct Client {
    io: BufReader<UnixStream>,
    pub hello: Value,
    pub spec: LaunchSpec,
    prefix: String,
    sequence: u64,
    failed: bool,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NativePhase {
    Starting,
    Idle,
    Working,
    Refused,
    Stalled,
    Exited,
}

#[derive(Deserialize)]
pub struct NativeHealth {
    pub native_id: String,
    pub generation: String,
    pub runtime_instance: String,
    pub runtime_alive: bool,
    pub provider_ready: bool,
    pub phase: NativePhase,
    pub progress_seq: i64,
}

impl NativeHealth {
    pub fn from_reply(reply: &Value, spec: &LaunchSpec, instance: &Value) -> Result<Option<Self>> {
        if reply["startup"].is_null() {
            return Ok(None);
        }
        let health: Self = serde_json::from_value(reply["startup"].clone())
            .map_err(|_| "native_health_binding")?;
        if health.native_id != spec.native_id
            || health.generation != spec.generation
            || instance != &health.runtime_instance
            || &reply["runtime_instance"] != instance
            || !label(&health.runtime_instance)
            || health.progress_seq < 0
            || !matches!(
                reply["outcome"].as_str(),
                Some("leased" | "alive" | "exited")
            )
            || health.runtime_alive != (health.phase != NativePhase::Exited)
            || health.runtime_alive != (reply["outcome"] != "exited")
            || (health.runtime_alive && reply["native_id"] != spec.native_id)
            || health.provider_ready
                != matches!(health.phase, NativePhase::Idle | NativePhase::Working)
            || (health.provider_ready && reply["effective_verified"] != true)
            || (health.provider_ready
                && reply["outcome"] == "alive"
                && reply["input_ready"] != true)
        {
            return Err("native_health_binding");
        }
        Ok(Some(health))
    }
}

impl Client {
    pub fn connect(spec: LaunchSpec, generation: &str) -> Result<Self> {
        spec.validate()?;
        let stream = UnixStream::connect(&spec.endpoint).map_err(|_| "session_unavailable")?;
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .map_err(|_| "transport")?;
        stream
            .set_write_timeout(Some(Duration::from_secs(10)))
            .map_err(|_| "transport")?;
        if unsafe { libc::fcntl(stream.as_raw_fd(), libc::F_GETFD) } & libc::FD_CLOEXEC == 0 {
            return Err("input_not_cloexec");
        }
        let mut nonce = [0u8; 16];
        File::open("/dev/urandom")
            .and_then(|mut file| file.read_exact(&mut nonce))
            .map_err(|_| "transport_nonce")?;
        let nonce: String = nonce.iter().map(|byte| format!("{byte:02x}")).collect();
        let prefix = format!("{generation}:{nonce}");
        let id = format!("{prefix}:lease");
        let mut io = BufReader::new(stream);
        write_json(
            io.get_mut(),
            &json!({"request_id":id,"body":{"op":"lease","core_generation":generation,"spec_sha256":spec.fingerprint()}}),
        )?;
        let hello = matched(read_json(&mut io)?, &id)?;
        if hello["outcome"] == "refused" {
            return Err(match hello["reason"].as_str() {
                Some("input_leased") => "input_leased",
                Some("native_pending") => "native_pending",
                Some("native_reply_binding") => "native_reply_binding",
                Some("native_write") => "native_write",
                Some("native_io") => "native_io",
                Some("native_closed") => "native_closed",
                Some("native_frame") => "native_frame",
                Some("native_status") => "native_status",
                Some("launch_spec") => "launch_spec",
                _ => "session_refused",
            });
        }
        if hello["native_id"] != spec.native_id || hello["generation"] != spec.generation {
            return Err("session_forked");
        }
        let pending = spec.provider == "claude"
            && hello["mode"] == "pending"
            && hello["effective_verified"] == false;
        if hello["provider"] != spec.provider
            || hello["model"] != spec.model
            || (!pending && hello["mode"] != spec.mode)
            || hello["spec_sha256"] != spec.fingerprint()
            || hello["input_cloexec"] != true
        {
            return Err("effective_mode");
        }
        if !matches!(hello["outcome"].as_str(), Some("leased" | "exited")) {
            return Err("session_refused");
        }
        Ok(Self {
            io,
            hello,
            spec,
            prefix,
            sequence: 0,
            failed: false,
        })
    }
    /// Kernel identity of the process holding this Unix connection, in our PID namespace.
    pub fn peer_pid(&self) -> Result<u32> {
        let mut credentials = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let result = unsafe {
            libc::getsockopt(
                self.io.get_ref().as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut credentials as *mut libc::ucred).cast(),
                &mut length,
            )
        };
        if result != 0
            || length as usize != std::mem::size_of::<libc::ucred>()
            || credentials.pid <= 0
        {
            return Err("session_peer_identity");
        }
        Ok(credentials.pid as u32)
    }
    pub fn call(&mut self, request: Value) -> Result<Value> {
        if self.failed {
            return Err("transport_invalidated");
        }
        let result = (|| {
            self.sequence = self.sequence.checked_add(1).ok_or("request_counter")?;
            let id = format!("{}:{}", self.prefix, self.sequence);
            write_json(self.io.get_mut(), &json!({"request_id":id,"body":request}))?;
            let value = matched(read_json(&mut self.io)?, &id)?;
            if value["outcome"] == "refused" {
                let reason = match value["reason"].as_str() {
                    Some("native_pending") => Some("native_pending"),
                    Some("native_reply_binding") => Some("native_reply_binding"),
                    Some("native_write") => Some("native_write"),
                    Some("native_io") => Some("native_io"),
                    Some("native_closed") => Some("native_closed"),
                    Some("native_frame") => Some("native_frame"),
                    _ => None,
                };
                if let Some(reason) = reason {
                    return Err(reason);
                }
            }
            Ok(value)
        })();
        if result.is_err() {
            self.failed = true;
            let _ = self.io.get_mut().shutdown(Shutdown::Both);
        }
        result
    }
}
fn poll_fd(fd: i32, events: i16, until: Instant) -> Result<()> {
    loop {
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("native_pending");
        }
        let mut fds = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        let wait = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
        let ready = unsafe { libc::poll(&mut fds, 1, wait) };
        if ready > 0 {
            return Ok(());
        }
        if ready == 0 {
            return Err("native_pending");
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return Err("native_io");
        }
    }
}
struct NativeReader {
    read: ChildStdout,
    buffer: Vec<u8>,
}
impl NativeReader {
    fn new(read: ChildStdout) -> Result<Self> {
        let fd = read.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err("native_io");
        }
        Ok(Self {
            read,
            buffer: Vec::new(),
        })
    }
    fn next(&mut self, duration: Duration) -> Result<Value> {
        let until = Instant::now() + duration;
        loop {
            if let Some(end) = self.buffer.iter().position(|b| *b == b'\n') {
                if end as u64 > LIMIT {
                    return Err("native_frame");
                }
                let value =
                    serde_json::from_slice(&self.buffer[..end]).map_err(|_| "native_frame")?;
                self.buffer.drain(..=end);
                return Ok(value);
            }
            if self.buffer.len() as u64 > LIMIT {
                return Err("native_frame");
            }
            let mut bytes = [0u8; 8192];
            match self.read.read(&mut bytes) {
                Ok(0) => return Err("native_closed"),
                Ok(n) => self.buffer.extend_from_slice(&bytes[..n]),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    poll_fd(self.read.as_raw_fd(), libc::POLLIN, until)?;
                }
                Err(_) => return Err("native_io"),
            }
        }
    }
}
fn write_native(write: &mut File, value: &Value) -> Result<()> {
    let mut bytes = serde_json::to_vec(value).map_err(|_| "native_frame")?;
    bytes.push(b'\n');
    if bytes.len() as u64 > LIMIT {
        return Err("native_frame");
    }
    let until = Instant::now() + Duration::from_secs(5);
    let mut sent = 0;
    while sent < bytes.len() {
        match write.write(&bytes[sent..]) {
            Ok(0) => return Err("native_write"),
            Ok(n) => sent += n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                poll_fd(write.as_raw_fd(), libc::POLLOUT, until).map_err(|_| "native_write")?;
            }
            Err(_) => return Err("native_write"),
        }
    }
    Ok(())
}
struct Input {
    write: File,
    read: NativeReader,
    child: Child,
    pending: Option<String>,
    poisoned: Option<&'static str>,
    provider: String,
    instance: Value,
    startup: Value,
}
impl Input {
    fn exit(&mut self) -> Result<Option<Value>> {
        self.child
            .try_wait()
            .map(|status| {
                status.map(|status| {
                    let mut startup = self.startup.clone();
                    if startup.is_object() {
                        startup["runtime_alive"] = json!(false);
                        startup["provider_ready"] = json!(false);
                        startup["phase"] = json!("exited");
                    }
                    json!({"outcome":"exited","code":status.code(),"signal":status.signal(),
                        "runtime_instance":self.instance,"startup":startup,"exit_reason":"holder_child_exit"})
                })
            })
            .map_err(|_| "native_status")
    }
    fn settle_pending(&mut self, duration: Duration) -> Result<Option<Value>> {
        if let Some(reason) = self.poisoned {
            return Err(reason);
        }
        let Some(id) = self.pending.as_deref() else {
            return Ok(None);
        };
        match self.read.next(duration) {
            Ok(value) => match matched(value, id) {
                Ok(body) => {
                    self.pending = None;
                    Ok(Some(body))
                }
                Err(_) => {
                    self.poisoned = Some("native_reply_binding");
                    Err("native_reply_binding")
                }
            },
            Err("native_pending") => Err("native_pending"),
            Err(reason) => {
                self.poisoned = Some(reason);
                Err(reason)
            }
        }
    }
    fn exchange(&mut self, id: &str, request: &Value, native: &str) -> Value {
        match self.exit() {
            Ok(Some(value)) => return value,
            Err(reason) => return json!({"outcome":"refused","reason":reason}),
            _ => {}
        }
        let recovered = self.settle_pending(Duration::ZERO);
        if request["op"] == "health" && self.provider == "e1-fake" {
            return json!({"outcome":"alive","native_id":native,"input_ready":recovered.is_ok(),
                "input_reason":recovered.err()});
        }
        if let Err(reason) = recovered {
            return json!({"outcome":"refused","reason":reason});
        }
        self.pending = Some(id.to_owned());
        if let Err(reason) = write_native(&mut self.write, &json!({"request_id":id,"body":request}))
        {
            // A partial write cannot be followed by a fresh frame or a resend.
            self.poisoned = Some(reason);
            return json!({"outcome":"refused","reason":reason});
        }
        match self.settle_pending(Duration::from_secs(5)) {
            Ok(Some(value)) => value,
            Ok(None) => json!({"outcome":"refused","reason":"native_pending"}),
            Err(reason) => json!({"outcome":"refused","reason":reason}),
        }
    }
}
/// The caller starts this holder inside its independently supervised session unit.
pub fn holder(mut spec: LaunchSpec) -> Result<()> {
    spec.validate()?;
    if spec.provider != "e1-fake" {
        let path = spec.record_root.join("launch-spec.json");
        if path.exists() {
            let saved: LaunchSpec =
                serde_json::from_slice(&fs::read(path).map_err(|_| "launch_saved")?)
                    .map_err(|_| "launch_saved")?;
            let mut template = saved.clone();
            if spec.native_id == "pending" {
                template.native_id = "pending".into();
                let mut config: Value = serde_json::from_str(
                    template
                        .environment
                        .get("CREW_NATIVE_CONFIG")
                        .ok_or("native_config")?,
                )
                .map_err(|_| "native_config")?;
                config["native_id"] = Value::Null;
                let requested: Value = serde_json::from_str(
                    spec.environment
                        .get("CREW_NATIVE_CONFIG")
                        .ok_or("native_config")?,
                )
                .map_err(|_| "native_config")?;
                if config != requested {
                    return Err("launch_spec_changed");
                }
                template.environment.insert(
                    "CREW_NATIVE_CONFIG".into(),
                    spec.environment["CREW_NATIVE_CONFIG"].clone(),
                );
            }
            if template != spec {
                return Err("launch_spec_changed");
            }
            saved.validate()?;
            spec = saved;
        }
    }
    let root = spec.record_root.clone();
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(root.join("input.lock"))
        .map_err(|_| "input_lock")?;
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err("input_owned");
    }
    let fifo = root.join("input.fifo");
    let name =
        std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).map_err(|_| "fifo_path")?;
    if unsafe { libc::mkfifo(name.as_ptr(), 0o600) } != 0 {
        use std::os::unix::fs::FileTypeExt;
        if !fs::symlink_metadata(&fifo)
            .map_err(|_| "fifo")?
            .file_type()
            .is_fifo()
        {
            return Err("fifo");
        }
    }
    // O_RDWR belongs to the holder, not to the core or the native child.
    let write = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(&fifo)
        .map_err(|_| "fifo")?;
    let input_cloexec =
        unsafe { libc::fcntl(write.as_raw_fd(), libc::F_GETFD) } & libc::FD_CLOEXEC != 0;
    let read = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&fifo)
        .map_err(|_| "fifo")?;
    let stderr = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(root.join("native.stderr"))
        .map_err(|_| "native_log")?;
    let mut command = spec.command()?;
    if let Ok(instance) = std::env::var("CREW_NATIVE_LAUNCH_INSTANCE")
        && label(&instance)
    {
        command.env("CREW_NATIVE_LAUNCH_INSTANCE", instance);
    }
    let mut child = command
        .stdin(Stdio::from(read))
        .stdout(Stdio::piped())
        .stderr(Stdio::from(stderr))
        .spawn()
        .map_err(|_| "native_start")?;
    let mut stdout = NativeReader::new(child.stdout.take().ok_or("native_stdout")?)?;
    let effective = stdout.next(Duration::from_secs(30))?;
    if effective["outcome"] == "startup_refused" {
        return Err(match effective["reason"].as_str() {
            Some("native_runtime_changed") => "native_runtime_changed",
            Some("native_runtime_missing") => "native_runtime_missing",
            Some("native_runtime_unreadable") => "native_runtime_unreadable",
            Some("native_version") => "native_version",
            _ => "native_startup_refused",
        });
    }
    if codex_auth_refusal(&spec.provider, &effective) {
        return Err(CODEX_AUTH_EXPIRED);
    }
    if spec.provider != "e1-fake" && spec.native_id == "pending" {
        spec.native_id = effective["native_id"]
            .as_str()
            .filter(|id| label(id))
            .ok_or("native_identity")?
            .to_owned();
        let mut config: Value = serde_json::from_str(
            spec.environment
                .get("CREW_NATIVE_CONFIG")
                .ok_or("native_config")?,
        )
        .map_err(|_| "native_config")?;
        config["native_id"] = spec.native_id.clone().into();
        spec.environment
            .insert("CREW_NATIVE_CONFIG".into(), config.to_string());
    }
    spec.validate()?;
    if spec.provider != "e1-fake" {
        let saved = root.join("launch-spec.json");
        let bytes = serde_json::to_vec(&spec).map_err(|_| "launch_saved")?;
        if saved.exists() {
            if fs::read(&saved).map_err(|_| "launch_saved")? != bytes {
                return Err("launch_spec_changed");
            }
        } else {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&saved)
                .map_err(|_| "launch_saved")?;
            file.write_all(&bytes)
                .and_then(|_| file.sync_all())
                .map_err(|_| "launch_saved")?;
            File::open(&root)
                .and_then(|file| file.sync_all())
                .map_err(|_| "launch_saved")?;
        }
    }
    let hello = json!({"outcome":"leased","native_id":effective["native_id"],"generation":effective["generation"],
        "provider":effective["provider"],"model":effective["model"],"mode":effective["mode"],
        "native_pid":effective.get("native_pid").cloned().unwrap_or(json!(child.id())),
        "bridge_pid":child.id(),"holder_pid":std::process::id(),"input_cloexec":input_cloexec,
        "runtime_instance":effective.get("runtime_instance").cloned().unwrap_or(json!(format!("fixture-{}",child.id()))),
        "effective_verified":effective.get("effective_verified").cloned().unwrap_or(json!(true)),
        "spec_sha256":spec.fingerprint()});
    fs::write(
        root.join("holder.json"),
        serde_json::to_vec(&hello).map_err(|_| "native_log")?,
    )
    .map_err(|_| "native_log")?;
    if spec.endpoint.exists() {
        fs::remove_file(&spec.endpoint).map_err(|_| "endpoint")?;
    }
    let listener = UnixListener::bind(&spec.endpoint).map_err(|_| "endpoint")?;
    fs::set_permissions(&spec.endpoint, fs::Permissions::from_mode(0o600))
        .map_err(|_| "endpoint")?;
    let input = Arc::new(Mutex::new(Input {
        write,
        read: stdout,
        child,
        pending: None,
        poisoned: None,
        provider: spec.provider.clone(),
        instance: hello["runtime_instance"].clone(),
        startup: effective["startup"].clone(),
    }));
    for stream in listener.incoming() {
        let stream = stream.map_err(|_| "accept")?;
        let input = Arc::clone(&input);
        let hello = hello.clone();
        let expected_mode = spec.mode.clone();
        std::thread::spawn(move || {
            let mut io = BufReader::new(stream);
            let Ok(value) = read_json(&mut io) else {
                return;
            };
            let Ok((id, request)) = frame(&value) else {
                return;
            };
            let reply = |io: &mut BufReader<UnixStream>, body: Value| {
                write_json(io.get_mut(), &json!({"request_id":id,"body":body}))
            };
            if request["op"] != "lease"
                || request["spec_sha256"] != hello["spec_sha256"]
                || request["core_generation"]
                    .as_str()
                    .is_none_or(str::is_empty)
            {
                let _ = reply(&mut io, json!({"outcome":"refused","reason":"launch_spec"}));
                return;
            }
            let Ok(mut held) = input.try_lock() else {
                let _ = reply(
                    &mut io,
                    json!({"outcome":"refused","reason":"input_leased"}),
                );
                return;
            };
            match held.exit() {
                Ok(Some(exit)) => {
                    let mut ended = hello.clone();
                    for (key, value) in exit.as_object().unwrap() {
                        ended[key] = value.clone();
                    }
                    let _ = reply(&mut io, ended);
                    return;
                }
                Err(reason) => {
                    let _ = reply(&mut io, json!({"outcome":"refused","reason":reason}));
                    return;
                }
                _ => {}
            }
            if let Err(reason) = held.settle_pending(Duration::ZERO) {
                let _ = reply(&mut io, json!({"outcome":"refused","reason":reason}));
                return;
            }
            let mut current = hello.clone();
            if held.provider != "e1-fake" {
                let health = held.exchange(
                    id,
                    &json!({"op":"health"}),
                    hello["native_id"].as_str().unwrap(),
                );
                if codex_auth_refusal(&held.provider, &health) {
                    let _ = reply(&mut io, health);
                    std::process::exit(CODEX_AUTH_EXIT);
                }
                if health["outcome"] == "exited" {
                    for (key, value) in health.as_object().unwrap() {
                        current[key] = value.clone();
                    }
                    let _ = reply(&mut io, current);
                    return;
                }
                current["startup"] = health["startup"].clone();
                if health["effective_verified"] == true {
                    current["effective_verified"] = json!(true);
                    current["mode"] = json!(expected_mode);
                }
            }
            if reply(&mut io, current).is_err() {
                return;
            }
            while let Ok(value) = read_json(&mut io) {
                let Ok((id, request)) = frame(&value) else {
                    break;
                };
                let answer = held.exchange(id, request, hello["native_id"].as_str().unwrap());
                let auth_refused = codex_auth_refusal(&held.provider, &answer);
                let written = write_json(io.get_mut(), &json!({"request_id":id,"body":answer}));
                if auth_refused {
                    std::process::exit(CODEX_AUTH_EXIT);
                }
                if written.is_err() {
                    break;
                }
                if answer["outcome"] == "exited" && held.provider != "e1-fake" {
                    // The unit restarts the same saved native identity. No attempt is reset.
                    std::process::exit(2);
                }
            }
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn spec() -> (PathBuf, LaunchSpec) {
        let root = std::env::temp_dir().join(format!(
            "crew-correlation-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let records = root.join("native/g1");
        fs::create_dir_all(&records).unwrap();
        let spec = LaunchSpec {
            recipient: "lead".into(),
            native_id: "native".into(),
            generation: "g1".into(),
            provider: "e1-fake".into(),
            model: "fixture".into(),
            mode: "structured".into(),
            cwd: root.clone(),
            endpoint: root.join("input.sock"),
            record_root: records,
            executable: "/usr/bin/true".into(),
            argv: vec![],
            environment: BTreeMap::new(),
            unit: "generated-test-only".into(),
        };
        (root, spec)
    }
    #[test]
    fn mismatched_socket_reply_closes_client_and_fresh_connection_has_a_nonce() {
        let (root, spec) = spec();
        let listener = UnixListener::bind(&spec.endpoint).unwrap();
        let expected = spec.clone();
        let server = std::thread::spawn(move || {
            let mut lease_ids = Vec::new();
            for _ in 0..2 {
                let (stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut io = BufReader::new(stream);
                let lease = read_json(&mut io).unwrap();
                let (id, _) = frame(&lease).unwrap();
                lease_ids.push(id.to_owned());
                write_json(io.get_mut(), &json!({"request_id":id,"body":{
                    "outcome":"leased","native_id":expected.native_id,"generation":expected.generation,
                    "provider":expected.provider,"model":expected.model,"mode":expected.mode,
                    "spec_sha256":expected.fingerprint(),"input_cloexec":true
                }})).unwrap();
                let request = read_json(&mut io).unwrap();
                let (id, _) = frame(&request).unwrap();
                assert_ne!(id, lease_ids.last().unwrap());
                write_json(
                    io.get_mut(),
                    &json!({"request_id":"stale-reply-from-another-core",
                    "body":{"outcome":"alive","native_id":"native"}}),
                )
                .unwrap();
                assert_eq!(read_json(&mut io), Err("transport_closed"));
            }
            lease_ids
        });
        for _ in 0..2 {
            let mut client = Client::connect(spec.clone(), "same-core-generation").unwrap();
            assert_eq!(client.call(json!({"op":"health"})), Err("reply_binding"));
            assert_eq!(
                client.call(json!({"op":"prepare_pull"})),
                Err("transport_invalidated")
            );
        }
        let ids = server.join().unwrap();
        assert_ne!(ids[0], ids[1]);
        for id in ids {
            let nonce = id
                .strip_prefix("same-core-generation:")
                .unwrap()
                .strip_suffix(":lease")
                .unwrap();
            assert_eq!(nonce.len(), 32);
            assert!(nonce.bytes().all(|b| b.is_ascii_hexdigit()));
        }
        fs::remove_dir_all(root).unwrap();
    }
}
