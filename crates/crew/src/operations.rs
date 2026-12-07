//! Native command surface. Adapters own provider artifacts, never crew state.
use crate::host_lease::{self, LeaseCommand};
use clap::{Args, Subcommand};
use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    fs,
    io::{Read, Write},
    os::unix::{
        fs::{DirBuilderExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::PathBuf,
    process::Command as Process,
    thread,
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, String>;

#[derive(Args)]
pub struct AdapterArgs {
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    args: Vec<OsString>,
}
#[derive(Args)]
pub struct SpawnArgs {
    name: String,
    #[arg(long)]
    kind: Option<String>,
    #[arg(long)]
    tier: Option<String>,
    #[arg(long)]
    model: Option<String>,
    #[arg(long)]
    effort: Option<String>,
    /// Keep the previous Codex context and tool-output limits for this new seat.
    #[arg(long)]
    full_context: bool,
    #[arg(long, default_value = ".")]
    cwd: PathBuf,
    #[arg(long)]
    parent: Option<String>,
    #[arg(long)]
    project: Option<String>,
    #[arg(long, required_unless_present = "brief", conflicts_with = "brief")]
    task: Option<String>,
    #[arg(long)]
    brief: Option<PathBuf>,
    /// Directory name under the crew state's reports directory.
    #[arg(long)]
    report_dir: Option<String>,
}
#[derive(Subcommand)]
pub enum QueueCommand {
    Add {
        #[arg(required=true, num_args=1..)]
        text: Vec<String>,
    },
    Next,
    Done {
        id: u64,
        #[arg(num_args=0..)]
        summary: Vec<String>,
    },
    List,
}
#[derive(Subcommand)]
pub enum StorageCommand {
    Status,
    Build(AdapterArgs),
    Gpu(AdapterArgs),
    Media(AdapterArgs),
    Lease {
        #[command(subcommand)]
        command: LeaseCommand,
    },
}
#[derive(Subcommand)]
pub enum Command {
    /// Register the actual Git checkout for the current worker lifetime.
    Checkout {
        path: Option<PathBuf>,
        #[arg(long)]
        from: Option<String>,
    },
    /// Report completion to the parent.
    Done {
        #[arg(long)]
        from: Option<String>,
        /// Conversation identity from the ChatGPT prompt.
        #[arg(long)]
        conversation: Option<String>,
        #[arg(long)]
        id: Option<String>,
        /// Finish even with unread mail from the parent.
        #[arg(long)]
        force: bool,
        #[arg(num_args=0..)]
        summary: Vec<String>,
    },
    Handoff {
        successor: String,
        #[arg(long)]
        task: String,
        #[arg(long)]
        next_task: String,
        #[arg(long)]
        commit: String,
        #[arg(long)]
        id: String,
    },
    Close {
        name: String,
    },
    Spawn(SpawnArgs),
    At {
        #[arg(required_unless_present = "remove")]
        delay: Option<String>,
        #[arg(required_unless_present = "remove")]
        recipient: Option<String>,
        #[arg(required_unless_present = "remove", num_args = 1..)]
        text: Vec<String>,
        #[arg(long)]
        from: Option<String>,
        /// Cancel the timer with this full timer ID.
        #[arg(long, value_name = "TIMER_ID", conflicts_with_all = ["delay", "recipient", "text", "from", "notify_lead"])]
        remove: Option<String>,
        /// Wake lead when its self-addressed timer fires.
        #[arg(long)]
        notify_lead: bool,
    },
    Every {
        #[arg(required_unless_present_any = ["remove", "pause", "resume"])]
        name: Option<String>,
        #[arg(required_unless_present_any = ["remove", "pause", "resume"])]
        interval: Option<String>,
        #[arg(required_unless_present_any = ["remove", "pause", "resume", "job"])]
        recipient: Option<String>,
        #[arg(num_args=0..)]
        text: Vec<String>,
        #[arg(long, conflicts_with_all = ["name", "interval", "recipient", "text", "from", "notify_lead", "job", "pause", "resume"])]
        remove: Option<String>,
        /// Pause a repeating timer by name.
        #[arg(long, conflicts_with_all = ["name", "interval", "recipient", "text", "from", "notify_lead", "job", "resume"])]
        pause: Option<String>,
        /// Resume a paused repeating timer by name.
        #[arg(long, conflicts_with_all = ["name", "interval", "recipient", "text", "from", "notify_lead", "job"])]
        resume: Option<String>,
        #[arg(long)]
        from: Option<String>,
        /// Wake lead when its self-addressed timer fires.
        #[arg(long)]
        notify_lead: bool,
        /// Launch a detached job in place of sending timer mail.
        #[arg(long, requires_all = ["cwd", "argv"], conflicts_with_all = ["recipient", "text", "notify_lead"])]
        job: bool,
        /// Conversation identity for a recurring ChatGPT job.
        #[arg(long, requires = "job")]
        conversation: Option<String>,
        /// Working directory for the detached job.
        #[arg(long, requires = "job")]
        cwd: Option<PathBuf>,
        #[arg(last = true, num_args = 1.., requires = "job")]
        argv: Vec<String>,
    },
    Queue {
        stream: String,
        #[arg(long)]
        from: Option<String>,
        /// Conversation identity from the ChatGPT prompt.
        #[arg(long)]
        conversation: Option<String>,
        #[command(subcommand)]
        command: QueueCommand,
    },
    Fuel {
        /// Show local fuel and Git progress for each open worker.
        #[arg(long, conflicts_with = "since")]
        workers: bool,
        #[arg(long, default_value = "24h")]
        since: String,
        #[arg(long)]
        json: bool,
    },
    Board {
        #[arg(long)]
        all: bool,
    },
    Limits {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        refresh: bool,
    },
    Meta {
        #[arg(long)]
        from: Option<String>,
        /// Conversation identity from the ChatGPT prompt.
        #[arg(long)]
        conversation: Option<String>,
        #[arg(long, hide = true)]
        key: Option<String>,
        #[arg(num_args=0..)]
        text: Vec<String>,
    },
    Whoami,
    /// Show every agent's model policy and live model, or switch one agent.
    ///
    /// `crew model NAME PROVIDER:MODEL` prefers that model and keeps failover.
    /// `--pin` runs only that model and waits out its cooldowns. `--auto` returns
    /// to the default chain. Seats switch at their next turn; native workers at
    /// their next generation.
    Model {
        name: Option<String>,
        model: Option<String>,
        #[arg(long, conflicts_with = "auto")]
        pin: bool,
        #[arg(long, conflicts_with = "model")]
        auto: bool,
        /// Ordered failover models after the preferred one (comma separated).
        #[arg(long, value_delimiter = ',', conflicts_with = "pin")]
        chain: Vec<String>,
        /// Codex reasoning effort (low, medium, high, xhigh); refused for other providers.
        #[arg(long)]
        effort: Option<String>,
        #[arg(long)]
        reason: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Send one concierge message to the owner's chat timeline (`-` reads stdin).
    /// Reuse the same `--key` only to retry the same text exactly once.
    Reply {
        #[arg(long)]
        key: Option<String>,
        #[arg(required = true, num_args = 1..)]
        text: Vec<String>,
    },
    Storage {
        #[command(subcommand)]
        command: StorageCommand,
    },
    #[command(name = "_callback", hide = true)]
    Callback {
        operation: String,
    },
    /// Check provider, wake and inbox routes using disposable probes.
    #[command(disable_help_flag = true)]
    Doctor(AdapterArgs),
    #[command(disable_help_flag = true)]
    Chatgpt(AdapterArgs),
    #[command(disable_help_flag = true)]
    Gemini(AdapterArgs),
    #[command(disable_help_flag = true)]
    Mistral(AdapterArgs),
    #[command(disable_help_flag = true)]
    Browser(AdapterArgs),
    #[command(disable_help_flag = true)]
    Web(AdapterArgs),
    #[command(disable_help_flag = true)]
    X(AdapterArgs),
    #[command(disable_help_flag = true)]
    Youtube(AdapterArgs),
    #[command(disable_help_flag = true)]
    Verify(AdapterArgs),
    #[command(disable_help_flag = true)]
    Council(AdapterArgs),
    #[command(disable_help_flag = true)]
    Review(AdapterArgs),
    #[command(disable_help_flag = true)]
    Route(AdapterArgs),
}

pub fn state() -> Result<PathBuf> {
    let path = std::env::var_os("CREW_STATE")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|s| PathBuf::from(s).join(".local/state/crew")))
        .ok_or("state_required")?;
    if !path.is_absolute() {
        return Err("state_absolute".into());
    }
    Ok(path)
}
pub fn whoami() -> String {
    if let Ok(name) = std::env::var("CREW_NAME")
        && !name.is_empty()
    {
        return name;
    }
    "unknown".into()
}
pub(crate) fn conversation_binding(from: &str, supplied: Option<String>) -> Option<String> {
    if from.starts_with("chatgpt:") {
        supplied.or_else(|| std::env::var("CREW_CHATGPT_CONVERSATION").ok())
    } else {
        None
    }
}
pub fn input(words: Vec<String>) -> Result<String> {
    let value = if words == ["-"] {
        let mut value = String::new();
        std::io::stdin()
            .take(8 * 1024 * 1024 + 1)
            .read_to_string(&mut value)
            .map_err(|_| "stdin")?;
        if value.len() > 8 * 1024 * 1024 {
            return Err("input_size".into());
        }
        value
    } else {
        words.join(" ")
    };
    Ok(value)
}
fn nonce() -> Result<String> {
    let mut bytes = [0u8; 16];
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|_| "nonce")?;
    Ok(bytes.iter().map(|n| format!("{n:02x}")).collect())
}
pub(crate) fn request(body: Value, id: Option<String>) -> Result<Value> {
    let state = state()?;
    let id = id.unwrap_or(format!("command:{}", nonce()?));
    let admitted = crew_store::commands::admit(&state, &id, &body).map_err(|e| e.reason)?;
    if admitted["outcome"] != "admitted" {
        return Ok(admitted);
    }
    // The admission is already durable if Core is down. A live Core finishes its
    // transaction and projections before answering this tick.
    let _ = crew_core::daemon::request(&state, &json!({"op":"tick"}));
    crew_store::commands::read(&state, &id).map_err(|e| e.reason)
}

fn close(name: String) -> Result<Value> {
    let mut result = request(json!({"op":"close","name":name}), None)?;
    if result["outcome"] != "stopping" {
        return Ok(result);
    }
    let request_id = result["request_id"]
        .as_str()
        .ok_or("close_request")?
        .to_owned();
    let state = state()?;
    let deadline = Instant::now() + Duration::from_secs(250);
    while Instant::now() < deadline {
        thread::sleep(Duration::from_millis(250));
        result = crew_store::commands::read(&state, &request_id).map_err(|error| error.reason)?;
        if result["outcome"] != "stopping" {
            return Ok(result);
        }
    }
    result["outcome"] = json!("still_running");
    Ok(result)
}
pub(crate) fn checkout_observation(
    owner: &str,
    path: Option<PathBuf>,
    source: &str,
) -> Result<Value> {
    let path = path.map_or_else(
        || std::env::current_dir().map_err(|_| "checkout_path".to_owned()),
        Ok,
    )?;
    let store = crew_store::Store::read(&state()?).map_err(|_| "store_read")?;
    crew_core::checkouts::capture(&store.connection, owner, &path, source)
        .map_err(|error| error.reason)
}
fn snapshot(key: &str, default: Value) -> Result<Value> {
    let state = state()?;
    if !state.join("crew.db").exists() {
        return Ok(default);
    }
    let store = crew_store::Store::read(&state).map_err(|_| "store_read")?;
    let row: Option<String> = store
        .connection
        .query_row("SELECT value FROM meta WHERE key=?", [key], |r| r.get(0))
        .optional()
        .map_err(|_| "store_read")?;
    row.map(|s| serde_json::from_str(&s).map_err(|_| "stored_metadata".into()))
        .unwrap_or(Ok(default))
}
fn models() -> Result<Value> {
    let state = state()?;
    if !state.join("crew.db").exists() {
        return Ok(json!({}));
    }
    let store = crew_store::Store::read(&state).map_err(|_| "store_read")?;
    let registry = snapshot("snapshot:agents.json", json!({}))?;
    crew_store::model_policy::live(&state, &store.connection, &registry)
        .map(Value::Object)
        .map_err(|_| "store_read".into())
}
fn model_lines(models: &Value) -> String {
    let mut out = Vec::new();
    for (name, row) in models.as_object().into_iter().flatten() {
        let live = &row["live"];
        let policy = &row["policy"];
        let running = match (live["backend"].as_str(), live["model"].as_str()) {
            (Some(b), Some(m)) => {
                let effort = live["effort"]
                    .as_str()
                    .map(|e| format!(" · {e}"))
                    .unwrap_or_default();
                format!("{b}:{m}{effort}")
            }
            _ if live["waiting_until"].is_number() => "cooling down".into(),
            _ => "—".into(),
        };
        let mut notes = Vec::new();
        if live["failover"] == true {
            notes.push(format!(
                "failover from {}",
                live["primary"].as_str().unwrap_or("primary")
            ));
        }
        let mode = policy["mode"].as_str().unwrap_or("auto");
        let wanted = match policy["model"].as_str() {
            Some(m) => format!("{mode} {m}"),
            None => mode.into(),
        };
        if live["switch_pending"] == true {
            notes.push(format!(
                "switch pending at {}",
                live["applies"]
                    .as_str()
                    .unwrap_or("next turn")
                    .replace('_', " ")
            ));
        }
        if let Some(error) = live["policy_error"].as_str() {
            notes.push(format!("policy refused by holder: {error}"));
        }
        let notes = if notes.is_empty() {
            String::new()
        } else {
            format!("  ({})", notes.join("; "))
        };
        out.push(format!("{name:<24} {running:<42} policy {wanted}{notes}"));
    }
    out.join("\n")
}
fn task_rows(predicate: &str) -> Result<Vec<Value>> {
    let state = state()?;
    if !state.join("crew.db").exists() {
        return Ok(Vec::new());
    }
    let store = crew_store::Store::read(&state).map_err(|_| "store_read")?;
    let mut q = store
        .connection
        .prepare(&format!(
            "SELECT row FROM task_policy WHERE {predicate} ORDER BY rowid"
        ))
        .map_err(|_| "store_read")?;
    q.query_map([], |r| r.get::<_, String>(0))
        .map_err(|_| "store_read")?
        .map(|r| {
            r.map_err(|_| "store_read".into())
                .and_then(|s| serde_json::from_str(&s).map_err(|_| "stored_metadata".into()))
        })
        .collect()
}
fn streams() -> Result<Value> {
    let state = state()?;
    if !state.join("crew.db").exists() {
        return Ok(json!({}));
    }
    let store = crew_store::Store::read(&state).map_err(|_| "store_read")?;
    let mut q = store
        .connection
        .prepare("SELECT name,row FROM streams ORDER BY name")
        .map_err(|_| "store_read")?;
    let mut result = json!({});
    for row in q
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(|_| "store_read")?
    {
        let (name, text) = row.map_err(|_| "store_read")?;
        result[&name] = serde_json::from_str(&text).map_err(|_| "stored_metadata")?;
    }
    Ok(result)
}
fn claude_api_spend() -> Result<Value> {
    use chrono::{Datelike, TimeZone, Utc};

    let now = Utc::now();
    let start = Utc
        .with_ymd_and_hms(now.year(), now.month(), 1, 0, 0, 0)
        .single()
        .ok_or("clock")?;
    let state = state()?;
    let (cost, measured, turns): (f64, i64, i64) = if state.join("crew.db").exists() {
        let store = crew_store::Store::read(&state).map_err(|_| "store_read")?;
        store
            .connection
            .query_row(
                "SELECT coalesce(sum(cost),0.0),count(cost),count(*) FROM (
                SELECT json_extract(usage,'$.estimated_cost_usd') AS cost FROM fuel_invocations
                WHERE provider='claude-api' AND observed=1 AND at_ms BETWEEN ? AND ?
             )",
                [start.timestamp_millis(), now.timestamp_millis()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .map_err(|_| "store_read")?
    } else {
        (0.0, 0, 0)
    };
    Ok(
        json!({"month_utc":start.format("%Y-%m").to_string(),"estimated_spend_usd":cost,
        "reference_credit_usd":100,"measured_turns":measured,"observed_turns":turns}),
    )
}

fn limits() -> Result<Value> {
    let limits = snapshot("snapshot:claude-limits.json", json!({}))?;
    let now = crew_store::clock::Clock::System.now_ms() as f64 / 1000.;
    let usage = snapshot("snapshot:claude-usage.json", Value::Null)?;
    let policy = crew_core::claude_policy::evaluate_observation(
        &usage,
        &limits,
        &snapshot("claude-usage-refresh", Value::Null)?,
        (now * 1000.) as i64,
    );
    let all = ["weekly", "5-hour", "session"]
        .iter()
        .any(|k| limits[k]["until"].as_f64().unwrap_or(0.) > now);
    Ok(
        json!({"limits":limits,"claude":policy,"usage":usage,"claude_api":claude_api_spend()?,
        "buckets":crew_core::claude_policy::bucket_view(&usage,(now*1000.) as i64),
        "concierge_model":crew_core::claude_policy::OPUS,"claude_limited":all,
        "last_refresh":snapshot("claude-usage-refresh",Value::Null)?,
        "capacity":snapshot("snapshot:capacity.json",json!({}))?}),
    )
}
fn refresh_claude_usage(admit: bool) -> Result<Value> {
    let state = state()?;
    let store = crew_store::Store::read(&state).map_err(|_| "claude_usage_core_required")?;
    crew_store::freeze::require_open(&store.connection).map_err(|e| e.reason)?;
    if admit {
        let held: bool = store
            .connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM meta WHERE key='hold' AND value='1')",
                [],
                |r| r.get(0),
            )
            .map_err(|_| "store_read")?;
        if held || snapshot("snapshot:capacity.json", json!({}))?["paused"] == true {
            return Err("claude_admission_held".into());
        }
    }
    drop(store);
    crew_core::daemon::request(&state, &json!({"op":"status"}))
        .map_err(|_| "claude_usage_core_required")?;
    let root = adapter_root()?;
    let sample = Process::new("/usr/bin/python3")
        .arg("-I")
        .arg(root.join("bin/crew_claude_usage.py"))
        .env("CREW_STATE", &state)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| serde_json::from_slice::<Value>(&output.stdout).ok());
    let body = match sample {
        Some(sample) => json!({"op":"claude_usage","sample":sample,"admit":admit}),
        None => json!({"op":"claude_usage","error":"refresh_failed","admit":admit}),
    };
    let result = request(body, None)?;
    if result["reason"] == "claude_admission_held" {
        return Err("claude_admission_held".into());
    }
    if result["outcome"] != "claude_usage" {
        return Err("claude_usage_core_required".into());
    }
    Ok(result)
}
fn delay(value: &str) -> Result<i64> {
    let (digits, mul) = match value.as_bytes().last() {
        Some(b's') => (&value[..value.len() - 1], 1i64),
        Some(b'm') => (&value[..value.len() - 1], 60),
        Some(b'h') => (&value[..value.len() - 1], 3600),
        _ => (value, 1),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err("delay".into());
    }
    digits
        .parse::<i64>()
        .ok()
        .and_then(|n| n.checked_mul(mul))
        .ok_or("delay".into())
}
fn due(seconds: i64) -> Result<String> {
    let now = chrono::Utc::now();
    let delta = chrono::TimeDelta::try_seconds(seconds).ok_or("delay")?;
    now.checked_add_signed(delta)
        .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .ok_or("delay".into())
}
fn timer(
    name: Option<String>,
    seconds: i64,
    to: String,
    from: Option<String>,
    text: Vec<String>,
    notify_lead: bool,
) -> Result<Value> {
    let text = input(text)?;
    if text.trim().is_empty() {
        return Err("timer_text".into());
    }
    let repeat = name.is_some();
    let id = if let Some(name) = name {
        repeat_timer_id(&name)?
    } else {
        format!("timer:{}", nonce()?)
    };
    request(
        json!({"op":"timer","id":id,"to":to,"from":from.unwrap_or_else(whoami),"text":text,
        "due_at":due(seconds)?,"interval_seconds":if repeat{json!(seconds)}else{Value::Null},
        "notify_lead":notify_lead}),
        None,
    )
}

fn repeat_timer_id(name: &str) -> Result<String> {
    if name.is_empty()
        || name.len() > 64
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err("timer_name".into());
    }
    Ok(format!("timer:repeat:{name}"))
}
pub fn adapter_root() -> Result<PathBuf> {
    let root = if let Some(path) = std::env::var_os("CREW_ADAPTER_ROOT") {
        PathBuf::from(path)
    } else {
        let exe = std::env::current_exe().map_err(|_| "executable")?;
        let installed = exe.parent().ok_or("executable")?.join("libexec/crew");
        if installed.is_dir() {
            installed
        } else {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
        }
    };
    root.canonicalize().map_err(|_| "adapters_missing".into())
}
fn adapter(command: &str, args: AdapterArgs) -> Result<Value> {
    let root = adapter_root()?;
    let lease = if command == "verify" {
        // The Python gate must pass the inherited descriptor through its
        // subprocess boundary. Refuse mismatched release assets, even for plans.
        let module =
            fs::read(root.join("bin/crew_verify.py")).map_err(|_| "verify_adapter_missing")?;
        if module != include_bytes!("../../../bin/crew_verify.py") {
            return Err("verify_adapter_pin_mismatch".into());
        }
        if args
            .args
            .iter()
            .any(|arg| matches!(arg.to_str(), Some("--plan" | "--help" | "-h")))
        {
            None
        } else {
            Some(host_lease::shared_or_exit()?)
        }
    } else {
        None
    };
    let mut process = Process::new("/usr/bin/python3");
    process
        .arg("-I")
        .arg(root.join("bin/crew-adapters"))
        .arg(command)
        .args(args.args)
        .env(
            "CREW_EXECUTABLE",
            std::env::current_exe().map_err(|_| "executable")?,
        )
        .env("CREW_ADAPTER_ROOT", &root)
        .env_remove("CREW_VERIFY_HOST_LEASE_FD")
        .env_remove("CREW_VERIFY_HOST_LEASE_ID");
    if let Some(lease) = &lease {
        let (dev, ino) = lease.identity();
        process
            .env("CREW_VERIFY_HOST_LEASE_FD", lease.fd().to_string())
            .env("CREW_VERIFY_HOST_LEASE_ID", format!("{dev}:{ino}"));
    }
    let error = process.exec();
    Err(format!("adapter_exec:{error}"))
}
fn spawn(args: SpawnArgs) -> Result<Value> {
    let tier = args
        .tier
        .as_deref()
        .unwrap_or(if args.kind.as_deref() == Some("claude") {
            "mythos"
        } else {
            "sol"
        });
    let (mut kind, mut model, mut effort) = match tier {
        "sol" => ("codex", "gpt-6.2-sol", Some("high")),
        "astra" => ("codex", "gpt-6.2-astra", Some("high")),
        "mythos" => ("claude", "claude-mythos-5-2", None),
        "opus" => ("claude", "claude-opus-5-5", None),
        "sonnet" => ("claude", "claude-sonnet-5-5", None),
        _ => return Err("tier".into()),
    };
    if let Some(selected) = args.kind.as_deref()
        && selected != kind
    {
        (kind, model, effort) = match selected {
            "codex" => ("codex", "gpt-6.2-sol", Some("high")),
            "claude" => ("claude", "claude-mythos-5-2", None),
            _ => return Err("kind".into()),
        };
    }
    model = args.model.as_deref().unwrap_or(model);
    if crew_session::native_mode(kind, model).is_none() {
        return Err("model_floor".into());
    }
    effort = args.effort.as_deref().or(effort);
    if kind == "codex" && !["high", "xhigh"].contains(&effort.unwrap_or("")) {
        return Err("effort_floor".into());
    }
    if args.full_context && kind != "codex" {
        return Err("full_context_requires_codex".into());
    }
    let name = &args.name;
    if name.is_empty()
        || name.len() > 32
        || !name.as_bytes()[0].is_ascii_lowercase()
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_".contains(&b))
        || ["lead", "concierge"].contains(&name.as_str())
    {
        return Err("agent_name".into());
    }
    let state = state()?;
    let inferred_report = args.brief.as_ref().and_then(|brief| {
        let path = brief.canonicalize().ok()?;
        let root = state.join("reports").canonicalize().ok()?;
        let relative = path.strip_prefix(root).ok()?;
        if relative.components().count() < 2 {
            return None;
        }
        relative
            .components()
            .next()?
            .as_os_str()
            .to_str()
            .map(str::to_owned)
    });
    let report_dir = args.report_dir.or(inferred_report);
    if report_dir
        .as_deref()
        .is_some_and(|dir| !crew_core::worker_fuel::report_name(dir))
    {
        return Err("report_dir".into());
    }
    let task = if let Some(path) = args.brief {
        fs::read_to_string(path).map_err(|_| "brief_read")?
    } else {
        args.task.ok_or("task")?
    };
    if task.trim().is_empty() || task.len() > 768 * 1024 {
        return Err("task_size".into());
    }
    let cwd = args.cwd.canonicalize().map_err(|_| "cwd")?;
    if !cwd.is_dir() {
        return Err("cwd".into());
    }
    let parent = args.parent.unwrap_or_else(|| {
        let caller = whoami();
        if caller == "unknown" {
            "lead".into()
        } else {
            caller
        }
    });
    let claude_api = kind == "claude" && {
        let store = crew_store::Store::read(&state).map_err(|_| "store_read")?;
        let policy =
            crew_store::model_policy::read(&store.connection, name).map_err(|_| "store_read")?;
        policy["model"]
            .as_str()
            .is_some_and(|m| m.starts_with("claude-api:"))
    };
    let usage = if kind == "claude" && !claude_api {
        Some(refresh_claude_usage(true)?)
    } else {
        None
    };
    let root = adapter_root()?;
    let id = format!("spawn:{}", nonce()?);
    if let Some(observed) = &usage {
        let result = request(
            json!({"op":"claude_spawn_preflight","name":name,"parent":parent,
            "spawn_request":id,"claude_sample_sha256":observed["sample_sha256"]}),
            Some(format!("preflight:{id}")),
        )?;
        if result["outcome"] != "claude_spawn_ready" {
            return Ok(result);
        }
    }
    let preparation = json!({"cwd":cwd,"project":args.project,"state":state});
    let output = Process::new("/usr/bin/python3")
        .arg("-I")
        .arg(root.join("bin/crew_launch.py"))
        .arg(preparation.to_string())
        .env("CREW_STATE", &state)
        .output()
        .map_err(|_| "brief_prepare")?;
    std::io::stderr()
        .write_all(&output.stderr)
        .map_err(|_| "brief_stderr")?;
    if !output.status.success() {
        return Err("brief_prepare".into());
    }
    let prepared: Value = serde_json::from_slice(&output.stdout).map_err(|_| "brief_prepare")?;
    let directory = state.join("briefs");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)
        .map_err(|_| "brief_write")?;
    let path = directory.join(format!("{}-{name}.md", id.replace(':', "-")));
    let mut brief = format!(
        "# Brief for `{name}`\n\nYou are `{name}` ({kind}), spawned by `{parent}`. Working directory: `{}`.\nRead `{}/charters/common.md` first: it is how this crew works.\n\n",
        cwd.display(),
        root.display()
    );
    brief.push_str("Before starting and whenever you notice it, think one level up: is this the right task, is there a simpler or bigger move, or is the crew repeating a mistake? Record a project lesson with its owner; send lead a digest. Use crew meta for cross-project proposals, then carry on.\n\n");
    if let Some(pack) = prepared["pack"].as_str() {
        brief.push_str(&format!(
            "Read the local context pack at `{pack}` for source excerpts.\n\n"
        ));
    }
    if let Some(guide) = prepared["guide"].as_str() {
        brief.push_str(&format!(
            "Read `{guide}`: the crew's lessons for this project.\n\n"
        ));
    }
    brief.push_str(&format!("## Task\n\n{}\n", task.trim()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .map_err(|_| "brief_write")?;
    file.write_all(brief.as_bytes())
        .and_then(|_| file.sync_all())
        .map_err(|_| "brief_write")?;
    let mut result = request(
        json!({"op":"spawn","name":name,"kind":kind,"model":model,"effort":effort,
        "cwd":cwd,"parent":parent,"brief":path,"task":task,"project":args.project,"adapter_root":root,
        "report_dir":report_dir,
        "codex_bounded_context":kind == "codex" && !args.full_context,
        "claude_api":claude_api,"claude_sample_sha256":usage.as_ref().map(|value| &value["sample_sha256"])}),
        Some(id),
    )?;
    if result["brief"].is_null() {
        result["brief"] = json!(path);
    }
    Ok(result)
}
fn storage(command: StorageCommand) -> Result<Value> {
    use crew_core::storage::{
        HEAVY_LAUNCH_FLOOR, WARNING_FLOOR, available_bytes, heavy_launch_held,
    };

    if let StorageCommand::Lease { command } = command {
        return host_lease::run(command);
    }
    let pool = match std::env::var_os("CREW_STORAGE_POOL") {
        Some(path) => PathBuf::from(path),
        None => std::env::current_dir().map_err(|_| "storage_pool")?,
    };
    let available = available_bytes(&pool).map_err(|error| error.reason)?;
    let held = heavy_launch_held(available);
    if matches!(command, StorageCommand::Status) {
        return Ok(
            json!({"available_bytes":available,"alert":available<WARNING_FLOOR,
            "held":held,"hold_below":HEAVY_LAUNCH_FLOOR}),
        );
    }
    if held {
        eprintln!(
            "crew: new heavy work held below {} GiB free",
            HEAVY_LAUNCH_FLOOR / crew_core::storage::GIB
        );
        std::process::exit(75);
    }
    let args = match command {
        StorageCommand::Build(a) | StorageCommand::Gpu(a) | StorageCommand::Media(a) => a.args,
        _ => unreachable!(),
    };
    let Some((exe, rest)) = args.split_first() else {
        return Err("storage_command".into());
    };
    let _lease = host_lease::shared_or_exit()?;
    Err(format!(
        "storage_exec:{}",
        Process::new(exe).args(rest).exec()
    ))
}
fn provider_counts() -> Result<Value> {
    let output = Process::new("/usr/bin/python3")
        .arg("-I")
        .arg(adapter_root()?.join("bin/crew_observe.py"))
        .arg("counts")
        .env("CREW_STATE", state()?)
        .output()
        .map_err(|_| "provider_counts")?;
    if !output.status.success() {
        return Err("provider_counts".into());
    }
    serde_json::from_slice(&output.stdout).map_err(|_| "provider_counts".into())
}
fn callback(operation: &str) -> Result<Value> {
    match operation {
        "claude-admit" => return refresh_claude_usage(true),
        "streams" => return streams(),
        "runtimes" => {
            let store = crew_store::Store::read(&state()?).map_err(|_| "store_read")?;
            let mut query = store
                .connection
                .prepare("SELECT spec FROM sessions WHERE state='running'")
                .map_err(|_| "store_read")?;
            let rows = query
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|_| "store_read")?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|_| "store_read")?;
            return Ok(Value::Array(rows.iter().map(|s| {
                let spec:Value=serde_json::from_str(s).unwrap_or(Value::Null);
                json!({"recipient":spec["recipient"],"native_id":spec["native_id"],"provider":spec["provider"],
                    "record_root":spec["record_root"],"model":spec["model"]})
            }).collect()));
        }
        "agents" => return snapshot("snapshot:agents.json", json!({})),
        "capacity" => return snapshot("snapshot:capacity.json", json!({})),
        _ => {}
    }
    let mut body: Value =
        serde_json::from_str(&input(vec!["-".into()])?).map_err(|_| "callback_json")?;
    if !body.is_object() {
        return Err("callback_object".into());
    }
    if operation == "stream-probe" {
        let name = body["name"].as_str().ok_or("command_field")?;
        let store = crew_store::Store::read(&state()?).map_err(|_| "store_read")?;
        return crew_core::chatgpt_probe(
            &store.connection,
            name,
            chrono::Utc::now().timestamp_millis(),
        )
        .map_err(|e| e.reason);
    }
    // The browser knows its reservation identity before admission, so it can
    // cancel even when the begin callback's acknowledgement is lost.
    let id = if operation == "stream-begin" {
        match body.as_object_mut().unwrap().remove("request_id") {
            Some(Value::String(id)) => Some(id),
            Some(_) => return Err("command_identity".into()),
            None => None,
        }
    } else {
        None
    };
    body["op"] = json!(operation.replace('-', "_"));
    request(body, id)
}
fn value(command: Command) -> Result<Value> {
    match command {
        Command::Checkout { path, from } => {
            let from = from.unwrap_or_else(whoami);
            let checkout = checkout_observation(&from, path, "explicit")?;
            request(
                json!({"op":"checkout","from":from,"checkout":checkout}),
                None,
            )
        }
        Command::Done {
            from,
            conversation,
            id,
            force,
            summary,
        } => {
            let from = from.unwrap_or_else(whoami);
            let summary = input(summary)?;
            let summary = if summary.is_empty() {
                "done".to_owned()
            } else {
                summary
            };
            let mut body = json!({"op":"done","from":from,"summary":summary,
                "parent":std::env::var("CREW_PARENT").unwrap_or_else(|_|"lead".into())});
            if let Some(conversation) = conversation_binding(&from, conversation) {
                body["sender_conversation"] = json!(conversation);
            }
            if force {
                body["force"] = json!(true);
            }
            let previous = if let Some(id) = &id
                && state()?.join("crew.db").exists()
            {
                let store = crew_store::Store::read(&state()?).map_err(|_| "store_read")?;
                store
                    .connection
                    .query_row("SELECT body FROM commands WHERE id=?", [id], |row| {
                        row.get::<_, String>(0)
                    })
                    .optional()
                    .map_err(|_| "store_read")?
                    .map(|body| serde_json::from_str::<Value>(&body).map_err(|_| "stored_metadata"))
                    .transpose()?
            } else {
                None
            };
            if let Some(previous) = previous {
                // A retry retains its original observation; changing sender, text or
                // parent still reaches the normal command-id conflict check.
                if let Some(checkout) = previous.get("checkout") {
                    body["checkout"] = checkout.clone();
                }
            } else {
                body["checkout"] = json!(checkout_observation(&from, None, "done").ok());
            }
            request(body, id)
        }
        Command::Handoff {
            successor,
            task,
            next_task,
            commit,
            id,
        } => {
            if id.is_empty() {
                return Err("handoff_id".into());
            }
            request(
                json!({"op":"handoff","from":whoami(),"to":successor,"task":task,
                           "next_task":next_task,"commit":commit}),
                Some(format!("handoff:{id}")),
            )
        }
        Command::Close { name } => close(name),
        Command::Spawn(args) => spawn(args),
        Command::At {
            delay: amount,
            recipient,
            text,
            from,
            remove,
            notify_lead,
        } => {
            if let Some(id) = remove {
                return request(json!({"op":"timer_remove","id":id}), None);
            }
            timer(
                None,
                delay(&amount.ok_or("delay")?)?,
                recipient.ok_or("recipient")?,
                from,
                text,
                notify_lead,
            )
        }
        Command::Every {
            name,
            interval,
            recipient,
            text,
            remove,
            pause,
            resume,
            from,
            notify_lead,
            job,
            conversation,
            cwd,
            argv,
        } => {
            for (op, name) in [
                ("timer_remove", remove),
                ("timer_pause", pause),
                ("timer_resume", resume),
            ] {
                if let Some(name) = name {
                    return request(json!({"op":op,"id":format!("timer:repeat:{name}")}), None);
                }
            }
            let seconds = delay(&interval.ok_or("interval")?)?;
            if seconds < 60 {
                return Err("timer_interval".into());
            }
            if job {
                let id = repeat_timer_id(&name.ok_or("timer_name")?)?;
                let cwd = cwd
                    .ok_or("job_worktree")?
                    .canonicalize()
                    .map_err(|_| "job_worktree")?;
                let worktree = cwd.to_str().ok_or("job_worktree")?;
                let from = from.unwrap_or_else(whoami);
                let conversation = conversation_binding(&from, conversation);
                return request(
                    json!({"op":"timer","id":id,"from":from,"conversation":conversation,
                        "due_at":due(seconds)?,"interval_seconds":seconds,
                        "job":{"worktree":worktree,"argv":argv}}),
                    None,
                );
            }
            timer(
                name,
                seconds,
                recipient.ok_or("recipient")?,
                from,
                text,
                notify_lead,
            )
        }
        Command::Queue {
            stream,
            from,
            conversation,
            command,
        } => {
            let stream = stream
                .strip_prefix("chatgpt:")
                .unwrap_or(&stream)
                .to_owned();
            let caller = from.unwrap_or_else(whoami);
            let conversation = conversation_binding(&caller, conversation);
            match command {
                QueueCommand::Add { text } => request(
                    json!({"op":"queue_add","stream":stream,"text":input(text)?.trim()}),
                    None,
                ),
                QueueCommand::Next => request(
                    json!({"op":"queue_next","stream":stream,"caller":caller,"sender_conversation":conversation}),
                    None,
                ),
                QueueCommand::Done { id, summary } => request(
                    json!({"op":"queue_done","stream":stream,"ticket":id,
                    "summary":input(summary)?,"caller":caller,"sender_conversation":conversation}),
                    None,
                ),
                QueueCommand::List => Ok(json!({"outcome":"queue","stream":stream,
                    "tickets":task_rows("NOT archived")?.into_iter().filter(|r|r["legacy_stream"]==stream).collect::<Vec<_>>()})),
            }
        }
        Command::Fuel {
            workers: true,
            json,
            ..
        } => {
            let state = state()?;
            let mut result = match crew_core::daemon::request(&state, &json!({"op":"worker_fuel"}))
            {
                Ok(report) if report["outcome"] == "worker_fuel" => report,
                _ => crew_core::worker_fuel::report(
                    &state,
                    crew_store::clock::Clock::System.now_ms(),
                )
                .map_err(|error| error.reason)?,
            };
            if !json {
                result["outcome"] = "worker_fuel_text".into();
            }
            Ok(result)
        }
        Command::Fuel {
            workers: false,
            since,
            ..
        } => crate::fuel::report(&state()?, &since),
        Command::Board { all } => {
            let state = state()?;
            let store = state
                .join("crew.db")
                .exists()
                .then(|| crew_store::Store::read(&state).map_err(|_| "store_read"))
                .transpose()?;
            let history = match &store {
                Some(store) if all => crew_core::checkouts::history(&store.connection)
                    .map_err(|error| error.reason)?,
                _ => json!([]),
            };
            let agents = snapshot("snapshot:agents.json", json!({}))?;
            let parent_chains = match &store {
                Some(store) => json!(
                    crew_core::parent_chains(&store.connection, &agents)
                        .map_err(|error| error.reason)?
                ),
                None => json!({}),
            };
            let models = models()?;
            let agents = agents
                .as_object()
                .ok_or("agents_snapshot")?
                .iter()
                .filter(|(_, v)| all || v["status"] != "closed")
                .map(|(k, v)| {
                    let mut v = v.clone();
                    // A seat's registry row is not where its model lives; its holder reports it.
                    let live = &models[k]["live"];
                    if live["source"] == "seat" {
                        v["kind"] = live["backend"].clone();
                        v["model"] = live["model"].clone();
                        v["effort"] = live["effort"].clone();
                    } else if v["kind"] != "codex" {
                        v.as_object_mut().unwrap().remove("effort");
                    }
                    (k.clone(), v)
                })
                .collect::<serde_json::Map<_, _>>();
            Ok(
                json!({"agents":agents,"parent_chains":parent_chains,"agent_history":history,"models":models,"streams":streams()?,"tasks":task_rows(if all { "1" } else { "NOT historical" })?,
                "limits":limits()?,"capacity":snapshot("snapshot:capacity.json",json!({}))?,
                "provider_counts":provider_counts()?,"codex_pace":snapshot("codex_pace",Value::Null)?,
                "storage":snapshot("snapshot:storage-alert.json",Value::Null)?}),
            )
        }
        Command::Limits { json: _, refresh } => {
            if refresh {
                refresh_claude_usage(false)?;
            }
            limits()
        }
        Command::Meta {
            from,
            conversation,
            key,
            text,
        } => {
            let text = input(text)?;
            if text.trim().is_empty() {
                let path = state()?.join("meta.md");
                let contents = if path.exists() {
                    fs::read_to_string(path).map_err(|_| "meta_read")?
                } else {
                    String::new()
                };
                return Ok(
                    json!({"outcome":"meta","text":contents.lines().rev().take(40).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n")}),
                );
            }
            let from = from.unwrap_or_else(whoami);
            let mut body = json!({"op":"meta","from":from,"key":key,"text":text});
            if let Some(conversation) = conversation_binding(&from, conversation) {
                body["sender_conversation"] = json!(conversation);
            }
            request(body, None)
        }
        Command::Whoami => Ok(json!({"outcome":"whoami","name":whoami()})),
        Command::Model {
            name,
            model,
            pin,
            auto,
            chain,
            effort,
            reason,
            json: raw,
        } => {
            if model.is_none() && !auto {
                if pin || !chain.is_empty() || effort.is_some() {
                    return Err("model_required".into());
                }
                let mut view = models()?;
                if let Some(name) = name {
                    view = json!({name.clone(): view.get(&name).cloned().ok_or("model_agent_unknown")?});
                }
                return Ok(json!({"outcome":if raw {"models_json"} else {"models"},"models":view}));
            }
            let name = name.ok_or("model_name")?;
            let mode = if auto {
                "auto"
            } else if pin {
                "pin"
            } else {
                "prefer"
            };
            request(
                json!({"op":"model","name":name,"mode":mode,"model":model,
                    "chain":if chain.is_empty() { Value::Null } else { json!(chain) },
                    "effort":effort,"reason":reason,"from":whoami()}),
                None,
            )
        }
        Command::Reply { key, text } => {
            if whoami() != "concierge" {
                return Err("concierge_reply_concierge_required".into());
            }
            let key = match key {
                Some(key) => key,
                None => nonce()?,
            };
            let (id, intent) = crew_store::owner_posts::reply_intent(&key, &input(text)?)
                .map_err(|error| error.reason)?;
            request(intent, Some(id))
        }
        Command::Storage { command } => storage(command),
        Command::Callback { operation } => callback(&operation),
        Command::Doctor(a) => adapter("doctor", a),
        Command::Chatgpt(a) => adapter("chatgpt", a),
        Command::Gemini(a) => adapter("gemini", a),
        Command::Mistral(a) => adapter("mistral", a),
        Command::Browser(a) => adapter("browser", a),
        Command::Web(a) => adapter("web", a),
        Command::X(a) => adapter("x", a),
        Command::Youtube(a) => adapter("youtube", a),
        Command::Verify(a) => adapter("verify", a),
        Command::Council(a) => adapter("council", a),
        Command::Review(a) => adapter("review", a),
        Command::Route(a) => adapter("route", a),
    }
}
pub fn run(command: Command) -> i32 {
    let is_callback = matches!(command, Command::Callback { .. });
    match value(command) {
        Ok(value) => {
            if is_callback {
                println!("{value}");
            } else {
                match value["outcome"].as_str() {
                    Some("worker_fuel_text") => {
                        for worker in value["workers"].as_array().into_iter().flatten() {
                            println!("{}", crate::fuel::worker_line(worker));
                        }
                    }
                    Some("models") => println!("{}", model_lines(&value["models"])),
                    Some("models_json") => println!("{}", value["models"]),
                    Some("whoami") => println!("{}", value["name"].as_str().unwrap_or("unknown")),
                    Some("meta") => println!("{}", value["text"].as_str().unwrap_or("")),
                    Some("ticket") => println!(
                        "ticket #{}\n{}",
                        value["ticket"],
                        value["text"].as_str().unwrap_or("")
                    ),
                    Some("queue_empty") => println!("STOP: no open tickets"),
                    Some("queue_added") => println!("ticket #{} added", value["ticket"]),
                    Some("queue_done") => println!("ticket #{} done", value["ticket"]),
                    Some("concierge_reply_recorded") => println!("reply #{} sent", value["id"]),
                    _ => println!("{value}"),
                }
            }
            if matches!(value["outcome"].as_str(), Some("refused" | "still_running")) {
                2
            } else {
                0
            }
        }
        Err(reason) => {
            eprintln!("{}", json!({"outcome":"refused","reason":reason}));
            2
        }
    }
}
