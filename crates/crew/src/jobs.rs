use crate::{
    metadata_result,
    operations::{checkout_observation, conversation_binding, request, state, whoami},
};
use clap::Subcommand;
use serde_json::{Value, json};
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    os::unix::fs::OpenOptionsExt,
    time::{Duration, Instant},
};

#[derive(Subcommand)]
pub enum Command {
    /// Ask Core to start a detached job in the current worktree.
    Run {
        name: String,
        /// Submit as this caller instead of CREW_NAME.
        #[arg(long)]
        from: Option<String>,
        /// Conversation identity from the ChatGPT assignment.
        #[arg(long)]
        conversation: Option<String>,
        /// Wall budget in seconds, including lock waits. Omit for no finite limit.
        #[arg(long, value_name = "SECONDS", value_parser = clap::value_parser!(u64).range(1..=crew_core::jobs::MAX_TIMEOUT_SECONDS))]
        timeout: Option<u64>,
        /// Use Core’s pinned Codex runtime and the signed-in profile.
        #[arg(long, value_parser = ["codex"])]
        agent: Option<String>,
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
    /// Show the current job and its recorded exit, if available.
    Status {
        name: String,
        /// Look up the job as this caller instead of CREW_NAME.
        #[arg(long)]
        from: Option<String>,
    },
    /// Wait for Core to settle one detached job. An observation timeout leaves it running.
    Wait {
        name: String,
        /// Observe this submitter's job (defaults to CREW_NAME).
        #[arg(long)]
        from: Option<String>,
        /// Require the exact job ID returned at admission, including on a later retry.
        #[arg(long)]
        id: Option<String>,
        /// End the observation after this many seconds. Zero takes one sample.
        #[arg(long, value_name = "SECONDS")]
        timeout: Option<u64>,
        /// Include the last 4 KiB of the bound job's log in the result.
        #[arg(long)]
        tail: bool,
    },
    /// Print the current job's combined stdout and stderr.
    Log {
        name: String,
        /// Look up the job as this caller instead of CREW_NAME.
        #[arg(long)]
        from: Option<String>,
    },
    /// Ask Core to stop the job's entire service.
    Stop {
        name: String,
        /// Look up the job as this caller instead of CREW_NAME.
        #[arg(long)]
        from: Option<String>,
    },
}

fn read(job_name: &str, owner: &str) -> Result<Value, String> {
    let store = crew_store::Store::read(&state()?).map_err(|_| "store_read")?;
    crew_core::jobs::status(&store.connection, owner, job_name).map_err(|error| error.reason)
}

fn open_log(job: &Value) -> Result<File, String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(job["log_path"].as_str().ok_or("job_log_path")?)
        .map_err(|_| "job_log_unavailable")?;
    if !file
        .metadata()
        .map_err(|_| "job_log_unavailable")?
        .is_file()
    {
        return Err("job_log_unavailable".into());
    }
    Ok(file)
}

fn log_tail(job: &Value) -> Result<String, String> {
    const BYTES: u64 = 4096;
    let mut log = open_log(job)?;
    let length = log.metadata().map_err(|_| "job_log_unavailable")?.len();
    let start = length.saturating_sub(BYTES);
    log.seek(SeekFrom::Start(start))
        .map_err(|_| "job_log_read")?;
    let mut bytes = Vec::new();
    log.take(length - start)
        .read_to_end(&mut bytes)
        .map_err(|_| "job_log_read")?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn wait(
    owner: &str,
    name: &str,
    expected: Option<String>,
    timeout: Option<u64>,
    tail: bool,
) -> Result<Value, String> {
    let start = Instant::now();
    let budget = timeout.map(Duration::from_secs);
    let store = crew_store::Store::read(&state()?).map_err(|_| "store_read")?;
    let mut identity = expected;
    loop {
        // Each indexed read sees the latest commit. No transaction spans a wait.
        if let Some(budget) = budget {
            store
                .connection
                .busy_timeout(
                    budget
                        .saturating_sub(start.elapsed())
                        .min(Duration::from_secs(10)),
                )
                .map_err(|_| "store_read")?;
        }
        let mut job = crew_core::jobs::status(&store.connection, owner, name)
            .map_err(|error| error.reason)?;
        let id = job["id"].as_str().ok_or("job_record")?;
        if identity.get_or_insert_with(|| id.to_owned()) != id {
            return Ok(json!({"outcome":"refused","reason":"job_replaced","id":identity}));
        }
        let settled = job["finished_at"].is_string();
        let remaining = budget.map(|wall| wall.saturating_sub(start.elapsed()));
        if settled || remaining == Some(Duration::ZERO) {
            job["wait_outcome"] = if settled { "settled" } else { "deadline" }.into();
            if tail {
                match log_tail(&job) {
                    Ok(text) => job["log_tail"] = text.into(),
                    Err(reason) => job["log_tail_error"] = reason.into(),
                }
            }
            return Ok(job);
        }
        let interval = Duration::from_secs(1);
        std::thread::sleep(remaining.map_or(interval, |left| interval.min(left)));
    }
}

pub fn run(command: Command) -> i32 {
    let owner = whoami();
    let result = match command {
        Command::Run {
            name,
            from,
            conversation,
            timeout,
            agent,
            argv,
        } => (|| {
            let owner = from.unwrap_or(owner);
            let conversation = conversation_binding(&owner, conversation);
            let worktree = std::env::current_dir()
                .map_err(|_| "job_worktree")?
                .canonicalize()
                .map_err(|_| "job_worktree")?;
            let worktree = worktree.to_str().ok_or("job_worktree")?;
            let checkout = checkout_observation(&owner, None, "job_run").ok();
            let mut result = request(
                json!({"op":"job_run","owner":owner,"name":name,"argv":argv,"worktree":worktree,
                    "timeout_seconds":timeout,"agent":agent,"checkout":checkout,"conversation":conversation}),
                None,
            )?;
            if result["outcome"] == "job" {
                result["wait_argv"] = json!([
                    "crew",
                    "job",
                    "wait",
                    name,
                    "--from",
                    owner,
                    "--id",
                    result["id"]
                ]);
            }
            Ok(result)
        })(),
        Command::Status { name, from } => read(&name, &from.unwrap_or(owner)),
        Command::Wait {
            name,
            from,
            id,
            timeout,
            tail,
        } => wait(&from.unwrap_or(owner), &name, id, timeout, tail),
        Command::Log { name, from } => {
            let owner = from.unwrap_or(owner);
            let result = (|| {
                let job = read(&name, &owner)?;
                let mut log = open_log(&job)?;
                match io::copy(&mut log, &mut io::stdout().lock()) {
                    Ok(_) => Ok(()),
                    Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
                    Err(_) => Err("job_log_output".into()),
                }
            })();
            return match result {
                Ok(()) => 0,
                Err(reason) => metadata_result(Err(reason)),
            };
        }
        Command::Stop { name, from } => request(
            json!({"op":"job_stop","owner":from.unwrap_or(owner),"name":name}),
            None,
        ),
    };
    metadata_result(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        command: Command,
    }

    #[test]
    fn every_job_operation_accepts_the_same_caller_override() {
        for op in ["run", "status", "wait", "log", "stop"] {
            let mut argv = vec!["job", op, "same", "--from", "chatgpt:fixture"];
            if op == "run" {
                argv.extend(["--", "/usr/bin/true"]);
            }
            let parsed = Cli::try_parse_from(argv).unwrap();
            let (name, from) = match parsed.command {
                Command::Run { name, from, .. }
                | Command::Status { name, from }
                | Command::Wait { name, from, .. }
                | Command::Log { name, from }
                | Command::Stop { name, from } => (name, from),
            };
            assert_eq!(name, "same");
            assert_eq!(from.as_deref(), Some("chatgpt:fixture"));
        }
    }
}
