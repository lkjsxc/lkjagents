//! Durable mail and receipt policy. Transport and native record verification are adapter responsibilities.
use crate::{Store, clock::Clock};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{DirBuilder, File, OpenOptions},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, OpenOptionsExt},
    },
    path::Path,
};

#[derive(Debug, Serialize)]
pub struct Error {
    pub reason: String,
}
impl Error {
    pub(crate) fn new(reason: &str) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}
type Result<T> = std::result::Result<T, Error>;
fn db<T>(value: rusqlite::Result<T>) -> Result<T> {
    value.map_err(|_| Error::new("storage"))
}
fn timestamp(ms: i64) -> Result<String> {
    if ms < 0 {
        return Err(Error::new("clock"));
    }
    DateTime::<Utc>::from_timestamp_millis(ms)
        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .ok_or_else(|| Error::new("clock"))
}
fn hash(body: &str) -> String {
    format!("{:x}", Sha256::digest(body.as_bytes()))
}
fn valid(value: &str) -> bool {
    !value.is_empty() && value.len() <= 1024 && !value.chars().any(char::is_control)
}
fn open(state: &Path) -> Result<Store> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(state)
        .map_err(|_| Error::new("storage"))?;
    Store::open(state).map_err(|r| Error::new(r.refused.as_deref().unwrap_or("storage")))
}
/// Commit an alarm and its suppression marker together, including inside a caller's transaction.
/// The caller's key identifies one waiting state, not one polling invocation.
pub fn alarm_once(
    c: &Connection,
    key: &str,
    kind: &str,
    metadata: &Value,
    at: &str,
) -> Result<i64> {
    db(c.execute_batch("SAVEPOINT durable_alarm"))?;
    let result = (|| {
        let previous: Option<String> = db(c
            .query_row("SELECT value FROM meta WHERE key=?", [key], |r| r.get(0))
            .optional())?;
        if let Some(value) = previous {
            return value.parse::<i64>().map_err(|_| Error::new("alarm_marker"));
        }
        db(c.execute(
            "INSERT INTO events(at,kind,metadata) VALUES(?,?,?)",
            params![at, kind, metadata.to_string()],
        ))?;
        let seq = c.last_insert_rowid();
        db(c.execute(
            "INSERT INTO meta(key,value) VALUES(?,?)",
            params![key, seq.to_string()],
        ))?;
        Ok(seq)
    })();
    match result {
        Ok(seq) => {
            db(c.execute_batch("RELEASE durable_alarm"))?;
            Ok(seq)
        }
        Err(error) => {
            let _ = c.execute_batch("ROLLBACK TO durable_alarm; RELEASE durable_alarm");
            Err(error)
        }
    }
}
fn event(c: &Connection, mail_id: &str, reason: &str, at: &str) -> Result<i64> {
    let state: Option<String> = db(c
        .query_row("SELECT delivery FROM mail WHERE id=?", [mail_id], |r| {
            r.get(0)
        })
        .optional())?;
    let key = format!(
        "mail-alarm:{}",
        hash(&json!([mail_id, state, reason]).to_string())
    );
    alarm_once(
        c,
        &key,
        "receipt_alarm",
        &json!({"mail_id":mail_id,"reason":reason}),
        at,
    )
}

// A policy refusal commits only its alarm; no mail, attempt or wake row changes.
fn refuse<T>(tx: Transaction<'_>, id: &str, reason: &str, wake: bool, at: &str) -> Result<T> {
    if wake {
        let state: Option<bool> = db(tx
            .query_row(
                "SELECT delivered_at IS NOT NULL FROM wakes WHERE id=?",
                [id],
                |r| r.get(0),
            )
            .optional())?;
        let key = format!(
            "wake-alarm:{}",
            hash(&json!([id, state, reason]).to_string())
        );
        alarm_once(
            &tx,
            &key,
            "receipt_alarm",
            &json!({"wake_id":id,"reason":reason}),
            at,
        )?;
    } else {
        event(&tx, id, reason, at)?;
    }
    db(tx.commit())?;
    Err(Error::new(reason))
}

/// Admission is allowed while the core is down or holds its authority lock.
pub fn admit(state: &Path, id: &str, recipient: &str, sender: &str, body: &str) -> Result<Value> {
    admit_at(
        state,
        id,
        recipient,
        sender,
        body,
        None,
        Clock::System.now_ms(),
    )
}
pub fn admit_at(
    state: &Path,
    id: &str,
    recipient: &str,
    sender: &str,
    body: &str,
    task_id: Option<&str>,
    at_ms: i64,
) -> Result<Value> {
    admit_options(
        state,
        id,
        recipient,
        sender,
        body,
        task_id,
        at_ms,
        Kind::Question,
        None,
    )
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Owner,
    Done,
    Blocked,
    Question,
    Fyi,
    Meta,
}

impl Kind {
    pub fn delivery(self) -> &'static str {
        if matches!(self, Self::Fyi | Self::Meta) {
            "passive"
        } else {
            "admitted"
        }
    }
}

const LATE_PREFIX: &str = "[LATE after stream close] ";
const UNBOUND_PREFIX: &str = "[UNBOUND ChatGPT report] ";

/// This identity survives addressed follow-ups in the same conversation.
pub fn conversation(row: &Value) -> Option<&str> {
    row["mail_lifetime"]
        .as_str()
        .or_else(|| row["tracking_id"].as_str())
}

pub fn replacing_conversation(row: &Value) -> bool {
    (row["launch_pending"].is_string() && row["launch_pending"] != row["tracking_id"])
        || (row["continuation_request"]["purpose"] != "mail"
            && matches!(
                row["continuation_request"]["stage"].as_str(),
                Some("attempted" | "uncertain")
            ))
}

#[derive(Default)]
pub struct ReportContext {
    pub late: Option<&'static str>,
    pub parent: Option<String>,
    pub conversation: Option<String>,
}

/// Resolve an outbound report, including a prompt that predates report bindings.
pub fn report_context(
    c: &Connection,
    sender: &str,
    binding: Option<&str>,
) -> Result<ReportContext> {
    resolve_report(
        c,
        sender,
        binding,
        Some(|row| conversation(row).is_none() || has_legacy_tracking(row)),
    )
}

/// Admit work from a bound conversation or the current prompt that predates binding.
pub fn admission_context(
    c: &Connection,
    sender: &str,
    binding: Option<&str>,
) -> Result<ReportContext> {
    resolve_report(
        c,
        sender,
        binding,
        Some(|row| {
            has_legacy_tracking(row)
                && conversation(row).is_some_and(|id| valid(id) && row["tracking_id"] == id)
        }),
    )
}

/// Job settlement requires the conversation recorded when the job was admitted.
pub fn conversation_context(
    c: &Connection,
    sender: &str,
    binding: Option<&str>,
) -> Result<ReportContext> {
    resolve_report(c, sender, binding, None)
}

fn has_legacy_tracking(row: &Value) -> bool {
    row["legacy_report_tracking"].is_string() && row["legacy_report_tracking"] == row["tracking_id"]
}

fn resolve_report(
    c: &Connection,
    sender: &str,
    binding: Option<&str>,
    allow_missing_binding: Option<fn(&Value) -> bool>,
) -> Result<ReportContext> {
    let Some(name) = sender.strip_prefix("chatgpt:") else {
        return Ok(ReportContext::default());
    };
    let unbound = ReportContext {
        late: Some("stream_unbound"),
        ..ReportContext::default()
    };
    if binding.is_some_and(|binding| !valid(binding))
        || (binding.is_none() && allow_missing_binding.is_none())
    {
        return Ok(unbound);
    }
    let current: Option<String> = db(c
        .query_row("SELECT row FROM streams WHERE name=?", [name], |row| {
            row.get(0)
        })
        .optional())?;
    let Some(current) = current else {
        return Ok(unbound);
    };
    let current =
        crate::strict::parse(current.as_bytes()).map_err(|_| Error::new("stored_payload"))?;
    let context = |row: &Value, late| ReportContext {
        late,
        parent: Some(row["parent"].as_str().unwrap_or("lead").to_owned()),
        conversation: conversation(row).map(str::to_owned),
    };
    let legacy = binding.is_none() && allow_missing_binding.is_some_and(|allow| allow(&current));
    if legacy || binding.is_some_and(|binding| conversation(&current) == Some(binding)) {
        let late = if replacing_conversation(&current) {
            Some("stream_replaced")
        } else if matches!(current["state"].as_str(), Some("closed" | "retired")) {
            Some("stream_closed")
        } else {
            None
        };
        return Ok(context(&current, late));
    }
    let Some(binding) = binding else {
        return Ok(unbound);
    };
    if let Some(previous) = current["history"]
        .as_array()
        .into_iter()
        .flatten()
        .rev()
        .find(|row| conversation(row) == Some(binding))
    {
        return Ok(context(previous, Some("stream_replaced")));
    }
    Ok(unbound)
}

pub fn original_text(row: &Value) -> Option<&str> {
    let text = row["text"].as_str()?;
    if row["late"] == true {
        text.strip_prefix(LATE_PREFIX)
            .or_else(|| text.strip_prefix(UNBOUND_PREFIX))
    } else {
        Some(text)
    }
}

/// Keep historical and unbound reports for review without admitting a wake.
pub fn classify_delivery(c: &Connection, row: &mut Value, kind: Kind) -> Result<&'static str> {
    let sender = row["from"].as_str().ok_or_else(|| Error::new("address"))?;
    if let Some(reason) = report_context(c, sender, row["sender_conversation"].as_str())?.late {
        return mark_late(row, reason);
    }
    Ok(kind.delivery())
}

pub fn mark_late(row: &mut Value, reason: &str) -> Result<&'static str> {
    let body = row["text"]
        .as_str()
        .ok_or_else(|| Error::new("stored_payload"))?;
    let prefix = if reason == "stream_unbound" {
        UNBOUND_PREFIX
    } else {
        LATE_PREFIX
    };
    row["text"] = json!(format!("{prefix}{body}"));
    row["late"] = json!(true);
    row["late_reason"] = json!(reason);
    Ok("passive")
}

/// Sequence lead's digest with the Store's other events, in the admission transaction.
pub fn record_lead_digest(c: &Connection, id: &str, at: &str) -> Result<()> {
    db(c.execute(
        "INSERT INTO events(at,kind,metadata) VALUES(?,'lead_fyi',?)",
        params![at, json!({"mail_id":id}).to_string()],
    ))?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn admit_options(
    state: &Path,
    id: &str,
    recipient: &str,
    sender: &str,
    body: &str,
    task_id: Option<&str>,
    at_ms: i64,
    kind: Kind,
    sender_conversation: Option<&str>,
) -> Result<Value> {
    let at = timestamp(at_ms)?;

    if ![id, recipient, sender].iter().all(|s| valid(s)) {
        return Err(Error::new("address"));
    }
    if kind.delivery() == "passive" && task_id.is_some() {
        return Err(Error::new("passive_task_mail"));
    }
    let mut store = open(state)?;
    let tx = db(store
        .connection
        .transaction_with_behavior(TransactionBehavior::Immediate))?;
    crate::freeze::require_open(&tx)?;
    let existing: Option<(String, String, String, String, Option<String>)> = db(tx
        .query_row(
            "SELECT recipient,body_hash,delivery,row,task_id FROM mail WHERE id=?",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional())?;
    if let Some((to, saved_hash, delivery, saved_row, saved_task)) = existing {
        let row =
            crate::strict::parse(saved_row.as_bytes()).map_err(|_| Error::new("stored_payload"))?;
        if to != recipient
            || original_text(&row) != Some(body)
            || row["from"] != sender
            || row["sender_conversation"].as_str() != sender_conversation
            || saved_task.as_deref() != task_id
            || row.get("kind").is_some_and(|saved| *saved != json!(kind))
            || (row.get("kind").is_none() && kind != Kind::Question)
        {
            return Err(Error::new("mail_id_conflict"));
        }
        db(tx.commit())?;
        return Ok(json!({"outcome":"noop","mail_id":id,"state":delivery,"body_hash":saved_hash}));
    }
    let mut row =
        json!({"id":id,"from":sender,"to":recipient,"text":body,"admitted_at":at,"kind":kind});
    if let Some(sender_conversation) = sender_conversation {
        row["sender_conversation"] = json!(sender_conversation);
    }
    let delivery = classify_delivery(&tx, &mut row, kind)?;
    let body_hash = hash(
        row["text"]
            .as_str()
            .ok_or_else(|| Error::new("stored_payload"))?,
    );
    db(tx.execute(
        "INSERT INTO mail(id,recipient,row,body_hash,delivery,task_id) VALUES(?,?,?,?,?,?)",
        params![id, recipient, row.to_string(), body_hash, delivery, task_id],
    ))?;
    if recipient == "lead" && delivery == "passive" {
        record_lead_digest(&tx, id, &at)?;
    }
    db(tx.commit())?;
    Ok(json!({"outcome":"admitted","mail_id":id,"body_hash":body_hash}))
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Binding {
    pub provider: String,
    pub provider_id: String,
    pub owner: String,
    pub recipient: String,
    pub native_id: String,
    pub endpoint: String,
    pub turn_id: String,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Receipt {
    pub mail_id: String,
    pub recipient: String,
    pub native_id: String,
    pub endpoint: String,
    pub turn_id: String,
    pub body_hash: String,
    pub record_owner: String,
}
#[derive(Debug, Serialize)]
pub struct Payload {
    pub mail_id: String,
    pub recipient: String,
    pub native_id: String,
    pub endpoint: String,
    pub turn_id: String,
    pub body_hash: String,
    pub body: String,
}
struct Authority {
    _file: File,
}
/// Default builds expose native-proof acceptance only.
#[cfg_attr(
    not(feature = "fixture-receipts"),
    doc = r"
```compile_fail
use crew_store::mail::{Receipt, ReceiptCore};
fn unchecked(core: &mut ReceiptCore, receipt: &Receipt) {
    core.accept(receipt);
}
```
"
)]
pub struct ReceiptCore {
    store: Store,
    _authority: Authority,
    generation: String,
    clock: Clock,
}

fn route(c: &Connection, recipient: &str, native_id: &str, endpoint: &str) -> Result<()> {
    let saved: Option<(String, String)> = db(c
        .query_row(
            "SELECT native_id,endpoint FROM mail_routes WHERE recipient=?",
            [recipient],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional())?;
    match saved {
        Some((n, e)) if n == native_id && e == endpoint => Ok(()),
        _ => Err(Error::new("wrong_endpoint_or_native_id")),
    }
}
impl ReceiptCore {
    pub fn open(state: &Path) -> Result<Self> {
        Self::open_with_clock(state, Clock::System)
    }
    pub fn open_with_clock(state: &Path, clock: Clock) -> Result<Self> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(state)
            .map_err(|_| Error::new("storage"))?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(state.join("core.lock"))
            .map_err(|_| Error::new("storage"))?;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(Error::new("core_running"));
        }
        let authority = Authority { _file: file };
        let store = open(state)?;
        Ok(Self {
            store,
            clock,
            _authority: authority,
            generation: format!(
                "{}-{}",
                std::process::id(),
                Utc::now().timestamp_nanos_opt().unwrap_or_default()
            ),
        })
    }
    /// Lifecycle SQL remains behind this live authority guard.
    pub fn database(&self) -> &Connection {
        &self.store.connection
    }
    pub fn database_mut(&mut self) -> &mut Connection {
        &mut self.store.connection
    }
    pub fn generation(&self) -> &str {
        &self.generation
    }
    pub fn register(&mut self, recipient: &str, native_id: &str, endpoint: &str) -> Result<Value> {
        if ![recipient, native_id, endpoint].iter().all(|s| valid(s)) {
            return Err(Error::new("address"));
        }
        db(self.store.connection.execute(
            "INSERT INTO mail_routes(recipient,native_id,endpoint) VALUES(?,?,?) ON CONFLICT(recipient) DO UPDATE SET native_id=excluded.native_id,endpoint=excluded.endpoint",
            params![recipient,native_id,endpoint]))?;
        Ok(json!({"outcome":"registered","recipient":recipient,"native_id":native_id}))
    }
    pub fn wake(
        &mut self,
        id: &str,
        recipient: &str,
        native_id: &str,
        endpoint: &str,
    ) -> Result<Value> {
        let at = timestamp(self.clock.now_ms())?;
        if !valid(id) {
            return Err(Error::new("wake_id"));
        }
        let tx = db(self
            .store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate))?;
        crate::freeze::require_open(&tx)?;
        if let Err(error) = route(&tx, recipient, native_id, endpoint) {
            return refuse(tx, id, &error.reason, true, &at);
        }
        let eligible: bool = db(tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM mail m WHERE recipient=? AND delivery='admitted' AND read_at IS NULL AND NOT EXISTS(SELECT 1 FROM meta WHERE key='mail-output:'||m.id))",
            [recipient],
            |r| r.get(0),
        ))?;
        if !eligible {
            return Err(Error::new("no_admitted_mail"));
        }
        let existing: Option<(String, String, String, String, Option<String>)> = db(tx
            .query_row(
                "SELECT recipient,native_id,endpoint,created_at,delivered_at FROM wakes WHERE id=?",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional())?;
        let mut insert = existing.is_none();
        if let Some((to, n, e, created, delivered)) = existing
            && (to != recipient || n != native_id || e != endpoint)
        {
            let reassigned: bool = db(tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions s JOIN mail m USING(recipient)
                 WHERE s.native_id=? AND s.recipient=? AND s.endpoint=? AND s.state='closed'
                   AND ?='wake:'||m.id AND m.delivery='admitted' AND m.read_at IS NULL
                   AND NOT EXISTS(SELECT 1 FROM meta WHERE key='mail-output:'||m.id))",
                params![n, to, e, id],
                |r| r.get(0),
            ))?;
            if to != recipient || n == native_id || !reassigned {
                return refuse(tx, id, "wake_id_conflict", true, &at);
            }
            // The successor gets a notification through its own input owner.
            // Preserve the closed owner's original binding and input evidence.
            // An acknowledged notification never released the mail body.
            let retired = format!("retired-wake:{}", hash(&json!([id, n, e]).to_string()));
            db(tx.execute(
                "INSERT INTO meta(key,value) VALUES(?,?)",
                params![
                    retired,
                    json!({"id":id,"recipient":to,"native_id":n,
                    "endpoint":e,"created_at":created,"delivered_at":delivered})
                    .to_string()
                ],
            ))?;
            db(tx.execute("DELETE FROM wakes WHERE id=?", [id]))?;
            insert = true;
        }
        if insert {
            db(tx.execute(
                "INSERT INTO wakes(id,recipient,native_id,endpoint,created_at) VALUES(?,?,?,?,?)",
                params![id, recipient, native_id, endpoint, at.clone()],
            ))?;
        }
        db(tx.commit())?;
        Ok(
            json!({"outcome":"wake","wake_id":id,"native_id":native_id,"endpoint":endpoint,
            "text":"[crew] mail waiting: run crew inbox"}),
        )
    }
    pub fn wake_delivered(&mut self, id: &str, native_id: &str, endpoint: &str) -> Result<Value> {
        let at = timestamp(self.clock.now_ms())?;
        let updated=db(self.store.connection.execute(
            "UPDATE wakes SET delivered_at=COALESCE(delivered_at,?) WHERE id=? AND native_id=? AND endpoint=?",
            params![at.clone(),id,native_id,endpoint]))?;
        if updated != 1 {
            return Err(Error::new("wake_binding"));
        }
        Ok(json!({"outcome":"wake_delivered","wake_id":id}))
    }
    /// The attempted row commits before the payload can leave this function.
    pub fn pull(&mut self, id: &str, binding: &Binding) -> Result<Payload> {
        let at = timestamp(self.clock.now_ms())?;
        if ![&binding.provider, &binding.provider_id, &binding.owner]
            .iter()
            .all(|s| valid(s))
        {
            return Err(Error::new("attempt_identity"));
        }
        if !valid(&binding.turn_id) {
            return Err(Error::new("turn_id"));
        }
        let tx = db(self
            .store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate))?;
        crate::freeze::require_open(&tx)?;
        if let Err(error) = route(
            &tx,
            &binding.recipient,
            &binding.native_id,
            &binding.endpoint,
        ) {
            return refuse(tx, id, &error.reason, false, &at);
        }
        let completed: bool = db(tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM turn_completions WHERE native_id=? AND turn_id=?)",
            params![binding.native_id, binding.turn_id],
            |r| r.get(0),
        ))?;
        if completed {
            return Err(Error::new("turn_already_complete"));
        }
        let saved: Option<(String, String, String, String)> = db(tx
            .query_row(
                "SELECT recipient,delivery,body_hash,row FROM mail WHERE id=?",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional())?;
        let (recipient, state, body_hash, row) = saved.ok_or_else(|| Error::new("mail_missing"))?;
        if recipient != binding.recipient {
            return refuse(tx, id, "wrong_recipient", false, &at);
        }
        if !matches!(state.as_str(), "admitted" | "passive") {
            return Err(Error::new("delivery_fenced"));
        }
        let output_fenced: bool = db(tx.query_row(
            "SELECT read_at IS NOT NULL OR EXISTS(SELECT 1 FROM meta WHERE key=?) FROM mail WHERE id=?",
            params![crate::inbox::key(id),id],|r|r.get(0)))?;
        if output_fenced {
            return Err(Error::new("output_fenced"));
        }
        let row: Value =
            crate::strict::parse(row.as_bytes()).map_err(|_| Error::new("stored_payload"))?;
        let body = row["text"]
            .as_str()
            .ok_or_else(|| Error::new("stored_payload"))?
            .to_owned();
        if hash(&body) != body_hash {
            return Err(Error::new("stored_body_hash"));
        }
        let attempt = format!("pull:{id}");
        let task_id: Option<String> = if ["codex", "claude"].contains(&binding.provider.as_str()) {
            db(
                tx.query_row("SELECT task_id FROM mail WHERE id=?", [id], |row| {
                    row.get(0)
                }),
            )?
        } else {
            None
        };
        db(tx.execute("INSERT INTO attempts(id,mail_id,state,owner,native_id,endpoint,core_generation,body_hash,turn_id,attempted_at,provider,provider_id,task_id) VALUES(?,?,'attempted',?,?,?,?,?,?,?,?,?,?)",
            params![attempt,id,binding.owner,binding.native_id,binding.endpoint,self.generation,body_hash,binding.turn_id,at,binding.provider,binding.provider_id,task_id]))?;
        db(tx.execute("UPDATE mail SET delivery='attempted',consuming_native_id=?,consuming_turn_id=? WHERE id=?",
            params![binding.native_id,binding.turn_id,id]))?;
        db(tx.commit())?;
        Ok(Payload {
            mail_id: id.into(),
            recipient,
            native_id: binding.native_id.clone(),
            endpoint: binding.endpoint.clone(),
            turn_id: binding.turn_id.clone(),
            body_hash,
            body,
        })
    }
    /// Adapter readback must already be positive, pinned-version, recipient-owned evidence.
    /// Pure policy entry point for fake-adapter fault tests. Native transports use accept_native.
    #[cfg(feature = "fixture-receipts")]
    pub fn accept(&mut self, receipt: &Receipt) -> Result<Value> {
        self.accept_proven(receipt, None)
    }
    fn saved_receipt(&self, id: &str) -> Result<Receipt> {
        let bound: bool = db(self.store.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM attempts WHERE mail_id=? AND native_id IS NOT NULL AND endpoint IS NOT NULL AND turn_id IS NOT NULL)",
            [id], |r| r.get(0)))?;
        if !bound {
            let exists: bool = db(self.store.connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM mail WHERE id=?)",
                [id],
                |r| r.get(0),
            ))?;
            let reason = if exists {
                "unbound_import_fence"
            } else {
                "mail_missing"
            };
            event(
                &self.store.connection,
                id,
                reason,
                &timestamp(self.clock.now_ms())?,
            )?;
            return Err(Error::new(reason));
        }
        db(self.store.connection.query_row(
            "SELECT m.recipient,a.native_id,a.endpoint,a.turn_id,a.body_hash FROM attempts a JOIN mail m ON a.mail_id=m.id WHERE m.id=?",
            [id], |r| Ok(Receipt {
                mail_id: id.into(), recipient:r.get(0)?, native_id:r.get(1)?, endpoint:r.get(2)?,
                turn_id:r.get(3)?, body_hash:r.get(4)?, record_owner:r.get(1)?,
            })))
    }
    /// Verify the complete owned record set, then commit evidence and acceptance together.
    pub fn accept_native(&mut self, id: &str, source: &crate::native::Source) -> Result<Value> {
        let at = timestamp(self.clock.now_ms())?;
        let receipt = self.saved_receipt(id)?;
        let state: String = db(self.store.connection.query_row(
            "SELECT state FROM attempts WHERE mail_id=?",
            [id],
            |r| r.get(0),
        ))?;
        if state == "accepted" || state == "consumed" {
            self.audit_native(id)?;
            return Ok(json!({"outcome":"noop","mail_id":id,"state":state}));
        }
        // Source ownership belongs permanently to the original native generation.
        // Liveness cannot revoke the identity needed to prove a late receipt.
        // This guard is unconditional, even when fixture helpers are linked.
        let owner: Option<(Option<String>, Option<String>)> = db(self
            .store
            .connection
            .query_row(
                "SELECT record_root,generation FROM sessions WHERE native_id=?",
                [&receipt.native_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional())?;
        if !owner.is_some_and(|(root, generation)| {
            root.as_deref()
                .is_some_and(|value| source.root.to_str() == Some(value))
                && generation.as_deref().is_some_and(|value| !value.is_empty())
        }) {
            event(&self.store.connection, id, "receipt_root_owner", &at)?;
            return Err(Error::new("receipt_root_owner"));
        }
        let proof = match crate::native::verify(source, &receipt) {
            Ok(proof) => proof,
            Err(reason) => {
                event(&self.store.connection, id, reason, &at)?;
                return Err(Error::new(reason));
            }
        };
        let caller = match crate::native::caller_id(&proof) {
            Ok(caller) => caller,
            Err(reason) => {
                event(&self.store.connection, id, reason, &at)?;
                return Err(Error::new(reason));
            }
        };
        let saved: (Option<String>, Option<String>) = db(self.store.connection.query_row(
            "SELECT provider,provider_id FROM attempts WHERE mail_id=?",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ))?;
        if saved.0.as_deref() != Some(&source.vendor) || saved.1.as_deref() != Some(&caller) {
            event(&self.store.connection, id, "receipt_provider_id", &at)?;
            return Err(Error::new("receipt_provider_id"));
        }
        self.accept_proven(&receipt, Some(&proof))
    }
    /// A re-audit is observational: it can alarm, but can never reset a delivery fence.
    pub fn audit_native(&mut self, id: &str) -> Result<Value> {
        let at = timestamp(self.clock.now_ms())?;
        let receipt = self.saved_receipt(id)?;
        let saved: Option<String> = db(self.store.connection.query_row(
            "SELECT receipt_ref FROM attempts WHERE mail_id=?",
            [id],
            |r| r.get(0),
        ))?;
        let proof = match saved
            .as_deref()
            .and_then(|s| serde_json::from_str::<crate::native::Proof>(s).ok())
        {
            Some(proof) => proof,
            None => {
                event(&self.store.connection, id, "receipt_proof_missing", &at)?;
                return Err(Error::new("receipt_proof_missing"));
            }
        };
        match crate::native::audit(&proof, &receipt) {
            Ok(current) => Ok(
                json!({"outcome":"verified","scope":"witnessed_prefix","later_content":"not_examined","mail_id":id,"receipt_ref":current}),
            ),
            Err(reason) => {
                event(&self.store.connection, id, reason, &at)?;
                Err(Error::new(reason))
            }
        }
    }
    fn accept_proven(
        &mut self,
        receipt: &Receipt,
        proof: Option<&crate::native::Proof>,
    ) -> Result<Value> {
        let at = timestamp(self.clock.now_ms())?;
        let tx = db(self
            .store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate))?;
        type Saved = (
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            String,
        );
        let saved:Option<Saved>=db(tx.query_row(
            "SELECT a.id,a.state,a.native_id,a.endpoint,a.turn_id,a.body_hash,m.recipient FROM attempts a JOIN mail m ON a.mail_id=m.id WHERE m.id=?",
            [&receipt.mail_id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?))).optional())?;
        let (attempt, state, native, endpoint, turn, body_hash, recipient) =
            saved.ok_or_else(|| Error::new("no_attempt"))?;
        let reason = if native.is_none() || endpoint.is_none() || turn.is_none() {
            "unbound_import_fence"
        } else if native.as_deref() != Some(&receipt.record_owner)
            || native.as_deref() != Some(&receipt.native_id)
        {
            "receipt_owner"
        } else if endpoint.as_deref() != Some(&receipt.endpoint) {
            "receipt_endpoint"
        } else if turn.as_deref() != Some(&receipt.turn_id) {
            "receipt_turn"
        } else if recipient != receipt.recipient {
            "receipt_recipient"
        } else if body_hash.as_deref() != Some(&receipt.body_hash) {
            "receipt_body_hash"
        } else {
            ""
        };
        if !reason.is_empty() {
            event(&tx, &receipt.mail_id, reason, &at)?;
            db(tx.commit())?;
            return Err(Error::new(reason));
        }
        if !["attempted", "uncertain", "accepted", "consumed"].contains(&state.as_str()) {
            return Err(Error::new("attempt_state"));
        }
        if state == "accepted" || state == "consumed" {
            db(tx.commit())?;
            return Ok(json!({"outcome":"noop","mail_id":receipt.mail_id,"state":state}));
        }
        let completion: Option<i64> = db(tx
            .query_row(
                "SELECT completed_ms FROM turn_completions WHERE native_id=? AND turn_id=?",
                params![receipt.native_id, receipt.turn_id],
                |r| r.get(0),
            )
            .optional())?;
        let next = if completion.is_some() {
            "consumed"
        } else {
            "accepted"
        };
        db(tx.execute(
            "UPDATE attempts SET state=?,accepted_at=?,consumed_at=?,receipt_ref=? WHERE id=?",
            params![
                next,
                at.clone(),
                completion.map(timestamp).transpose()?,
                proof.map(|p| serde_json::to_string(p).expect("serializable proof")),
                attempt
            ],
        ))?;
        db(tx.execute(
            "UPDATE mail SET delivery=?,read_at=? WHERE id=?",
            params![next, at.clone(), receipt.mail_id],
        ))?;
        db(tx.commit())?;
        Ok(json!({"outcome":next,"mail_id":receipt.mail_id,"state":next}))
    }
    /// Observation is an alarm only. It cannot accept, consume, expire, reset or resend mail.
    pub fn observe(&mut self, id: &str, kind: &str) -> Result<Value> {
        let at = timestamp(self.clock.now_ms())?;
        let reason = match kind {
            "missing" => "receipt_missing",
            "unknown" => "receipt_version_unknown",
            "refused" => "receipt_readback_refused",
            "transport" => "receipt_transport_unknown",
            _ => return Err(Error::new("observation_kind")),
        };
        let state: Option<String> = db(self
            .store
            .connection
            .query_row("SELECT delivery FROM mail WHERE id=?", [id], |r| r.get(0))
            .optional())?;
        let reason = if state.is_some() {
            reason
        } else {
            "mail_missing"
        };
        let alarm = event(&self.store.connection, id, reason, &at)?;
        Ok(json!({"outcome":"alarm","alarm_id":alarm,"mail_id":id,"reason":reason,"state":state}))
    }
    pub fn complete(&mut self, native_id: &str, turn_id: &str, at_ms: i64) -> Result<Value> {
        let completed_at = timestamp(at_ms)?;
        let deadline = at_ms
            .checked_add(60_000)
            .ok_or_else(|| Error::new("clock"))?;
        let tx = db(self
            .store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate))?;
        let known:bool=db(tx.query_row("SELECT EXISTS(SELECT 1 FROM mail_routes WHERE native_id=? UNION SELECT 1 FROM attempts WHERE native_id=?)",
            params![native_id,native_id],|r|r.get(0)))?;
        if !known {
            return Err(Error::new("unknown_session"));
        }
        let recorded = db(tx.execute("INSERT INTO turn_completions(native_id,turn_id,completed_ms) VALUES(?,?,?) ON CONFLICT DO NOTHING",
            params![native_id,turn_id,at_ms]))?;
        // Suspicion is broader than consumption: a later native boundary must
        // expose a lost/aborted bound turn. Replayed old completions add no boundary.
        if recorded != 0 {
            db(tx.execute("INSERT INTO receipt_boundaries(attempt_id,deadline_ms) SELECT id,? FROM attempts WHERE native_id=? AND state='attempted' ON CONFLICT DO NOTHING",
                params![deadline,native_id]))?;
        }
        db(tx.execute("UPDATE mail SET delivery='consumed' WHERE id IN(SELECT mail_id FROM attempts WHERE native_id=? AND turn_id=? AND state='accepted')",
            params![native_id,turn_id]))?;
        let consumed=db(tx.execute("UPDATE attempts SET state='consumed',consumed_at=? WHERE native_id=? AND turn_id=? AND state='accepted'",
            params![completed_at,native_id,turn_id]))?;
        db(tx.commit())?;
        Ok(
            json!({"outcome":"turn_complete","native_id":native_id,"turn_id":turn_id,"consumed":consumed}),
        )
    }
    /// End/death creates suspicion, never proof and never permission to resend.
    pub fn boundary(
        &mut self,
        native_id: &str,
        event_id: &str,
        kind: &str,
        at_ms: i64,
    ) -> Result<Value> {
        timestamp(at_ms)?;
        if !["end", "death"].contains(&kind) || !valid(event_id) {
            return Err(Error::new("boundary"));
        }
        let deadline = at_ms
            .checked_add(60_000)
            .ok_or_else(|| Error::new("clock"))?;
        let tx = db(self
            .store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate))?;
        let known: bool = db(tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE native_id=? UNION SELECT 1 FROM mail_routes WHERE native_id=? UNION SELECT 1 FROM attempts WHERE native_id=?)",
            params![native_id,native_id,native_id], |r| r.get(0)))?;
        if !known {
            return Err(Error::new("unknown_session"));
        }
        let inserted = db(tx.execute("INSERT INTO session_boundaries(native_id,event_id,kind,at_ms) VALUES(?,?,?,?) ON CONFLICT DO NOTHING",
            params![native_id,event_id,kind,at_ms]))?;
        // A generation may be reattached after a prior boundary. Dedupe per attempt.
        db(tx.execute("INSERT INTO receipt_boundaries(attempt_id,deadline_ms) SELECT id,? FROM attempts WHERE native_id=? AND state='attempted' ON CONFLICT DO NOTHING",
            params![deadline,native_id]))?;
        db(tx.execute(
            "UPDATE sessions SET state=? WHERE native_id=?",
            params![if kind == "death" { "dead" } else { "ended" }, native_id],
        ))?;
        // An old generation cannot close a principal already owned by a newer live session.
        db(tx.execute("UPDATE principals SET state=CASE kind WHEN 'helper' THEN 'closed' WHEN 'stream' THEN 'stopped' ELSE state END WHERE name=(SELECT recipient FROM sessions WHERE native_id=?) AND NOT EXISTS(SELECT 1 FROM sessions s WHERE s.recipient=principals.name AND s.native_id<>? AND s.state='running')",
            params![native_id,native_id]))?;
        db(tx.commit())?;
        Ok(json!({"outcome":"session_boundary","kind":kind,"recorded":inserted}))
    }
    pub fn expire(&mut self, at_ms: i64) -> Result<Value> {
        let at = timestamp(at_ms)?;
        let tx = db(self
            .store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate))?;
        let rows = {
            let mut q=db(tx.prepare("SELECT a.id,a.mail_id,a.owner FROM attempts a JOIN receipt_boundaries b ON a.id=b.attempt_id WHERE a.state='attempted' AND b.deadline_ms<=?"))?;
            db(q.query_map([at_ms], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, String>(2)?,
                ))
            }))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| Error::new("storage"))?
        };
        for (attempt, mail, owner) in &rows {
            db(tx.execute(
                "UPDATE attempts SET state='uncertain' WHERE id=?",
                [attempt],
            ))?;
            db(tx.execute("UPDATE mail SET delivery='uncertain' WHERE id=?", [mail]))?;
            db(tx.execute("INSERT INTO events(at,kind,metadata) VALUES(?,'receipt_alarm',?)",
                params![at, json!({"mail_id":mail,"attempt_id":attempt,"owner":owner,"reason":"receipt_deadline"}).to_string()]))?;
        }
        db(tx.commit())?;
        Ok(json!({"outcome":"deadline_check","uncertain":rows.len()}))
    }
}
pub fn inspect(state: &Path, id: &str) -> Result<Value> {
    let store = Store::read(state).map_err(|_| Error::new("storage"))?;
    let row=db(store.connection.query_row(
        "SELECT recipient,body_hash,delivery,read_at,consuming_native_id,consuming_turn_id FROM mail WHERE id=?",[id],
        |r|Ok(json!({"mail_id":id,"recipient":r.get::<_,String>(0)?,"body_hash":r.get::<_,String>(1)?,
            "state":r.get::<_,String>(2)?,"read_at":r.get::<_,Option<String>>(3)?,
            "native_id":r.get::<_,Option<String>>(4)?,"turn_id":r.get::<_,Option<String>>(5)?}))))?;
    Ok(row)
}
