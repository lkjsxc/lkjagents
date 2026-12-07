//! Read-only store observation and disposable file fixtures.
mod board_timers;
mod checkpoints;
mod files;
mod gemini;
mod inventory;
mod journals;
mod ledger;
mod model;
mod owner_posts;
mod provider_agents;
mod store_view;
mod task_inventory;
use crew_records::Vendor;
use crew_web::{
    dto::{Config, Failure, Snapshot, Source, SourceState, View, valid_name},
    hub::Hub,
};
use files::{Document, DocumentKind, Tail, now};
use model::{Model, STATUS_REFRESH};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
pub use store_view::{LockWait, LockWaits, StoreObserver};
pub struct FixtureObserver {
    model: Mutex<Model>,
    hub: Arc<Hub>,
}
impl FixtureObserver {
    pub async fn open(config: Config, root: PathBuf) -> Arc<Self> {
        let hub = Arc::new(Hub::new());
        let observer = Arc::new(Self {
            model: Mutex::new(Model::new(config, hub.clone())),
            hub,
        });
        let initial = observer.clone();
        let claude = root.join("claude-projects");
        let codex = root.join("codex-sessions");
        let initial_claude = claude.clone();
        let initial_codex = codex.clone();
        tokio::task::spawn_blocking(move || {
            let mut m = initial.model.lock().unwrap();
            discover(&mut m);
            poll_files(&mut m, true);
            resolve_records(&mut m, &initial_claude, &initial_codex);
            m.pace = codex_pace(&initial_codex);
            m.emit_derived();
        })
        .await
        .expect("initial observer read");
        let reader = observer.clone();
        let output = root.join("output");
        std::thread::Builder::new()
            .name("crew-observe".into())
            .spawn(move || {
                let mut scan = Instant::now();
                let mut tail = Instant::now();
                let mut emit = Instant::now();
                let mut pace = Instant::now();
                loop {
                    {
                        let mut m = reader.model.lock().unwrap();
                        if scan.elapsed() >= Duration::from_secs(1) {
                            discover(&mut m);
                            resolve_records(&mut m, &claude, &codex);
                            scan = Instant::now();
                        }
                        let tails = tail.elapsed() >= Duration::from_millis(500);
                        poll_files(&mut m, tails);
                        if tails {
                            poll_fixture_output(&mut m, &output);
                            tail = Instant::now();
                        }
                        if pace.elapsed() >= Duration::from_secs(10) {
                            m.pace = codex_pace(&codex);
                            pace = Instant::now();
                        }
                        if emit.elapsed() >= Duration::from_millis(500) {
                            m.emit_derived();
                            emit = Instant::now();
                        }
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            })
            .expect("observer thread");
        observer
    }
}
impl Source for FixtureObserver {
    fn ledger(&self, query: &crew_web::dto::LedgerRead) -> Result<Snapshot, Failure> {
        self.model.lock().unwrap().ledger_read(query)
    }
    fn ledger_owners(&self, query: &crew_web::dto::LedgerOwners) -> Result<Value, Failure> {
        self.model.lock().unwrap().ledger_owners(query)
    }
    fn snapshot(&self, view: &View) -> Result<Snapshot, Failure> {
        self.model.lock().unwrap().snapshot(view)
    }
    fn page(&self, view: &View, before: &str, limit: usize) -> Result<Snapshot, Failure> {
        self.model.lock().unwrap().page(view, before, limit)
    }
    fn item(&self, view: &View, key: &str) -> Result<Value, Failure> {
        self.model.lock().unwrap().item(view, key)
    }
    fn health(&self) -> Value {
        let m = self.model.lock().unwrap();
        let mut counts = std::collections::BTreeMap::<String, u64>::new();
        for source in m.sources().values() {
            *counts.entry(source.state.clone()).or_default() += 1;
        }
        json!({"generation":self.hub.generation,"seq":self.hub.seq(),"sources":counts})
    }
    fn hub(&self) -> Arc<Hub> {
        self.hub.clone()
    }
}
fn entries(path: &Path) -> Vec<PathBuf> {
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| !t.is_symlink()))
        .map(|e| e.path())
        .collect()
}
fn discover(m: &mut Model) {
    for (directory, prefix, tail) in [("mail", "mail:", 400), ("queues", "queuefile:", 0)] {
        let root = m.config.state_dir.join(directory);
        for path in entries(&root) {
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(name) = path
                .file_stem()
                .and_then(|n| n.to_str())
                .filter(|n| valid_name(n))
            else {
                continue;
            };
            let id = format!("{prefix}{name}");
            let label = format!("{directory}/{name}.jsonl");
            m.docs
                .entry(id)
                .or_insert_with(|| Document::new(path, label, DocumentKind::Rows { tail }));
        }
    }
}
fn poll_files(m: &mut Model, tails: bool) {
    let live = m.live_names();
    let open: BTreeSet<_> = m.hub.mailboxes().into_iter().collect();
    let mut ledger_changed = false;
    for (id, doc) in &mut m.docs {
        let cadence = if let Some(name) = id.strip_prefix("mail:") {
            if live.contains(name) || open.contains(name) {
                Duration::from_millis(500)
            } else {
                STATUS_REFRESH
            }
        } else {
            Duration::from_secs(1)
        };
        let change = doc.poll(cadence);
        if id == "ledger" && (change.data || change.status) {
            ledger_changed = true;
        }
        if change.replaced && id.starts_with("mail:") {
            m.hub.replaced(id);
        }
    }
    if ledger_changed {
        m.refresh_ledger();
    }
    if tails {
        poll_tail(&m.hub, "feed", &mut m.feed);
        for (name, tail) in &mut m.records {
            poll_tail(&m.hub, &format!("record:{name}"), tail);
        }
    }
}
fn poll_fixture_output(m: &mut Model, root: &Path) {
    for name in m.hub.screens() {
        if !m.native.contains_key(&name) {
            continue;
        }
        let mut source = SourceState::missing(format!("session:{name}/output"));
        source.read_at = Some(now());
        let path = root.join(format!("{name}.ansi"));
        match files::read_bounded(&path, 32768).and_then(|bytes| {
            String::from_utf8(bytes)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
        }) {
            Ok(ansi) => {
                source.state = "ok".into();
                if m.screens
                    .get(&name)
                    .is_none_or(|frame| frame["ansi"] != ansi)
                {
                    let frame = json!({"name":name,"captured_at":now(),"ansi":ansi,"source":"native_output"});
                    m.hub.screen(&name, frame.clone());
                    m.screens.insert(name.clone(), frame);
                }
            }
            Err(error) => {
                source.state = "unavailable".into();
                source.error = Some(error.to_string());
            }
        }
        m.screen_sources.insert(name, source);
    }
}
fn poll_tail(hub: &Hub, id: &str, tail: &mut Tail) {
    match tail.poll() {
        Ok((replaced, rows)) => {
            if replaced {
                hub.replaced(id);
            }
            for row in rows {
                hub.publish(id, "append", &model::key(&row["line"]), row);
            }
        }
        Err(error) => {
            if tail.source.state == "ok" {
                tail.source.state = "unavailable".into();
            }
            tail.source.error = Some(error);
        }
    }
}
fn resolve_records(m: &mut Model, claude: &Path, codex: &Path) {
    let bindings = m.document("fixture-bindings");
    m.native = bindings
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(name, _)| valid_name(name))
        .map(|(name, row)| (name.clone(), row.clone()))
        .collect();
    for (name, agent) in &m.native {
        let name = name.as_str();
        let Some(id) = agent
            .get("native_id")
            .and_then(Value::as_str)
            .filter(|s| valid_name(s))
        else {
            continue;
        };
        let vendor = match agent["provider"].as_str() {
            Some("claude") => Vendor::Claude,
            Some("codex") => Vendor::Codex,
            _ => continue,
        };
        if m.native_ids.get(name).is_some_and(|old| old == id) {
            continue;
        }
        let root = if vendor == Vendor::Claude {
            claude
        } else {
            codex
        };
        let Some(path) = resolve_path(root, vendor, id) else {
            continue;
        };
        let changed = m.native_ids.contains_key(name);
        if let Some(from) = m.native_ids.get(name) {
            m.hub.publish(&format!("record:{name}"),"append","0",json!({"line":0,"offset":0,"ts":now(),"kind":"session_change",
                "subtype":null,"uuid":null,"mail_id":null,"mail_from":null,"blocks":[{"type":"raw","json":{"from":from,"to":id}}],"bytes":0,"truncated":false}));
        }
        m.native_ids.insert(name.into(), id.into());
        let label = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned();
        let mut tail = Tail::new(path, label, Some(vendor));
        poll_tail(&m.hub, &format!("record:{name}"), &mut tail);
        if changed {
            if tail.total as usize > tail.rows.len() {
                m.hub.replaced(&format!("record:{name}"));
            } else {
                for row in &tail.rows {
                    m.hub.publish(
                        &format!("record:{name}"),
                        "append",
                        &model::key(&row["line"]),
                        row.clone(),
                    );
                }
            }
        }
        m.records.insert(name.into(), tail);
    }
}
fn resolve_path(root: &Path, vendor: Vendor, id: &str) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    match vendor {
        Vendor::Claude => {
            for project in entries(root) {
                let path = project.join(format!("{id}.jsonl"));
                if fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
                    candidates.push(path);
                }
            }
        }
        Vendor::Codex => {
            for day in days(root) {
                for path in entries(&day) {
                    if path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                        n.starts_with("rollout-") && n.ends_with(&format!("-{id}.jsonl"))
                    }) {
                        candidates.push(path);
                    }
                }
            }
        }
        Vendor::ClaudeApi | Vendor::ClaudeStream | Vendor::Antigravity => return None,
    }
    candidates.sort_by_key(|p| fs::metadata(p).and_then(|m| m.modified()).ok());
    candidates.pop()
}
fn days(root: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for year in entries(root) {
        for month in entries(&year) {
            paths.extend(entries(&month).into_iter().filter(|p| p.is_dir()));
        }
    }
    paths.sort();
    paths
}
fn codex_pace(root: &Path) -> Value {
    use std::io::{Read, Seek, SeekFrom};
    let mut paths = Vec::new();
    for day in days(root).into_iter().rev().take(2) {
        paths.extend(entries(&day).into_iter().filter(|p| {
            p.file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.starts_with("rollout-") && s.ends_with(".jsonl"))
        }));
    }
    paths.sort_by_key(|p| fs::metadata(p).and_then(|m| m.modified()).ok());
    for path in paths.into_iter().rev().take(4) {
        let Ok(mut file) = files::open(&path) else {
            continue;
        };
        let Ok(len) = file.metadata().map(|m| m.len()) else {
            continue;
        };
        if file
            .seek(SeekFrom::Start(len.saturating_sub(400_000)))
            .is_err()
        {
            continue;
        }
        let mut bytes = Vec::new();
        if std::io::Read::by_ref(&mut file)
            .take(400_000)
            .read_to_end(&mut bytes)
            .is_err()
        {
            continue;
        }
        for line in bytes.split(|b| *b == b'\n').rev() {
            let Ok(v) = serde_json::from_slice::<Value>(line) else {
                continue;
            };
            let Some(p) = v.pointer("/payload/rate_limits/primary") else {
                continue;
            };
            let (Some(used), Some(window), Some(reset)) = (
                p["used_percent"].as_f64(),
                p["window_minutes"].as_f64(),
                p["resets_at"].as_f64(),
            ) else {
                continue;
            };
            if window <= 0. {
                continue;
            }
            let elapsed = (1.
                - (reset - chrono::Utc::now().timestamp_millis() as f64 / 1000.) / (window * 60.))
                .clamp(0., 1.);
            let pace = elapsed * 100.;
            return json!({"used_percent":used,"pace_percent":(pace*10.).round()/10.,"ahead":((used-pace)*10.).round()/10.,"resets_at":p["resets_at"]});
        }
    }
    Value::Null
}
