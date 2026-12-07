mod fuel;
mod host_lease;
mod jobs;
mod lock;
mod native_root;
mod operations;
use clap::{ArgGroup, Parser, Subcommand, ValueEnum};
use std::{net::SocketAddr, path::PathBuf};
#[derive(Parser)]
#[command(
    name = "crew",
    about = "lkjagents: durable orchestration for AI agent teams"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    #[command(flatten)]
    Operations(operations::Command),
    /// Run a command under a shared flock or inspect shared locks.
    Lock(lock::Args),
    /// Run or inspect a job that survives the calling seat.
    Job {
        #[command(subcommand)]
        command: jobs::Command,
    },
    #[command(hide = true)]
    JobExec {
        directory: String,
    },
    #[command(hide = true)]
    JobExit {
        directory: String,
    },
    Core {
        #[arg(long, required_unless_present = "release", conflicts_with = "release")]
        config: Option<PathBuf>,
        #[arg(long)]
        release: Option<PathBuf>,
    },
    Session {
        #[arg(long)]
        spec: PathBuf,
    },
    NativeRoot {
        #[command(subcommand)]
        command: native_root::Command,
    },
    Status,
    Hold {
        state: String,
    },
    Interrupt {
        native_id: String,
    },
    Send {
        recipient: String,
        #[arg(required=true, num_args=1..)]
        text: Vec<String>,
        #[arg(long)]
        from: Option<String>,
        /// Conversation identity from the ChatGPT prompt.
        #[arg(long)]
        conversation: Option<String>,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        task: Option<String>,
        #[arg(long, value_enum, default_value = "question")]
        kind: MailKind,
    },
    Feed,
    Inbox {
        recipient: Option<String>,
        #[arg(long)]
        all: bool,
        /// Explicitly retry unconfirmed local inbox output (may repeat a prior flush).
        #[arg(long, conflicts_with_all = ["all", "wait"])]
        fenced: bool,
        #[arg(long, num_args=0..=1, default_missing_value="600", default_value_t=0)]
        wait: u64,
    },
    Ledger {
        #[command(subcommand)]
        command: LedgerCommand,
    },
    Ui {
        #[arg(long)]
        config: Option<PathBuf>,
        #[command(subcommand)]
        command: Option<WebCommand>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum MailKind {
    Owner,
    Done,
    Blocked,
    Question,
    Fyi,
    Meta,
}

impl From<MailKind> for crew_store::mail::Kind {
    fn from(kind: MailKind) -> Self {
        match kind {
            MailKind::Owner => Self::Owner,
            MailKind::Done => Self::Done,
            MailKind::Blocked => Self::Blocked,
            MailKind::Question => Self::Question,
            MailKind::Fyi => Self::Fyi,
            MailKind::Meta => Self::Meta,
        }
    }
}
#[derive(Subcommand)]
enum WebCommand {
    /// Open a shared owner UI tab.
    #[command(group(ArgGroup::new("target").required(true).args(["file", "stream", "tab"])))]
    Open {
        /// reports/<relative path> or tmp/<relative path>
        #[arg(long)]
        file: Option<String>,
        #[arg(long)]
        stream: Option<String>,
        #[arg(long)]
        tab: Option<UiTarget>,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        no_focus: bool,
    },
    /// Select a shared owner UI tab.
    Focus { id: String },
    /// Close a shared owner UI tab.
    Close { id: String },
    /// List shared owner UI tabs as JSON.
    Tabs,
    /// Serve a generated, disposable read-only observer fixture.
    ObserveFixture {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        config: PathBuf,
    },
    /// Generated, disposable owner-Post simulator. Never opens the production write route.
    PostFixture {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        config: PathBuf,
    },
    Probe {
        #[arg(long)]
        listen: SocketAddr,
        #[arg(long = "allowed-host")]
        hosts: Vec<String>,
        #[arg(long = "allowed-origin")]
        origins: Vec<String>,
        #[arg(long)]
        learn_hosts: bool,
    },
    ProbePeer {
        #[arg(long)]
        listen: SocketAddr,
        #[arg(long)]
        target: String,
    },
    Check {
        #[arg(long)]
        config: PathBuf,
    },
}
#[derive(Clone, ValueEnum)]
enum UiTarget {
    Post,
    Timeline,
    Files,
}
#[derive(Subcommand)]
enum LedgerCommand {
    Triage {
        #[arg(long)]
        manifest: PathBuf,
        #[arg(long, requires = "expect_sha256")]
        apply: bool,
        #[arg(long, requires = "apply")]
        expect_sha256: Option<String>,
    },
    Archived,
    ReverseExport {
        #[arg(long)]
        legacy_state: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    ReverseApply {
        #[arg(long)]
        bundle: PathBuf,
        #[arg(long)]
        target_state: PathBuf,
    },
    Freeze {
        #[arg(long)]
        id: String,
    },
    FreezeStatus,
    Thaw {
        #[arg(long)]
        id: String,
    },
    Import {
        path: PathBuf,
        #[arg(long)]
        source_state: PathBuf,
        #[arg(long)]
        previous: Option<PathBuf>,
        #[arg(long)]
        seal: bool,
    },
    Diff {
        old: PathBuf,
        new: PathBuf,
    },
    Export {
        #[arg(long)]
        out: Option<PathBuf>,
    },
    Status,
}
#[allow(clippy::result_large_err)]
fn read_ledger(path: &std::path::Path) -> Result<Vec<u8>, crew_store::ledger::Report> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let mut bytes = Vec::new();
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .and_then(|f| f.take(32 * 1024 * 1024 + 1).read_to_end(&mut bytes))
        .map_err(|_| crew_store::file_error())?;
    if bytes.len() > 32 * 1024 * 1024 {
        return Err(crew_store::file_error());
    }
    Ok(bytes)
}
#[allow(clippy::result_large_err)]
fn ledger_cli(command: LedgerCommand) -> i32 {
    let command = match command {
        LedgerCommand::ReverseExport { legacy_state, out } => {
            return metadata_result((|| {
                let state = std::env::var_os("CREW_STATE")
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
                    .ok_or_else(|| "explicit_state_required".to_owned())?;
                crew_store::reverse::export(&state, &legacy_state, &out).map_err(|e| e.reason)
            })());
        }
        LedgerCommand::ReverseApply {
            bundle,
            target_state,
        } => {
            return metadata_result(
                crew_store::reverse::apply(&bundle, &target_state).map_err(|e| e.reason),
            );
        }
        LedgerCommand::Triage {
            manifest,
            expect_sha256,
            ..
        } => {
            return metadata_result((|| {
                let state = operations::state()?;
                let bytes = read_ledger(&manifest).map_err(|_| "archive_manifest_read")?;
                let manifest =
                    crew_store::ledger::ArchiveManifest::parse(&bytes).map_err(|e| e.reason)?;
                match expect_sha256 {
                    None => {
                        crew_store::ledger::plan_archive(&state, &manifest).map_err(|e| e.reason)
                    }
                    Some(expected) => {
                        match crew_store::ledger::try_archive_offline(&state, &manifest, &expected)
                            .map_err(|e| e.reason)?
                        {
                            Some(receipt) => Ok(receipt),
                            None => {
                                let mut result = operations::request(
                                    serde_json::json!({"op":"ledger_archive","manifest":manifest,"expect_sha256":expected}),
                                    None,
                                )?;
                                if result["outcome"] == "admitted" {
                                    result["outcome"] = serde_json::json!("refused");
                                    result["reason"] = serde_json::json!("archive_pending");
                                } else if result["outcome"] == "archived" {
                                    result
                                        .as_object_mut()
                                        .expect("archive receipt")
                                        .remove("request_id");
                                }
                                Ok(result)
                            }
                        }
                    }
                }
            })());
        }
        LedgerCommand::Archived => {
            return metadata_result((|| {
                crew_store::ledger::archived(&operations::state()?).map_err(|e| e.reason)
            })());
        }
        LedgerCommand::Freeze { id } => return freeze_cli(Some((&id, false))),
        LedgerCommand::Thaw { id } => return freeze_cli(Some((&id, true))),
        LedgerCommand::FreezeStatus => return freeze_cli(None),
        other => other,
    };
    use crew_store::ledger::Report;
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let action = || -> Result<Option<Report>, Report> {
        if let LedgerCommand::Diff { old, new } = &command {
            return Ok(Some(crew_store::diff(
                &read_ledger(old)?,
                &read_ledger(new)?,
            )));
        }
        let state = std::env::var_os("CREW_STATE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| Report::refused("explicit_state_required"))?;
        match command {
            LedgerCommand::Import {
                path,
                source_state,
                previous,
                seal,
            } => {
                let bytes = read_ledger(&path)?;
                let previous = previous.as_ref().map(|p| read_ledger(p)).transpose()?;
                Ok(Some(crew_store::import(
                    &state,
                    &bytes,
                    &source_state,
                    previous.as_deref(),
                    seal,
                )))
            }
            LedgerCommand::Export { out } => {
                let bytes = crew_store::Store::read(&state)?.export()?;
                if let Some(path) = out {
                    // Never overwrite a report or follow a symlink.
                    std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(0o600)
                        .custom_flags(libc::O_NOFOLLOW)
                        .open(path)
                        .and_then(|mut f| f.write_all(&bytes))
                        .map_err(|_| Report::refused("export_write"))?;
                } else {
                    std::io::stdout()
                        .lock()
                        .write_all(&bytes)
                        .map_err(|_| Report::refused("export_write"))?;
                }
                Ok(None)
            }
            LedgerCommand::Triage { .. } | LedgerCommand::Archived => unreachable!(),
            LedgerCommand::Status => {
                println!("{}", crew_store::Store::read(&state)?.status()?);
                Ok(None)
            }
            LedgerCommand::ReverseExport { .. }
            | LedgerCommand::ReverseApply { .. }
            | LedgerCommand::Diff { .. }
            | LedgerCommand::Freeze { .. }
            | LedgerCommand::Thaw { .. }
            | LedgerCommand::FreezeStatus => unreachable!(),
        }
    };
    let report = match action() {
        Ok(None) => return 0,
        Ok(Some(r)) | Err(r) => r,
    };
    println!(
        "{}",
        serde_json::to_string(&report).expect("report serialization")
    );
    report.exit_code()
}
fn freeze_cli(change: Option<(&str, bool)>) -> i32 {
    metadata_result((|| -> Result<serde_json::Value, String> {
        let state = std::env::var_os("CREW_STATE")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| "explicit_state_required".to_owned())?;
        let Some((id, thaw)) = change else {
            return crew_store::freeze::inspect(&state).map_err(|e| e.reason);
        };
        let request = serde_json::json!({"op":if thaw {"thaw"} else {"freeze"},"id":id});
        match crew_core::daemon::request(&state, &request) {
            Ok(value) => Ok(value),
            Err(error) if error.reason == "core_unavailable" => {
                crew_store::freeze::offline(&state, id, thaw).map_err(|e| e.reason)
            }
            Err(error) => Err(error.reason),
        }
    })())
}
fn inbox_cli(recipient: &str, wait: u64, all: bool, fenced: bool) -> i32 {
    let action = || -> Result<(), crew_store::mail::Error> {
        let state = operations::state().map_err(|reason| crew_store::mail::Error { reason })?;
        let mut inbox = crew_store::inbox::Inbox::open(&state, recipient)?;
        if fenced {
            inbox.print_fenced(&mut std::io::stdout().lock())?;
            return Ok(());
        }
        if all {
            inbox.history(&mut std::io::stdout().lock())?;
        }
        inbox.print(
            &mut std::io::stdout().lock(),
            std::time::Duration::from_secs(wait.min(3600)),
        )?;
        Ok(())
    };
    match action() {
        Ok(()) => 0,
        Err(error) => {
            eprintln!(
                "{}",
                serde_json::json!({"outcome":"refused","reason":error.reason})
            );
            2
        }
    }
}

fn explicit_state() -> Result<PathBuf, String> {
    operations::state()
}

fn metadata_result(action: Result<serde_json::Value, String>) -> i32 {
    match action {
        Ok(value) => {
            println!("{value}");
            if value["outcome"] == "refused" { 2 } else { 0 }
        }
        Err(reason) => {
            eprintln!(
                "{}",
                serde_json::json!({"outcome":"refused","reason":reason})
            );
            2
        }
    }
}
fn control(body: serde_json::Value) -> i32 {
    metadata_result(
        explicit_state().and_then(|state| {
            crew_core::daemon::request(&state, &body).map_err(|error| error.reason)
        }),
    )
}
fn send(
    recipient: &str,
    text: &str,
    from: &str,
    id: Option<String>,
    task: Option<String>,
    kind: MailKind,
    conversation: Option<&str>,
) -> i32 {
    use std::io::Read;
    let action = || -> Result<serde_json::Value, String> {
        let state = explicit_state()?;
        let id = if let Some(id) = id {
            id
        } else {
            let mut nonce = [0_u8; 16];
            std::fs::File::open("/dev/urandom")
                .and_then(|mut file| file.read_exact(&mut nonce))
                .map_err(|_| "admission_nonce".to_owned())?;
            format!(
                "mail-{}",
                nonce
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>()
            )
        };
        if recipient.starts_with("chatgpt:") {
            use sha2::{Digest, Sha256};
            let request_id = format!("stream-mail:{:x}", Sha256::digest(id.as_bytes()));
            let mut result = operations::request(
                serde_json::json!({
                    "op":"stream_mail_send","mail_id":id,"to":recipient,"from":from,"text":text,
                    "task_id":task,"kind":crew_store::mail::Kind::from(kind),"sender_conversation":conversation
                }),
                Some(request_id),
            )?;
            if result["outcome"] == "admitted" {
                // Durable request only: the Core has not yet verified a provider route.
                result["outcome"] = serde_json::json!("queued");
                result["reason"] = serde_json::json!("awaiting_core");
                result["mail_id"] = serde_json::json!(id);
            }
            return Ok(result);
        }
        crew_store::mail::admit_options(
            &state,
            &id,
            recipient,
            from,
            text,
            task.as_deref(),
            crew_store::clock::Clock::System.now_ms(),
            kind.into(),
            conversation,
        )
        .map_err(|error| error.reason)
    };
    metadata_result(action())
}
fn feed() -> i32 {
    use std::io::{IsTerminal, Write};
    let action =
        || -> Result<(), String> {
            let state = explicit_state()?;
            let store = crew_store::Store::read(&state).map_err(|_| "store_read".to_owned())?;
            let follow = std::io::stdout().is_terminal();
            let mut cursor: i64 = store
                .connection
                .query_row(
                    "SELECT max(0,coalesce(max(seq),0)-200) FROM events",
                    [],
                    |row| row.get(0),
                )
                .map_err(|_| "store_read".to_owned())?;
            loop {
                let mut statement = store.connection.prepare(
                "SELECT seq,at,kind,metadata FROM events WHERE seq>? ORDER BY seq LIMIT 200")
                .map_err(|_| "store_read".to_owned())?;
                let rows = statement
                    .query_map([cursor], |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                        ))
                    })
                    .map_err(|_| "store_read".to_owned())?;
                for row in rows {
                    let (sequence, at, kind, metadata) =
                        row.map_err(|_| "store_read".to_owned())?;
                    cursor = sequence;
                    let value = serde_json::json!({"seq":sequence,"at":at,"kind":kind,
                    "metadata":serde_json::from_str::<serde_json::Value>(&metadata)
                        .map_err(|_| "stored_metadata".to_owned())?});
                    writeln!(std::io::stdout(), "{value}").map_err(|_| "output".to_owned())?;
                }
                drop(statement);
                std::io::stdout().flush().map_err(|_| "output".to_owned())?;
                if !follow {
                    return Ok(());
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        };
    match action() {
        Ok(()) => 0,
        Err(reason) => metadata_result(Err(reason)),
    }
}

fn main() {
    match Cli::parse().command {
        Command::Lock(args) => std::process::exit(lock::run(args)),
        Command::Job { command } => std::process::exit(jobs::run(command)),
        Command::JobExec { directory } => {
            std::process::exit(
                match crew_core::jobs::execute(&directory, || {
                    host_lease::shared_for_exec().map_err(|error| (error.code, error.reason))
                }) {
                    Ok(code) => code,
                    Err(error) => {
                        eprintln!("crew job: {}", error.reason);
                        126
                    }
                },
            );
        }
        Command::JobExit { directory } => {
            std::process::exit(match crew_core::jobs::record_exit(&directory) {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("crew job exit: {}", error.reason);
                    1
                }
            });
        }
        command => run_cli(command),
    }
}

#[tokio::main]
async fn run_cli(command: Command) {
    let result = match command {
        Command::Operations(command) => std::process::exit(operations::run(command)),
        Command::Lock(_) => unreachable!("locks run without an async runtime"),
        Command::Job { .. } | Command::JobExec { .. } | Command::JobExit { .. } => {
            unreachable!("jobs run without an async runtime")
        }
        Command::Core { config, release } => {
            let result = explicit_state().and_then(|state| {
                let result = if let Some(path) = release {
                    crew_core::release::serve(&state, &path)
                } else {
                    crew_core::daemon::serve(&state, config.as_deref().expect("clap config"))
                };
                result.map_err(|error| error.reason)
            });
            std::process::exit(match result {
                Ok(()) => 0,
                Err(reason) => metadata_result(Err(reason)),
            });
        }
        Command::Session { spec } => {
            let action = || -> Result<serde_json::Value, String> {
                let bytes = std::fs::read(spec).map_err(|_| "launch_read".to_owned())?;
                if bytes.len() > 1024 * 1024 {
                    return Err("launch_size".into());
                }
                let spec: crew_session::LaunchSpec =
                    serde_json::from_slice(&bytes).map_err(|_| "launch_spec".to_owned())?;
                if spec.provider == "e1-fake" {
                    return Err("fixture_launcher".into());
                }
                crew_session::holder(spec).map_err(str::to_owned)?;
                Ok(serde_json::json!({"outcome":"session_ended"}))
            };
            let result = action();
            let exit = match result.as_ref().err().map(String::as_str) {
                Some("launch_spec" | "launch_spec_changed") => {
                    Some(crew_session::LAUNCH_CONFIG_EXIT)
                }
                Some(crew_session::CODEX_AUTH_EXPIRED) => Some(crew_session::CODEX_AUTH_EXIT),
                _ => None,
            };
            let status = metadata_result(result);
            std::process::exit(exit.unwrap_or(status));
        }
        Command::NativeRoot { command } => std::process::exit(native_root::run(command)),
        Command::Status => std::process::exit(control(serde_json::json!({"op":"status"}))),
        Command::Hold { state } => {
            if !["on", "off"].contains(&state.as_str()) {
                std::process::exit(metadata_result(Err("hold".into())));
            }
            std::process::exit(control(serde_json::json!({"op":"hold","on":state=="on"})));
        }
        Command::Interrupt { native_id } => std::process::exit(control(
            serde_json::json!({"op":"interrupt","native_id":native_id}),
        )),
        Command::Send {
            recipient,
            text,
            from,
            conversation,
            id,
            task,
            kind,
        } => {
            let text = match operations::input(text) {
                Ok(text) => text,
                Err(reason) => std::process::exit(metadata_result(Err(reason))),
            };
            let from = from.unwrap_or_else(operations::whoami);
            let conversation = operations::conversation_binding(&from, conversation);
            std::process::exit(send(
                &recipient,
                &text,
                &from,
                id,
                task,
                kind,
                conversation.as_deref(),
            ))
        }
        Command::Feed => std::process::exit(feed()),
        Command::Inbox {
            recipient,
            wait,
            all,
            fenced,
        } => std::process::exit(inbox_cli(
            &recipient.unwrap_or_else(operations::whoami),
            wait,
            all,
            fenced,
        )),
        Command::Ledger { command } => std::process::exit(ledger_cli(command)),
        Command::Ui {
            command: Some(WebCommand::ObserveFixture { root, config }),
            ..
        } => run_observe_fixture(root, config).await,
        Command::Ui {
            command: Some(WebCommand::PostFixture { root, config }),
            ..
        } => run_post_fixture(root, config).await,
        Command::Ui {
            command:
                Some(WebCommand::Probe {
                    listen,
                    hosts,
                    origins,
                    learn_hosts,
                }),
            ..
        } => {
            crew_web::probe::serve(
                listen,
                crew_web::guard::Policy {
                    hosts,
                    origins,
                    learn_hosts,
                    audit: true,
                },
            )
            .await
        }
        Command::Ui {
            command: Some(WebCommand::ProbePeer { listen, target }),
            ..
        } => crew_web::probe::serve_peer(listen, target).await,
        Command::Ui {
            command: Some(WebCommand::Check { config }),
            ..
        } => run(config, true).await,
        Command::Ui {
            config,
            command:
                Some(
                    command @ (WebCommand::Open { .. }
                    | WebCommand::Focus { .. }
                    | WebCommand::Close { .. }
                    | WebCommand::Tabs),
                ),
            ..
        } => ui_tabs(config, command).await,
        Command::Ui {
            config: Some(config),
            command: None,
        } => run(config, false).await,
        Command::Ui {
            config: None,
            command: None,
            ..
        } => Err((2, "--config is required".into())),
    };
    if let Err((code, error)) = result {
        eprintln!("{}", error.replace('\n', " "));
        std::process::exit(code);
    }
}
async fn ui_tabs(config: Option<PathBuf>, command: WebCommand) -> Result<(), (i32, String)> {
    use crew_web::ui_tabs::Action;

    let root = if let Some(path) = config {
        let config = crew_web::dto::Config::load(&path).map_err(|error| (2, error))?;
        config
            .tabs_dir()
            .map(PathBuf::from)
            .ok_or_else(|| (2, "Files and Tabs are disabled in this config".into()))?
    } else {
        operations::state().map_err(|error| (2, error))?
    };
    let action = match command {
        WebCommand::Open {
            file,
            stream,
            tab,
            title,
            no_focus,
        } => {
            let target = match (file, stream, tab) {
                (Some(file), None, None) => format!("file:{file}"),
                (None, Some(stream), None) => format!("stream:{stream}"),
                (None, None, Some(tab)) => tab.to_possible_value().unwrap().get_name().to_owned(),
                _ => return Err((2, "exactly one tab target is required".into())),
            };
            Some(Action::Open {
                target,
                title,
                focus: !no_focus,
                actor: Some(operations::whoami()),
            })
        }
        WebCommand::Focus { id } => Some(Action::Focus { id, actor: None }),
        WebCommand::Close { id } => Some(Action::Close { id, actor: None }),
        WebCommand::Tabs => None,
        _ => unreachable!(),
    };
    let result = crew_web::ui_tabs::request_local(&root, action)
        .await
        .map_err(|error| (1, error))?;
    println!("{result}");
    Ok(())
}
async fn run(path: PathBuf, check: bool) -> Result<(), (i32, String)> {
    use crew_web::dto::Source;
    let config = crew_web::dto::Config::load(&path).map_err(|e| (2, e))?;
    let observer = crew_observe::StoreObserver::open_with_lock_waits(
        config.clone(),
        !check,
        lock::roster_waits,
    )
    .map_err(|e| (1, e.message))?;
    if check {
        println!("{}", observer.health());
        return Ok(());
    }
    crew_web::server::serve(&config, observer).await
}

async fn run_observe_fixture(root: PathBuf, path: PathBuf) -> Result<(), (i32, String)> {
    let config = crew_web::post_fixture::validate_observer(&root, &path).map_err(|e| (2, e))?;
    let observer = crew_observe::FixtureObserver::open(config.clone(), root).await;
    crew_web::server::serve(&config, observer).await
}

async fn run_post_fixture(root: PathBuf, path: PathBuf) -> Result<(), (i32, String)> {
    let (root, config) = crew_web::post_fixture::validate(&root, &path).map_err(|e| (2, e))?;
    let observer = crew_observe::FixtureObserver::open(config.clone(), root.clone()).await;
    crew_web::post_fixture::serve(&config, &root, observer).await
}
