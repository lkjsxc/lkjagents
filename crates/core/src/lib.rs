//! Durable lifecycle authority with independently supervised session holders.
mod agent_snapshot;
pub mod automation;
pub mod checkouts;
mod claude_admission;
pub mod claude_policy;
#[cfg(test)]
mod claude_policy_tests;
mod commands;
pub mod daemon;
mod governors;
pub mod jobs;
pub mod launch;
mod maintenance;
mod native_auth;
mod native_lifecycle;
#[cfg(test)]
mod owner_post_tests;
mod project_watch;
mod refresh;
mod refresh_units;
pub mod release;
mod runtime;
pub mod storage;
mod stream_close;
mod stream_commands;
mod stream_mail;
mod units;
mod watch;
pub mod worker_fuel;
mod worktree_cache;
use chrono::{DateTime, SecondsFormat, Utc};
pub use commands::parent_chains;
use crew_session::{Client, LaunchSpec};
use crew_store::{
    clock::Clock,
    mail::{self, Binding, ReceiptCore},
};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};
pub use stream_commands::probe as chatgpt_probe;
pub use watch::XhighObservation;

#[derive(Debug, Serialize)]
pub struct Error {
    pub reason: String,
}
impl From<&str> for Error {
    fn from(reason: &str) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}
impl From<rusqlite::Error> for Error {
    fn from(_: rusqlite::Error) -> Self {
        "storage".into()
    }
}
impl From<mail::Error> for Error {
    fn from(e: mail::Error) -> Self {
        Self { reason: e.reason }
    }
}
type Result<T> = std::result::Result<T, Error>;
fn hash(s: &str) -> String {
    format!("{:x}", Sha256::digest(s.as_bytes()))
}
fn stamp(ms: i64) -> Result<String> {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .filter(|_| ms >= 0)
        .map(|t| t.to_rfc3339_opts(SecondsFormat::Millis, true))
        .ok_or_else(|| "clock".into())
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Caller {
    pub recipient: String,
    pub native_id: String,
    pub endpoint: String,
}

type NativeRootFingerprint = Vec<(PathBuf, u64, u64, u64, i64, i64)>;

fn native_root_fingerprint(root: &Path) -> Option<NativeRootFingerprint> {
    if !root.is_absolute() || fs::canonicalize(root).ok().as_deref() != Some(root) {
        return None;
    }
    fn visit(root: &Path, dir: &Path, out: &mut NativeRootFingerprint) -> Option<()> {
        for entry in fs::read_dir(dir).ok()? {
            let path = entry.ok()?.path();
            path.to_str()?;
            let meta = fs::symlink_metadata(&path).ok()?;
            if meta.file_type().is_symlink() {
                return None;
            }
            if meta.is_dir() {
                visit(root, &path, out)?;
            } else if path.extension().is_some_and(|s| s == "jsonl") {
                if !meta.is_file() || out.len() >= 4096 {
                    return None;
                }
                let rel = path.strip_prefix(root).ok()?.to_path_buf();
                out.push((
                    rel,
                    meta.dev(),
                    meta.ino(),
                    meta.len(),
                    meta.mtime(),
                    meta.mtime_nsec(),
                ));
            }
        }
        Some(())
    }
    let mut entries = Vec::new();
    visit(root, root, &mut entries)?;
    entries.sort();
    Some(entries)
}

pub struct Core {
    receipt: ReceiptCore,
    clients: BTreeMap<String, Client>,
    state: PathBuf,
    clock: Clock,
    automations: bool,
    lead_bootstrap_mail: Option<String>,
    owner_posts: bool,
    detached_jobs: bool,
    parked_config: Option<launch::Config>,
    job_maintenance_errors: BTreeMap<String, String>,
    reconcile_seen: BTreeMap<(String, String), NativeRootFingerprint>,
    worker_fuel: worker_fuel::Meter,
    agents_snapshot: agent_snapshot::AgentSnapshot,
}
impl Core {
    pub fn open(state: &Path, clock: Clock) -> Result<Self> {
        Self::open_with_bootstrap(state, clock, None, false, false)
    }

    fn open_with_bootstrap(
        state: &Path,
        clock: Clock,
        lead_bootstrap_mail: Option<String>,
        owner_posts: bool,
        detached_jobs: bool,
    ) -> Result<Self> {
        let mut core = Self::open_unticked(
            state,
            clock,
            lead_bootstrap_mail,
            owner_posts,
            detached_jobs,
        )?;
        core.tick()?;
        Ok(core)
    }

    fn open_unticked(
        state: &Path,
        clock: Clock,
        lead_bootstrap_mail: Option<String>,
        owner_posts: bool,
        detached_jobs: bool,
    ) -> Result<Self> {
        // This is the first resource acquired. A losing core never opens an adapter socket.
        let receipt = ReceiptCore::open_with_clock(state, clock.clone())?;
        let mut core = Self {
            receipt,
            clients: BTreeMap::new(),
            state: state.into(),
            clock,
            automations: false,
            lead_bootstrap_mail,
            owner_posts,
            detached_jobs,
            parked_config: None,
            job_maintenance_errors: BTreeMap::new(),
            reconcile_seen: BTreeMap::new(),
            worker_fuel: worker_fuel::Meter::default(),
            agents_snapshot: agent_snapshot::AgentSnapshot::default(),
        };
        if !core.is_frozen()? {
            core.check_clock()?;
            for name in ["lead", "concierge"] {
                core.receipt.database().execute("INSERT INTO principals(name,kind,state) VALUES(?,'resident','live') ON CONFLICT(name) DO NOTHING",[name])?;
            }
        }
        Ok(core)
    }
    pub fn is_frozen(&self) -> Result<bool> {
        Ok(crew_store::freeze::active(self.receipt.database())?)
    }
    pub fn freeze(&mut self, id: &str, thaw: bool) -> Result<Value> {
        let ms = self.clock.now_ms();
        Ok(crew_store::freeze::change(
            self.receipt.database_mut(),
            id,
            thaw,
            ms,
        )?)
    }
    pub fn generation(&self) -> &str {
        self.receipt.generation()
    }
    fn check_clock(&mut self) -> Result<i64> {
        let ms = self.clock.now_ms();
        stamp(ms)?;
        let tx = self
            .receipt
            .database_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let old: Option<String> = tx
            .query_row(
                "SELECT value FROM meta WHERE key='last_clock_ms'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if old
            .as_deref()
            .and_then(|s| s.parse::<i64>().ok())
            .is_some_and(|last| ms < last)
        {
            return Err("clock_regressed".into());
        }
        tx.execute("INSERT INTO meta(key,value) VALUES('last_clock_ms',?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",[ms.to_string()])?;
        tx.commit()?;
        Ok(ms)
    }
    fn alarm(&mut self, kind: &str, id: &str, reason: &str) -> Result<()> {
        let at = stamp(self.clock.now_ms())?;
        let state: Option<String> = self.receipt.database().query_row(
            "SELECT 'session:'||state||':'||COALESCE(generation,'') FROM sessions WHERE native_id=? UNION ALL SELECT 'attempt:'||id||':'||state FROM attempts WHERE id=? OR mail_id=? UNION ALL SELECT 'principal:'||kind||':'||state FROM principals WHERE name=? LIMIT 1",
            params![id,id,id,id], |r| r.get(0)).optional()?;
        let key = format!(
            "core-alarm:{kind}:{}:{}",
            hash(id),
            hash(&json!([state, reason]).to_string())
        );
        mail::alarm_once(
            self.receipt.database(),
            &key,
            kind,
            &json!({"id":id,"reason":reason}),
            &at,
        )?;
        Ok(())
    }
    fn recover(&mut self) -> Result<()> {
        let specs: Vec<String> = {
            let mut q = self
                .receipt
                .database()
                .prepare("SELECT spec FROM sessions WHERE state='running' ORDER BY native_id")?;
            q.query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        for text in specs {
            let spec: LaunchSpec =
                serde_json::from_str(&text).map_err(|_| Error::from("stored_spec"))?;
            if self.clients.contains_key(&spec.native_id) || self.native_retired(&spec.native_id)? {
                continue;
            }
            // Contention and transport loss retain running ownership for a later tick.
            if let Err(error) = self.attach(spec)
                && ["storage", "clock", "clock_regressed"].contains(&error.reason.as_str())
            {
                return Err(error);
            }
        }
        Ok(())
    }
    fn session_call(&mut self, native: &str, request: Value) -> Result<Value> {
        let result = self
            .clients
            .get_mut(native)
            .ok_or_else(|| Error::from("session_unattached"))?
            .call(request);
        match result {
            Ok(value) => Ok(value),
            Err(reason) => {
                // No later request may read a delayed reply from this connection.
                self.clients.remove(native);
                self.alarm("session_recovery", native, reason)?;
                Err(reason.into())
            }
        }
    }
    fn principal(&self, name: &str, mail_native: Option<&str>) -> Result<String> {
        let p: Option<(String, String)> = self
            .receipt
            .database()
            .query_row(
                "SELECT kind,state FROM principals p WHERE name=? AND
                 (p.state<>'done' OR (p.kind='helper' AND EXISTS(
                     SELECT 1 FROM sessions s WHERE s.recipient=p.name
                     AND s.native_id=? AND s.state='running')))",
                params![name, mail_native],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match p {
            Some((kind, state))
                if (kind == "resident" && state == "live")
                    || (kind == "stream" && state == "working")
                    || (kind == "helper" && ["running", "done"].contains(&state.as_str())) =>
            {
                Ok(if kind == "helper" {
                    "lead".into()
                } else {
                    name.into()
                })
            }
            _ => Err("recipient_unaddressable".into()),
        }
    }
    pub fn attach(&mut self, spec: LaunchSpec) -> Result<Value> {
        self.tracked_attach(spec, None)
    }
    /// Explicit registration of a new helper/stream lifetime; ordinary attach stays fail-closed.
    pub fn register_session(&mut self, spec: LaunchSpec, kind: &str) -> Result<Value> {
        crew_store::freeze::require_open(self.receipt.database())?;
        self.check_clock()?;
        let name = if kind == "stream" {
            spec.recipient.strip_prefix("chatgpt:")
        } else if kind == "helper" && !["lead", "concierge"].contains(&spec.recipient.as_str()) {
            Some(spec.recipient.as_str())
        } else {
            None
        };
        if name.is_none_or(|name| {
            name.is_empty()
                || name.len() >= 120
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        }) {
            return Err("principal_kind".into());
        }
        let exists: bool = self.receipt.database().query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE native_id=?)",
            [&spec.native_id],
            |r| r.get(0),
        )?;
        if exists {
            return Err("native_identity_reused".into());
        }
        self.tracked_attach(spec, Some(kind))
    }
    /// Resume an already owned exact generation; no identity/root/spec may be replaced.
    pub fn resume(&mut self, spec: LaunchSpec) -> Result<Value> {
        crew_store::freeze::require_open(self.receipt.database())?;
        self.check_clock()?;
        let saved: Option<(String,String)> = self.receipt.database().query_row(
            "SELECT s.spec,p.kind FROM sessions s JOIN principals p ON p.name=s.recipient WHERE s.native_id=?",
            [&spec.native_id], |r| Ok((r.get(0)?,r.get(1)?))).optional()?;
        let (old, kind) = saved.ok_or_else(|| Error::from("session_unknown"))?;
        if old != serde_json::to_string(&spec).unwrap() {
            return Err("launch_spec_changed".into());
        }
        self.tracked_attach(spec, Some(&kind))
    }
    fn tracked_attach(&mut self, spec: LaunchSpec, principal_kind: Option<&str>) -> Result<Value> {
        crew_store::freeze::require_open(self.receipt.database())?;
        let native = spec.native_id.clone();
        match self.attach_owned(spec, principal_kind) {
            Ok(value) => Ok(value),
            Err(error) => {
                let kind = if [
                    "input_leased",
                    "session_unavailable",
                    "native_pending",
                    "native_exited",
                ]
                .contains(&error.reason.as_str())
                    || error.reason.starts_with("transport")
                    || error.reason.starts_with("reply_")
                    || error.reason.starts_with("native_")
                {
                    "session_recovery"
                } else {
                    "receipt_alarm"
                };
                self.alarm(kind, &native, &error.reason)?;
                Err(error)
            }
        }
    }
    fn attach_owned(&mut self, spec: LaunchSpec, principal_kind: Option<&str>) -> Result<Value> {
        self.check_clock()?;
        spec.validate().map_err(Error::from)?;
        if self.native_retired(&spec.native_id)?
            || units::Unit::stop_fenced(self.receipt.database(), &format!("{}.service", spec.unit))?
        {
            return Err("native_retired".into());
        }
        let existing: Option<(String, bool)> = self
            .receipt
            .database()
            .query_row(
                "SELECT kind,state='done' AND EXISTS(SELECT 1 FROM sessions s WHERE
                    s.recipient=p.name AND s.native_id=? AND s.state='running')
                 FROM principals p WHERE name=?",
                params![spec.native_id, spec.recipient],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let (existing_kind, was_done) = existing.unzip();
        let kind = if let Some(kind) = principal_kind {
            if !["resident", "stream", "helper"].contains(&kind)
                || existing_kind.as_deref().is_some_and(|old| old != kind)
            {
                return Err("principal_kind".into());
            }
            kind.to_owned()
        } else {
            self.principal(&spec.recipient, Some(&spec.native_id))?;
            existing_kind.ok_or_else(|| Error::from("recipient_unaddressable"))?
        };
        if let Some(existing) = self.clients.get(&spec.native_id) {
            if existing.spec == spec {
                return Ok(existing.hello.clone());
            }
            return Err("launch_spec_changed".into());
        }
        let conflict: bool = self.receipt.database().query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE (native_id=? AND spec<>?) OR (recipient=? AND native_id<>? AND state='running') OR (record_root=? AND native_id<>?))",
            params![spec.native_id,serde_json::to_string(&spec).unwrap(),spec.recipient,spec.native_id,spec.record_root.to_str(),spec.native_id],|r|r.get(0))?;
        if conflict {
            return Err("session_binding".into());
        }
        // A busy lease is observed once and retried by a later tick, never called death.
        let spawn = self.startup_binding(&spec)?;
        let client = Client::connect(spec.clone(), self.generation()).map_err(Error::from)?;
        let hello = client.hello.clone();
        let startup = if spawn.is_some() {
            native_lifecycle::check_unit_peer(&client)?;
            crew_session::NativeHealth::from_reply(&hello, &spec, &hello["runtime_instance"])
                .map_err(Error::from)?
        } else {
            None
        };
        if hello["outcome"] == "exited" {
            if let (Some(request), Some(health)) = (&spawn, &startup) {
                native_lifecycle::record_health(
                    self.receipt.database(),
                    request,
                    health,
                    self.clock.now_ms(),
                )?;
            }
            let saved: bool = self.receipt.database().query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE native_id=?)",
                [&spec.native_id],
                |row| row.get(0),
            )?;
            if saved {
                self.native_exit(&spec.native_id, &spec.generation, &hello)?;
            }
            return Err("native_exited".into());
        }
        let generation = self.generation().to_owned();
        let principal_state = match kind.as_str() {
            "helper" if was_done == Some(true) => "done",
            "helper" => "running",
            "stream" => "working",
            _ => "live",
        };
        let tx = self
            .receipt
            .database_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("INSERT INTO sessions(native_id,spec,driver,state,recipient,endpoint,generation,record_root,effective_spec) VALUES(?,?,?,'running',?,?,?,?,?) ON CONFLICT(native_id) DO UPDATE SET driver=excluded.driver,state='running',effective_spec=excluded.effective_spec",
            params![spec.native_id,serde_json::to_string(&spec).unwrap(),generation,spec.recipient,spec.endpoint.to_str(),spec.generation,spec.record_root.to_str(),hello.to_string()])?;
        tx.execute("INSERT INTO principals(name,kind,state) VALUES(?,?,?) ON CONFLICT(name) DO UPDATE SET state=excluded.state",
            params![spec.recipient,kind,principal_state])?;
        tx.execute("INSERT INTO mail_routes(recipient,native_id,endpoint) VALUES(?,?,?) ON CONFLICT(recipient) DO UPDATE SET native_id=excluded.native_id,endpoint=excluded.endpoint",
            params![spec.recipient,spec.native_id,spec.endpoint.to_str()])?;
        if let Some(request) = &spawn {
            native_lifecycle::bind(&tx, request, &spec)?;
            if let Some(health) = &startup {
                native_lifecycle::record_health(&tx, request, health, self.clock.now_ms())?;
            }
        }
        // A successful reattachment closes this recovery episode.
        tx.execute(
            "DELETE FROM meta WHERE key GLOB ?",
            [format!(
                "core-alarm:session_recovery:{}:*",
                hash(&spec.native_id)
            )],
        )?;
        tx.commit()?;
        self.clients.insert(spec.native_id.clone(), client);
        Ok(hello)
    }
    fn authorize(&mut self, caller: &Caller) -> Result<String> {
        let owner = match self.principal(&caller.recipient, Some(&caller.native_id)) {
            Ok(x) => x,
            Err(e) => {
                self.alarm("receipt_alarm", &caller.recipient, &e.reason)?;
                return Err(e);
            }
        };
        let valid = self.clients.get(&caller.native_id).is_some_and(|c| {
            c.spec.recipient == caller.recipient
                && c.spec.endpoint.to_str() == Some(&caller.endpoint)
        });
        if !valid {
            self.alarm("receipt_alarm", &caller.recipient, "caller_binding")?;
            return Err("caller_binding".into());
        }
        Ok(owner)
    }
    fn eligible_mail(&self, id: &str, recipient: &str) -> Result<bool> {
        Ok(self.receipt.database().query_row(
            "SELECT EXISTS(SELECT 1 FROM mail m LEFT JOIN task_policy t ON m.task_id=t.id WHERE m.id=? AND m.recipient=? AND m.read_at IS NULL AND NOT EXISTS(SELECT 1 FROM meta WHERE key='mail-output:'||m.id) AND (m.task_id IS NULL OR t.mail_eligible))",
            params![id,recipient],|r|r.get(0))?)
    }
    pub fn list(&mut self, caller: &Caller) -> Result<Value> {
        self.check_clock()?;
        self.authorize(caller)?;
        let mut q=self.receipt.database().prepare(
            "SELECT m.id,m.delivery,m.body_hash FROM mail m LEFT JOIN task_policy t ON m.task_id=t.id WHERE m.recipient=? AND m.read_at IS NULL AND NOT EXISTS(SELECT 1 FROM meta WHERE key='mail-output:'||m.id) AND (m.task_id IS NULL OR t.mail_eligible) ORDER BY m.id")?;
        let rows=q.query_map([&caller.recipient],|r|Ok(json!({"mail_id":r.get::<_,String>(0)?,"state":r.get::<_,String>(1)?,"body_hash":r.get::<_,String>(2)?})))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(json!({"outcome":"mail_list","mail":rows}))
    }
    pub fn admit(
        &mut self,
        id: &str,
        recipient: &str,
        sender: &str,
        body: &str,
        task_id: Option<&str>,
    ) -> Result<Value> {
        let ms = self.check_clock()?;
        Ok(mail::admit_at(
            &self.state,
            id,
            recipient,
            sender,
            body,
            task_id,
            ms,
        )?)
    }
    pub fn pull(&mut self, caller: &Caller, id: &str) -> Result<Value> {
        crew_store::freeze::require_open(self.receipt.database())?;
        self.check_clock()?;
        let owner = self.authorize(caller)?;
        if !self.bootstrap_mail_allowed(&caller.recipient, id) {
            return Err("lead_bootstrap_input_fenced".into());
        }
        if !self.eligible_mail(id, &caller.recipient)? {
            self.alarm("receipt_alarm", id, "mail_task_ineligible")?;
            return Err("mail_task_ineligible".into());
        }
        let state: Option<String> = self
            .receipt
            .database()
            .query_row("SELECT delivery FROM mail WHERE id=?", [id], |r| r.get(0))
            .optional()?;
        if !matches!(state.as_deref(), Some("admitted" | "passive")) {
            return Err("delivery_fenced".into());
        }
        let spec = self.clients[&caller.native_id].spec.clone();
        let gate = self.refresh_gate(&spec.native_id)?;
        if !gate.pull_allowed(self.receipt.database(), &spec.native_id, id)? {
            return Err("lead_refresh_input_fenced".into());
        }
        if state.as_deref() == Some("admitted")
            && spec.claude_subscription_governed()
            && !claude_admission::body_claimed(
                self.receipt.database(),
                gate.admission_mail(id),
                &spec.native_id,
                &spec.model,
            )?
        {
            return Err("claude_admission_required".into());
        }
        let call = self.session_call(&caller.native_id, json!({"op":"prepare_pull"}))?;
        let (provider_id, turn_id) = validate_call(&call, &spec)?;
        let binding = Binding {
            recipient: caller.recipient.clone(),
            native_id: caller.native_id.clone(),
            endpoint: caller.endpoint.clone(),
            provider: spec.provider,
            provider_id,
            turn_id,
            owner,
        };
        // The returned payload exists only after its exact native call and uncertainty owner commit.
        let payload = self.receipt.pull(id, &binding)?;
        let response = self.session_call(
            &caller.native_id,
            json!({"op":"payload","provider_id":binding.provider_id,"payload":payload}),
        )?;
        if response["outcome"] != "effect_recorded" {
            self.alarm("receipt_alarm", id, "provider_result_unknown")?;
        }
        self.reconcile()?;
        Ok(
            json!({"outcome":"pull_attempted","mail_id":id,"native_id":binding.native_id,"turn_id":binding.turn_id,"provider_id":binding.provider_id,"owner":binding.owner}),
        )
    }
    fn bootstrap_mail_allowed(&self, recipient: &str, id: &str) -> bool {
        self.lead_bootstrap_mail
            .as_deref()
            .is_none_or(|bootstrap| recipient == "lead" && id == bootstrap)
    }
    pub fn hold(&mut self, on: bool) -> Result<Value> {
        crew_store::freeze::require_open(self.receipt.database())?;
        self.check_clock()?;
        let tx = self
            .receipt
            .database_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        crew_store::freeze::require_open(&tx)?;
        tx.execute("INSERT INTO meta(key,value) VALUES('hold',?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",[if on {"1"}else{"0"}])?;
        tx.commit()?;
        Ok(json!({"outcome":"hold","on":on}))
    }
    pub fn tick(&mut self) -> Result<Value> {
        if self.is_frozen()? {
            // Retain evidence from already attempted work without delivering
            // another payload, timer, wake, command or scheduled producer.
            self.observe_native_auth(self.clock.now_ms())?;
            self.service_native(false, false)?;
            self.reconcile()?;
            return Ok(
                json!({"outcome":"tick","frozen":true,"held":true,"dispatches":0,"timers":0,"wakes":0}),
            );
        }
        let ms = self.check_clock()?;
        {
            let tx = self
                .receipt
                .database_mut()
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            stream_commands::expire_reservations(&tx, &stamp(ms)?, ms)?;
            tx.commit()?;
        }
        self.process_commands(ms)?;
        self.receipt.expire(ms)?;
        self.recover()?;
        self.observe_native_auth(ms)?;
        let busy = self.health()?;
        self.check_worker_fuel(ms)?;
        self.mark_unreachable_startups(ms)?;
        self.reconcile()?;
        let xhigh_alarms = self.watch_xhigh(ms)?;
        let held: bool = self.receipt.database().query_row(
            "SELECT EXISTS(SELECT 1 FROM meta WHERE key='hold' AND value='1')",
            [],
            |r| r.get(0),
        )?;
        let resting = self.lift_rest(held)?;
        if !(held || resting) {
            self.watch_spawn_deadlines(ms)?;
        }
        let api_only = resting
            && !held
            && claude_admission::subscription_rest(&commands::meta(
                self.receipt.database(),
                "snapshot:capacity.json",
                Value::Null,
            )?);
        self.service_native(!held && (!resting || api_only), api_only)?;
        if held || resting {
            self.reconcile_parked_workers(ms)?;
            let wakes = if api_only { self.wake(true, &busy)? } else { 0 };
            return Ok(
                json!({"outcome":"tick","held":held,"resting":resting,"dispatches":0,"timers":0,"wakes":wakes,"xhigh_alarms":xhigh_alarms}),
            );
        }
        if self.lead_bootstrap_mail.is_some() {
            // The cutover config survives Core restarts and keeps ordinary work queued until release.
            self.reconcile_parked_workers(ms)?;
            let wakes = self.wake(false, &busy)?;
            return Ok(
                json!({"outcome":"tick","dispatches":0,"timers":0,"wakes":wakes,"xhigh_alarms":xhigh_alarms}),
            );
        }
        let timers = self.fire_timers(ms)?;
        let dispatches = self.dispatch()?;
        // Choose a parked successor before delivering ordinary notifications.
        self.reconcile_parked_workers(ms)?;
        let wakes = self.wake(false, &busy)?;
        Ok(
            json!({"outcome":"tick","dispatches":dispatches,"timers":timers,"wakes":wakes,"xhigh_alarms":xhigh_alarms}),
        )
    }
    fn fire_timers(&mut self, ms: i64) -> Result<usize> {
        let rows: Vec<(String, String)> = {
            let mut q=self.receipt.database().prepare("SELECT t.id,t.row FROM task_policy t JOIN timers x ON x.task_id=t.id WHERE x.enabled=1 AND NOT t.historical AND t.mail_eligible AND t.unfenced ORDER BY t.id")?;
            q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?
        };
        let mut fired = 0;
        for (id, text) in rows {
            let mut row = crew_store::strict::parse(text.as_bytes()).map_err(Error::from)?;
            let owner = row["owner"]
                .as_str()
                .ok_or_else(|| Error::from("timer_owner"))?
                .to_owned();
            let job = row.get("job").is_some();
            if (job && !self.detached_jobs) || (!job && self.principal(&owner, None).is_err()) {
                continue;
            }
            let due = row["due_at"]
                .as_str()
                .ok_or_else(|| Error::from("timer_due"))?
                .to_owned();
            let due_ms = DateTime::parse_from_rfc3339(&due)
                .map_err(|_| Error::from("timer_due"))?
                .timestamp_millis();
            if due_ms > ms {
                continue;
            }
            let repeat = row["interval_seconds"].as_i64();
            if job {
                let seconds = repeat.ok_or("timer_interval")?;
                row["due_at"] = json!(next_repeat_due(ms, due_ms, seconds)?);
                let at = stamp(self.check_clock()?)?;
                let tx = self
                    .receipt
                    .database_mut()
                    .transaction_with_behavior(TransactionBehavior::Immediate)?;
                crew_store::freeze::require_open(&tx)?;
                jobs::TimerJob::fire(&tx, &self.state, &id, &due, &row, &at)?;
                commands::save_timer(&tx, &id, &row, true)?;
                tx.commit()?;
                fired += 1;
                continue;
            }
            let rotation = row
                .get("step_back")
                .map(|v| v.as_u64().ok_or_else(|| Error::from("timer_step_back")))
                .transpose()?;
            if rotation.is_some() && owner != "lead" {
                return Err("timer_step_back_owner".into());
            }
            let body = if let Some(rotation) = rotation {
                step_back_body(rotation)
            } else {
                let body = row["next_action"]
                    .as_str()
                    .ok_or_else(|| Error::from("timer_body"))?;
                if row["interval_seconds"].is_null() {
                    format!(
                        "(timer set by {}) {body}",
                        row["sender"].as_str().unwrap_or("lead")
                    )
                } else {
                    body.to_owned()
                }
            };
            let sender = if rotation.is_some() {
                "timer:crew-keep"
            } else {
                row["sender"].as_str().unwrap_or("lead")
            }
            .to_owned();
            let mail_id = format!("timer-{}", hash(&format!("{id}\0{due}")));
            // A replay uses the durable delivery time, never a later retry clock.
            let recorded: Option<String> = self.receipt.database().query_row(
                "SELECT m.row FROM timer_occurrences o JOIN mail m ON m.id=o.mail_id WHERE o.timer_id=? AND o.due_at=?",
                params![id,due], |r| r.get(0)).optional()?;
            let delivery_ms = if let Some(text) = &recorded {
                let message = crew_store::strict::parse(text.as_bytes()).map_err(Error::from)?;
                DateTime::parse_from_rfc3339(
                    message["admitted_at"]
                        .as_str()
                        .ok_or_else(|| Error::from("timer_delivery"))?,
                )
                .map_err(|_| Error::from("timer_delivery"))?
                .timestamp_millis()
            } else {
                self.check_clock()?
            };
            let enabled = if let Some(rotation) = rotation {
                let next_rotation = rotation
                    .checked_add(1)
                    .ok_or_else(|| Error::from("timer_step_back"))?;
                let next = delivery_ms
                    .checked_add(6 * 60 * 60 * 1000)
                    .ok_or_else(|| Error::from("clock"))?;
                row["step_back"] = json!(next_rotation);
                row["due_at"] = Value::String(stamp(next)?);
                row["next_action"] = Value::String(step_back_body(next_rotation));
                row["sender"] = Value::String("crew-keep".into());
                true
            } else if let Some(seconds) = repeat {
                row["due_at"] = json!(next_repeat_due(ms, due_ms, seconds)?);
                true
            } else {
                row["status"] = Value::String("done".into());
                false
            };
            let at = stamp(delivery_ms)?;
            let delivery = if owner == "lead" && sender == "lead" && row["notify_lead"] != true {
                "suppressed"
            } else {
                "admitted"
            };
            let message = json!({"id":mail_id,"from":sender,"to":owner,"text":body,"admitted_at":at,"task_id":id,"kind":"question"});
            let task_id = (delivery == "admitted").then_some(id.as_str());
            let tx = self
                .receipt
                .database_mut()
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            if recorded.is_none() {
                tx.execute("INSERT INTO mail(id,recipient,row,body_hash,delivery,task_id) VALUES(?,?,?,?,?,?)",
                    params![mail_id,owner,message.to_string(),hash(&body),delivery,task_id])?;
                tx.execute(
                    "INSERT INTO timer_occurrences(timer_id,due_at,mail_id) VALUES(?,?,?)",
                    params![id, due, mail_id],
                )?;
                fired += 1;
            }
            // Both changes commit together, including when an already-seen occurrence is replayed.
            commands::save_timer(&tx, &id, &row, enabled)?;
            tx.commit()?;
        }
        Ok(fired)
    }
    fn dispatch(&mut self) -> Result<usize> {
        let rows: Vec<(String, String, String)> = {
            let mut q = self
                .receipt
                .database()
                .prepare("SELECT id,row,recipient FROM task_dispatch ORDER BY id")?;
            q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<_>>()?
        };
        let mut sent = 0;
        for (id, text, recipient) in rows {
            let mut row = crew_store::strict::parse(text.as_bytes()).map_err(Error::from)?;
            let Ok(owner) = self.principal(&recipient, None) else {
                continue;
            };
            let Some(native) = self
                .clients
                .iter()
                .find(|(_, c)| c.spec.recipient == recipient)
                .map(|(id, _)| id.clone())
            else {
                continue;
            };
            let spec = self.clients[&native].spec.clone();
            let gate = self.refresh_gate(&native)?;
            if gate.old || gate.bootstrapping || gate.pull_only().is_some() {
                continue;
            }
            if spec.provider != "e1-fake" {
                self.native_task(&spec, &id, &mut row, &owner)?;
                sent += 1;
                continue;
            }
            let call = self.session_call(&native, json!({"op":"prepare_dispatch"}))?;
            let (provider_id, turn_id) = validate_call(&call, &spec)?;
            let attempt = format!("task-{}", provider_id);
            let mid = format!("task-{}", hash(&attempt));
            let body = row["next_action"]
                .as_str()
                .ok_or_else(|| Error::from("task_body"))?
                .to_owned();
            let at = stamp(self.clock.now_ms())?;
            let generation = self.generation().to_owned();
            let message = json!({"id":mid,"from":owner,"to":recipient,"text":body,"admitted_at":at,"task_id":id});
            row["status"] = Value::String("active".into());
            let tx = self
                .receipt
                .database_mut()
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute("INSERT INTO attempts(id,task_id,state,provider,owner,native_id,endpoint,core_generation,body_hash,provider_id,turn_id,attempted_at) VALUES(?,?,'attempted',?,?,?,?,?,?,?,?,?)",
                params![attempt,id,spec.provider,owner,native,spec.endpoint.to_str(),generation,hash(&body),provider_id,turn_id,at])?;
            tx.execute(
                "UPDATE tasks SET row=? WHERE id=?",
                params![row.to_string(), id],
            )?;
            tx.execute("INSERT INTO mail(id,recipient,row,body_hash,delivery,task_id) VALUES(?,?,?,?,'admitted',?)",
                params![mid,recipient,message.to_string(),hash(&body),id])?;
            tx.commit()?;
            // The start request has metadata only. Work text leaves solely through pull.
            let outcome = self.session_call(
                &native,
                json!({"op":"spawn","task_id":id,"attempt_id":attempt,
                "provider_id":provider_id,"turn_id":turn_id,"native_id":native}),
            )?;
            if outcome["outcome"] != "effect_recorded" {
                self.alarm("receipt_alarm", &attempt, "provider_result_unknown")?;
            }
            sent += 1;
        }
        Ok(sent)
    }
    fn wake(&mut self, api_only: bool, busy: &BTreeSet<String>) -> Result<usize> {
        let agents = self.agents_snapshot.read(self.receipt.database())?;
        let rows: Vec<(String, String, String, bool)> = {
            // Match service_native's FIFO so the wake and inbox select the same queue head.
            let mut q = self.receipt.database().prepare(
                "SELECT m.id,m.recipient,r.native_id,w.id IS NOT NULL FROM mail m LEFT JOIN task_policy t ON m.task_id=t.id
                 JOIN mail_routes r ON r.recipient=m.recipient
                 LEFT JOIN wakes w ON w.id='wake:'||m.id AND w.native_id=r.native_id AND w.endpoint=r.endpoint
                 WHERE m.delivery='admitted' AND m.read_at IS NULL
                 AND NOT EXISTS(SELECT 1 FROM meta WHERE key='mail-output:'||m.id)
                 AND (m.task_id IS NULL OR t.mail_eligible)
                 AND w.delivered_at IS NULL
                 ORDER BY m.rowid",
            )?;
            q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<rusqlite::Result<_>>()?
        };
        let mut sent = 0;
        for (mid, recipient, native, pending) in rows {
            if let Some(lifetime) = agents[&recipient]["spawn_request"].as_str()
                && worker_fuel::breaker::pending(self.receipt.database(), lifetime)?
            {
                continue;
            }
            if !self.bootstrap_mail_allowed(&recipient, &mid) {
                continue;
            }
            if !self.clients.contains_key(&native) {
                continue;
            }
            // A busy holder can retry pending wakes on the first idle tick.
            if pending && busy.contains(&native) {
                continue;
            }
            if self.principal(&recipient, Some(&native)).is_err() {
                continue;
            }
            if !self
                .refresh_gate(&native)?
                .wake_allowed(self.receipt.database(), &native, &mid)?
            {
                continue;
            }
            if api_only && !self.clients[&native].spec.claude_api() {
                continue;
            }
            let spec = &self.clients[&native].spec;
            let identity = if spec.claude_included() {
                native_auth::claude_credential_identity()
            } else {
                Value::Null
            };
            if !native_auth::wake_allowed(self.receipt.database(), spec, &identity)? {
                continue;
            }
            let governed = spec.claude_subscription_governed();
            let model = self.clients[&native].spec.model.clone();
            let ms = self.clock.now_ms();
            if governed
                && !claude_admission::ready(self.receipt.database(), &mid, &native, &model, ms)?
            {
                continue;
            }
            let endpoint = self.clients[&native]
                .spec
                .endpoint
                .to_string_lossy()
                .into_owned();
            if governed
                && !claude_admission::claim(self.receipt.database_mut(), &mid, &native, &model, ms)?
            {
                continue;
            }
            let wid = format!("wake:{mid}");
            let wake = match self.receipt.wake(&wid, &recipient, &native, &endpoint) {
                Ok(wake) => wake,
                Err(error) if error.reason == "storage" => return Err(error.into()),
                Err(_) => continue,
            };
            let mut request = json!({"op":"wake","text":wake["text"],"wake_id":wid});
            if !identity.is_null() {
                request["claude_credential_identity"] = identity;
            }
            let result = match self.session_call(&native, request) {
                Ok(result) => result,
                Err(error) if error.reason == "storage" => return Err(error),
                Err(_) => continue,
            };
            if result["outcome"] == "refused" && result["reason"] == "native_busy" {
                // The holder refused before input. Keep the claim and recheck
                // the current allowance before its next dispatch attempt.
                continue;
            }
            if result["outcome"] != "effect_recorded" {
                self.alarm("receipt_alarm", &mid, "wake_unknown")?;
                continue;
            }
            match self.receipt.wake_delivered(&wid, &native, &endpoint) {
                Ok(_) => sent += 1,
                Err(error) if error.reason == "storage" => return Err(error.into()),
                Err(error) => self.alarm("receipt_alarm", &mid, &error.reason)?,
            }
        }
        Ok(sent)
    }
    fn reconcile(&mut self) -> Result<()> {
        let rows: Vec<(String, Option<String>, String, String)> = {
            let mut q=self.receipt.database().prepare("SELECT id,mail_id,native_id,provider_id FROM attempts WHERE state IN ('attempted','uncertain') AND native_id IS NOT NULL AND provider_id IS NOT NULL")?;
            q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<rusqlite::Result<_>>()?
        };
        let active_keys: BTreeSet<(String, String)> = rows
            .iter()
            .filter_map(|(attempt, message, _, _)| {
                message.as_ref().map(|mid| (attempt.clone(), mid.clone()))
            })
            .collect();
        self.reconcile_seen.retain(|k, _| active_keys.contains(k));
        let mut root_fingerprints: BTreeMap<PathBuf, Option<NativeRootFingerprint>> =
            BTreeMap::new();
        for (attempt, message, native, provider_id) in rows {
            let saved: Option<String> = self
                .receipt
                .database()
                .query_row(
                    "SELECT spec FROM sessions WHERE native_id=?",
                    [&native],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(saved) = saved {
                let spec: LaunchSpec =
                    serde_json::from_str(&saved).map_err(|_| Error::from("stored_spec"))?;
                if spec.provider != "e1-fake" {
                    if let Some(mid) = message.as_deref() {
                        let cache_key = (attempt.clone(), mid.to_owned());
                        let fp = root_fingerprints
                            .entry(spec.record_root.clone())
                            .or_insert_with(|| native_root_fingerprint(&spec.record_root))
                            .clone();
                        if let Some(ref current) = fp
                            && self.reconcile_seen.get(&cache_key) == Some(current)
                        {
                            continue;
                        }
                        match crew_store::native::locate(&spec.provider, &spec.record_root, &native)
                        {
                            Ok(source) => match self.receipt.accept_native(mid, &source) {
                                Ok(_) => {
                                    self.reconcile_seen.remove(&cache_key);
                                }
                                Err(error) if error.reason == "storage" => {
                                    return Err(error.into());
                                }
                                Err(_) => {
                                    if let Some(current) = fp {
                                        self.reconcile_seen.insert(cache_key, current);
                                    }
                                }
                            },
                            Err(reason) => {
                                self.alarm("receipt_alarm", &attempt, reason)?;
                                if let Some(current) = fp {
                                    self.reconcile_seen.insert(cache_key, current);
                                }
                            }
                        }
                    } else {
                        self.alarm("receipt_alarm", &attempt, "native_mail_binding_missing")?;
                    }
                    continue;
                }
            }
            if !self.clients.contains_key(&native) {
                continue;
            }
            let result =
                self.session_call(&native, json!({"op":"readback","provider_id":provider_id}));
            let (kind, reason) = match result {
                Err(error) if error.reason == "storage" => return Err(error),
                Err(_) => ("transport", "receipt_transport_unknown"),
                Ok(value) => match value["outcome"].as_str() {
                    Some("missing") => ("missing", "receipt_missing"),
                    Some("unknown") => ("unknown", "receipt_version_unknown"),
                    Some("refused" | "exited") => ("refused", "receipt_readback_refused"),
                    Some("receipt" | "present" | "accepted" | "consumed") => {
                        ("positive", "positive_readback_requires_native_proof")
                    }
                    _ => ("unknown", "receipt_version_unknown"),
                },
            };
            if let Some(mid) = message {
                if kind == "positive" {
                    self.alarm("receipt_alarm", &attempt, reason)?;
                } else {
                    self.receipt.observe(&mid, kind)?;
                }
            } else {
                self.alarm("receipt_alarm", &attempt, reason)?;
            }
        }
        Ok(())
    }
    pub fn complete(&mut self, native: &str, turn: &str) -> Result<Value> {
        let ms = self.check_clock()?;
        Ok(self.receipt.complete(native, turn, ms)?)
    }
    pub fn boundary(&mut self, native: &str, event: &str, kind: &str) -> Result<Value> {
        let ms = self.check_clock()?;
        let result = self.receipt.boundary(native, event, kind, ms)?;
        self.clients.remove(native);
        Ok(result)
    }
    pub fn advance(&mut self, ms: i64) -> Result<Value> {
        self.clock.advance(ms).map_err(Error::from)?;
        self.check_clock()?;
        Ok(json!({"outcome":"clock","at_ms":ms}))
    }
    pub fn status(&self) -> Result<Value> {
        let mut q=self.receipt.database().prepare("SELECT native_id,recipient,state,driver,generation,record_root FROM sessions ORDER BY native_id")?;
        let mut rows=q.query_map([],|r|Ok(json!({"native_id":r.get::<_,String>(0)?,"recipient":r.get::<_,Option<String>>(1)?,
            "state":r.get::<_,String>(2)?,"driver":r.get::<_,Option<String>>(3)?,"generation":r.get::<_,Option<String>>(4)?,
            "record_root":r.get::<_,Option<String>>(5)?})))?.collect::<rusqlite::Result<Vec<_>>>()?;
        let registry = commands::meta(self.receipt.database(), "snapshot:agents.json", json!({}))?;
        let parent_chains = parent_chains(self.receipt.database(), &registry)?;
        let mut native_failures: Vec<_> = registry
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, agent)| agent["status"] == "failed")
            .map(|(name, agent)| json!({"name":name,"outcome":agent["outcome"]}))
            .collect();
        native_failures.extend(self.pending_spawn_failures(&registry)?);
        for row in &mut rows {
            if !matches!(row["state"].as_str(), Some("running" | "dead")) {
                continue;
            }
            let native = row["native_id"].as_str().unwrap();
            let current: bool = self.receipt.database().query_row(
                "SELECT EXISTS(SELECT 1 FROM mail_routes WHERE native_id=?)",
                [native],
                |r| r.get(0),
            )?;
            if current && let Some(failure) = native_auth::failure(self.receipt.database(), native)?
            {
                if !native_failures
                    .iter()
                    .any(|existing| existing["name"] == row["recipient"])
                {
                    native_failures
                        .push(json!({"name":row["recipient"],"outcome":failure["reason"]}));
                }
                row["state"] = json!("failed");
                row["failure"] = failure["reason"].clone();
            }
        }
        let models: serde_json::Map<String, Value> =
            crew_store::model_policy::live(&self.state, self.receipt.database(), &registry)?
                .iter()
                .map(|(name, entry)| (name.clone(), crew_store::model_policy::summary(entry)))
                .collect();
        let mut unread = self.receipt.database().prepare(
            "SELECT p.name, count(m.id) FROM principals p
             LEFT JOIN mail m ON m.recipient=p.name AND m.read_at IS NULL
             WHERE p.kind='helper' GROUP BY p.name ORDER BY p.name",
        )?;
        let unread_mail = unread
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, json!(row.get::<_, i64>(1)?)))
            })?
            .collect::<rusqlite::Result<serde_json::Map<_, _>>>()?;
        Ok(
            json!({"outcome":"core_ready","models":models,"core_pid":std::process::id(),"core_generation":self.generation(),"sessions":rows,"parent_chains":parent_chains,"native_failures":native_failures,"unread_mail":unread_mail,"at_ms":self.clock.now_ms(),"xhigh":self.xhigh_capacity()?,"freeze":crew_store::freeze::status(self.receipt.database())?,"lead_bootstrap_mail":self.lead_bootstrap_mail}),
        )
    }
}
fn validate_call(call: &Value, spec: &LaunchSpec) -> Result<(String, String)> {
    if call["outcome"] != "native_call"
        || call["native_id"] != spec.native_id
        || call["provider"] != spec.provider
    {
        return Err("provider_call_binding".into());
    }
    if spec.provider != "e1-fake" {
        let effective = &call["effective"];
        if effective["native_id"] != spec.native_id
            || effective["provider"] != spec.provider
            || effective["model"] != spec.model
            || effective["mode"] != spec.mode
            || effective["cwd"].as_str() != spec.cwd.to_str()
        {
            return Err("effective_spec".into());
        }
    }
    let get = |key: &str| {
        call[key]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() < 128 && !s.chars().any(char::is_control))
            .map(str::to_owned)
            .ok_or_else(|| Error::from("provider_call_identity"))
    };
    Ok((get("provider_id")?, get("turn_id")?))
}

fn next_repeat_due(now_ms: i64, due_ms: i64, seconds: i64) -> Result<String> {
    if seconds <= 0 {
        return Err("timer_interval".into());
    }
    let interval = seconds.checked_mul(1000).ok_or("clock")?;
    // Deliver one occurrence after a gap and advance past all missed slots.
    let slots = now_ms
        .checked_sub(due_ms)
        .and_then(|elapsed| elapsed.checked_div(interval))
        .and_then(|elapsed_slots| elapsed_slots.checked_add(1))
        .ok_or("clock")?;
    let next = slots
        .checked_mul(interval)
        .and_then(|delta| due_ms.checked_add(delta))
        .ok_or("clock")?;
    stamp(next)
}

fn step_back_body(rotation: u64) -> String {
    let model = ["Opus", "astra", "ChatGPT xhigh", "Gemini"][(rotation % 4) as usize];
    format!(
        "Six-hour step-back. The next voice is {model}. Choose whether to ask it based on quota and \
        timing. Give it the morning summary, backlog and meta.md. Ask what the crew should stop, \
        what it should do instead, and which rule is wrong. Decide and record the outcome in meta.md."
    )
}

#[cfg(test)]
mod reconcile_cache_tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn native_root_fingerprint_tracks_jsonl_changes_and_rejects_symlinks() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("crew-reconcile-fp-{}-{nonce}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let root = fs::canonicalize(&dir).unwrap();
        let nested = root.join("2026/11/28");
        fs::create_dir_all(&nested).unwrap();

        let empty = native_root_fingerprint(&root).unwrap();
        assert!(empty.is_empty());

        let log = nested.join("session.jsonl");
        fs::write(&log, b"{\"type\":\"session_meta\"}\n").unwrap();
        let fp1 = native_root_fingerprint(&root).unwrap();
        assert_eq!(fp1.len(), 1);
        assert_eq!(fp1, native_root_fingerprint(&root).unwrap());

        fs::write(&log, b"{\"type\":\"session_meta\"}\n{\"type\":\"turn\"}\n").unwrap();
        let fp2 = native_root_fingerprint(&root).unwrap();
        assert_ne!(fp1, fp2);

        let link = nested.join("alias.jsonl");
        symlink(&log, &link).unwrap();
        assert!(native_root_fingerprint(&root).is_none());

        let _ = fs::remove_dir_all(&dir);
    }
}
