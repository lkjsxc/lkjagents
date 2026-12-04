//! Descriptive checkout evidence, separate from immutable native launch authority.
use crate::{
    Error, Result,
    commands::{meta, name, put_meta, put_stream, stream, text},
};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// Resolve the physical Git worktree root without inherited Git redirections.
pub fn resolve(path: &Path) -> Result<PathBuf> {
    let path = fs::canonicalize(path).map_err(|_| "checkout_path")?;
    if !path.is_dir() {
        return Err("checkout_path".into());
    }
    let output = git(&path)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .map_err(|_| "checkout_git")?;
    if !output.status.success() {
        return Err("checkout_git".into());
    }
    let root = String::from_utf8(output.stdout).map_err(|_| "checkout_path")?;
    fs::canonicalize(root.strip_suffix('\n').unwrap_or(&root)).map_err(|_| "checkout_path".into())
}

pub(crate) fn git(path: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .args(["-c", "core.fsmonitor=false", "-C"])
        .arg(path)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env_remove("GIT_CEILING_DIRECTORIES")
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    command
}

fn owner_row(db: &Connection, owner: &str) -> Result<(Value, &'static str)> {
    if let Some(owner) = owner.strip_prefix("chatgpt:") {
        name(owner)?;
        let row = stream(db, owner)?;
        if ["closed", "retired", "stopped"].contains(&row["state"].as_str().unwrap_or("")) {
            return Err("checkout_closed".into());
        }
        Ok((row, "tracking_id"))
    } else {
        name(owner)?;
        let row = meta(db, "snapshot:agents.json", json!({}))?[owner].clone();
        if !row.is_object() {
            return Err("checkout_owner".into());
        }
        if row["status"] == "closed" {
            return Err("checkout_closed".into());
        }
        Ok((row, "spawn_request"))
    }
}

fn lifetime(row: &Value, field: &str) -> Result<Value> {
    Ok(json!({"field":field,"id":text(row, field).map_err(|_| Error::from("checkout_lifetime"))?}))
}

/// Capture the current lifetime before durable admission can wait for Core.
pub fn capture(db: &Connection, owner: &str, path: &Path, source: &str) -> Result<Value> {
    let root = resolve(path)?;
    let (row, field) = owner_row(db, owner)?;
    Ok(json!({"path":root,"lifetime":lifetime(&row, field)?,"source":source}))
}

fn priority(source: &str) -> Result<u8> {
    match source {
        "explicit" => Ok(3),
        "done" => Ok(2),
        "job_run" => Ok(1),
        _ => Err("checkout_source".into()),
    }
}

pub(super) fn apply(db: &Connection, owner: &str, observation: &Value, at: &str) -> Result<Value> {
    apply_observation(db, owner, observation, at, false)
}

/// Automatic metadata must not reject its owning command after a lifetime race.
/// Explicit registration and malformed observations retain their normal refusal.
pub(super) fn apply_automatic(
    db: &Connection,
    owner: &str,
    observation: &Value,
    at: &str,
) -> Result<()> {
    apply_observation(db, owner, observation, at, true).map(|_| ())
}

fn apply_observation(
    db: &Connection,
    owner: &str,
    observation: &Value,
    at: &str,
    automatic: bool,
) -> Result<Value> {
    let source = text(observation, "source")?;
    let rank = priority(source)?;
    if automatic && !["done", "job_run"].contains(&source) {
        return Err("checkout_source".into());
    }
    let path = Path::new(text(observation, "path")?);
    if !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err("checkout_path".into());
    }
    let (mut row, field) = owner_row(db, owner)?;
    let current_lifetime = lifetime(&row, field)?;
    if observation["lifetime"] != current_lifetime {
        if automatic
            && observation["lifetime"]
                .as_object()
                .is_some_and(|binding| binding.len() == 2)
            && observation["lifetime"]["field"] == current_lifetime["field"]
            && observation["lifetime"]["id"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
        {
            return Ok(json!({"outcome":"checkout_stale","owner":owner}));
        }
        return Err("checkout_lifetime".into());
    }
    // Explicit registration belongs to the whole lifetime. A later report or
    // auxiliary job from another repository must not silently replace it.
    if row["checkout_lifetime"] == current_lifetime
        && row["checkout_source"]
            .as_str()
            .and_then(|source| priority(source).ok())
            .unwrap_or(0)
            > rank
    {
        return Ok(json!({"outcome":"checkout_kept","owner":owner,"checkout":row["checkout"]}));
    }
    // Automatic observations describe the path captured at admission. Completion
    // remains valid if the worktree disappears while its command waits for Core.
    if source == "explicit" && resolve(path)?.as_path() != path {
        return Err("checkout_path".into());
    }
    row.as_object_mut()
        .unwrap()
        .remove("checkout_inherited_from");
    row["checkout"] = json!(path);
    row["checkout_source"] = json!(source);
    row["checkout_recorded_at"] = json!(at);
    row["checkout_lifetime"] = observation["lifetime"].clone();
    if let Some(stream_name) = owner.strip_prefix("chatgpt:") {
        put_stream(db, stream_name, &row)?;
    } else {
        let mut agents = meta(db, "snapshot:agents.json", json!({}))?;
        agents[owner] = row;
        put_meta(db, "snapshot:agents.json", &agents)?;
    }
    Ok(json!({"outcome":"checkout_recorded","owner":owner,"checkout":path}))
}

pub(super) fn clear(row: &mut Value) {
    for field in [
        "checkout",
        "checkout_lifetime",
        "checkout_source",
        "checkout_recorded_at",
        "checkout_inherited_from",
    ] {
        row.as_object_mut().unwrap().remove(field);
    }
}

/// Include previous native lifetimes in an explicit full board inventory.
pub fn history(db: &Connection) -> Result<Value> {
    let mut query =
        db.prepare("SELECT value FROM meta WHERE key GLOB 'agent-history:*' ORDER BY key")?;
    let mut rows = Vec::new();
    for row in query.query_map([], |row| row.get::<_, String>(0))? {
        rows.push(serde_json::from_str::<Value>(&row?).map_err(|_| "agents_snapshot")?);
    }
    Ok(json!(rows))
}
