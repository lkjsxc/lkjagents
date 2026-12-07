//! Caller-owned inbox output. A read mark is not a native consumption receipt.
use crate::{
    Store,
    mail::{self, Error},
    strict,
};
use chrono::{SecondsFormat, Utc};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, Error>;
const OUTPUT_BUDGET: usize = 3500;
const POLL: Duration = Duration::from_millis(100);
// Browser prompt claims have a separate owner and native/provider reconciliation.
// Only an intact caller-owned output claim can be explicitly retried here.
const LOCAL_CLAIM: &str = "json_extract(f.value,'$.state')='claimed'
    AND json_type(f.value,'$.token')='text' AND json_extract(f.value,'$.token')!=''
    AND json_type(f.value,'$.route') IS NULL
    AND json_extract(f.value,'$.mail_id')=m.id
    AND json_extract(f.value,'$.recipient')=m.recipient
    AND json_extract(f.value,'$.body_hash')=m.body_hash";
fn db<T>(value: rusqlite::Result<T>) -> Result<T> {
    value.map_err(|_| Error::new("storage"))
}
fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}
fn hash(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}
pub(crate) fn key(id: &str) -> String {
    format!("mail-output:{id}")
}
/// Whether the caller can read its mail through the local inbox right now.
pub fn addressable(c: &rusqlite::Connection, recipient: &str) -> Result<bool> {
    if recipient == "concierge" {
        // A concierge in an external holder reads its mail here.
        return db(c.query_row("SELECT EXISTS(SELECT 1 FROM principals WHERE name='concierge' AND kind='resident' AND state='live')
            AND EXISTS(SELECT 1 FROM meta WHERE key='concierge-external' AND value='true')
            AND NOT EXISTS(SELECT 1 FROM sessions WHERE recipient='concierge' AND state='running')",[],|r|r.get(0)));
    }
    if recipient == "lead" {
        // A lead that runs outside a native session (an external holder) reads its mail here.
        return db(c.query_row("SELECT EXISTS(SELECT 1 FROM principals WHERE name='lead' AND kind='resident' AND state='live')
            AND EXISTS(SELECT 1 FROM meta WHERE key='lead-external' AND value='true')",[],|r|r.get(0)));
    }
    db(c.query_row("SELECT EXISTS(SELECT 1 FROM principals WHERE name=? AND kind='stream' AND state='working')",[recipient],|r|r.get(0)))
}
fn nonce() -> Result<String> {
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|_| Error::new("output_nonce"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}
struct Claim {
    id: String,
    token: String,
    body_hash: String,
    block: String,
}
enum Next {
    Empty,
    Budget,
    Claimed(Claim),
}
#[derive(Debug, serde::Serialize)]
pub struct Summary {
    pub printed: usize,
    pub remaining: usize,
    pub unconfirmed: usize,
}
pub struct Inbox {
    store: Store,
    recipient: String,
    output_lock: PathBuf,
}
impl Inbox {
    pub fn open(state: &Path, recipient: &str) -> Result<Self> {
        if ["lead", "concierge"].contains(&recipient) && state.is_absolute() {
            // Addressable only while the Core runs with that seat in an external holder.
            return Self::open_as(state, recipient);
        }
        let suffix = recipient
            .strip_prefix("chatgpt:")
            .ok_or_else(|| Error::new("inbox_recipient"))?;
        if !state.is_absolute()
            || suffix.is_empty()
            || suffix.len() >= 120
            || !suffix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        {
            return Err(Error::new("inbox_recipient"));
        }
        Self::open_as(state, recipient)
    }
    fn open_as(state: &Path, recipient: &str) -> Result<Self> {
        // No core flock: admission and a caller's read marks work while the core owns authority.
        let store = Store::open(state)
            .map_err(|r| Error::new(r.refused.as_deref().unwrap_or("storage")))?;
        let inbox = Self {
            store,
            recipient: recipient.into(),
            output_lock: state.join(format!("inbox-output-{}.lock", hash(recipient))),
        };
        inbox.addressable()?;
        Ok(inbox)
    }
    /// Explicit --all reprints only confirmed prior reads. Unconfirmed claims
    /// remain fenced and the ordinary unread path still reserves before output.
    pub fn history<W: Write>(&self, output: &mut W) -> Result<()> {
        let mut q = db(self.store.connection.prepare(
            "SELECT id,row FROM mail WHERE recipient=? AND read_at IS NOT NULL ORDER BY read_at,id",
        ))?;
        for row in db(q.query_map([&self.recipient], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        }))? {
            let (id, text) = db(row)?;
            let row = strict::parse(text.as_bytes()).map_err(|_| Error::new("stored_payload"))?;
            let body = row["text"]
                .as_str()
                .ok_or_else(|| Error::new("stored_payload"))?;
            writeln!(
                output,
                "[crew mail #{} from {}]\n{}",
                id,
                row["from"].as_str().unwrap_or("unknown"),
                body
            )
            .map_err(|_| Error::new("output"))?;
        }
        output.flush().map_err(|_| Error::new("output"))
    }
    fn addressable(&self) -> Result<()> {
        let live = addressable(&self.store.connection, &self.recipient)?;
        if live {
            Ok(())
        } else {
            Err(Error::new("recipient_unaddressable"))
        }
    }
    // Ordinary writers share this guard and still compete through SQLite claims.
    // Explicit recovery excludes live local writers, but never holds a database
    // transaction across stdout or a polling wait. Process exit releases the guard.
    fn lock_output(&self, fenced: bool) -> Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&self.output_lock)
            .map_err(|_| Error::new("output_lock"))?;
        let mode = if fenced { libc::LOCK_EX } else { libc::LOCK_SH };
        if unsafe { libc::flock(file.as_raw_fd(), mode | libc::LOCK_NB) } != 0 {
            return Err(Error::new("output_busy"));
        }
        Ok(file)
    }
    fn next(&mut self, budget: Option<usize>, fenced: bool) -> Result<Next> {
        let tx = db(self
            .store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate))?;
        crate::freeze::require_open(&tx)?;
        let live = addressable(&tx, &self.recipient)?;
        if !live {
            return Err(Error::new("recipient_unaddressable"));
        }
        let filter = if fenced { LOCAL_CLAIM } else { "f.key IS NULL" };
        let row: Option<(String,String,String,Option<String>)>=db(tx.query_row(
            &format!("SELECT m.id,m.row,m.body_hash,f.value FROM mail m LEFT JOIN task_policy t ON t.id=m.task_id
             LEFT JOIN meta f ON f.key='mail-output:'||m.id
             WHERE m.recipient=? AND m.delivery IN ('admitted','passive') AND m.read_at IS NULL
             AND ({filter}) AND (m.task_id IS NULL OR t.mail_eligible)
             ORDER BY m.delivery,COALESCE(json_extract(m.row,'$.admitted_at'),json_extract(m.row,'$.ts')),m.id LIMIT 1"),
            [&self.recipient],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional())?;
        let Some((id, text, body_hash, saved)) = row else {
            return Ok(Next::Empty);
        };
        let value = strict::parse(text.as_bytes()).map_err(|_| Error::new("stored_payload"))?;
        let body = value["text"]
            .as_str()
            .ok_or_else(|| Error::new("stored_payload"))?;
        if hash(body) != body_hash {
            return Err(Error::new("stored_body_hash"));
        }
        let label = value
            .get("id")
            .map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| v.to_string())
            })
            .unwrap_or_else(|| id.clone());
        let at = value["admitted_at"]
            .as_str()
            .or_else(|| value["ts"].as_str())
            .unwrap_or("");
        let sender = value["from"].as_str().unwrap_or("");
        let block = format!("--- #{label} {at} from {sender}\n{body}\n");
        if budget.is_some_and(|left| block.chars().count() > left) {
            return Ok(Next::Budget);
        }
        let token = nonce()?;
        if let Some(saved) = saved {
            // The exclusive output guard proves no current local writer owns
            // the old token. Keep the fence continuously present on retry.
            let mut record =
                strict::parse(saved.as_bytes()).map_err(|_| Error::new("output_claim"))?;
            record["token"] = json!(token);
            record["reclaimed_at"] = json!(now());
            db(tx.execute(
                "UPDATE meta SET value=? WHERE key=?",
                params![record.to_string(), key(&id)],
            ))?;
        } else {
            let record = json!({"mail_id":id,"recipient":self.recipient,"token":token,"body_hash":body_hash,
                "state":"claimed","claimed_at":now()});
            db(tx.execute(
                "INSERT INTO meta(key,value) VALUES(?,?)",
                params![key(&id), record.to_string()],
            ))?;
        }
        db(tx.execute(
            "INSERT INTO events(at,kind,metadata) VALUES(?,'mail_output_claimed',?)",
            params![
                now(),
                json!({"mail_id":id,"recipient":self.recipient,"body_hash":body_hash}).to_string()
            ],
        ))?;
        db(tx.commit())?;
        Ok(Next::Claimed(Claim {
            id,
            token,
            body_hash,
            block,
        }))
    }
    fn printed(&mut self, claim: &Claim) -> Result<()> {
        let tx = db(self
            .store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate))?;
        crate::freeze::require_open(&tx)?;
        let saved: String = db(tx.query_row(
            "SELECT value FROM meta WHERE key=?",
            [key(&claim.id)],
            |r| r.get(0),
        ))?;
        let mut saved: Value =
            strict::parse(saved.as_bytes()).map_err(|_| Error::new("output_claim"))?;
        if saved["token"] != claim.token
            || saved["recipient"] != self.recipient
            || saved["body_hash"] != claim.body_hash
            || saved["state"] != "claimed"
        {
            return Err(Error::new("output_claim"));
        }
        let at = now();
        let changed=db(tx.execute(
            "UPDATE mail SET read_at=? WHERE id=? AND recipient=? AND body_hash=? AND delivery IN ('admitted','passive') AND read_at IS NULL",
            params![at,claim.id,self.recipient,claim.body_hash]))?;
        if changed != 1 {
            return Err(Error::new("output_mark"));
        }
        saved["state"] = json!("printed");
        saved["printed_at"] = json!(at);
        db(tx.execute(
            "UPDATE meta SET value=? WHERE key=?",
            params![saved.to_string(), key(&claim.id)],
        ))?;
        db(tx.execute(
            "INSERT INTO events(at,kind,metadata) VALUES(?,'mail_output_printed',?)",
            params![
                at,
                json!({"mail_id":claim.id,"recipient":self.recipient,"body_hash":claim.body_hash})
                    .to_string()
            ],
        ))?;
        db(tx.commit())?;
        Ok(())
    }
    fn counts(&self) -> Result<(usize, usize, usize)> {
        let remaining = db(self.store.connection.query_row(
            "SELECT count(*) FROM mail m LEFT JOIN task_policy t ON t.id=m.task_id
             WHERE m.recipient=? AND m.delivery IN ('admitted','passive') AND m.read_at IS NULL
             AND NOT EXISTS(SELECT 1 FROM meta WHERE key='mail-output:'||m.id)
             AND (m.task_id IS NULL OR t.mail_eligible)",
            [&self.recipient],
            |r| r.get::<_, i64>(0),
        ))?;
        let (unconfirmed, recoverable) = db(self.store.connection.query_row(
            &format!("SELECT count(*),count(CASE WHEN ({LOCAL_CLAIM}) AND m.delivery IN ('admitted','passive')
             AND (m.task_id IS NULL OR t.mail_eligible) THEN 1 END)
             FROM mail m JOIN meta f ON f.key='mail-output:'||m.id
             LEFT JOIN task_policy t ON t.id=m.task_id WHERE m.recipient=? AND m.read_at IS NULL"),
            [&self.recipient],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        ))?;
        Ok((
            usize::try_from(remaining).map_err(|_| Error::new("storage_count"))?,
            usize::try_from(unconfirmed).map_err(|_| Error::new("storage_count"))?,
            usize::try_from(recoverable).map_err(|_| Error::new("storage_count"))?,
        ))
    }
    pub fn print<W: Write>(&mut self, output: &mut W, wait: Duration) -> Result<Summary> {
        self.print_mode(output, wait, false)
    }
    /// Explicitly retry local output claims, including a possible prior flush
    /// whose read mark was lost. Never select ordinary unread mail.
    pub fn print_fenced<W: Write>(&mut self, output: &mut W) -> Result<Summary> {
        self.print_mode(output, Duration::ZERO, true)
    }
    fn print_mode<W: Write>(
        &mut self,
        output: &mut W,
        wait: Duration,
        fenced: bool,
    ) -> Result<Summary> {
        let recovery_guard = if fenced {
            Some(self.lock_output(true)?)
        } else {
            None
        };
        let until = Instant::now()
            .checked_add(wait)
            .ok_or_else(|| Error::new("wait_range"))?;
        let mut printed = 0;
        let mut used = 0usize;
        loop {
            let budget = (!fenced && printed > 0).then(|| OUTPUT_BUDGET.saturating_sub(used));
            let guard = if recovery_guard.is_none() {
                Some(self.lock_output(false)?)
            } else {
                None
            };
            match self.next(budget, fenced)? {
                Next::Claimed(claim) => {
                    if output
                        .write_all(claim.block.as_bytes())
                        .and_then(|_| output.flush())
                        .is_err()
                    {
                        let tx = db(self
                            .store
                            .connection
                            .transaction_with_behavior(TransactionBehavior::Immediate))?;
                        crate::freeze::require_open(&tx)?;
                        mail::alarm_once(
                            &tx,
                            &format!("output-alarm:{}", claim.id),
                            "receipt_alarm",
                            &json!({"mail_id":claim.id,"recipient":self.recipient,"reason":"output_unconfirmed"}),
                            &now(),
                        )?;
                        db(tx.commit())?;
                        return Err(Error::new("output_write"));
                    }
                    // Full output must precede this caller-owned mark. No native effect state changes.
                    self.printed(&claim)?;
                    used = used.saturating_add(claim.block.chars().count());
                    printed += 1;
                }
                Next::Empty if printed == 0 && Instant::now() < until => {
                    drop(guard);
                    if self.counts()?.1 > 0 {
                        break;
                    }
                    std::thread::sleep(POLL.min(until.saturating_duration_since(Instant::now())));
                }
                Next::Empty | Next::Budget => break,
            }
        }
        let (remaining, unconfirmed, recoverable) = self.counts()?;
        if printed == 0 && (fenced || unconfirmed == 0) {
            let scope = if fenced {
                "recoverable fenced"
            } else {
                "unread"
            };
            writeln!(output, "(no {scope} mail for {})", self.recipient)
                .map_err(|_| Error::new("output_write"))?;
        }
        if remaining > 0 {
            writeln!(output, "({remaining} more unread; run crew inbox again)")
                .map_err(|_| Error::new("output_write"))?;
        }
        if unconfirmed > 0 {
            writeln!(
                output,
                "({unconfirmed} unread with unconfirmed output; automatic replay is fenced{})",
                if recoverable > 0 {
                    format!(
                        "; recover {recoverable} local output claim(s) with crew inbox {} --fenced",
                        self.recipient
                    )
                } else {
                    String::new()
                }
            )
            .map_err(|_| Error::new("output_write"))?;
        }
        output.flush().map_err(|_| Error::new("output_write"))?;
        Ok(Summary {
            printed,
            remaining,
            unconfirmed,
        })
    }
}
