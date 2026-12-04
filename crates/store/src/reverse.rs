//! Offline, resumable projection into an already frozen legacy restore.
//! This does not replace the operator's incumbent-writer fence or full backup.
use crate::{AuthorityRead, Store, freeze, mail::Error, strict};
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

type Result<T> = std::result::Result<T, Error>;
const LIMIT: u64 = 32 * 1024 * 1024;
const SETTINGS: &[&str] = &[
    "capacity.json",
    "claude-limits.json",
    "limits.json",
    "digest.json",
    "edge-tab-alert.json",
    "storage-alert.json",
];
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Image {
    sha256: String,
    text: String,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Bundle {
    version: u32,
    exported_at: String,
    source_store: PathBuf,
    freeze: Value,
    base: BTreeMap<String, Option<String>>,
    files: BTreeMap<String, Image>,
    mail_map: BTreeMap<String, Value>,
}
fn err(reason: &str) -> Error {
    Error::new(reason)
}
fn db<T>(value: rusqlite::Result<T>) -> Result<T> {
    value.map_err(|_| err("storage"))
}
fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}
fn parse(bytes: &[u8]) -> Result<Value> {
    strict::parse(bytes).map_err(|_| err("reverse_json"))
}
fn text(value: &Value) -> Result<String> {
    serde_json::to_string(value)
        .map(|s| s + "\n")
        .map_err(|_| err("reverse_json"))
}
fn root(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute() || fs::canonicalize(path).ok().as_deref() != Some(path) || !path.is_dir()
    {
        return Err(err("reverse_root"));
    }
    Ok(path.into())
}
fn label(name: &str) -> bool {
    !name.is_empty()
        && name.len() < 200
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_:.".contains(&b))
}
fn allowed(name: &str) -> bool {
    if [
        "HOLD",
        "agents.json",
        "chatgpt.json",
        "timers.json",
        "lead-notes.md",
        "rust-handoff/state.json",
        "rust-handoff/task-ledger.json",
    ]
    .contains(&name)
        || SETTINGS.contains(&name)
    {
        return true;
    }
    name.split_once('/').is_some_and(|(dir, file)| {
        ["mail", "queues"].contains(&dir) && file.strip_suffix(".jsonl").is_some_and(label)
    })
}
fn safe_path(root: &Path, name: &str) -> Result<PathBuf> {
    if !allowed(name) {
        return Err(err("reverse_path"));
    }
    let path = root.join(name);
    if let Some(parent) = path.parent()
        && parent.exists()
        && fs::canonicalize(parent).ok().as_deref() != Some(parent)
    {
        return Err(err("reverse_symlink"));
    }
    Ok(path)
}
fn read(path: &Path, limit: u64) -> Result<Option<Vec<u8>>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && metadata.len() <= limit => {}
        Ok(_) => return Err(err("reverse_file")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(err("reverse_read")),
    }
    let mut bytes = Vec::new();
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .and_then(|file| file.take(limit + 1).read_to_end(&mut bytes))
        .map_err(|_| err("reverse_read"))?;
    if bytes.len() as u64 > limit {
        return Err(err("reverse_size"));
    }
    Ok(Some(bytes))
}
fn manifest(root: &Path) -> Result<BTreeMap<String, Option<Vec<u8>>>> {
    let mut names: BTreeSet<String> = [
        "HOLD",
        "agents.json",
        "chatgpt.json",
        "timers.json",
        "lead-notes.md",
        "rust-handoff/state.json",
        "rust-handoff/task-ledger.json",
    ]
    .into_iter()
    .chain(SETTINGS.iter().copied())
    .map(str::to_owned)
    .collect();
    for dir in ["mail", "queues"] {
        let path = root.join(dir);
        if !path.exists() {
            continue;
        }
        if fs::canonicalize(&path).ok().as_ref() != Some(&path) {
            return Err(err("reverse_symlink"));
        }
        for entry in fs::read_dir(path).map_err(|_| err("reverse_read"))? {
            let entry = entry.map_err(|_| err("reverse_read"))?;
            let file = entry
                .file_name()
                .into_string()
                .map_err(|_| err("reverse_path"))?;
            if file.ends_with(".jsonl") {
                names.insert(format!("{dir}/{file}"));
            }
        }
    }
    names
        .into_iter()
        .map(|name| Ok((name.clone(), read(&safe_path(root, &name)?, LIMIT)?)))
        .collect()
}
fn hashes(values: &BTreeMap<String, Option<Vec<u8>>>) -> BTreeMap<String, Option<String>> {
    values
        .iter()
        .map(|(k, v)| (k.clone(), v.as_ref().map(|b| sha(b))))
        .collect()
}
fn meta(c: &Connection, key: &str, default: Value) -> Result<Value> {
    db(
        c.query_row("SELECT value FROM meta WHERE key=?", [key], |r| {
            r.get::<_, String>(0)
        })
        .optional(),
    )?
    .map(|s| parse(s.as_bytes()))
    .unwrap_or(Ok(default))
}
fn rows(c: &Connection, sql: &str) -> Result<Vec<Value>> {
    let mut q = db(c.prepare(sql))?;
    db(q.query_map([], |r| r.get::<_, String>(0)))?
        .map(|s| parse(db(s)?.as_bytes()))
        .collect()
}
fn jsonl(bytes: &[u8]) -> Result<Vec<Value>> {
    bytes
        .split(|b| *b == b'\n')
        .filter(|line| !line.is_empty())
        .map(parse)
        .collect()
}
fn lines(rows: &[Value]) -> Result<String> {
    rows.iter()
        .map(text)
        .collect::<Result<Vec<_>>>()
        .map(|v| v.concat())
}
fn image(bundle: &mut Bundle, name: &str, value: String) -> Result<()> {
    if !allowed(name) || value.len() as u64 > LIMIT {
        return Err(err("reverse_image"));
    }
    bundle.base.entry(name.into()).or_insert(None);
    bundle.files.insert(
        name.into(),
        Image {
            sha256: sha(value.as_bytes()),
            text: value,
        },
    );
    Ok(())
}
fn atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().ok_or_else(|| err("reverse_path"))?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)
        .map_err(|_| err("reverse_write"))?;
    if fs::canonicalize(parent).ok().as_deref() != Some(parent) {
        return Err(err("reverse_symlink"));
    }
    let mut random = [0_u8; 16];
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut random))
        .map_err(|_| err("reverse_nonce"))?;
    let temporary = parent.join(format!(".reverse-{}", sha(&random)));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temporary)
        .map_err(|_| err("reverse_write"))?;
    file.write_all(bytes)
        .and_then(|_| file.sync_all())
        .map_err(|_| err("reverse_write"))?;
    fs::rename(&temporary, path).map_err(|_| err("reverse_write"))?;
    File::open(parent)
        .and_then(|f| f.sync_all())
        .map_err(|_| err("reverse_sync"))
}

pub fn export(state: &Path, legacy: &Path, out: &Path) -> Result<Value> {
    let state = root(state)?;
    let legacy = root(legacy)?;
    if state == legacy || !out.is_absolute() {
        return Err(err("reverse_root"));
    }
    let _guard = AuthorityRead::acquire(&state)
        .map_err(|r| err(r.refused.as_deref().unwrap_or("storage")))?;
    let store = Store::read(&state).map_err(|_| err("store_read"))?;
    let tx = db(store.connection.unchecked_transaction())?;
    if !freeze::active(&tx)? {
        return Err(err("freeze_required"));
    }
    let before = manifest(&legacy)?;
    if before["HOLD"].is_none() {
        return Err(err("legacy_hold_required"));
    }
    for name in ["agents.json", "chatgpt.json", "timers.json"] {
        if before[name].is_none() {
            return Err(err("legacy_source_missing"));
        }
    }
    let lead_notes = read(&state.join("lead-notes.md"), LIMIT)?;
    if before["lead-notes.md"].is_some() && lead_notes.is_none() {
        return Err(err("reverse_lead_notes_missing"));
    }
    let mut bundle = Bundle {
        version: 1,
        exported_at: now(),
        source_store: state,
        freeze: freeze::status(&tx)?,
        base: hashes(&before),
        files: BTreeMap::new(),
        mail_map: BTreeMap::new(),
    };
    if let Some(bytes) = &lead_notes {
        image(
            &mut bundle,
            "lead-notes.md",
            String::from_utf8(bytes.clone()).map_err(|_| err("reverse_lead_notes_utf8"))?,
        )?;
    }
    let tasks = rows(&tx, "SELECT row FROM tasks ORDER BY id")?;
    let task_fences: BTreeSet<String> = {
        let mut q=db(tx.prepare("SELECT DISTINCT task_id FROM attempts WHERE task_id IS NOT NULL AND state IN ('attempted','accepted','uncertain')"))?;
        db(q.query_map([], |r| r.get(0)))?
            .collect::<rusqlite::Result<_>>()
            .map_err(|_| err("storage"))?
    };
    let mut mailboxes: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for (name, bytes) in &before {
        if name.starts_with("mail/")
            && let Some(bytes) = bytes
        {
            let rows = jsonl(bytes)?;
            if rows
                .iter()
                .enumerate()
                .any(|(i, row)| row["id"].as_u64() != Some(i as u64 + 1))
            {
                return Err(err("legacy_mail_sequence"));
            }
            mailboxes.insert(name.clone(), rows);
        }
    }
    let mut query=db(tx.prepare("SELECT m.id,m.legacy_ref,m.recipient,m.row,m.body_hash,m.delivery,m.read_at,m.task_id,(SELECT value FROM meta WHERE key='mail-output:'||m.id),EXISTS(SELECT 1 FROM attempts a WHERE a.mail_id=m.id AND a.state IN ('attempted','accepted','uncertain')) FROM mail m ORDER BY m.rowid"))?;
    let messages = db(query.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, Option<String>>(6)?,
            r.get::<_, Option<String>>(7)?,
            r.get::<_, Option<String>>(8)?,
            r.get::<_, bool>(9)?,
        ))
    }))?;
    for message in messages {
        let (id, legacy_ref, to, raw, body_hash, delivery, read_at, task, output, attempt) =
            db(message)?;
        if !label(&to) {
            return Err(err("reverse_recipient"));
        }
        let row = parse(raw.as_bytes())?;
        let body = row["text"].as_str().ok_or_else(|| err("reverse_mail"))?;
        if sha(body.as_bytes()) != body_hash {
            return Err(err("reverse_mail_hash"));
        }
        let name = format!("mail/{}.jsonl", to.replace(':', "_"));
        let mailbox = mailboxes.entry(name.clone()).or_default();
        let index = if let Some(reference) = legacy_ref {
            let (file, number) = reference
                .rsplit_once('#')
                .ok_or_else(|| err("reverse_legacy_ref"))?;
            let number = number
                .parse::<usize>()
                .map_err(|_| err("reverse_legacy_ref"))?;
            if file != name || number == 0 || number > mailbox.len() {
                return Err(err("reverse_legacy_ref"));
            }
            number - 1
        } else if let Some(index) = mailbox.iter().position(|r| r["rust_mail_id"] == id) {
            index
        } else {
            mailbox.push(json!({"id":mailbox.len()+1,"ts":row["admitted_at"].as_str().or_else(||row["ts"].as_str()).unwrap_or(&bundle.exported_at),
                "from":row["from"],"to":to,"text":body,"read":false,"pushed":false,"key":format!("crew-rust:{id}"),"rust_mail_id":id}));
            mailbox.len() - 1
        };
        let old = &mut mailbox[index];
        if old["text"] != body
            || old["from"] != row["from"]
            || old["to"].as_str().is_some_and(|s| s != to)
        {
            return Err(err("reverse_mail_conflict"));
        }
        let output = output.map(|s| parse(s.as_bytes())).transpose()?;
        let paused = task.as_ref().is_some_and(|id| {
            task_fences.contains(id)
                || tasks.iter().any(|t| {
                    t["id"] == *id
                        && (t["status"] == "paused"
                            || t["status"] == "blocked"
                            || !t["fence"].is_null())
                })
        });
        let consumed = read_at.is_some() || delivery == "consumed";
        let fenced = !consumed && (attempt || output.is_some() || delivery != "admitted" || paused);
        let read = old["read"] == true || consumed || fenced;
        old["read"] = read.into();
        old["rust_mail_id"] = id.clone().into();
        if fenced {
            old["pushed"] = true.into();
            old["rust_quarantine"] = json!({"delivery":delivery,"native_attempt":attempt,"output_claim":output.is_some(),"task_paused_or_fenced":paused});
        }
        bundle.mail_map.insert(
            id,
            json!({"legacy_ref":format!("{name}#{}",index+1),"body_hash":body_hash,
            "disposition":if fenced {"fenced"} else if read {"read"} else {"unread"}}),
        );
    }
    drop(query);
    for (name, mailbox) in mailboxes {
        image(&mut bundle, &name, lines(&mailbox)?)?;
    }
    let mut queues: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for (name, bytes) in &before {
        if name.starts_with("queues/")
            && let Some(bytes) = bytes
        {
            queues.insert(name.clone(), jsonl(bytes)?);
        }
    }
    let mut seen = BTreeSet::new();
    for task in &tasks {
        let id = task["id"].as_str().ok_or_else(|| err("reverse_task"))?;
        if !id.starts_with("queue:") {
            continue;
        }
        let stream = task["legacy_stream"]
            .as_str()
            .filter(|s| label(s))
            .ok_or_else(|| err("reverse_queue"))?;
        let number = id
            .rsplit(':')
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|n| *n > 0)
            .ok_or_else(|| err("reverse_queue"))?;
        let name = format!("queues/{}.jsonl", stream.replace(':', "_"));
        let rows = queues.entry(name.clone()).or_default();
        let index = rows
            .iter()
            .position(|r| r["id"] == number)
            .unwrap_or_else(|| {
                rows.push(json!({"id":number}));
                rows.len() - 1
            });
        let fenced = !task["fence"].is_null() || task_fences.contains(id);
        let status = if fenced {
            "paused"
        } else {
            match task["status"].as_str() {
                Some("done") => "done",
                Some("ready") => "open",
                Some("active") => "taken",
                _ => "paused",
            }
        };
        let row = &mut rows[index];
        row["text"] = task["next_action"].clone();
        row["status"] = status.into();
        row["rust_task_id"] = id.into();
        for key in ["added", "taken", "done", "summary", "reservation"] {
            if let Some(v) = task.get(key) {
                row[key] = v.clone();
            }
        }
        seen.insert((name, number));
    }
    for (name, mut rows) in queues {
        for row in &mut rows {
            if ["open", "taken"].contains(&row["status"].as_str().unwrap_or(""))
                && !seen.contains(&(name.clone(), row["id"].as_u64().unwrap_or(0)))
            {
                row["status"] = "paused".into();
                row["rust_quarantine"] = "absent_from_rust_ledger".into();
            }
        }
        rows.sort_by_key(|r| r["id"].as_u64().unwrap_or(0));
        if rows
            .iter()
            .enumerate()
            .any(|(i, row)| row["id"].as_u64() != Some(i as u64 + 1))
        {
            return Err(err("reverse_queue_sequence"));
        }
        image(&mut bundle, &name, lines(&rows)?)?;
    }
    let timer_names: BTreeMap<String, String> = {
        let mut query =
            db(tx.prepare("SELECT value,substr(key,12) FROM meta WHERE key GLOB 'timer-name:*'"))?;
        let pairs =
            db(query.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))))?;
        let mut names = BTreeMap::new();
        for pair in pairs {
            let (id, name) = db(pair)?;
            names.insert(
                parse(id.as_bytes())?
                    .as_str()
                    .ok_or_else(|| err("reverse_timer"))?
                    .into(),
                name,
            );
        }
        names
    };
    let enabled: BTreeSet<String> = {
        let mut q = db(tx.prepare("SELECT task_id FROM timers WHERE enabled=1"))?;
        db(q.query_map([], |r| r.get(0)))?
            .collect::<rusqlite::Result<_>>()
            .map_err(|_| err("storage"))?
    };
    let mut timers = Vec::new();
    for task in &tasks {
        let id = task["id"].as_str().unwrap_or("");
        if !id.starts_with("timer:")
            || !enabled.contains(id)
            || !task["fence"].is_null()
            || task_fences.contains(id)
            || ["done", "paused", "blocked"].contains(&task["status"].as_str().unwrap_or(""))
        {
            continue;
        }
        if task.get("job").is_some() {
            return Err(err("reverse_timer_job_unsupported"));
        }
        let due = task["due_at"]
            .as_str()
            .ok_or_else(|| err("reverse_timer"))?;
        let ms = DateTime::parse_from_rfc3339(due)
            .map_err(|_| err("reverse_timer"))?
            .timestamp_millis();
        let mut row = json!({"at":ms as f64/1000.,"due":due,"to":task["owner"],"from":task["sender"].as_str().unwrap_or("lead"),"text":task["next_action"]});
        if task["step_back"].is_u64() {
            row["step_back"] = task["step_back"].clone();
        } else if let Some(seconds) = task["interval_seconds"].as_u64() {
            let name = task["repeat_name"]
                .as_str()
                .map(str::to_owned)
                .or_else(|| timer_names.get(id).cloned())
                .unwrap_or_else(|| format!("rust-{}", &sha(id.as_bytes())[..20]));
            row["repeat"] = name.into();
            row["interval"] = seconds.into();
        }
        timers.push(row);
    }
    image(&mut bundle, "timers.json", text(&json!(timers))?)?;
    let mut streams = serde_json::Map::new();
    for row in rows(
        &tx,
        "SELECT json_object('name',name,'row',json(row)) FROM streams ORDER BY name",
    )? {
        let name = row["name"].as_str().ok_or_else(|| err("reverse_stream"))?;
        let mut value = row["row"].clone();
        if value["state"] == "unconfirmed"
            || !value["launch_pending"].is_null()
            || !value["continuation_pending"].is_null()
            || !value["continuation_request"].is_null()
        {
            value["hold"] = true.into();
        }
        streams.insert(name.into(), value);
    }
    image(&mut bundle, "chatgpt.json", text(&Value::Object(streams))?)?;
    let agents = meta(
        &tx,
        "snapshot:agents.json",
        parse(before["agents.json"].as_ref().unwrap())?,
    )?;
    image(&mut bundle, "agents.json", text(&agents)?)?;
    for name in SETTINGS {
        if let value = meta(&tx, &format!("snapshot:{name}"), Value::Null)?
            && !value.is_null()
        {
            image(&mut bundle, name, text(&value)?)?;
        }
    }
    let raw: Option<Vec<u8>> = db(tx
        .query_row(
            "SELECT raw FROM imports WHERE outcome='applied' ORDER BY seq DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional())?;
    let mut ledger = raw
        .map(|s| parse(&s))
        .transpose()?
        .unwrap_or_else(|| json!({"schema_version":1,"generated_at":bundle.exported_at}));
    ledger["tasks"] = json!(tasks);
    image(&mut bundle, "rust-handoff/task-ledger.json", text(&ledger)?)?;
    let mut sessions = Vec::new();
    for row in rows(
        &tx,
        "SELECT json_object('native_id',native_id,'recipient',recipient,'generation',generation,'state',state,'spec',spec,'record_root',record_root,'endpoint',endpoint,'effective_spec',effective_spec) FROM sessions ORDER BY native_id",
    )? {
        let spec_text = row["spec"].as_str().ok_or_else(|| err("reverse_session"))?;
        let spec = parse(spec_text.as_bytes())?;
        let effective = row["effective_spec"]
            .as_str()
            .map(|s| parse(s.as_bytes()))
            .transpose()?
            .unwrap_or(Value::Null);
        sessions.push(json!({"native_id":row["native_id"],"recipient":row["recipient"],"generation":row["generation"],"state":row["state"],
            "provider":spec["provider"],"model":spec["model"],"mode":spec["mode"],"cwd":spec["cwd"],"unit":spec["unit"],
            "record_root":row["record_root"],"endpoint":row["endpoint"],"launch_spec_sha256":sha(spec_text.as_bytes()),
            "effective":{"native_id":effective["native_id"],"provider":effective["provider"],"model":effective["model"],"mode":effective["mode"],"cwd":effective["cwd"]}}));
    }
    let retained = json!({"version":1,"source_store":bundle.source_store,"freeze":bundle.freeze,"mail_map":bundle.mail_map,
        "sessions":sessions,"tasks":tasks,"legacy_timers":parse(before["timers.json"].as_ref().unwrap())?,
        "attempts":rows(&tx,"SELECT json_object('id',id,'task_id',task_id,'mail_id',mail_id,'state',state,'native_id',native_id,'core_generation',core_generation,'provider_id',provider_id,'turn_id',turn_id,'body_hash',body_hash,'receipt_ref',receipt_ref) FROM attempts ORDER BY id")?,
        "timer_occurrences":rows(&tx,"SELECT json_object('timer_id',timer_id,'due_at',due_at,'mail_id',mail_id) FROM timer_occurrences ORDER BY timer_id,due_at")?,
        "pending_commands":rows(&tx,"SELECT json_object('id',id,'seq',seq,'admitted_ms',admitted_ms) FROM commands WHERE result IS NULL ORDER BY seq")?,
        "authority":"frozen; release native input holders and verify incumbent authority separately"});
    image(&mut bundle, "rust-handoff/state.json", text(&retained)?)?;
    if hashes(&manifest(&legacy)?) != hashes(&before) {
        return Err(err("legacy_source_changed"));
    }
    if read(&bundle.source_store.join("lead-notes.md"), LIMIT)? != lead_notes {
        return Err(err("reverse_lead_notes_changed"));
    }
    db(tx.commit())?;
    let bytes = serde_json::to_vec(&bundle).map_err(|_| err("reverse_json"))?;
    if bytes.len() > 256 * 1024 * 1024 {
        return Err(err("reverse_size"));
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(out)
        .map_err(|_| err("reverse_write"))?;
    file.write_all(&bytes)
        .and_then(|_| file.sync_all())
        .map_err(|_| err("reverse_write"))?;
    File::open(out.parent().ok_or_else(|| err("reverse_path"))?)
        .and_then(|f| f.sync_all())
        .map_err(|_| err("reverse_sync"))?;
    Ok(
        json!({"outcome":"reverse_exported","bundle":out,"sha256":sha(&bytes),"files":bundle.files.len(),"mail_mapped":bundle.mail_map.len()}),
    )
}

pub fn apply(bundle_path: &Path, target: &Path) -> Result<Value> {
    let target = root(target)?;
    let bytes =
        read(bundle_path, 256 * 1024 * 1024)?.ok_or_else(|| err("reverse_bundle_missing"))?;
    let bundle: Bundle =
        serde_json::from_value(parse(&bytes)?).map_err(|_| err("reverse_bundle"))?;
    let identity = sha(&bytes);
    if bundle.version != 1
        || bundle.freeze["fence"]["active"] != true
        || target == bundle.source_store
        || target.join("crew.db").exists()
    {
        return Err(err("reverse_bundle"));
    }
    if read(&target.join("HOLD"), LIMIT)?.is_none() {
        return Err(err("legacy_hold_required"));
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(target.join(".rust-reverse.lock"))
        .map_err(|_| err("reverse_lock"))?;
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(err("reverse_busy"));
    }
    for (name, image) in &bundle.files {
        if !allowed(name)
            || name == "HOLD"
            || !bundle.base.contains_key(name)
            || image.text.len() as u64 > LIMIT
            || sha(image.text.as_bytes()) != image.sha256
        {
            return Err(err("reverse_image"));
        }
    }
    // A stopped apply may have renamed a file without recording its journal
    // step. Only the captured before or exact after bytes can resume that step.
    for (name, before) in &bundle.base {
        let current = read(&safe_path(&target, name)?, LIMIT)?
            .as_ref()
            .map(|b| sha(b));
        let after = bundle.files.get(name).map(|i| i.sha256.clone());
        if &current != before
            && !after.is_some_and(|hash| current.as_deref() == Some(hash.as_str()))
        {
            return Err(err("reverse_target_changed"));
        }
    }
    let journal_path = target.join("rust-handoff/apply.json");
    if let Some(raw) = read(&journal_path, LIMIT)? {
        let old = parse(&raw)?;
        if old["bundle_sha256"] != identity {
            return Err(err("reverse_bundle_conflict"));
        }
        if old["status"] == "complete" {
            for (name, image) in &bundle.files {
                if read(&safe_path(&target, name)?, LIMIT)?
                    .as_ref()
                    .map(|b| sha(b))
                    .as_deref()
                    != Some(&image.sha256)
                {
                    return Err(err("reverse_target_changed"));
                }
            }
            return Ok(
                json!({"outcome":"reverse_applied","replay":true,"sha256":identity,"files":bundle.files.len(),"hold_preserved":true}),
            );
        }
    }
    let mut journal =
        json!({"version":1,"bundle_sha256":identity,"status":"applying","completed":[]});
    atomic(&journal_path, text(&journal)?.as_bytes())?;
    for (name, image) in &bundle.files {
        if read(&target.join("HOLD"), LIMIT)?.is_none() {
            return Err(err("legacy_hold_required"));
        }
        let path = safe_path(&target, name)?;
        let current = read(&path, LIMIT)?.as_ref().map(|b| sha(b));
        if current.as_deref() != Some(&image.sha256) {
            if current != bundle.base[name] {
                return Err(err("reverse_target_changed"));
            }
            atomic(&path, image.text.as_bytes())?;
        }
        journal["completed"]
            .as_array_mut()
            .unwrap()
            .push(name.clone().into());
        atomic(&journal_path, text(&journal)?.as_bytes())?;
    }
    journal["status"] = "complete".into();
    atomic(&journal_path, text(&journal)?.as_bytes())?;
    Ok(
        json!({"outcome":"reverse_applied","replay":false,"sha256":identity,"files":bundle.files.len(),"hold_preserved":true}),
    )
}
