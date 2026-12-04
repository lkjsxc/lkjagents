//! A generated, disposable contract simulator for the owner Post UI.
//!
//! The explicit `ui post-fixture` command opens the simulator. Ordinary `ui --config` uses the
//! GET/HEAD guard and leaves the Post capability disabled.
use crate::{
    dto::{Config, Failure, Snapshot, Source, SourceState, View},
    guard::{Policy, rejection, security_headers},
    hub::Hub,
};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const MARKER: &str = "crew-post-fixture-v1\n";
const MAX_POSTS: usize = 512;
const MAX_ATTEMPTS: usize = 4096;
const MAX_TEXT: usize = 64 * 1024;
const MAX_JSON: u64 = 8 * 1024 * 1024;

/// One chat timeline message: an owner message or an independent concierge message.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct PostRow {
    pub id: u64,
    pub from: String,
    pub key: String,
    pub at: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_at: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
struct Handoff {
    post_id: u64,
    key: String,
    mail_id: String,
    body_sha256: String,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
struct Journal {
    version: u8,
    next_id: u64,
    posts: Vec<PostRow>,
    handoffs: Vec<Handoff>,
}
impl Default for Journal {
    fn default() -> Self {
        Self {
            version: 1,
            next_id: 1,
            posts: Vec::new(),
            handoffs: Vec::new(),
        }
    }
}
#[derive(Clone, Debug, Deserialize, Serialize)]
struct Attempt {
    key: String,
    body_sha256: String,
    status: u16,
    accepted: bool,
}
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Observations {
    attempts: Vec<Attempt>,
    posts: usize,
    unique_keys: usize,
    handoffs: usize,
    conflicts: u64,
    denied: u64,
}
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Mode {
    #[default]
    Accept,
    Unavailable,
    Expired,
    Reject,
    Delay,
    LostAfterAccept,
    DuplicateHandoff,
}
fn default_delay() -> u64 {
    11_000
}
fn ok_state() -> String {
    "ok".into()
}
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Control {
    revision: u64,
    #[serde(default)]
    mode: Mode,
    #[serde(default = "default_delay")]
    delay_ms: u64,
    #[serde(default)]
    rows: Vec<PostRow>,
    #[serde(default = "ok_state")]
    source_state: String,
}
#[derive(Clone)]
struct Data {
    journal: Journal,
    observations: Observations,
    control: Control,
    source: SourceState,
    control_bad: bool,
    last_fresh: Instant,
}
struct Fixture {
    root: PathBuf,
    base: Arc<dyn Source>,
    token: String,
    data: Mutex<Data>,
}
#[derive(Clone)]
struct Admission {
    fixture: Arc<Fixture>,
    policy: Policy,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Submission {
    key: String,
    text: String,
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}
fn digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}
fn fixture_error() -> Failure {
    Failure::new(503, "Synthetic Post fixture is unavailable")
}

/// Require a real descendant, rejecting symlinks and lexical traversal before opening anything.
fn descendant(root: &Path, path: &Path, required: bool) -> Result<(), String> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| "fixture path escapes its root")?;
    let mut current = root.to_path_buf();
    let components: Vec<_> = relative.components().collect();
    for (i, component) in components.iter().enumerate() {
        let Component::Normal(name) = component else {
            return Err("fixture path is not canonical".into());
        };
        current.push(name);
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err("fixture symlink refused".into());
            }
            Ok(meta) if i + 1 < components.len() && !meta.is_dir() => {
                return Err("fixture parent is not a directory".into());
            }
            Ok(_) => (),
            Err(e)
                if !required
                    && i + 1 == components.len()
                    && e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err("fixture path is missing".into()),
        }
    }
    Ok(())
}
fn regular(root: &Path, path: &Path, required: bool) -> Result<(), String> {
    descendant(root, path, required)?;
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => Ok(()),
        Err(e) if !required && e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        _ => Err("fixture input is not a regular file".into()),
    }
}
fn check_tree(root: &Path, path: &Path) -> Result<(), String> {
    descendant(root, path, true)?;
    let mut stack = vec![path.to_path_buf()];
    let mut count = 0;
    while let Some(path) = stack.pop() {
        count += 1;
        if count > 10_000 {
            return Err("fixture input inventory is too large".into());
        }
        let meta = fs::symlink_metadata(&path).map_err(|_| "fixture inventory failed")?;
        if meta.file_type().is_symlink() {
            return Err("fixture symlink refused".into());
        }
        if meta.is_dir() {
            for entry in fs::read_dir(&path).map_err(|_| "fixture inventory failed")? {
                stack.push(entry.map_err(|_| "fixture inventory failed")?.path());
            }
        } else if !meta.is_file() {
            return Err("fixture special file refused".into());
        }
    }
    Ok(())
}
/// Refuse unmarked roots and external inputs before the disposable observer starts.
pub fn validate_observer(root: &Path, config_path: &Path) -> Result<Config, String> {
    validate_inputs(
        root,
        config_path,
        ".crew-observe-fixture",
        "crew-observe-fixture-v1\n",
    )
}

fn validate_inputs(
    root: &Path,
    config_path: &Path,
    marker: &str,
    contents: &str,
) -> Result<Config, String> {
    if !root.is_absolute() {
        return Err("fixture root must be absolute".into());
    }
    let canonical = root.canonicalize().map_err(|_| "fixture root is missing")?;
    if canonical != root
        || !fs::symlink_metadata(root)
            .map_err(|_| "fixture root is missing")?
            .is_dir()
    {
        return Err("fixture root must be a canonical directory".into());
    }
    let marker = root.join(marker);
    regular(root, &marker, true)?;
    if fs::metadata(&marker)
        .map_err(|_| "fixture marker missing")?
        .len()
        != contents.len() as u64
        || fs::read_to_string(marker).map_err(|_| "fixture marker missing")? != contents
    {
        return Err("generated fixture marker is required".into());
    }
    regular(root, config_path, true)?;
    let config = Config::load(config_path)?;
    if config.owner_post.is_some() {
        return Err("fixtures cannot enable live owner Post".into());
    }
    if config.reports_dir.is_some() || config.ui_tabs_dir.is_some() {
        return Err("fixtures cannot enable Files and Tabs".into());
    }
    let port = config.listen.port();
    if port == 0 || port == 28080 || (28140..=28152).contains(&port) {
        return Err("fixture requires a fresh nonreserved loopback port".into());
    }
    let host = format!("127.0.0.1:{port}");
    let hosts: BTreeSet<_> = config.allowed_hosts.iter().cloned().collect();
    let origins: BTreeSet<_> = config.allowed_origins.iter().cloned().collect();
    let paired: BTreeSet<_> = hosts.iter().map(|h| format!("http://{h}")).collect();
    // Extra explicitly listed loopback endpoints are only for the DOM gate's transparent counting proxy.
    if !hosts.contains(&host)
        || hosts.len() != config.allowed_hosts.len()
        || origins.len() != config.allowed_origins.len()
        || origins != paired
        || hosts.iter().any(|h| {
            let Some(p) = h
                .strip_prefix("127.0.0.1:")
                .and_then(|p| p.parse::<u16>().ok())
            else {
                return true;
            };
            p == 0 || p == 28080 || (28140..=28152).contains(&p) || *h != format!("127.0.0.1:{p}")
        })
    {
        return Err(
            "fixture Host and Origin must be exact paired nonreserved loopback endpoints".into(),
        );
    }
    for path in [
        &config.state_dir,
        &root.join("claude-projects"),
        &root.join("codex-sessions"),
        &root.join("output"),
    ] {
        check_tree(root, path)?;
    }
    Ok(config)
}

pub fn validate(root: &Path, config_path: &Path) -> Result<(PathBuf, Config), String> {
    let config = validate_inputs(root, config_path, ".crew-post-fixture", MARKER)?;
    for name in [
        "post-journal.json",
        "post-observations.json",
        "post-page-token.json",
    ] {
        regular(root, &root.join(name), false)?;
    }
    regular(root, &root.join("post-control.json"), true)?;
    Ok((root.to_owned(), config))
}
fn read_json<T: DeserializeOwned>(root: &Path, name: &str) -> Result<T, String> {
    let path = root.join(name);
    regular(root, &path, true)?;
    if fs::metadata(&path)
        .map_err(|_| "fixture input missing")?
        .len()
        > MAX_JSON
    {
        return Err("fixture JSON exceeds its budget".into());
    }
    serde_json::from_slice(&fs::read(path).map_err(|_| "fixture input read failed")?)
        .map_err(|_| "fixture JSON is malformed".into())
}
/// One replaceable synthetic document, not a Core transaction or native-mail receipt.
fn save_json<T: Serialize>(root: &Path, name: &str, value: &T) -> Result<(), String> {
    let path = root.join(name);
    regular(root, &path, false)?;
    let bytes = serde_json::to_vec(value).map_err(|_| "fixture serialization failed")?;
    if bytes.len() as u64 > MAX_JSON {
        return Err("fixture JSON exceeds its budget".into());
    }
    let tmp = root.join(format!(".{name}.{}.tmp", crate::probe::nonce()));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|_| "fixture temporary write failed")?;
        file.write_all(&bytes)
            .and_then(|_| file.sync_all())
            .map_err(|_| "fixture write failed")?;
        fs::rename(&tmp, &path).map_err(|_| "fixture replacement failed")?;
        fs::File::open(root)
            .and_then(|f| f.sync_all())
            .map_err(|_| "fixture directory sync failed")?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}
fn validate_row(row: &PostRow) -> Result<(), String> {
    if row.id == 0
        || row.id >= 9_007_199_254_740_991
        || row.key.is_empty()
        || row.key.len() > 128
        || row.text.len() > MAX_TEXT
        || chrono::DateTime::parse_from_rfc3339(&row.at).is_err()
        || !matches!(row.from.as_str(), "owner" | "concierge")
        || (row.from == "concierge" && row.read_at.is_some())
    {
        return Err("invalid synthetic Post row".into());
    }
    Ok(())
}
fn validate_journal(journal: &Journal) -> Result<(), String> {
    if journal.version != 1
        || journal.posts.len() > MAX_POSTS
        || journal.handoffs.len() > MAX_POSTS * 2
    {
        return Err("invalid synthetic Post journal".into());
    }
    let mut ids = BTreeSet::new();
    let mut keys = BTreeSet::new();
    for row in &journal.posts {
        validate_row(row)?;
        if !ids.insert(row.id) || !keys.insert(row.key.as_str()) {
            return Err("duplicate synthetic Post identity".into());
        }
    }
    if journal.next_id == 0
        || journal.next_id <= journal.posts.iter().map(|r| r.id).max().unwrap_or(0)
    {
        return Err("invalid synthetic receipt sequence".into());
    }
    for handoff in &journal.handoffs {
        if !journal.posts.iter().any(|r| {
            r.id == handoff.post_id
                && r.key == handoff.key
                && digest(&r.text) == handoff.body_sha256
                && handoff.mail_id == format!("fixture-post-{}", r.id)
        }) {
            return Err("orphan synthetic handoff".into());
        }
    }
    Ok(())
}
fn validate_control(control: &Control) -> Result<(), String> {
    if control.rows.len() > MAX_POSTS
        || control.delay_ms > 15_000
        || !matches!(
            control.source_state.as_str(),
            "ok" | "stale" | "unavailable"
        )
    {
        return Err("invalid synthetic Post control".into());
    }
    let mut ids = BTreeSet::new();
    for row in &control.rows {
        validate_row(row)?;
        if !ids.insert(row.id) {
            return Err("duplicate control row".into());
        }
    }
    Ok(())
}
fn merge_rows(journal: &mut Journal, rows: &[PostRow]) -> Result<Vec<PostRow>, String> {
    let mut changed = Vec::new();
    for row in rows {
        if let Some(old) = journal.posts.iter_mut().find(|old| old.id == row.id) {
            if old.from != row.from
                || old.key != row.key
                || old.at != row.at
                || old.text != row.text
            {
                return Err("synthetic original Post text and identity are immutable".into());
            }
            if old != row {
                *old = row.clone();
                changed.push(row.clone());
            }
        } else {
            journal.posts.push(row.clone());
            changed.push(row.clone());
        }
        journal.next_id = journal.next_id.max(row.id + 1);
    }
    journal.posts.sort_by_key(|r| r.id);
    validate_journal(journal)?;
    Ok(changed)
}
fn counts(data: &mut Data) {
    data.observations.posts = data.journal.posts.len();
    data.observations.unique_keys = data
        .journal
        .posts
        .iter()
        .map(|r| &r.key)
        .collect::<BTreeSet<_>>()
        .len();
    data.observations.handoffs = data.journal.handoffs.len();
}
impl Fixture {
    fn open(root: &Path, base: Arc<dyn Source>) -> Result<Arc<Self>, String> {
        let control: Control = read_json(root, "post-control.json")?;
        validate_control(&control)?;
        let mut journal = if root.join("post-journal.json").exists() {
            read_json(root, "post-journal.json")?
        } else {
            Journal::default()
        };
        validate_journal(&journal)?;
        merge_rows(&mut journal, &control.rows)?;
        let observations: Observations = if root.join("post-observations.json").exists() {
            read_json(root, "post-observations.json")?
        } else {
            Observations::default()
        };
        if observations.attempts.len() > MAX_ATTEMPTS {
            return Err("fixture attempt history is full".into());
        }
        let stamp = now();
        let source = SourceState {
            label: "Synthetic owner Posts".into(),
            state: control.source_state.clone(),
            read_at: Some(stamp.clone()),
            changed_at: Some(stamp),
            error: None,
        };
        let token: String = if root.join("post-page-token.json").exists() {
            read_json(root, "post-page-token.json")?
        } else {
            let token = crate::probe::nonce();
            save_json(root, "post-page-token.json", &token)?;
            token
        };
        if token.len() != 32 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("invalid synthetic page token".into());
        }
        let mut data = Data {
            journal,
            observations,
            control,
            source,
            control_bad: false,
            last_fresh: Instant::now(),
        };
        counts(&mut data);
        save_json(root, "post-journal.json", &data.journal)?;
        save_json(root, "post-observations.json", &data.observations)?;
        Ok(Arc::new(Self {
            root: root.to_path_buf(),
            base,
            token,
            data: Mutex::new(data),
        }))
    }
    fn refresh(&self) -> Result<(), String> {
        let result = read_json::<Control>(&self.root, "post-control.json").and_then(|c| {
            validate_control(&c)?;
            Ok(c)
        });
        let mut data = self.data.lock().unwrap();
        let control = match result {
            Ok(c) => c,
            Err(_) => {
                if !data.control_bad {
                    data.control_bad = true;
                    data.source.state = "malformed".into();
                    data.source.error = Some("Synthetic fixture control is malformed".into());
                    self.base
                        .hub()
                        .publish("posts", "status", "posts", json!(data.source));
                }
                return Err("fixture control unavailable".into());
            }
        };
        if !data.control_bad && data.control == control {
            // A successful unchanged read is fresh too. Bound freshness-only SSE patches without rewriting
            // receipts, observations, changed_at, or an intentionally stale/unavailable scenario.
            if control.source_state == "ok" && data.last_fresh.elapsed() >= Duration::from_secs(10)
            {
                data.source.read_at = Some(now());
                data.last_fresh = Instant::now();
                self.base
                    .hub()
                    .publish("posts", "status", "posts", json!(data.source));
            }
            return Ok(());
        }
        if control.revision < data.control.revision {
            return Err("fixture control revision went backwards".into());
        }
        let mut next = data.clone();
        let changed = merge_rows(&mut next.journal, &control.rows)?;
        next.control = control;
        next.control_bad = false;
        next.source.state = next.control.source_state.clone();
        next.source.error = None;
        next.source.read_at = Some(now());
        next.source.changed_at = next.source.read_at.clone();
        next.last_fresh = Instant::now();
        counts(&mut next);
        save_json(&self.root, "post-journal.json", &next.journal)?;
        save_json(&self.root, "post-observations.json", &next.observations)?;
        *data = next;
        for row in changed {
            self.base
                .hub()
                .publish("posts", "upsert", &row.id.to_string(), json!(row));
        }
        self.base
            .hub()
            .publish("posts", "status", "posts", json!(data.source));
        Ok(())
    }
    fn snapshot_window(&self, before: Option<u64>, limit: usize) -> Snapshot {
        let data = self.data.lock().unwrap();
        let mut rows: Vec<_> = data
            .journal
            .posts
            .iter()
            .rev()
            .filter(|r| before.is_none_or(|n| r.id < n))
            .take(limit)
            .cloned()
            .collect();
        rows.reverse();
        let hub = self.base.hub();
        Snapshot {
            generation: hub.generation.clone(),
            seq: hub.seq(),
            taken_at: now(),
            view: "posts".into(),
            name: None,
            sources: BTreeMap::from([("posts".into(), data.source.clone())]),
            data: json!({"posts":rows,"total":data.journal.posts.len()}),
        }
    }
    fn deny(&self) {
        let mut data = self.data.lock().unwrap();
        data.observations.denied += 1;
        let _ = save_json(&self.root, "post-observations.json", &data.observations);
    }
    fn record_error(&self, submission: &Submission, status: u16) -> Result<(), Failure> {
        let mut data = self.data.lock().unwrap();
        if data.observations.attempts.len() >= MAX_ATTEMPTS {
            return Err(fixture_error());
        }
        data.observations.attempts.push(Attempt {
            key: submission.key.clone(),
            body_sha256: digest(&submission.text),
            status,
            accepted: false,
        });
        if status == 409 {
            data.observations.conflicts += 1;
        }
        save_json(&self.root, "post-observations.json", &data.observations)
            .map_err(|_| fixture_error())
    }
    fn accept(&self, submission: Submission, mode: Mode) -> Result<Value, Failure> {
        let mut data = self.data.lock().unwrap();
        if data.observations.attempts.len() >= MAX_ATTEMPTS {
            return Err(fixture_error());
        }
        if let Some(old) = data
            .journal
            .posts
            .iter()
            .find(|row| row.from == "owner" && row.key == submission.key)
            && old.text != submission.text
        {
            drop(data);
            self.record_error(&submission, 409)?;
            return Err(Failure::new(
                409,
                "This key already belongs to different text",
            ));
        }
        let mut next = data.clone();
        let mut created = false;
        let row = if let Some(old) = next
            .journal
            .posts
            .iter()
            .find(|row| row.from == "owner" && row.key == submission.key)
        {
            old.clone()
        } else {
            if next.journal.posts.len() >= MAX_POSTS {
                return Err(Failure::new(507, "Synthetic Post fixture is full"));
            }
            let id = next.journal.next_id;
            let row = PostRow {
                id,
                from: "owner".into(),
                key: submission.key,
                at: now(),
                text: submission.text,
                read_at: None,
            };
            let handoff = Handoff {
                post_id: id,
                key: row.key.clone(),
                mail_id: format!("fixture-post-{id}"),
                body_sha256: digest(&row.text),
            };
            next.journal.next_id += 1;
            next.journal.posts.push(row.clone());
            next.journal.handoffs.push(handoff.clone());
            // Intentional counterexample: a card deduplicates while this independent witness sees two handoffs.
            if mode == Mode::DuplicateHandoff {
                next.journal.handoffs.push(handoff);
            }
            created = true;
            row
        };
        next.observations.attempts.push(Attempt {
            key: row.key.clone(),
            body_sha256: digest(&row.text),
            status: 200,
            accepted: true,
        });
        next.source.read_at = Some(now());
        next.source.changed_at = next.source.read_at.clone();
        next.last_fresh = Instant::now();
        counts(&mut next);
        validate_journal(&next.journal).map_err(|_| fixture_error())?;
        save_json(&self.root, "post-journal.json", &next.journal).map_err(|_| fixture_error())?;
        // An observation write failure can lose the response, but the persisted receipt remains retryable.
        *data = next;
        save_json(&self.root, "post-observations.json", &data.observations)
            .map_err(|_| fixture_error())?;
        if created {
            self.base
                .hub()
                .publish("posts", "upsert", &row.id.to_string(), json!(row));
        }
        Ok(json!({"id":row.id,"at":row.at}))
    }
}
impl Source for Fixture {
    fn inventory(
        &self,
        view: &View,
        query: &crate::dto::InventoryRead,
    ) -> Result<Snapshot, Failure> {
        self.base.inventory(view, query)
    }
    fn ledger(&self, query: &crate::dto::LedgerRead) -> Result<Snapshot, Failure> {
        self.base.ledger(query)
    }
    fn ledger_owners(&self, query: &crate::dto::LedgerOwners) -> Result<Value, Failure> {
        self.base.ledger_owners(query)
    }
    fn capabilities(&self) -> Value {
        json!({"owner_post":true,"page_token":self.token})
    }
    fn snapshot(&self, view: &View) -> Result<Snapshot, Failure> {
        if view.kind == "posts" {
            Ok(self.snapshot_window(None, 50))
        } else {
            self.base.snapshot(view)
        }
    }
    fn page(&self, view: &View, before: &str, limit: usize) -> Result<Snapshot, Failure> {
        if view.kind != "posts" {
            return self.base.page(view, before, limit);
        }
        let before = before
            .parse::<u64>()
            .map_err(|_| Failure::new(400, "invalid Post cursor"))?;
        Ok(self.snapshot_window(Some(before), limit))
    }
    fn item(&self, view: &View, key: &str) -> Result<Value, Failure> {
        if view.kind != "posts" {
            return self.base.item(view, key);
        }
        let id = key
            .parse::<u64>()
            .map_err(|_| Failure::new(404, "not found"))?;
        self.data
            .lock()
            .unwrap()
            .journal
            .posts
            .iter()
            .find(|r| r.id == id)
            .map(|r| json!(r))
            .ok_or_else(|| Failure::new(404, "not found"))
    }
    fn health(&self) -> Value {
        self.base.health()
    }
    fn hub(&self) -> Arc<Hub> {
        self.base.hub()
    }
}
fn header_text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|h| h.to_str().ok())
}
async fn fixture_guard(State(state): State<Admission>, request: Request, next: Next) -> Response {
    let is_post = request.method() == Method::POST && request.uri().path() == "/api/posts";
    let method = if is_post {
        &Method::GET
    } else {
        request.method()
    };
    let mut refused = rejection(
        &state.policy,
        method,
        request.uri().path(),
        request.headers(),
    );
    if is_post {
        let h = request.headers();
        let expected_origin = format!("http://{}", header_text(h, "host").unwrap_or(""));
        if header_text(h, "origin") != Some(expected_origin.as_str())
            || header_text(h, "sec-fetch-site") != Some("same-origin")
            || header_text(h, "x-crew-page-token") != Some(state.fixture.token.as_str())
        {
            refused = Some(StatusCode::FORBIDDEN);
        } else if !header_text(h, "content-type")
            .is_some_and(|v| v.split(';').next() == Some("application/json"))
        {
            refused = Some(StatusCode::UNSUPPORTED_MEDIA_TYPE);
        }
    }
    let path = request.uri().path().to_owned();
    let mut response = match refused {
        Some(status) => {
            state.fixture.deny();
            let mut response =
                Failure::new(status.as_u16(), "Synthetic fixture request rejected").into_response();
            if status == StatusCode::METHOD_NOT_ALLOWED {
                response
                    .headers_mut()
                    .insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
            }
            response
        }
        None => next.run(request).await,
    };
    security_headers(response.headers_mut());
    if path.starts_with("/api/") {
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static(if path == "/api/events" {
                "no-store, no-cache, no-transform"
            } else {
                "no-store"
            }),
        );
    }
    response
}
async fn submit(
    State(fixture): State<Arc<Fixture>>,
    Json(submission): Json<Submission>,
) -> Response {
    if submission.key.is_empty()
        || submission.key.len() > 128
        || submission.text.trim().is_empty()
        || submission.text.len() > MAX_TEXT
    {
        return Failure::new(400, "A key and nonempty text are required").into_response();
    }
    if fixture.refresh().is_err() {
        return fixture_error().into_response();
    }
    let (mode, delay_ms) = {
        let data = fixture.data.lock().unwrap();
        (data.control.mode, data.control.delay_ms)
    };
    let failure = match mode {
        Mode::Unavailable => Some((503, "Synthetic service is unavailable")),
        Mode::Expired => Some((401, "Synthetic sign-in expired")),
        Mode::Reject => Some((409, "Synthetic post rejected")),
        _ => None,
    };
    if let Some((status, message)) = failure {
        return match fixture.record_error(&submission, status) {
            Ok(()) => Failure::new(status, message).into_response(),
            Err(e) => e.into_response(),
        };
    }
    if mode == Mode::Delay {
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
    }
    match fixture.accept(submission, mode) {
        Ok(_) if mode == Mode::LostAfterAccept => {
            // The receipt is already in the journal. Expose a short response then close with a body error.
            let chunks: [Result<Bytes, std::io::Error>; 2] = [
                Ok(Bytes::from_static(b"{")),
                Err(std::io::Error::other("synthetic response loss")),
            ];
            let mut response = Response::new(Body::from_stream(futures_util::stream::iter(chunks)));
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            response
        }
        Ok(receipt) => Json(receipt).into_response(),
        Err(error) => error.into_response(),
    }
}
pub async fn serve(
    config: &Config,
    root: &Path,
    base: Arc<dyn Source>,
) -> Result<(), (i32, String)> {
    let fixture = Fixture::open(root, base).map_err(|e| (2, e))?;
    let listener = crate::bind(config.listen).await?;
    let reads = crate::server::router(fixture.clone());
    let writes = Router::new()
        .route("/api/posts", post(submit))
        .layer(DefaultBodyLimit::max(MAX_TEXT * 6 + 1024))
        .with_state(fixture.clone());
    let admission = Admission {
        fixture: fixture.clone(),
        policy: config.policy(),
    };
    let app = reads
        .merge(writes)
        .layer(middleware::from_fn_with_state(admission, fixture_guard));
    let poll = fixture.clone();
    let polling = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let _ = poll.refresh();
        }
    });
    let result = axum::serve(listener, app)
        .await
        .map_err(|e| (1, e.to_string()));
    polling.abort();
    result
}
