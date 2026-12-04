use super::{Worker, checkout, workers};
use crate::{
    Core, Error, Result, checkouts,
    commands::{meta, post, put_meta},
    hash, stamp,
    units::Unit,
};
use crew_store::mail::Kind;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs,
    path::{Component, Path},
    process::Stdio,
    time::UNIX_EPOCH,
};

const CACHE_READ_LIMIT: u64 = 25_000_000;
const SAMPLE_MS: i64 = 5_000;
const INTERRUPT_GRACE_MS: i64 = 30_000;
const WIP_SUBJECT: &str = "WIP (fuel breaker)";

#[derive(Deserialize, Serialize)]
struct Trip {
    native: String,
    at_ms: i64,
    interrupted: bool,
    closing: bool,
}

fn key(lifetime: &str) -> String {
    format!("fuel-breaker:{}", hash(lifetime))
}

fn progress_key(lifetime: &str) -> String {
    format!("fuel-progress:{}", hash(lifetime))
}

pub(crate) fn forget_progress(db: &Connection, row: &Value) -> Result<()> {
    if row["kind"] == "claude"
        && let Some(lifetime) = row["spawn_request"].as_str()
    {
        db.execute("DELETE FROM meta WHERE key=?", [progress_key(lifetime)])?;
    }
    Ok(())
}

fn trip(db: &Connection, lifetime: &str) -> Result<Option<Trip>> {
    let value = meta(db, &key(lifetime), Value::Null)?;
    serde_json::from_value(value).map_err(|_| Error::from("fuel_trip"))
}

pub(crate) fn pending(db: &Connection, lifetime: &str) -> Result<bool> {
    Ok(trip(db, lifetime)?.is_some())
}

impl Core {
    pub(crate) fn check_worker_fuel(&mut self, ms: i64) -> Result<()> {
        self.scan_worker_fuel(ms, Unit::stop)
    }

    fn scan_worker_fuel(&mut self, ms: i64, stop: impl Fn(&Unit) -> Result<()>) -> Result<()> {
        if ms < self.worker_fuel.next_sample_ms {
            return Ok(());
        }
        self.worker_fuel.next_sample_ms = ms.saturating_add(SAMPLE_MS);
        let workers = workers(self.receipt.database(), &self.state, false)?;
        let active_natives: BTreeSet<_> = workers
            .iter()
            .filter_map(|worker| worker.native.as_ref())
            .collect();
        self.worker_fuel
            .traces
            .retain(|native, _| active_natives.contains(native));
        for worker in workers.iter().filter(|worker| worker.provider == "claude") {
            if let Err(error) = self.check_claude_fuel(worker, ms, &stop) {
                if error.reason == "storage" {
                    return Err(error);
                }
                self.alarm("fuel_breaker_waiting", &worker.lifetime, &error.reason)?;
            }
        }
        Ok(())
    }

    fn check_claude_fuel(
        &mut self,
        worker: &Worker,
        ms: i64,
        stop: impl FnMut(&Unit) -> Result<()>,
    ) -> Result<()> {
        let mut trip = match trip(self.receipt.database(), &worker.lifetime)? {
            Some(trip) => trip,
            None => {
                let Some(native) = &worker.native else {
                    return Ok(());
                };
                let Some(spawned) = worker.spawned.filter(|_| worker.root.is_some()) else {
                    return Ok(());
                };
                let progress =
                    checkpoint(self.receipt.database(), &self.state, worker, spawned, ms)?;
                let since = if progress > spawned {
                    progress.saturating_add(1)
                } else {
                    spawned
                };
                self.worker_fuel.sample_trace(worker, ms);
                if self.worker_fuel.traces[native].observed_cache_read_since(since, ms)
                    <= CACHE_READ_LIMIT
                {
                    return Ok(());
                }
                let trip = Trip {
                    native: native.clone(),
                    at_ms: ms,
                    interrupted: false,
                    closing: false,
                };
                put_meta(
                    self.receipt.database(),
                    &key(&worker.lifetime),
                    &json!(trip),
                )?;
                trip
            }
        };

        if !trip.closing {
            let health = match self.session_call(&trip.native, json!({"op":"health"})) {
                Err(error) if error.reason == "storage" => return Err(error),
                result => result.unwrap_or(Value::Null),
            };
            let bound = health["native_id"] == trip.native && health["outcome"] == "alive";
            let busy = bound && health["busy"] == true;
            let idle = bound && health["busy"] == false;
            if busy && !trip.interrupted {
                trip.interrupted = true;
                put_meta(
                    self.receipt.database(),
                    &key(&worker.lifetime),
                    &json!(trip),
                )?;
                // Core stops the same unit after the interruption even if the reply is lost.
                let _ = self.interrupt(&trip.native);
            }
            if !idle && ms.saturating_sub(trip.at_ms) < INTERRUPT_GRACE_MS {
                return Ok(());
            }
            // The ordinary close path preserves outstanding attempt evidence. A
            // timeout here authorizes stopping the unit, not completing a turn.
            trip.closing = true;
            put_meta(
                self.receipt.database(),
                &key(&worker.lifetime),
                &json!(trip),
            )?;
        }

        self.close_requested(&key(&worker.lifetime), &json!({"name":worker.name}), stop)?;
        Ok(())
    }
}

pub(crate) fn prepare_notice(
    db: &Connection,
    row: &Value,
    name: &str,
) -> Result<Option<(String, String)>> {
    let Some(lifetime) = row["spawn_request"].as_str() else {
        return Ok(None);
    };
    if trip(db, lifetime)?.is_none() {
        return Ok(None);
    }
    let message = match checkout(row, "spawn_request") {
        Some(path) => match save_wip(&path, lifetime) {
            Ok(Some(sha)) => format!("WIP {sha}"),
            Ok(None) => "WIP clean".into(),
            Err(_) => "WIP unavailable (checkout preserved)".into(),
        },
        None => "WIP unavailable (no registered checkout)".into(),
    };
    Ok(Some((
        key(lifetime),
        format!("{name}: fuel breaker, cache-read > 25M since progress, {message}"),
    )))
}

pub(crate) fn deliver_notice(db: &Connection, id: &str, body: &str, ms: i64) -> Result<()> {
    post(db, id, "lead", "crew-core", body, &stamp(ms)?, Kind::Fyi)?;
    db.execute("DELETE FROM meta WHERE key=?", [id])?;
    Ok(())
}

pub fn report_name(name: &str) -> bool {
    let mut parts = Path::new(name).components();
    matches!(parts.next(), Some(Component::Normal(part)) if part == name) && parts.next().is_none()
}

fn report_progress(path: &Path) -> Option<i64> {
    let mut newest = None;
    for entry in fs::read_dir(path).ok()?.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let modified = if kind.is_dir() {
            report_progress(&entry.path())
        } else if kind.is_file() {
            entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| i64::try_from(t.duration_since(UNIX_EPOCH).ok()?.as_millis()).ok())
        } else {
            None
        };
        newest = newest.max(modified);
    }
    newest
}

fn checkpoint(
    db: &Connection,
    state: &Path,
    worker: &Worker,
    spawned: i64,
    now: i64,
) -> Result<i64> {
    let key = progress_key(&worker.lifetime);
    let previous = meta(db, &key, Value::Null)?.as_i64().unwrap_or(spawned);
    let observed = progress(state, worker, spawned, now);
    if observed > previous {
        put_meta(db, &key, &json!(observed))?;
    }
    Ok(previous.max(observed))
}

fn progress(state: &Path, worker: &Worker, spawned: i64, now: i64) -> i64 {
    let commit_at = worker.checkout.as_ref().and_then(|path| {
        if checkouts::resolve(path).ok()?.as_path() != path {
            return None;
        }
        git_output(path, &["show", "-s", "--format=%ct", "HEAD"])
            .ok()?
            .trim()
            .parse::<i64>()
            .ok()?
            .checked_mul(1000)
    });
    let report_at = worker
        .report_dir
        .as_deref()
        .filter(|name| report_name(name))
        .and_then(|name| {
            let path = state.join("reports").join(name);
            if fs::canonicalize(&path).ok()? != path {
                return None;
            }
            report_progress(&path)
        });
    [worker.done_at, commit_at, report_at]
        .into_iter()
        .flatten()
        .filter(|at| *at <= now)
        .fold(spawned, i64::max)
}

fn git_output(path: &Path, args: &[&str]) -> Result<String> {
    let output = checkouts::git(path)
        .args(args)
        .output()
        .map_err(|_| "fuel_git")?;
    if !output.status.success() {
        return Err("fuel_git".into());
    }
    String::from_utf8(output.stdout).map_err(|_| Error::from("fuel_git"))
}

fn save_wip(path: &Path, lifetime: &str) -> Result<Option<String>> {
    if checkouts::resolve(path)?.as_path() != path {
        return Err("fuel_checkout".into());
    }
    git_output(path, &["symbolic-ref", "--quiet", "HEAD"])?;
    let marker = format!("Crew-Fuel-Breaker: {}", hash(lifetime));
    if git_output(path, &["show", "-s", "--format=%B", "HEAD"]).is_ok_and(|message| {
        message.lines().next() == Some(WIP_SUBJECT) && message.lines().any(|line| line == marker)
    }) {
        return git_output(path, &["rev-parse", "HEAD"]).map(|sha| Some(sha.trim().into()));
    }
    let status = checkouts::git(path)
        .args(["status", "--porcelain=v1", "--untracked-files=normal"])
        .output()
        .map_err(|_| "fuel_git")?;
    if !status.status.success() {
        return Err("fuel_git".into());
    }
    if status.stdout.is_empty() {
        return Ok(None);
    }
    let run = |args: &[&str]| -> Result<()> {
        let status = checkouts::git(path)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "commit.gpgSign=false",
                "-c",
                "user.name=Crew Fuel Breaker",
                "-c",
                "user.email=crew-fuel-breaker@localhost",
            ])
            .args(args)
            .stdout(Stdio::null())
            .status()
            .map_err(|_| "fuel_git")?;
        if status.success() {
            Ok(())
        } else {
            Err("fuel_git".into())
        }
    };
    run(&["add", "--all", "--", ":/"])?;
    run(&["commit", "-m", WIP_SUBJECT, "-m", &marker])?;
    git_output(path, &["rev-parse", "HEAD"]).map(|sha| Some(sha.trim().into()))
}

#[cfg(test)]
mod tests;
