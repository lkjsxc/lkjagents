//! The owner chat: owner messages and concierge messages are independent rows in the
//! command journal, ordered by its sequence. An owner message also hands one mail to concierge.
use crate::{Store, commands, mail::Error};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

pub const OPERATION: &str = "owner_post";
pub const REPLY: &str = "concierge_reply";
pub const MAX_TEXT_BYTES: usize = 64 * 1024;
pub const MAX_FILES: usize = 4;
pub const MAX_ATTACHMENT_BYTES: usize = 1024 * 1024 * 1024;

/// Refuse overflow as well as totals above the Post budget.
pub fn attachments_fit(sizes: impl IntoIterator<Item = usize>) -> bool {
    sizes
        .into_iter()
        .try_fold(0usize, |total, size| {
            total
                .checked_add(size)
                .filter(|&next| next <= MAX_ATTACHMENT_BYTES)
        })
        .is_some()
}
const MAX_IDENTIFIER_BYTES: usize = 128;

type Result<T> = std::result::Result<T, Error>;

fn db<T>(result: rusqlite::Result<T>) -> Result<T> {
    result.map_err(|_| Error::new("storage"))
}

fn valid_identifier(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_IDENTIFIER_BYTES && !value.chars().any(char::is_control)
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Attachment {
    pub name: String,
    pub mime: String,
    pub size: usize,
    pub sha256: String,
}

impl Attachment {
    pub fn valid(&self) -> bool {
        !self.name.is_empty()
            && self.name.len() <= 255
            && !matches!(self.name.as_str(), "." | "..")
            && !self
                .name
                .chars()
                .any(|c| c.is_control() || "/\\".contains(c))
            && self.mime.len() <= 127
            && self.mime.split_once('/').is_some_and(|(kind, subtype)| {
                [kind, subtype].into_iter().all(|token| {
                    !token.is_empty()
                        && token
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&b))
                })
            })
            && self.sha256.len() == 64
            && self
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AttachmentFile {
    #[serde(flatten)]
    pub manifest: Attachment,
    pub path: PathBuf,
}

pub fn directory(state: &Path, request_id: &str) -> PathBuf {
    state
        .join("attachments")
        .join(request_id.strip_prefix("owner-post:").unwrap())
}

pub fn identity(owner: &str, key: &str, text: &str, with_files: bool) -> Result<String> {
    if !valid_identifier(owner)
        || !valid_identifier(key)
        || (!with_files && text.trim().is_empty())
        || text.len() > MAX_TEXT_BYTES
    {
        return Err(Error::new("owner_post_input"));
    }
    let identity = json!([owner, key]).to_string();
    Ok(format!(
        "owner-post:{:x}",
        Sha256::digest(identity.as_bytes())
    ))
}

pub fn attachment_name(index: usize, sha256: &str, extension: &str) -> String {
    format!("{index:02}-{sha256}.{extension}")
}

fn intent(
    state: &Path,
    owner: &str,
    key: &str,
    text: &str,
    files: &[AttachmentFile],
) -> Result<(String, Value)> {
    let id = identity(owner, key, text, !files.is_empty())?;
    let dir = directory(state, &id);
    if files.len() > MAX_FILES
        || files.iter().any(|file| !file.manifest.valid())
        || !attachments_fit(files.iter().map(|file| file.manifest.size))
        || files.iter().enumerate().any(|(index, file)| {
            let ext = file
                .path
                .extension()
                .and_then(|ext| ext.to_str())
                .unwrap_or("");
            !matches!(ext, "bin" | "png" | "jpg" | "gif" | "webp" | "pdf" | "txt")
                || file.path != dir.join(attachment_name(index, &file.manifest.sha256, ext))
                || !file.path.is_absolute()
        })
    {
        return Err(Error::new("owner_post_input"));
    }
    let mut command = json!({"op":OPERATION,"owner":owner,"key":key,"text":text});
    if !files.is_empty() {
        command["attachments"] = json!(files);
    }
    Ok((id, command))
}

/// Return the original result or enqueue an exact intent for the resident Core.
/// The owner assertion is supplied by the caller's authenticated route.
pub fn submit(
    state: &Path,
    owner: &str,
    key: &str,
    text: &str,
    files: &[AttachmentFile],
) -> Result<Value> {
    let (id, body) = intent(state, owner, key, text, files)?;
    let read = Store::read(state).map_err(|_| Error::new("store_read"))?;
    let previous: Option<String> = db(read
        .connection
        .query_row("SELECT body FROM commands WHERE id=?", [&id], |row| {
            row.get(0)
        })
        .optional())?;
    if let Some(previous) = previous {
        let expected = body.to_string();
        if previous != expected {
            return Err(Error::new("command_id_conflict"));
        }
        return commands::lookup(&read.connection, &id)?
            .ok_or_else(|| Error::new("request_missing"));
    }
    commands::admit(state, &id, &body)
}

/// Insert the one recoverable concierge handoff in the transaction that will
/// persist the command result. This never claims delivery or native receipt.
pub fn apply(
    tx: &Transaction<'_>,
    state: &Path,
    request_id: &str,
    command: &Value,
    at: &str,
) -> Result<Value> {
    crate::freeze::require_open(tx)?;
    let field = |key| {
        command[key]
            .as_str()
            .ok_or_else(|| Error::new("owner_post_input"))
    };
    let text = field("text")?;
    let files: Vec<AttachmentFile> = match command.get("attachments") {
        Some(value) => {
            serde_json::from_value(value.clone()).map_err(|_| Error::new("owner_post_input"))?
        }
        None => Vec::new(),
    };
    let (id, expected) = intent(state, field("owner")?, field("key")?, text, &files)?;
    if id != request_id || command != &expected {
        return Err(Error::new("owner_post_identity"));
    }
    let post_id: i64 = db(
        tx.query_row("SELECT seq FROM commands WHERE id=?", [&id], |row| {
            row.get(0)
        }),
    )?;
    if !(1..(1 << 53)).contains(&post_id) {
        return Err(Error::new("owner_post_id"));
    }
    let mail_id = format!("owner-post-mail:{post_id}");
    let mut body = text.to_owned();
    if !files.is_empty() {
        use std::fmt::Write as _;
        write!(body, "\n\nAttachments ({}):", files.len()).unwrap();
        for AttachmentFile { manifest, path } in &files {
            write!(
                body,
                "\n- name: {}\n  mime: {}\n  size: {} bytes\n  sha256: {}\n  path: {}",
                json!(manifest.name),
                manifest.mime,
                manifest.size,
                manifest.sha256,
                path.display()
            )
            .unwrap();
        }
    }
    let row = json!({
        "id":mail_id,
        "from":"owner",
        "kind":"owner",
        "to":"concierge",
        "text":body,
        "admitted_at":at,
        "owner_post_id":post_id,
    });
    let inserted = db(tx.execute(
        "INSERT INTO mail(id,recipient,row,body_hash,delivery) VALUES(?,'concierge',?,?,'admitted') ON CONFLICT(id) DO NOTHING",
        params![mail_id, row.to_string(), format!("{:x}", Sha256::digest(body.as_bytes()))],
    ))?;
    if inserted != 1 {
        return Err(Error::new("owner_post_mail_conflict"));
    }
    Ok(json!({"outcome":"owner_post_received","id":post_id,"at":at,"mail_id":mail_id}))
}

/// Concierge chat messages are standalone timeline rows. They answer no particular
/// owner message and never close one; the command journal row is the message.
pub fn reply_intent(key: &str, text: &str) -> Result<(String, Value)> {
    if !valid_identifier(key) || text.trim().is_empty() || text.len() > MAX_TEXT_BYTES {
        return Err(Error::new("concierge_reply_input"));
    }
    let id = format!("concierge-reply:{:x}", Sha256::digest(key.as_bytes()));
    Ok((id, json!({"op":REPLY,"key":key,"text":text})))
}

pub fn apply_reply(
    tx: &Transaction<'_>,
    request_id: &str,
    command: &Value,
    at: &str,
) -> Result<Value> {
    crate::freeze::require_open(tx)?;
    let field = |key| {
        command[key]
            .as_str()
            .ok_or_else(|| Error::new("concierge_reply_input"))
    };
    let (id, expected) = reply_intent(field("key")?, field("text")?)?;
    if id != request_id || command != &expected {
        return Err(Error::new("concierge_reply_identity"));
    }
    let seq: i64 = db(
        tx.query_row("SELECT seq FROM commands WHERE id=?", [&id], |row| {
            row.get(0)
        }),
    )?;
    Ok(json!({"outcome":"concierge_reply_recorded","id":seq,"at":at}))
}
