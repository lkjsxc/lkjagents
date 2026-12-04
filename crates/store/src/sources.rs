use crate::{
    ledger::{Ledger, Reject, fence_valid, id},
    strict,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, OpenOptions},
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
#[derive(Clone, PartialEq)]
struct Stamp {
    size: u64,
    mtime: i64,
    nanos: i64,
    inode: u64,
    device: u64,
    ctime: i64,
    ctime_nanos: i64,
}
fn stamp(path: &Path) -> Result<Stamp, &'static str> {
    let m = fs::symlink_metadata(path).map_err(|_| "source_missing")?;
    if !m.is_file() {
        return Err("source_file");
    }
    Ok(Stamp {
        size: m.len(),
        mtime: m.mtime(),
        nanos: m.mtime_nsec(),
        inode: m.ino(),
        device: m.dev(),
        ctime: m.ctime(),
        ctime_nanos: m.ctime_nsec(),
    })
}
pub struct Mail {
    pub legacy_ref: String,
    pub recipient: String,
    pub row: Value,
    pub body_hash: String,
    pub uncertain: bool,
}
pub struct Sources {
    pub root: PathBuf,
    pub streams: Value,
    pub agents: Value,
    pub timers: Vec<Value>,
    pub queues: BTreeMap<String, Vec<Value>>,
    pub mail: Vec<Mail>,
    pub settings: BTreeMap<String, Value>,
    pub held: bool,
    optional: BTreeMap<PathBuf, bool>,
    stamps: Vec<(PathBuf, Stamp)>,
    hashes: BTreeMap<String, String>,
    directories: Vec<(PathBuf, BTreeSet<PathBuf>)>,
}
impl Sources {
    pub fn load(root: &Path) -> Result<Self, Vec<Reject>> {
        let root = root
            .canonicalize()
            .map_err(|_| vec![Reject::new("-", "source_missing")])?;
        let mut sources = Self {
            root,
            streams: Value::Null,
            agents: Value::Null,
            timers: Vec::new(),
            queues: BTreeMap::new(),
            mail: Vec::new(),
            settings: BTreeMap::new(),
            held: false,
            optional: BTreeMap::new(),
            stamps: Vec::new(),
            hashes: BTreeMap::new(),
            directories: Vec::new(),
        };
        sources.streams = sources.document("chatgpt.json")?;
        sources.agents = sources.document("agents.json")?;
        let timers = sources.document("timers.json")?;
        if !sources.streams.is_object() || !sources.agents.is_object() || !timers.is_array() {
            return Err(vec![Reject::new("-", "source_shape")]);
        }
        sources.timers = timers.as_array().unwrap().clone();
        for name in [
            "capacity.json",
            "claude-limits.json",
            "limits.json",
            "digest.json",
            "edge-tab-alert.json",
            "storage-alert.json",
        ] {
            if sources.optional_present(name)? {
                let value = sources.document(name)?;
                if !value.is_object() {
                    return Err(vec![Reject::new(name, "source_shape")]);
                }
                sources.settings.insert(name.into(), value);
            }
        }
        sources.held = sources.optional_present("HOLD")?;
        if sources.held {
            sources.read(&sources.root.join("HOLD"), "HOLD")?;
        }
        for directory in ["queues", "mail"] {
            let paths = sources.files(directory)?;
            for path in paths {
                let label = path
                    .strip_prefix(&sources.root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                let bytes = sources.read(&path, &label)?;
                let name = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .ok_or_else(|| vec![Reject::new(&label, "source_name")])?
                    .to_owned();
                let mut rows = Vec::new();
                for (n, line) in bytes
                    .split(|b| *b == b'\n')
                    .filter(|b| !b.is_empty())
                    .enumerate()
                {
                    let row = strict::parse(line).map_err(|reason| {
                        vec![Reject::new(format!("{label}#{}", n + 1), reason)]
                    })?;
                    if !row.is_object() {
                        return Err(vec![Reject::new(
                            format!("{label}#{}", n + 1),
                            "source_shape",
                        )]);
                    }
                    if directory == "queues" {
                        rows.push(row);
                    } else if row["read"] != true {
                        let number = row["id"].as_u64().filter(|n| *n > 0).ok_or_else(|| {
                            vec![Reject::new(format!("{label}#{}", n + 1), "mail_id")]
                        })?;
                        let text = row["text"].as_str().ok_or_else(|| {
                            vec![Reject::new(format!("{label}#{number}"), "mail_text")]
                        })?;
                        let recipient =
                            row["to"].as_str().map(str::to_owned).unwrap_or_else(|| {
                                name.strip_prefix("chatgpt_")
                                    .map(|s| format!("chatgpt:{s}"))
                                    .unwrap_or_else(|| name.clone())
                            });
                        let message = Mail {
                            legacy_ref: format!("{label}#{number}"),
                            recipient,
                            body_hash: format!("{:x}", Sha256::digest(text.as_bytes())),
                            uncertain: row["pushed"] == true,
                            row,
                        };
                        sources.mail.push(message);
                    }
                }
                if directory == "queues" {
                    sources.queues.insert(name, rows);
                }
            }
        }
        if !sources.unchanged() {
            return Err(vec![Reject::new("-", "source_changed")]);
        }
        Ok(sources)
    }
    fn optional_present(&mut self, name: &str) -> Result<bool, Vec<Reject>> {
        let path = self.root.join(name);
        let present = match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() => true,
            Ok(_) => return Err(vec![Reject::new(name, "source_file")]),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(_) => return Err(vec![Reject::new(name, "source_read")]),
        };
        self.optional.insert(path, present);
        Ok(present)
    }
    fn document(&mut self, name: &str) -> Result<Value, Vec<Reject>> {
        let bytes = self.read(&self.root.join(name), name)?;
        strict::parse(&bytes).map_err(|reason| vec![Reject::new(name, reason)])
    }
    fn read(&mut self, path: &Path, label: &str) -> Result<Vec<u8>, Vec<Reject>> {
        let before = stamp(path).map_err(|reason| vec![Reject::new(label, reason)])?;
        let mut bytes = Vec::new();
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
            .map_err(|_| vec![Reject::new(label, "source_read")])?
            .take(32 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| vec![Reject::new(label, "source_read")])?;
        if bytes.len() > 32 * 1024 * 1024 {
            return Err(vec![Reject::new(label, "source_size")]);
        }
        if stamp(path).ok().as_ref() != Some(&before) {
            return Err(vec![Reject::new(label, "source_changed")]);
        }
        let path_key = path
            .strip_prefix(&self.root)
            .map_err(|_| vec![Reject::new(label, "source_path")])?
            .to_str()
            .filter(|key| !key.contains(['\0', '\n', '\r']))
            .ok_or_else(|| vec![Reject::new(label, "source_name")])?
            .to_owned();
        let hash = format!("{:x}", Sha256::digest(&bytes));
        if self.hashes.get(&path_key).is_some_and(|old| old != &hash) {
            return Err(vec![Reject::new(label, "source_changed")]);
        }
        self.hashes.insert(path_key, hash);
        self.stamps.push((path.into(), before));
        Ok(bytes)
    }
    fn files(&mut self, directory: &str) -> Result<BTreeSet<PathBuf>, Vec<Reject>> {
        let path = self.root.join(directory);
        let entries = listing(&path).map_err(|_| vec![Reject::new(directory, "source_read")])?;
        self.directories.push((path, entries.clone()));
        Ok(entries)
    }
    /// Canonical P1 cut: sorted UTF-8 path, NUL, lowercase file SHA-256, newline.
    /// The explicit PATH ledger occupies the migration/task-ledger.json input slot.
    pub fn source_sha256(&self, ledger_sha256: &str) -> Result<String, &'static str> {
        if self
            .hashes
            .get("migration/task-ledger.json")
            .is_some_and(|hash| hash != ledger_sha256)
        {
            return Err("ledger_source_mismatch");
        }
        let mut files = self.hashes.clone();
        files.insert("migration/task-ledger.json".into(), ledger_sha256.into());
        let mut digest = Sha256::new();
        for (path, hash) in files {
            digest.update(path.as_bytes());
            digest.update([0]);
            digest.update(hash.as_bytes());
            digest.update(b"\n");
        }
        Ok(format!("{:x}", digest.finalize()))
    }
    pub fn unchanged(&self) -> bool {
        if self
            .optional
            .iter()
            .any(|(path, present)| match fs::symlink_metadata(path) {
                Ok(metadata) => !present || !metadata.is_file(),
                Err(error) => *present || error.kind() != std::io::ErrorKind::NotFound,
            })
        {
            return false;
        }
        self.stamps
            .iter()
            .all(|(p, s)| stamp(p).ok().as_ref() == Some(s))
            && self.hashes.iter().all(|(relative, expected)| {
                let path = self.root.join(relative);
                let mut bytes = Vec::new();
                OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                    .open(path)
                    .and_then(|file| file.take(32 * 1024 * 1024 + 1).read_to_end(&mut bytes))
                    .is_ok()
                    && bytes.len() <= 32 * 1024 * 1024
                    && format!("{:x}", Sha256::digest(&bytes)) == *expected
            })
            && self
                .directories
                .iter()
                .all(|(p, old)| listing(p).ok().as_ref() == Some(old))
    }
    pub fn validate(&mut self, ledger: &Ledger) -> Vec<Reject> {
        let mut rejects = Vec::new();
        for row in &ledger.tasks {
            let name = id(row);
            if let Some(owner) = row["owner"].as_str().filter(|s| !s.is_empty())
                && !["lead", "concierge"].contains(&owner)
            {
                if let Some(stream) = owner.strip_prefix("chatgpt:") {
                    if self.streams.get(stream).is_none()
                        || (row["status"] != "done" && self.streams[stream]["state"] != "working")
                    {
                        rejects.push(Reject::new(name, "owner_unaddressable"));
                    }
                } else {
                    rejects.push(Reject::new(name, "owner_not_durable"));
                }
            }
            if let Some(owner) = row.get("execution_owner").filter(|v| !v.is_null())
                && owner
                    .as_str()
                    .is_none_or(|o| self.agents[o]["status"] != "running")
            {
                rejects.push(Reject::new(name, "execution_owner_not_live"));
            }
            if let Some(fence) = row.get("fence").filter(|v| fence_valid(v))
                && !self.receipt(fence["receipt_ref"].as_str().unwrap())
            {
                rejects.push(Reject::new(name, "fence_receipt"));
            }
        }
        rejects
    }
    fn receipt(&mut self, reference: &str) -> bool {
        let relative = reference.split('#').next().unwrap_or("");
        if relative.is_empty() || Path::new(relative).is_absolute() {
            return false;
        }
        let path = self.root.join(relative);
        let Ok(canonical) = path.canonicalize() else {
            return false;
        };
        if !canonical.starts_with(&self.root) {
            return false;
        }
        self.read(&canonical, relative).is_ok()
    }
    pub fn joins(&self, ledger: &Ledger) -> Vec<Reject> {
        let mut rejects = Vec::new();
        let rows: Vec<_> = ledger
            .tasks
            .iter()
            .filter(|r| r["status"] != "done")
            .collect();
        let timers: Vec<_> = rows
            .iter()
            .copied()
            .filter(|r| id(r).starts_with("timer:"))
            .collect();
        for row in &timers {
            if self.timers.iter().filter(|t| timer_match(row, t)).count() != 1 {
                rejects.push(Reject::new(id(row), "join_unmatched"));
            }
        }
        for (i, timer) in self.timers.iter().enumerate() {
            if timers.iter().filter(|r| timer_match(r, timer)).count() != 1 {
                rejects.push(Reject::new(format!("timers.json[{i}]"), "join_unmatched"));
            }
        }
        let queue_rows: Vec<_> = rows
            .iter()
            .copied()
            .filter(|r| id(r).starts_with("queue:"))
            .collect();
        for row in &queue_rows {
            let matches = self
                .queues
                .iter()
                .flat_map(|(name, items)| {
                    items
                        .iter()
                        .filter(|q| q["status"] != "done")
                        .map(move |q| (name, q))
                })
                .filter(|(name, q)| queue_match(row, name, q))
                .count();
            if matches != 1 {
                rejects.push(Reject::new(id(row), "join_unmatched"));
            }
        }
        for (name, items) in &self.queues {
            for q in items.iter().filter(|q| q["status"] != "done") {
                if queue_rows
                    .iter()
                    .filter(|r| queue_match(r, name, q))
                    .count()
                    != 1
                {
                    rejects.push(Reject::new(
                        format!("queues/{name}.jsonl#{}", q["id"]),
                        "join_unmatched",
                    ));
                }
            }
        }
        let stream_rows: Vec<_> = rows
            .iter()
            .copied()
            .filter(|r| id(r).starts_with("stream:"))
            .collect();
        for row in &stream_rows {
            let suffix = id(row).strip_prefix("stream:").unwrap();
            if self
                .streams
                .get(suffix)
                .is_none_or(|v| v["state"] == "done")
            {
                rejects.push(Reject::new(id(row), "join_unmatched"));
            }
            if self.streams[suffix]["state"] == "stopped"
                && (row["status"] != "paused" || row["owner"] != "lead")
            {
                rejects.push(Reject::new(id(row), "stopped_stream_not_paused"));
            }
        }
        for (name, stream) in self.streams.as_object().unwrap() {
            if stream["state"] != "done"
                && stream_rows
                    .iter()
                    .filter(|r| id(r).strip_prefix("stream:") == Some(name.as_str()))
                    .count()
                    != 1
            {
                rejects.push(Reject::new(
                    format!("chatgpt.json#{name}"),
                    "join_unmatched",
                ));
            }
        }
        rejects
    }
}
fn listing(path: &Path) -> std::io::Result<BTreeSet<PathBuf>> {
    match fs::read_dir(path) {
        Ok(entries) => entries
            .filter_map(|e| match e {
                Ok(e) if e.path().extension().is_some_and(|s| s == "jsonl") => Some(Ok(e.path())),
                Ok(_) => None,
                Err(e) => Some(Err(e)),
            })
            .collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(e) => Err(e),
    }
}
fn timer_match(row: &Value, timer: &Value) -> bool {
    row["owner"] == timer["to"]
        && row["due_at"] == timer["due"]
        && row["next_action"] == timer["text"]
        && row["interval_seconds"] == timer["interval"]
        && row.get("sender") == timer.get("from")
        && row.get("step_back") == timer.get("step_back")
}
fn queue_match(row: &Value, name: &str, item: &Value) -> bool {
    row["legacy_stream"] == name
        && id(row)
            .rsplit(':')
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            == item["id"].as_u64()
}
