use crate::{
    metadata_result,
    operations::{checkout_observation, request, state, whoami},
};
use clap::Subcommand;
use serde_json::{Value, json};
use std::{fs::OpenOptions, io, os::unix::fs::OpenOptionsExt};

#[derive(Subcommand)]
pub enum Command {
    /// Ask Core to start a detached job in the current worktree.
    Run {
        name: String,
        /// Submit as this caller instead of CREW_NAME.
        #[arg(long)]
        from: Option<String>,
        /// Wall budget in seconds, including lock waits. Omit for no finite limit.
        #[arg(long, value_name = "SECONDS", value_parser = clap::value_parser!(u64).range(1..=crew_core::jobs::MAX_TIMEOUT_SECONDS))]
        timeout: Option<u64>,
        /// Let this job use the host Codex installation and signed-in profile.
        #[arg(long, value_parser = ["codex"])]
        agent: Option<String>,
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
    /// Show the current job and its recorded exit, if available.
    Status { name: String },
    /// Print the current job's combined stdout and stderr.
    Log { name: String },
    /// Ask Core to stop the job's entire service.
    Stop { name: String },
}

fn read(job_name: &str, owner: &str) -> Result<Value, String> {
    let store = crew_store::Store::read(&state()?).map_err(|_| "store_read")?;
    crew_core::jobs::status(&store.connection, owner, job_name).map_err(|error| error.reason)
}

pub fn run(command: Command) -> i32 {
    let owner = whoami();
    let result = match command {
        Command::Run {
            name,
            from,
            timeout,
            agent,
            argv,
        } => (|| {
            let owner = from.unwrap_or(owner);
            let worktree = std::env::current_dir()
                .map_err(|_| "job_worktree")?
                .canonicalize()
                .map_err(|_| "job_worktree")?;
            let worktree = worktree.to_str().ok_or("job_worktree")?;
            let checkout = checkout_observation(&owner, None, "job_run").ok();
            request(
                json!({"op":"job_run","owner":owner,"name":name,"argv":argv,"worktree":worktree,"timeout_seconds":timeout,"agent":agent,"checkout":checkout}),
                None,
            )
        })(),
        Command::Status { name } => read(&name, &owner),
        Command::Log { name } => {
            let result = (|| {
                let job = read(&name, &owner)?;
                let mut log = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(job["log_path"].as_str().ok_or("job_log_path")?)
                    .map_err(|_| "job_log_unavailable")?;
                if !log.metadata().map_err(|_| "job_log_unavailable")?.is_file() {
                    return Err("job_log_unavailable".into());
                }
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
        Command::Stop { name } => request(json!({"op":"job_stop","owner":owner,"name":name}), None),
    };
    metadata_result(result)
}
