use crate::files::{Document, DocumentKind, RecordHead, Tail, now};
use chrono::DateTime;
use crew_web::{
    dto::{Config, Failure, InventoryRead, LedgerOwners, LedgerRead, Snapshot, SourceState, View},
    hub::Hub,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
    time::Duration,
};

pub(crate) const STATUS_REFRESH: Duration = Duration::from_secs(10);
// Leave room for the slowest poll, status publication and scheduling jitter.
const SOURCE_STALE_AFTER: Duration = STATUS_REFRESH.saturating_add(Duration::from_secs(5));

pub struct Model {
    pub config: Config,
    pub hub: Arc<Hub>,
    pub docs: BTreeMap<String, Document>,
    pub feed: Tail,
    pub records: BTreeMap<String, Tail>,
    pub native_ids: HashMap<String, String>,
    pub journal_sources: BTreeMap<String, SourceState>,
    pub journal_heads: BTreeMap<String, RecordHead>,
    pub store_mode: bool,
    pub native: BTreeMap<String, Value>,
    pub seat_models: BTreeMap<String, (String, String)>,
    pub holder_evidence: BTreeMap<String, Value>,
    pub delegated: BTreeMap<String, usize>,
    pub wait_reasons: BTreeMap<String, String>,
    /// Core model policy joined with what each agent runs (`crew_store::model_policy::summary`).
    pub model_states: BTreeMap<String, Value>,
    pub screens: HashMap<String, Value>,
    pub screen_sources: HashMap<String, SourceState>,
    pub rows: HashMap<String, BTreeMap<String, Value>>,
    pub statuses: BTreeMap<String, SourceState>,
    pub pace: Value,
    pub ledger: crate::ledger::Ledger,
    /// The complete queue:/timer: namespace has independent acceptance from Ledger.
    pub task_inventory: crate::ledger::Ledger,
    gemini: crate::gemini::Runs,
}
pub(crate) struct AgentMetadata {
    pub registry: Option<Value>,
    pub native: Option<Value>,
}

pub(crate) fn full_agent_text(registry: Option<&Value>, key: &str) -> Result<Value, Failure> {
    let field = if key == "assignment" {
        "task"
    } else {
        "summary"
    };
    let text = registry
        .and_then(|row| row[field].as_str())
        .ok_or_else(|| Failure::new(404, "not found"))?;
    let value = json!({"text":text,"bytes":text.len(),"truncated":false});
    if value.to_string().len() > crate::files::ITEM_LIMIT {
        return Err(Failure::new(413, "item exceeds 8 MB"));
    }
    Ok(value)
}

fn object(value: &Value) -> BTreeMap<String, Value> {
    value
        .as_object()
        .map(|o| o.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default()
}
pub fn key(value: &Value) -> String {
    value
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| value.to_string())
}
impl Model {
    pub fn new(config: Config, hub: Arc<Hub>) -> Self {
        let root = &config.state_dir;
        let mut docs = BTreeMap::new();
        for (id, path, kind) in [
            ("registry", "agents.json", DocumentKind::Json),
            ("streams", "chatgpt.json", DocumentKind::Json),
            ("capacity", "capacity.json", DocumentKind::Json),
            ("timers", "timers.json", DocumentKind::Json),
            ("ledger", "migration/task-ledger.json", DocumentKind::Json),
            ("hold", "HOLD", DocumentKind::Exists),
            (
                "fixture-bindings",
                "native-sessions.json",
                DocumentKind::Json,
            ),
        ] {
            docs.insert(id.into(), Document::new(root.join(path), path.into(), kind));
        }
        Self {
            feed: Tail::new(root.join("feed.log"), "feed.log".into(), None),
            gemini: crate::gemini::Runs::new(root.join("gemini")),
            config,
            hub,
            docs,
            records: BTreeMap::new(),
            native_ids: HashMap::new(),
            journal_sources: BTreeMap::new(),
            journal_heads: BTreeMap::new(),
            store_mode: false,
            native: BTreeMap::new(),
            seat_models: BTreeMap::new(),
            holder_evidence: BTreeMap::new(),
            delegated: BTreeMap::new(),
            wait_reasons: BTreeMap::new(),
            model_states: BTreeMap::new(),
            screens: HashMap::new(),
            screen_sources: HashMap::new(),
            rows: HashMap::new(),
            statuses: BTreeMap::new(),
            pace: Value::Null,
            ledger: crate::ledger::Ledger::default(),
            task_inventory: crate::ledger::Ledger::default(),
        }
    }
    pub fn refresh_ledger(&mut self) {
        let Some(doc) = self.docs.get_mut("ledger") else {
            return;
        };
        if doc.state.state != "ok" {
            return;
        }
        match self.ledger.replace(&doc.value) {
            Ok(true) => {
                doc.state.changed_at = Some(now());
                // The source cut and its invalidation are published under the same model lock.
                self.hub
                    .publish("ledger", "upsert", "_meta", json!({"rev":self.ledger.rev}));
            }
            Ok(false) => {}
            Err(error) => {
                doc.state.state = "malformed".into();
                doc.state.error = Some(error);
            }
        }
    }
    pub fn refresh_task_inventory(&mut self, identity_error: Option<&str>) {
        let Some(doc) = self.docs.get_mut("task-inventory") else {
            return;
        };
        if doc.state.state != "ok" {
            return;
        }
        // Namespace membership comes from the same SQL cut's generated ID.
        // An inconsistent relevant row rejects the whole candidate, never a row.
        let accepted = match identity_error {
            Some(error) => Err(error.to_owned()),
            None => self.task_inventory.replace(&doc.value),
        };
        match accepted {
            Ok(true) => {
                doc.state.changed_at = Some(now());
                for view in ["queues", "timers"] {
                    self.hub.publish(
                        view,
                        "upsert",
                        "_meta",
                        json!({"rev":self.task_inventory.rev}),
                    );
                }
            }
            Ok(false) => {}
            Err(error) => {
                doc.state.state = "malformed".into();
                doc.state.error = Some(error);
            }
        }
    }
    pub fn document(&self, id: &str) -> Value {
        self.docs
            .get(id)
            .map(|d| d.value.clone())
            .unwrap_or(Value::Null)
    }
    pub fn live_names(&self) -> BTreeSet<String> {
        self.docs
            .get("registry")
            .and_then(|doc| doc.value.as_object())
            .into_iter()
            .flatten()
            .filter(|(name, agent)| crew_web::dto::valid_name(name) && agent["status"] == "running")
            .map(|(name, _)| name.clone())
            .collect()
    }
    pub fn mailbox_names(&self) -> Vec<String> {
        self.docs
            .keys()
            .filter_map(|k| k.strip_prefix("mail:").map(str::to_owned))
            .collect()
    }
    pub fn mail_info(&self, name: &str) -> Value {
        self.docs
            .get(&format!("mail:{name}"))
            .map(|doc| {
                let unread = doc.unread;
                json!({"unread":unread,"total":doc.total})
            })
            .unwrap_or(Value::Null)
    }
    pub fn agent(&self, name: &str) -> Option<Value> {
        let fixture = self.records.get(name).and_then(Tail::head);
        self.agent_with_record(
            name,
            self.journal_heads.get(name).or(fixture.as_ref()),
            self.docs.get("registry").and_then(|d| d.value.get(name)),
            self.native.get(name),
        )
    }

    fn agent_with_record(
        &self,
        name: &str,
        head: Option<&RecordHead>,
        registry: Option<&Value>,
        native: Option<&Value>,
    ) -> Option<Value> {
        if registry.is_none() && native.is_none() {
            return None;
        }
        let reg = registry.unwrap_or(&Value::Null);
        let external = self
            .holder_evidence
            .get(name)
            .is_some_and(|h| h["state"] != "parked")
            || head.is_some_and(|record| record.vendor.is_external());
        let active = self.seat_models.get(name);
        let kind = active
            .map(|(backend, _)| backend.as_str())
            .or_else(|| native.and_then(|a| a["provider"].as_str()))
            .or_else(|| {
                head.filter(|record| external && record.model.is_some())
                    .map(|record| record.vendor.name())
            })
            .or_else(|| reg["kind"].as_str());
        let kind = kind.filter(|k| ["codex", "claude", "claude-api", "pi", "agy"].contains(k));
        let record = head.map(|head| {
            let mut state = head.state.clone();
            if !self.store_mode
                && let Some(tail) = self.records.get(name)
            {
                state.file = tail.source.label.clone();
            }
            // A seat can select a new backend before it writes the first line.
            if active.is_some_and(|(backend, _)| {
                let vendor = head.vendor.name();
                backend != vendor && !(backend == "claude-api" && vendor == "claude")
            }) {
                state.turn.state = "unknown".into();
                state.turn.since = None;
                state.open_tool = None;
                state.context_tokens = None;
                state.mode = None;
            }
            state
        });
        let model = active
            .map(|(_, model)| model.as_str())
            .or_else(|| head.and_then(|record| record.model.as_deref()))
            .map_or_else(|| reg["model"].clone(), |model| json!(model));
        let effort = (kind == Some("codex")).then(|| &reg["effort"]);
        let task = reg["task"]
            .as_str()
            .and_then(|s| s.lines().find(|line| !line.trim().is_empty()))
            .map(|line| crate::inventory::prefix(line, 256));
        let state = record
            .as_ref()
            .filter(|r| r.pinned)
            .map(|r| r.turn.state.as_str());
        let last_activity = record.as_ref().and_then(|r| r.last_line_at.as_deref());
        let holder = self.holder_evidence.get(name);
        // A completed handoff advisory cannot mask a later, positively observed turn.
        let resumed = holder.is_some_and(|h| h["state"] == "parked")
            && record
                .as_ref()
                .is_some_and(|r| r.pinned && (r.turn.state == "in_turn" || r.open_tool.is_some()));
        let holder = if resumed { None } else { holder };
        let reason = self
            .wait_reasons
            .get(name)
            .filter(|v| !resumed || *v != "parked, handoff ready");

        let waiting = holder
            .is_some_and(|h| matches!(h["state"].as_str(), Some("parked" | "idle")))
            || (holder.is_none()
                && state == Some("idle")
                && record.as_ref().is_some_and(|r| r.open_tool.is_none()));
        let count = self.delegated.get(name).copied().unwrap_or(0);
        let delegated_wait =
            waiting && count > 0 && reason.is_none_or(|r| r == "parked, handoff ready");
        let delegated_reason = delegated_wait.then(|| {
            format!(
                "{count} active detached job{}",
                if count == 1 { "" } else { "s" }
            )
        });
        let reason = delegated_reason.as_ref().or(reason);

        Some(
            json!({"name":name,"kind":kind,"model":model,"effort":effort,
            "model_state":self.model_states.get(name),
            "holder":holder,"wait_reason":reason,"waiting_on_job":delegated_wait,"active_detached_jobs":count,
            "agent_name":name,"provider":kind,"state":state,"started":crate::provider_agents::time(&reg["started"]),
            "seat_started":crate::provider_agents::time(&reg["seat_started"]),
            "last_activity":last_activity,"task":task,"url":null,
            "parent":reg["parent"],"cwd":reg["cwd"],
            "registry":registry.map(|r|json!({"status":r["status"],"started":r["started"],"closed":r["closed"]})),
            "native":native,"external":external,"record":record,"mail":self.mail_info(name)}),
        )
    }
    pub fn timer_rows(&self) -> Vec<Value> {
        self.docs
            .get("timers")
            .and_then(|d| d.value.as_array())
            .map(|rows| {
                rows.iter()
                    .map(|row| {
                        use sha2::{Digest, Sha256};
                        let mut row = row.clone();
                        let canonical = canonical(&row).to_string();
                        row["key"] = Value::String(
                            format!("{:x}", Sha256::digest(canonical.as_bytes()))[..12].into(),
                        );
                        row["at_iso"] = row["at"]
                            .as_f64()
                            .and_then(|at| DateTime::from_timestamp_millis((at * 1000.) as i64))
                            .map(|at| Value::String(at.to_rfc3339()))
                            .unwrap_or(Value::Null);
                        row
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
    fn stream_rows(&self) -> Vec<Value> {
        object(&self.document("streams"))
            .into_iter()
            .filter(|(name, _)| crew_web::dto::valid_name(name))
            .map(|(name, row)| {
                let mut value = crate::provider_agents::stream(&name, &row);
                let owner = format!("chatgpt:{name}");
                value["wait_reason"] = json!(self.wait_reasons.get(&owner));
                value["active_detached_jobs"] =
                    json!(self.delegated.get(&owner).copied().unwrap_or(0));
                value
            })
            .collect()
    }
    fn job_rows(&self) -> Vec<Value> {
        self.docs
            .get("provider-jobs")
            .and_then(|doc| doc.value.as_array())
            .cloned()
            .unwrap_or_default()
    }
    fn closed(&self) -> Vec<Value> {
        self.docs
            .get("registry")
            .and_then(|doc| doc.value.as_object())
            .into_iter()
            .flatten()
            .filter_map(|(name, row)| {
                if !crew_web::dto::valid_name(name) {
                    return None;
                }
                let closed = row["closed"].as_str()?;
                let timestamp = DateTime::parse_from_rfc3339(closed).ok()?;
                let age = chrono::Utc::now().signed_duration_since(timestamp);
                (age.num_seconds() >= 0)
                    .then(|| json!({"name":name,"started":crate::provider_agents::time(&row["started"]),"closed":timestamp.to_rfc3339(),"state":if row["status"] == "failed" {"failed"} else {"closed"}}))
            })
            .collect()
    }
    fn mailbox_rows(&self) -> Vec<Value> {
        let live = self.live_names();
        self.mailbox_names().iter().map(|name|{let info=self.mail_info(name);json!({"name":name,"messages":info["total"],"unread":info["unread"],"live":live.contains(name)})}).collect()
    }
    fn queue_rows(&self) -> Vec<Value> {
        self.docs
            .iter()
            .filter_map(|(id, doc)| id.strip_prefix("queuefile:").map(|name| (name, doc)))
            .map(|(name, doc)| {
                let items: Vec<Value> = doc
                    .value
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|r| {
                        let mut row = r.clone();
                        row["stream"] = name.into();
                        row
                    })
                    .collect();
                let open = items.iter().filter(|r| r["status"] == "open").count();
                json!({"stream":name,"open":open,"items":items})
            })
            .collect()
    }
    pub(crate) fn board_snapshot_at(&self, at: DateTime<chrono::Utc>) -> Snapshot {
        let count = |provider: &str| {
            self.native
                .values()
                .filter(|a| a["provider"] == provider && a["state"] == "running")
                .count()
        };
        let codex = count("codex");
        let claude = count("claude");
        let pro = object(&self.document("streams"))
            .values()
            .filter(|s| s["state"] == "working")
            .count();
        let view = View::from_key("board").expect("Board view");
        let mut snapshot = Snapshot {
            generation: self.hub.generation.clone(),
            seq: self.hub.seq(),
            taken_at: at.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
            view: view.kind.clone(),
            name: None,
            sources: self
                .sources()
                .into_iter()
                .filter(|(id, _)| view.depends(id))
                .collect(),
            data: json!({"capacity":self.document("capacity"),"occupancy":{"codex":codex,"claude":claude,"pro":pro},
                "codex_pace":self.pace,"storage":storage(&self.config.state_dir),
                "hold":self.document("hold").as_bool().unwrap_or(false),"not_shown":["Gemini, Mistral and ChatGPT prompt counts"]}),
        };
        // Preserve the existing inclusive upper bound, including overdue timers.
        let end = at + chrono::TimeDelta::hours(6);
        if self.store_mode {
            crate::board_timers::store(&mut snapshot, &self.task_inventory, end);
        } else {
            crate::board_timers::fixture(&mut snapshot, self.timer_rows(), end);
        }
        snapshot
    }
    pub fn sources(&self) -> BTreeMap<String, SourceState> {
        let mut sources: BTreeMap<String, SourceState> = self
            .docs
            .iter()
            .filter(|(id, _)| !id.starts_with("queuefile:"))
            .map(|(id, d)| (id.clone(), d.state.clone()))
            .collect();
        let mut queues = SourceState {
            label: "queues/".into(),
            state: "ok".into(),
            read_at: Some(now()),
            changed_at: None,
            error: None,
        };
        for (id, doc) in &self.docs {
            if id.starts_with("queuefile:") && doc.state.state != "ok" {
                queues.state = doc.state.state.clone();
                queues.error = doc.state.error.clone();
            }
        }
        sources.insert("queues".into(), queues);
        if self.store_mode
            && let Some(source) = sources.get("task-inventory").cloned()
        {
            for view in ["queues", "timers"] {
                let mut source = source.clone();
                source.label = "crew.db/tasks".into();
                source.error = source
                    .error
                    .as_ref()
                    .map(|error| crate::inventory::prefix(error, 1024));
                sources.insert(view.into(), source);
            }
        }
        sources.insert("feed".into(), self.feed.source.clone());
        sources.insert("gemini".into(), self.gemini.source.clone());
        for (name, record) in &self.records {
            sources.insert(format!("record:{name}"), record.source.clone());
        }
        for (name, source) in &self.journal_sources {
            sources.insert(format!("record:{name}"), source.clone());
        }
        for (name, source) in &self.screen_sources {
            sources.insert(format!("screen:{name}"), source.clone());
        }
        let now = chrono::Utc::now();
        for state in sources.values_mut() {
            if state.state == "ok"
                && state
                    .read_at
                    .as_deref()
                    .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
                    .and_then(|at| now.signed_duration_since(at).to_std().ok())
                    .is_some_and(|age| age > SOURCE_STALE_AFTER)
            {
                state.state = "stale".into();
            }
        }
        sources
    }
    pub fn ledger_read(&self, query: &LedgerRead) -> Result<Snapshot, Failure> {
        let mut sources: BTreeMap<_, _> = self
            .sources()
            .into_iter()
            .filter(|(key, _)| key == "ledger")
            .collect();
        if let Some(source) = sources.get_mut("ledger")
            && let Some(error) = &source.error
        {
            source.error = Some(crate::inventory::prefix(error, 1024));
        }
        let snapshot = Snapshot {
            generation: self.hub.generation.clone(),
            seq: self.hub.seq(),
            taken_at: now(),
            view: "ledger".into(),
            name: None,
            sources,
            data: json!({}),
        };
        if serde_json::to_vec(&snapshot)
            .expect("Ledger envelope")
            .len()
            > 2048
        {
            return Err(Failure::new(500, "Ledger envelope budget exceeded"));
        }
        self.ledger.read(snapshot, query)
    }
    pub fn inventory_read(&self, view: &View, query: &InventoryRead) -> Result<Snapshot, Failure> {
        let sources = self
            .sources()
            .into_iter()
            .filter(|(key, _)| key == &view.kind)
            .collect();
        let snapshot = Snapshot {
            generation: self.hub.generation.clone(),
            seq: self.hub.seq(),
            taken_at: now(),
            view: view.kind.clone(),
            name: None,
            sources,
            data: json!({}),
        };
        crate::task_inventory::read(&self.task_inventory, snapshot, query)
    }
    pub fn ledger_owners(&self, query: &LedgerOwners) -> Result<Value, Failure> {
        self.ledger.owner_page(&self.hub.generation, query)
    }
    pub fn snapshot(&self, view: &View) -> Result<Snapshot, Failure> {
        if self.store_mode && matches!(view.kind.as_str(), "queues" | "timers") {
            return self.inventory_read(view, &InventoryRead::default());
        }
        if view.kind == "ledger" {
            return self.ledger_read(&LedgerRead::default());
        }
        let mut snapshot = self.snapshot_unbudgeted(view)?;
        if view.kind == "agents" {
            crate::provider_agents::roster_page(&mut snapshot, None, usize::MAX)?;
        }
        budget(&mut snapshot)?;
        Ok(snapshot)
    }
    pub(crate) fn snapshot_unbudgeted(&self, view: &View) -> Result<Snapshot, Failure> {
        if view.kind == "board" {
            return Ok(self.board_snapshot_at(chrono::Utc::now()));
        }
        let name = view.name.as_deref().unwrap_or("");
        let mut sources: BTreeMap<_, _> = self
            .sources()
            .into_iter()
            .filter(|(id, _)| view.depends(id))
            .collect();
        let data = match view.kind.as_str() {
            "agents" => {
                let mut names: Vec<_> = self.live_names().into_iter().collect();
                names.sort_by_key(|n| {
                    (
                        if n == "concierge" {
                            0
                        } else if n == "lead" {
                            1
                        } else {
                            2
                        },
                        n.clone(),
                    )
                });
                json!({"agents":names.iter().filter_map(|n|self.agent(n).map(crate::provider_agents::native_list)).collect::<Vec<_>>(),"streams":self.stream_rows(),"jobs":self.job_rows(),"closed_recent":self.closed()})
            }
            "agent" => {
                let tail = self.records.get(name);
                let head = tail.and_then(Tail::head);
                let rows = tail.map(Tail::latest).transpose()?.unwrap_or_default();
                self.agent_data(
                    name,
                    None,
                    head.as_ref(),
                    tail.map_or(0, |tail| tail.total),
                    rows,
                )?
            }
            "screen" => {
                if !self.native.contains_key(name) {
                    return Err(Failure::new(404, "unknown name"));
                }
                sources
                    .entry(format!("screen:{name}"))
                    .or_insert_with(|| SourceState::missing(format!("session:{name}/output")));
                self.screens
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| json!({"name":name,"captured_at":null,"ansi":null}))
            }
            "feed" => {
                let rows: Vec<_> = self
                    .feed
                    .rows
                    .iter()
                    .rev()
                    .take(200)
                    .cloned()
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                json!({"first_line":rows.first().and_then(|r|r["line"].as_u64()).unwrap_or(1),"total_lines":self.feed.total,"lines":rows})
            }
            "gemini" => self.gemini.head.clone(),
            "mail" => json!({"mailboxes":self.mailbox_rows()}),
            "mailbox" => {
                let d = self
                    .docs
                    .get(&format!("mail:{name}"))
                    .ok_or_else(|| Failure::new(404, "unknown name"))?;
                json!({"name":name,"messages":d.value.as_array().into_iter().flatten().map(crate::files::bounded).collect::<Vec<_>>(),"total":d.total})
            }
            "timers" => json!({"timers":self.timer_rows()}),
            "queues" => json!({"queues":self.queue_rows()}),
            _ => return Err(Failure::new(404, "not found")),
        };
        Ok(Snapshot {
            generation: self.hub.generation.clone(),
            seq: self.hub.seq(),
            taken_at: now(),
            view: view.kind.clone(),
            name: view.name.clone(),
            sources,
            data,
        })
    }
    fn agent_data(
        &self,
        name: &str,
        archived: Option<&AgentMetadata>,
        head: Option<&RecordHead>,
        total: u64,
        rows: Vec<Value>,
    ) -> Result<Value, Failure> {
        let (registry, native) = if let Some(archived) = archived {
            (archived.registry.as_ref(), archived.native.as_ref())
        } else {
            (
                self.docs.get("registry").and_then(|d| d.value.get(name)),
                self.native.get(name),
            )
        };
        let agent = self
            .agent_with_record(name, head, registry, native)
            .ok_or_else(|| Failure::new(404, "unknown name"))?;
        let text = |key| {
            registry
                .and_then(|r| r[key].as_str())
                .map(|s| crate::files::bounded_text(s, 16 * 1024))
        };
        let first = rows
            .first()
            .and_then(|row| row["line"].as_u64())
            .unwrap_or(1);
        Ok(
            json!({"agent":agent,"assignment":text("task"),"done_report":text("summary"),
            "first_line":first,"total_lines":total,"lines":rows}),
        )
    }

    pub fn journal_snapshot(
        &self,
        view: &View,
        archived: Option<&AgentMetadata>,
        head: Option<&RecordHead>,
        total: u64,
        source: Option<SourceState>,
        rows: Vec<Value>,
    ) -> Result<Snapshot, Failure> {
        let name = view.name.as_deref().unwrap_or("");
        let mut sources = BTreeMap::new();
        for id in ["registry".into(), format!("mail:{name}")] {
            if let Some(doc) = self.docs.get(&id) {
                sources.insert(id, doc.state.clone());
            }
        }
        if let Some(source) = source {
            sources.insert(format!("record:{name}"), source);
        }
        Ok(Snapshot {
            generation: self.hub.generation.clone(),
            seq: self.hub.seq(),
            taken_at: now(),
            view: view.kind.clone(),
            name: view.name.clone(),
            sources,
            data: self.agent_data(
                name,
                archived,
                head.or_else(|| self.journal_heads.get(name)),
                total,
                rows,
            )?,
        })
    }

    pub fn screen_snapshot(
        &self,
        view: &View,
        archived: bool,
        source: Option<SourceState>,
        output: Option<String>,
    ) -> Result<Snapshot, Failure> {
        let name = view.name.as_deref().unwrap_or("");
        if !archived && !self.native.contains_key(name) {
            return Err(Failure::new(404, "unknown name"));
        }
        let mut source = source.unwrap_or_else(|| SourceState::missing(""));
        source.label = format!("session:{name}/output");
        let data = match (self.screens.get(name), output) {
            (Some(previous), Some(output)) if previous["ansi"] == output => previous.clone(),
            (_, Some(output)) if !output.is_empty() => {
                json!({"name":name,"captured_at":now(),"ansi":output,"source":"native_output"})
            }
            (Some(previous), _) => previous.clone(),
            _ => json!({"name":name,"captured_at":null,"ansi":null}),
        };
        Ok(Snapshot {
            generation: self.hub.generation.clone(),
            seq: self.hub.seq(),
            taken_at: now(),
            view: view.kind.clone(),
            name: view.name.clone(),
            sources: BTreeMap::from([(format!("screen:{name}"), source)]),
            data,
        })
    }

    pub fn page(&self, view: &View, before: &str, limit: usize) -> Result<Snapshot, Failure> {
        // The requested older window has its own budget, independent of the live suffix.
        let mut snapshot = self.snapshot_unbudgeted(view)?;
        if view.kind == "agents" {
            crate::provider_agents::roster_page(&mut snapshot, Some(before), limit)?;
            budget(&mut snapshot)?;
            return Ok(snapshot);
        }
        if view.kind == "gemini" {
            snapshot.data = self.gemini.page(before, limit)?;
            budget(&mut snapshot)?;
            return Ok(snapshot);
        }
        let before = before
            .parse::<u64>()
            .map_err(|_| Failure::new(400, "invalid before"))?;
        let name = view.name.as_deref().unwrap_or("");
        match view.kind.as_str() {
            "agent" | "feed" => {
                let tail = if view.kind == "feed" {
                    Some(&self.feed)
                } else {
                    self.records.get(name)
                };
                let rows = tail
                    .map(|t| t.page(before, limit))
                    .transpose()?
                    .unwrap_or_default();
                snapshot.data["first_line"] = rows
                    .first()
                    .map(|r| r["line"].clone())
                    .unwrap_or(Value::from(1));
                snapshot.data["lines"] = Value::Array(rows);
            }
            "mailbox" => {
                let path = &self
                    .docs
                    .get(&format!("mail:{name}"))
                    .ok_or_else(|| Failure::new(404, "unknown name"))?
                    .path;
                let rows = mail_all(path)?;
                snapshot.data["messages"] = rows
                    .into_iter()
                    .filter(|r| r["id"].as_u64().is_some_and(|id| id < before))
                    .rev()
                    .take(limit)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<_>>()
                    .into();
            }
            _ => return Err(Failure::new(404, "not found")),
        }
        budget(&mut snapshot)?;
        Ok(snapshot)
    }
    pub fn item(&self, view: &View, key: &str) -> Result<Value, Failure> {
        if self.store_mode && matches!(view.kind.as_str(), "queues" | "timers") {
            return crate::task_inventory::item(
                &self.task_inventory,
                &self.hub.generation,
                &view.kind,
                key,
            );
        }
        if view.kind == "ledger" {
            return self.ledger.item(&self.hub.generation, key);
        }
        let name = view.name.as_deref().unwrap_or("");
        if view.kind == "agent" && matches!(key, "assignment" | "done_report") {
            let registry = self
                .docs
                .get("registry")
                .and_then(|doc| doc.value.get(name));
            return full_agent_text(registry, key);
        }
        let number = key
            .parse::<u64>()
            .map_err(|_| Failure::new(404, "not found"))?;
        match view.kind.as_str() {
            "agent" => self
                .records
                .get(name)
                .ok_or_else(|| Failure::new(404, "unknown name"))?
                .item(number),
            "feed" => self.feed.item(number),
            "mailbox" => {
                let path = &self
                    .docs
                    .get(&format!("mail:{name}"))
                    .ok_or_else(|| Failure::new(404, "unknown name"))?
                    .path;
                let mut value = mail_all(path)?
                    .into_iter()
                    .find(|r| r["id"].as_u64() == Some(number))
                    .ok_or_else(|| Failure::new(404, "not found"))?;
                if value.to_string().len() > crate::files::ITEM_LIMIT {
                    return Err(Failure::new(
                        413,
                        format!(
                            "item is {} MB",
                            value.to_string().len().div_ceil(1024 * 1024)
                        ),
                    ));
                }
                value["truncated"] = false.into();
                Ok(value)
            }
            _ => Err(Failure::new(404, "not found")),
        }
    }
    pub fn emit_derived(&mut self) {
        self.emit_derived_at(chrono::Utc::now());
    }

    pub(crate) fn emit_derived_at(&mut self, at: DateTime<chrono::Utc>) {
        self.gemini.poll(&self.hub);
        let mut derived = HashMap::<String, BTreeMap<String, Value>>::new();
        derived.insert(
            "agents".into(),
            self.live_names()
                .iter()
                .filter_map(|n| {
                    self.agent(n)
                        .map(|row| (n.clone(), crate::provider_agents::native_list(row)))
                })
                .collect(),
        );
        derived.insert(
            "streams".into(),
            self.stream_rows()
                .into_iter()
                .map(|r| (key(&r["name"]), r))
                .collect(),
        );
        derived.insert(
            "jobs".into(),
            self.job_rows()
                .into_iter()
                .map(|r| (key(&r["name"]), r))
                .collect(),
        );
        derived.insert(
            "closed_recent".into(),
            self.closed()
                .into_iter()
                .map(|r| (key(&r["name"]), r))
                .collect(),
        );
        derived.insert(
            "mailboxes".into(),
            self.mailbox_rows()
                .into_iter()
                .map(|r| (key(&r["name"]), r))
                .collect(),
        );
        derived.insert(
            "board".into(),
            BTreeMap::from([("board".into(), self.board_snapshot_at(at).data)]),
        );
        // The Store task views publish one revision-only invalidation when their
        // accepted namespace cut changes; only the file fixture uses row patches.
        if !self.store_mode {
            derived.insert(
                "timers".into(),
                self.timer_rows()
                    .into_iter()
                    .map(|row| (key(&row["key"]), row))
                    .collect(),
            );
            let mut queues = BTreeMap::new();
            for section in self.queue_rows() {
                for row in section["items"].as_array().into_iter().flatten() {
                    queues.insert(
                        format!("{}:{}", key(&row["stream"]), key(&row["id"])),
                        row.clone(),
                    );
                }
            }
            derived.insert("queues".into(), queues);
        }
        if self.store_mode {
            let details = self
                .hub
                .agents()
                .into_iter()
                .filter_map(|name| {
                    self.agent(&name)
                        .filter(|row| {
                            row["native"]["state"]
                                .as_str()
                                .is_some_and(|state| state != "running")
                        })
                        .map(|row| (name, row))
                })
                .collect();
            derived.insert("agent_details".into(), details);
        }
        for (id, doc) in &self.docs {
            if !self.store_mode && id.starts_with("mail:") {
                derived.insert(
                    id.clone(),
                    doc.value
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|r| (key(&r["id"]), crate::files::bounded(r)))
                        .collect(),
                );
            }
        }
        for (source, rows) in &derived {
            let before = self.rows.get(source);
            for (k, v) in rows {
                if before.and_then(|m| m.get(k)) != Some(v) {
                    if source == "agent_details" {
                        self.hub.agent_detail(k, v.clone());
                    } else {
                        self.hub.publish(source, "upsert", k, v.clone());
                    }
                }
            }
            if let Some(before) = before {
                for k in before.keys() {
                    if !rows.contains_key(k) && source != "agent_details" {
                        self.hub.publish(source, "remove", k, Value::Null);
                    }
                }
            }
        }
        self.rows = derived;
        let now = chrono::Utc::now();
        let sources = self.sources();
        self.statuses.retain(|id, _| sources.contains_key(id));
        for (id, status) in sources {
            let previous = self.statuses.get(&id);
            let changed = previous.is_none_or(|p| {
                p.state != status.state
                    || p.error != status.error
                    || p.changed_at != status.changed_at
            });
            let published_read = previous.and_then(|s| s.read_at.as_deref());
            let refresh = status.read_at.as_deref() != published_read
                && published_read
                    .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
                    .is_none_or(|at| {
                        now.signed_duration_since(at)
                            .to_std()
                            .is_ok_and(|age| age >= STATUS_REFRESH)
                    });
            if changed || refresh {
                self.hub
                    .publish(&id, "status", &id, serde_json::to_value(&status).unwrap());
                self.statuses.insert(id, status);
            }
        }
    }
}
fn canonical(value: &Value) -> Value {
    match value {
        Value::Object(o) => {
            let sorted: BTreeMap<_, _> = o.iter().map(|(k, v)| (k.clone(), canonical(v))).collect();
            serde_json::to_value(sorted).unwrap()
        }
        Value::Array(a) => Value::Array(a.iter().map(canonical).collect()),
        other => other.clone(),
    }
}
fn storage(path: &std::path::Path) -> Value {
    use std::{ffi::CString, mem::MaybeUninit, os::unix::ffi::OsStrExt};
    let mut result = MaybeUninit::<libc::statvfs>::uninit();
    let name = CString::new(path.as_os_str().as_bytes()).unwrap();
    // statvfs initializes the structure only on success.
    if unsafe { libc::statvfs(name.as_ptr(), result.as_mut_ptr()) } == 0 {
        let s = unsafe { result.assume_init() };
        json!({"path":path,"free_bytes":s.f_bavail*s.f_frsize,"total_bytes":s.f_blocks*s.f_frsize})
    } else {
        json!({"path":path,"free_bytes":null,"total_bytes":null})
    }
}
pub(crate) fn budget(snapshot: &mut Snapshot) -> Result<(), Failure> {
    const BODY_LIMIT: usize = 256 * 1024;
    let field = match snapshot.view.as_str() {
        "agent" | "feed" => "lines",
        "mailbox" => "messages",
        _ => {
            return if snapshot_size(snapshot) <= BODY_LIMIT {
                Ok(())
            } else {
                Err(Failure::new(413, "snapshot exceeds 256 KB"))
            };
        }
    };
    let array = snapshot.data[field]
        .as_array_mut()
        .ok_or_else(|| Failure::new(500, "missing snapshot list"))?;
    if array.len() > 200 {
        array.drain(..array.len() - 200);
    }
    for row in array.iter_mut() {
        *row = crate::files::bounded(row);
        if row.to_string().len() > 64 * 1024 {
            return Err(Failure::new(500, "snapshot item exceeds 64 KB"));
        }
    }
    let rows = std::mem::take(array);
    let head_size = snapshot_size(snapshot);
    snapshot.data[field] = rows.into();
    if head_size > 64 * 1024 {
        return Err(Failure::new(500, "snapshot head exceeds 64 KB"));
    }
    // The head and item caps compose: even the newest capped item always fits.
    // Remove only the oldest side; every page still ends at before - 1.
    let mut size = snapshot_size(snapshot);
    while size > BODY_LIMIT {
        let array = snapshot.data[field].as_array_mut().unwrap();
        let removed = array.remove(0);
        size = size.saturating_sub(removed.to_string().len() + 1);
        if field == "lines" {
            snapshot.data["first_line"] = snapshot.data[field][0]["line"].clone();
        }
        if size <= BODY_LIMIT {
            size = snapshot_size(snapshot);
        }
    }
    Ok(())
}
fn snapshot_size(snapshot: &Snapshot) -> usize {
    serde_json::to_vec(snapshot).map_or(usize::MAX, |v| v.len())
}
fn mail_all(path: &std::path::Path) -> Result<Vec<Value>, Failure> {
    let mut reader = std::io::BufReader::new(
        crate::files::open(path).map_err(|e| Failure::new(503, e.to_string()))?,
    );
    let mut rows = Vec::new();
    let mut bytes = Vec::new();
    loop {
        let (size, complete) =
            crate::files::bounded_line(&mut reader, &mut bytes, crate::files::ITEM_LIMIT + 1)
                .map_err(|e| Failure::new(503, e.to_string()))?;
        if size == 0 || !complete {
            break;
        }
        if size > crate::files::ITEM_LIMIT {
            return Err(Failure::new(
                413,
                format!("item is {} MB", size.div_ceil(1024 * 1024)),
            ));
        }
        let mut row: Value =
            serde_json::from_slice(&bytes).map_err(|e| Failure::new(503, e.to_string()))?;
        row["line"] = (rows.len() + 1).into();
        rows.push(row);
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{SecondsFormat, TimeDelta, Utc};

    #[test]
    fn delegation_count_does_not_claim_a_running_parent_is_blocked() {
        let mut model = Model::new(
            Config {
                listen: "127.0.0.1:0".parse().unwrap(),
                state_dir: "/fixture".into(),
                allowed_hosts: vec![],
                allowed_origins: vec![],
                owner_post: None,
                reports_dir: None,
                ui_tabs_dir: None,
            },
            Arc::new(Hub::new()),
        );
        model.delegated.insert("lead".into(), 2);
        model.delegated.insert("chatgpt:review".into(), 1);
        model.docs.get_mut("streams").unwrap().value = json!({"review":{"state":"working"}});
        let reg = json!({"kind":"agy","status":"running"});
        model
            .holder_evidence
            .insert("lead".into(), json!({"state":"running"}));
        let running = model
            .agent_with_record("lead", None, Some(&reg), None)
            .unwrap();
        assert_eq!(running["active_detached_jobs"], 2);
        assert!(running["wait_reason"].is_null());
        assert_eq!(running["waiting_on_job"], false);
        model
            .holder_evidence
            .insert("lead".into(), json!({"state":"idle"}));
        let idle = model
            .agent_with_record("lead", None, Some(&reg), None)
            .unwrap();
        assert_eq!(idle["wait_reason"], "2 active detached jobs");
        assert_eq!(idle["waiting_on_job"], true);
        model
            .wait_reasons
            .insert("lead".into(), "waiting for quota".into());
        let quota = model
            .agent_with_record("lead", None, Some(&reg), None)
            .unwrap();
        assert_eq!(quota["wait_reason"], "waiting for quota");
        assert_eq!(quota["active_detached_jobs"], 2);
        let stream = &model.stream_rows()[0];
        assert_eq!(stream["active_detached_jobs"], 1);
        assert_eq!(stream["state"], "working");
        assert!(stream["wait_reason"].is_null());
    }

    #[test]
    fn source_staleness_allows_refresh_grace_and_preserves_errors() {
        let mut model = Model::new(
            Config {
                listen: "127.0.0.1:0".parse().unwrap(),
                state_dir: "/fixture".into(),
                allowed_hosts: vec![],
                allowed_origins: vec![],
                owner_post: None,
                reports_dir: None,
                ui_tabs_dir: None,
            },
            Arc::new(Hub::new()),
        );
        let now = Utc::now();
        for (id, state, age) in [
            ("registry", "ok", 9),
            ("streams", "ok", 13),
            ("capacity", "ok", 16),
            ("timers", "malformed", 16),
        ] {
            let source = &mut model.docs.get_mut(id).unwrap().state;
            source.state = state.into();
            source.read_at =
                Some((now - TimeDelta::seconds(age)).to_rfc3339_opts(SecondsFormat::Millis, true));
        }
        let sources = model.sources();
        assert_eq!(sources["registry"].state, "ok");
        assert_eq!(sources["streams"].state, "ok");
        assert_eq!(sources["capacity"].state, "stale");
        assert_eq!(sources["timers"].state, "malformed");
    }
}
