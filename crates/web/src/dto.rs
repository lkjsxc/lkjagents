use crate::hub::Hub;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub listen: SocketAddr,
    pub state_dir: PathBuf,
    pub allowed_hosts: Vec<String>,
    pub allowed_origins: Vec<String>,
    pub owner_post: Option<crate::owner_post::Config>,
    pub reports_dir: Option<PathBuf>,
    pub ui_tabs_dir: Option<PathBuf>,
}
impl Config {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let config: Self = toml::from_str(&text).map_err(|e| format!("invalid config: {e}"))?;
        crate::validate_listen(config.listen)?;
        config.policy().validate()?;
        if let Some(owner_post) = &config.owner_post {
            owner_post.validate(&config)?;
        }
        if [&config.reports_dir, &config.ui_tabs_dir]
            .into_iter()
            .flatten()
            .any(|path| !path.is_absolute())
        {
            return Err("reports_dir and ui_tabs_dir must be absolute".into());
        }
        if !config.state_dir.is_dir() {
            return Err(format!("{} is missing", config.state_dir.display()));
        }
        Ok(config)
    }
    pub fn policy(&self) -> crate::guard::Policy {
        crate::guard::Policy {
            hosts: self.allowed_hosts.clone(),
            origins: self.allowed_origins.clone(),
            learn_hosts: false,
            audit: false,
        }
    }
    pub fn tabs_dir(&self) -> Option<&Path> {
        self.ui_tabs_dir
            .as_deref()
            .or_else(|| self.owner_post.as_ref().map(|_| self.state_dir.as_path()))
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SourceState {
    pub label: String,
    pub state: String,
    pub read_at: Option<String>,
    pub changed_at: Option<String>,
    pub error: Option<String>,
}
impl SourceState {
    pub fn missing(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            state: "missing".into(),
            read_at: None,
            changed_at: None,
            error: None,
        }
    }
}
#[derive(Clone, Debug, Serialize)]
pub struct Snapshot {
    pub generation: String,
    pub seq: u64,
    pub taken_at: String,
    pub view: String,
    pub name: Option<String>,
    pub sources: BTreeMap<String, SourceState>,
    pub data: Value,
}
#[derive(Clone, Debug, Serialize)]
pub struct Patch {
    pub seq: u64,
    pub source: String,
    pub op: String,
    pub key: String,
    pub value: Value,
    /// Internal routing only; the existing wire patch remains unchanged.
    #[serde(skip)]
    pub target: Option<String>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct View {
    pub kind: String,
    pub name: Option<String>,
}
impl View {
    pub fn new(kind: String, name: Option<String>) -> Result<Self, Failure> {
        if ![
            "agents", "agent", "screen", "feed", "board", "mail", "mailbox", "timers", "queues",
            "ledger", "posts", "ui_tabs", "gemini",
        ]
        .contains(&kind.as_str())
        {
            return Err(Failure::new(404, "not found"));
        }
        if let Some(n) = &name
            && (matches!(kind.as_str(), "posts" | "ui_tabs" | "gemini") || !valid_name(n))
        {
            return Err(Failure::new(404, "unknown name"));
        }
        if ["agent", "screen", "mailbox"].contains(&kind.as_str()) && name.is_none() {
            return Err(Failure::new(404, "unknown name"));
        }
        Ok(Self { kind, name })
    }
    /// `kind` or `kind:name`: how a multiplexed stream names the view. Kinds never contain `:`.
    pub fn key(&self) -> String {
        match &self.name {
            Some(n) => format!("{}:{n}", self.kind),
            None => self.kind.clone(),
        }
    }
    pub fn from_key(key: &str) -> Result<Self, Failure> {
        match key.split_once(':') {
            Some((kind, name)) => Self::new(kind.into(), Some(name.into())),
            None => Self::new(key.into(), None),
        }
    }
    pub fn accepts(&self, p: &Patch) -> bool {
        if let Some(target) = &p.target {
            return self.key() == *target;
        }
        if p.op == "status" {
            return self.depends(&p.source);
        }
        match self.kind.as_str() {
            "agents" => {
                matches!(
                    p.source.as_str(),
                    "agents" | "streams" | "jobs" | "closed_recent"
                )
            }
            "agent" => {
                p.source == format!("record:{}", self.name.as_deref().unwrap_or(""))
                    || (p.source == "agents" && Some(&p.key) == self.name.as_ref())
            }
            "screen" => false,
            "feed" => p.source == "feed",
            "board" => p.source == "board",
            "mail" => p.source == "mailboxes",
            "mailbox" => p.source == format!("mail:{}", self.name.as_deref().unwrap_or("")),
            other => p.source == other,
        }
    }
    pub fn depends(&self, source: &str) -> bool {
        match self.kind.as_str() {
            "agents" => matches!(source, "registry" | "streams" | "provider-jobs"),
            "agent" => {
                source == "registry"
                    || source == format!("record:{}", self.name.as_deref().unwrap_or(""))
                    || source == format!("mail:{}", self.name.as_deref().unwrap_or(""))
            }
            "screen" => source == format!("screen:{}", self.name.as_deref().unwrap_or("")),
            "board" => matches!(source, "capacity" | "streams" | "timers" | "hold" | "board"),
            "mail" => source == "registry" || source.starts_with("mail:"),
            "mailbox" => source == format!("mail:{}", self.name.as_deref().unwrap_or("")),
            other => source == other,
        }
    }
}
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 96
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b":._-".contains(&b))
}
#[derive(Debug, Clone)]
pub struct Failure {
    pub status: u16,
    pub message: String,
    pub fields: BTreeMap<String, Value>,
}
impl Failure {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            fields: BTreeMap::new(),
        }
    }
    pub fn with_field(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.fields.insert(key.into(), value.into());
        self
    }
}

/// Ledger filters describe the entire accepted revision, never only loaded rows.
#[derive(Clone, Debug, Default)]
pub struct LedgerFilter {
    pub status: Option<String>,
    pub owner: Option<String>,
}
/// An exclusive forward position, bound to one observer generation and Ledger revision.
#[derive(Clone, Debug)]
pub struct InventoryPage {
    pub after: String,
    pub rev: u64,
    pub generation: String,
}
#[derive(Clone, Debug)]
pub struct LedgerRead {
    pub filter: LedgerFilter,
    pub page: Option<InventoryPage>,
    pub limit: usize,
}
impl Default for LedgerRead {
    fn default() -> Self {
        Self {
            filter: LedgerFilter::default(),
            page: None,
            limit: 200,
        }
    }
}
/// Queues/Timers use the same generation/revision cursor as Ledger, without filters.
#[derive(Clone, Debug)]
pub struct InventoryRead {
    pub page: Option<InventoryPage>,
    pub limit: usize,
}
impl Default for InventoryRead {
    fn default() -> Self {
        Self {
            page: None,
            limit: 200,
        }
    }
}
#[derive(Clone, Debug)]
pub struct LedgerOwners {
    pub generation: String,
    pub rev: u64,
    pub query: Option<String>,
    pub after: Option<String>,
    pub limit: usize,
}
pub trait Source: Send + Sync + 'static {
    /// Store inventories are bounded; the separate file fixture retains its own source format.
    fn inventory(&self, view: &View, query: &InventoryRead) -> Result<Snapshot, Failure> {
        if query.page.is_some() {
            return Err(Failure::new(404, "not found"));
        }
        self.snapshot(view)
    }
    fn ledger(&self, query: &LedgerRead) -> Result<Snapshot, Failure>;
    fn ledger_owners(&self, query: &LedgerOwners) -> Result<Value, Failure>;
    /// Read-only sources never advertise a writable Post surface.
    fn capabilities(&self) -> Value {
        serde_json::json!({"owner_post": false})
    }
    fn snapshot(&self, view: &View) -> Result<Snapshot, Failure>;
    fn page(&self, view: &View, before: &str, limit: usize) -> Result<Snapshot, Failure>;
    fn item(&self, view: &View, key: &str) -> Result<Value, Failure>;
    fn health(&self) -> Value;
    fn hub(&self) -> Arc<Hub>;
}
