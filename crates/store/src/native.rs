//! Pinned native receipt verification. Never infer delivery from absence.
use crate::mail::Receipt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::{Component, Path, PathBuf},
};

pub const PARSER: &str = "crew-native-receipt/1";
pub(crate) const MAX_NATIVE_FILES: usize = 4096;
pub(crate) const MAX_NATIVE_FILE_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const MAX_NATIVE_TOTAL_BYTES: usize = 256 * 1024 * 1024;
pub(crate) const MAX_NATIVE_RECORD_BYTES: usize = 4 * 1024 * 1024;
type Result<T> = std::result::Result<T, &'static str>;
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub vendor: String,
    pub root: PathBuf,
    /// Relative to the complete owned native-record root, not a caller-picked file list.
    pub record: PathBuf,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub path: PathBuf,
    pub bytes: u64,
    pub sha256: String,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Proof {
    pub parser: String,
    pub runtime: String,
    pub source: Source,
    pub offset: u64,
    /// Exact JSONL record including its terminal newline.
    pub bytes: u64,
    pub raw_sha256: String,
    pub native_id: String,
    pub turn_id: String,
    pub mail_id: String,
    pub body_hash: String,
    pub inventory: Vec<Snapshot>,
}
fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn inventory(root: &Path) -> Result<BTreeMap<PathBuf, Vec<u8>>> {
    if !root.is_absolute()
        || fs::canonicalize(root).map_err(|_| "receipt_inventory_unreadable")? != root
    {
        return Err("receipt_root");
    }
    fn visit(
        root: &Path,
        dir: &Path,
        out: &mut BTreeMap<PathBuf, Vec<u8>>,
        total: &mut usize,
    ) -> Result<()> {
        for entry in fs::read_dir(dir).map_err(|_| "receipt_inventory_unreadable")? {
            let path = entry.map_err(|_| "receipt_inventory_unreadable")?.path();
            if path.to_str().is_none() {
                return Err("receipt_locator");
            }
            let meta = fs::symlink_metadata(&path).map_err(|_| "receipt_inventory_unreadable")?;
            if meta.file_type().is_symlink() {
                return Err("receipt_inventory_symlink");
            }
            if meta.is_dir() {
                visit(root, &path, out, total)?;
            } else if path.extension().is_some_and(|s| s == "jsonl") {
                if !meta.is_file()
                    || meta.len() > MAX_NATIVE_FILE_BYTES as u64
                    || out.len() >= MAX_NATIVE_FILES
                {
                    return Err("receipt_inventory_limit");
                }
                let bytes = fs::read(&path).map_err(|_| "receipt_inventory_unreadable")?;
                *total += bytes.len();
                if *total > MAX_NATIVE_TOTAL_BYTES {
                    return Err("receipt_inventory_limit");
                }
                if !bytes.is_empty() && !bytes.ends_with(b"\n") {
                    return Err("receipt_inventory_partial");
                }
                out.insert(
                    path.strip_prefix(root)
                        .map_err(|_| "receipt_root")?
                        .to_owned(),
                    bytes,
                );
            }
        }
        Ok(())
    }
    let mut out = BTreeMap::new();
    visit(root, root, &mut out, &mut 0)?;
    Ok(out)
}
/// Locate the addressed parent without accepting any adapter-written receipt envelope.
pub fn locate(vendor: &str, root: &Path, native_id: &str) -> Result<Source> {
    let files = inventory(root)?;
    let mut found = None;
    for (path, bytes) in &files {
        for raw in bytes.split_inclusive(|byte| *byte == b'\n') {
            let value = crate::strict::parse(raw).map_err(|_| "receipt_shape_unknown")?;
            let owns = match vendor {
                "codex" => value["type"] == "session_meta" && value["payload"]["id"] == native_id,
                "claude" => value["sessionId"] == native_id && value["isSidechain"] == false,
                _ => return Err("receipt_version_unknown"),
            };
            if owns {
                if found.as_ref().is_some_and(|old| old != path) {
                    return Err("receipt_owner_ambiguous");
                }
                found = Some(path.clone());
            }
        }
    }
    Ok(Source {
        vendor: vendor.into(),
        root: root.into(),
        record: found.ok_or("receipt_missing")?,
    })
}

fn text(v: &Value) -> Result<String> {
    if let Some(s) = v.as_str() {
        return Ok(s.into());
    }
    let a = v.as_array().ok_or("receipt_shape_unknown")?;
    if a.len() != 1 || a[0]["type"] != "text" {
        return Err("receipt_shape_unknown");
    }
    a[0]["text"]
        .as_str()
        .map(str::to_owned)
        .ok_or("receipt_shape_unknown")
}
fn body(value: &str, receipt: &Receipt) -> Result<()> {
    let envelope: Value =
        crate::strict::parse(value.as_bytes()).map_err(|_| "receipt_shape_unknown")?;
    let p = &envelope["crew_mail"];
    for (key, wanted) in [
        ("mail_id", &receipt.mail_id),
        ("recipient", &receipt.recipient),
        ("native_id", &receipt.native_id),
        ("endpoint", &receipt.endpoint),
        ("turn_id", &receipt.turn_id),
        ("body_hash", &receipt.body_hash),
    ] {
        if p[key].as_str() != Some(wanted) {
            return Err("receipt_envelope_binding");
        }
    }
    if hash(
        p["body"]
            .as_str()
            .ok_or("receipt_shape_unknown")?
            .as_bytes(),
    ) != receipt.body_hash
    {
        return Err("receipt_body_hash");
    }
    Ok(())
}
/// Search decoded strings too, so JSON escape spelling cannot hide sibling delivery.
fn mentions(v: &Value, id: &str) -> bool {
    match v {
        Value::String(s) => s.contains(id),
        Value::Array(a) => a.iter().any(|v| mentions(v, id)),
        Value::Object(o) => o.iter().any(|(k, v)| k.contains(id) || mentions(v, id)),
        _ => false,
    }
}
// An earlier inbox result can quote a later mail ID in its message text.
// Exempt only that text in a different, independently bound parent result.
// Sibling files, duplicate target envelopes and unknown containers stay fenced.
fn other_mail_mention(event: &Value, content: &str, receipt: &Receipt) -> bool {
    let Ok(mut envelope) = crate::strict::parse(content.as_bytes()) else {
        return false;
    };
    let mail = &envelope["crew_mail"];
    let Some(message) = mail["body"].as_str() else {
        return false;
    };
    if mail["mail_id"]
        .as_str()
        .is_none_or(|id| id.is_empty() || id == receipt.mail_id)
        || !message.contains(&receipt.mail_id)
        || mail["body_hash"] == receipt.body_hash
        || mail["body_hash"] != hash(message.as_bytes())
        || mail["native_id"] != receipt.native_id
        || mail["recipient"] != receipt.recipient
        || mail["endpoint"] != receipt.endpoint
        || mail["turn_id"] != event["payload"]["turn_id"]
    {
        return false;
    }
    envelope["crew_mail"]["body"] = Value::Null;
    let mut outer = event.clone();
    outer["payload"]["item"]["result"]["content"][0]["text"] = Value::Null;
    !mentions(&envelope, &receipt.mail_id) && !mentions(&outer, &receipt.mail_id)
}

pub(crate) fn verify(source: &Source, receipt: &Receipt) -> Result<Proof> {
    let files = inventory(&source.root)?;
    let proof = verify_files(source, receipt, files.clone())?;
    if inventory(&source.root)? != files {
        return Err("receipt_inventory_changed");
    }
    Ok(proof)
}
fn verify_files(
    source: &Source,
    receipt: &Receipt,
    files: BTreeMap<PathBuf, Vec<u8>>,
) -> Result<Proof> {
    if source.record.as_os_str().is_empty()
        || source
            .record
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err("receipt_locator");
    }
    let runtime = match source.vendor.as_str() {
        "codex" => "0.171.0",
        "claude" => "2.1.330",
        _ => return Err("receipt_version_unknown"),
    };
    if !files.contains_key(&source.record) {
        return Err("receipt_missing");
    }
    let mut found = None;
    for (path, bytes) in &files {
        let mut offset = 0;
        let mut owner_ok = false;
        let mut pinned_file = false;
        let mut claude_calls = BTreeMap::new();
        let mut codex_calls = BTreeMap::new();
        let mut codex_exec = BTreeMap::new();
        let mut codex_exec_seen = std::collections::BTreeSet::new();
        let mut prompts = BTreeMap::<String, Value>::new();
        for raw in bytes.split_inclusive(|b| *b == b'\n') {
            if raw.len() > MAX_NATIVE_RECORD_BYTES {
                return Err("receipt_inventory_limit");
            }
            let v: Value = crate::strict::parse(raw).map_err(|_| "receipt_shape_unknown")?;
            let hit = mentions(&v, &receipt.mail_id);
            if source.vendor == "codex" && v["type"] == "session_meta" {
                if v["payload"]["cli_version"] != runtime {
                    return Err("receipt_version_unknown");
                }
                pinned_file = true;
            }
            if source.vendor == "claude"
                && let Some(version) = v.get("version")
            {
                if version != runtime {
                    return Err("receipt_version_unknown");
                }
                pinned_file = true;
            }
            if path != &source.record {
                if hit {
                    return Err("receipt_other_record");
                }
                continue;
            }
            if source.vendor == "codex" && v["type"] == "session_meta" {
                let p = &v["payload"];
                owner_ok = p["id"] == receipt.native_id
                    && p["cli_version"] == runtime
                    && p["source"].is_string();
                if !owner_ok {
                    return Err("receipt_owner_or_version");
                }
            }
            if source.vendor == "claude"
                && let Some(id) = v["uuid"].as_str()
            {
                let prompt = v
                    .get("promptId")
                    .cloned()
                    .or_else(|| {
                        v["parentUuid"]
                            .as_str()
                            .and_then(|p| prompts.get(p).cloned())
                    })
                    .unwrap_or(Value::Null);
                prompts.insert(id.to_owned(), prompt);
            }
            if source.vendor == "claude"
                && v["type"] == "assistant"
                && let Some(blocks) = v["message"]["content"].as_array()
            {
                for block in blocks {
                    if block["type"] == "tool_use"
                        && block["name"] == "mcp__crew_fixture__inbox"
                        && let Some(id) = block["id"].as_str()
                    {
                        claude_calls.insert(
                            id.to_owned(),
                            (
                                v["uuid"].clone(),
                                prompts
                                    .get(v["uuid"].as_str().unwrap_or(""))
                                    .cloned()
                                    .unwrap_or(Value::Null),
                                v["sessionId"].clone(),
                                v["isSidechain"].clone(),
                            ),
                        );
                    }
                }
            }
            if source.vendor == "codex"
                && v["type"] == "response_item"
                && v["payload"]["type"] == "function_call"
                && v["payload"]["namespace"] == "mcp__crew_fixture"
                && v["payload"]["name"] == "inbox"
            {
                let id = v["payload"]["call_id"].as_str().ok_or("receipt_tool")?;
                if codex_calls
                    .insert(id.to_owned(), v["payload"].clone())
                    .is_some()
                {
                    return Err("receipt_duplicate");
                }
            }
            if source.vendor == "codex" && v["type"] == "response_item" {
                let call = &v["payload"];
                if call["type"] == "custom_tool_call" && call["name"] == "exec" {
                    let id = call["call_id"].as_str().ok_or("receipt_tool_chain")?;
                    if !codex_exec_seen.insert(id.to_owned()) {
                        return Err("receipt_duplicate");
                    }
                    codex_exec.insert(id.to_owned(), call.clone());
                } else if call["type"] == "custom_tool_call_output"
                    && let Some(id) = call["call_id"].as_str()
                    && codex_exec_seen.contains(id)
                    && codex_exec.remove(id).is_none()
                {
                    return Err("receipt_duplicate");
                }
            }
            let candidate = if source.vendor == "codex" {
                v["type"] == "event_msg"
                    && v["payload"]["type"] == "item_completed"
                    && matches!(
                        v["payload"]["item"]["type"].as_str(),
                        Some("DynamicToolCall" | "McpToolCall")
                    )
                    && hit
            } else {
                v["type"] == "user"
                    && v["message"]["content"].as_array().is_some_and(|a| {
                        a.iter()
                            .any(|x| x["type"] == "tool_result" && mentions(x, &receipt.mail_id))
                    })
            };
            if candidate {
                let content = if source.vendor == "codex" {
                    let p = &v["payload"];
                    let item = &p["item"];
                    if owner_ok
                        && p["thread_id"] == receipt.native_id
                        && item["type"] == "McpToolCall"
                        && let Some(turn) = p["turn_id"].as_str()
                        && let Ok(content) = codex_content(item, &codex_calls, &codex_exec, turn)
                        && other_mail_mention(&v, &content, receipt)
                    {
                        offset += raw.len() as u64;
                        continue;
                    }
                    if !owner_ok
                        || p["thread_id"] != receipt.native_id
                        || p["turn_id"] != receipt.turn_id
                    {
                        return Err("receipt_native_binding");
                    }
                    codex_content(item, &codex_calls, &codex_exec, &receipt.turn_id)?
                } else {
                    if v["sessionId"] != receipt.native_id
                        || v["promptId"] != receipt.turn_id
                        || v["isSidechain"] != false
                        || v["version"] != runtime
                        || v["message"]["role"] != "user"
                    {
                        return Err("receipt_native_binding");
                    }
                    let blocks = v["message"]["content"]
                        .as_array()
                        .ok_or("receipt_shape_unknown")?;
                    if blocks.len() != 1 {
                        return Err("receipt_shape_unknown");
                    }
                    let b = &blocks[0];
                    if b["is_error"] == true {
                        return Err("receipt_tool");
                    }
                    let call = claude_calls
                        .get(b["tool_use_id"].as_str().ok_or("receipt_tool")?)
                        .ok_or("receipt_tool")?;
                    if call.0 != v["sourceToolAssistantUUID"]
                        || call.0 != v["parentUuid"]
                        || call.1 != receipt.turn_id
                        || call.2 != receipt.native_id
                        || call.3 != false
                    {
                        return Err("receipt_tool_chain");
                    }
                    text(&b["content"])?
                };
                body(&content, receipt)?;
                if found.is_some() {
                    return Err("receipt_duplicate");
                }
                found = Some((offset, raw.len() as u64, hash(raw)));
            }
            // Any ID-bearing unrecognized container must be shown as unknown.
            if hit
                && !candidate
                && ![
                    "response_item",
                    "api-request-blob",
                    "api-request",
                    "assistant",
                ]
                .contains(&v["type"].as_str().unwrap_or(""))
            {
                return Err("receipt_shape_unknown");
            }
            if hit && source.vendor == "claude" && v["isSidechain"] == true {
                return Err("receipt_other_record");
            }
            offset += raw.len() as u64;
        }
        if !pinned_file {
            return Err("receipt_inventory_unknown");
        }
    }
    let (offset, bytes, raw_sha256) = found.ok_or("receipt_missing")?;
    Ok(Proof {
        parser: PARSER.into(),
        runtime: runtime.into(),
        source: source.clone(),
        offset,
        bytes,
        raw_sha256,
        native_id: receipt.native_id.clone(),
        turn_id: receipt.turn_id.clone(),
        mail_id: receipt.mail_id.clone(),
        body_hash: receipt.body_hash.clone(),
        inventory: files
            .into_iter()
            .map(|(path, b)| Snapshot {
                path,
                bytes: b.len() as u64,
                sha256: hash(&b),
            })
            .collect(),
    })
}
fn codex_content(
    item: &Value,
    calls: &BTreeMap<String, Value>,
    active_exec: &BTreeMap<String, Value>,
    turn_id: &str,
) -> Result<String> {
    if item["status"] != "completed" {
        return Err("receipt_tool");
    }
    // Existing native records are irreplaceable delivery evidence. This parser
    // audits the external format they used; current calls always use MCP.
    let (content, kind) = if item["type"] == "DynamicToolCall" {
        if item["tool"] != "crew_inbox" || item["success"] != true {
            return Err("receipt_tool");
        }
        (&item["content_items"], "inputText")
    } else {
        if item["server"] != "crew_fixture"
            || item["tool"] != "inbox"
            || item["arguments"] != serde_json::json!({})
            || !item["error"].is_null()
            || item["result"]["isError"] != false
        {
            return Err("receipt_tool");
        }
        let id = item["id"].as_str().ok_or("receipt_tool")?;
        if let Some(call) = calls.get(id) {
            let arguments: Value =
                serde_json::from_str(call["arguments"].as_str().ok_or("receipt_tool_chain")?)
                    .map_err(|_| "receipt_tool_chain")?;
            if arguments != serde_json::json!({})
                || call["internal_chat_message_metadata_passthrough"]["turn_id"] != turn_id
            {
                return Err("receipt_tool_chain");
            }
        } else {
            // Codex code mode records an inner MCP item between its native exec
            // call and output. The event carries the inner caller/thread/turn;
            // a unique still-open native exec supplies the enclosing lineage.
            let nested = id.strip_prefix("exec-").is_some_and(|id| {
                id.len() == 36
                    && id.bytes().enumerate().all(|(i, byte)| {
                        if [8, 13, 18, 23].contains(&i) {
                            byte == b'-'
                        } else {
                            byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
                        }
                    })
            });
            let parents: Vec<_> = active_exec
                .values()
                .filter(|call| {
                    call["internal_chat_message_metadata_passthrough"]["turn_id"] == turn_id
                })
                .collect();
            if !nested
                || parents.len() != 1
                || parents[0]["status"] != "completed"
                || !parents[0]["input"].is_string()
                || parents[0]["id"].as_str().is_none_or(str::is_empty)
            {
                return Err("receipt_tool_chain");
            }
        }
        (&item["result"]["content"], "text")
    };
    let values = content.as_array().ok_or("receipt_shape_unknown")?;
    if values.len() != 1 || values[0]["type"] != kind {
        return Err("receipt_shape_unknown");
    }
    values[0]["text"]
        .as_str()
        .map(str::to_owned)
        .ok_or("receipt_shape_unknown")
}

/// Re-audit the exact witnessed prefixes. Later activity is outside the old proof's scope.
pub(crate) fn audit(proof: &Proof, receipt: &Receipt) -> Result<Proof> {
    if proof.parser != PARSER {
        return Err("receipt_version_unknown");
    }
    if !proof.source.root.is_absolute()
        || fs::canonicalize(&proof.source.root).map_err(|_| "receipt_root")? != proof.source.root
    {
        return Err("receipt_root");
    }
    let prefixes = || -> Result<BTreeMap<PathBuf, Vec<u8>>> {
        let mut files = BTreeMap::new();
        let mut total = 0_u64;
        for old in &proof.inventory {
            if old.path.as_os_str().is_empty()
                || old
                    .path
                    .components()
                    .any(|c| !matches!(c, Component::Normal(_)))
            {
                return Err("receipt_locator");
            }
            total = total
                .checked_add(old.bytes)
                .ok_or("receipt_inventory_limit")?;
            if old.bytes > MAX_NATIVE_FILE_BYTES as u64
                || total > MAX_NATIVE_TOTAL_BYTES as u64
                || files.len() >= MAX_NATIVE_FILES
            {
                return Err("receipt_inventory_limit");
            }
            let path = proof.source.root.join(&old.path);
            if fs::canonicalize(&path).map_err(|_| "receipt_record_changed")? != path {
                return Err("receipt_inventory_symlink");
            }
            let file = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&path)
                .map_err(|_| "receipt_record_changed")?;
            if !file
                .metadata()
                .map_err(|_| "receipt_record_changed")?
                .is_file()
            {
                return Err("receipt_record_changed");
            }
            let mut bytes = Vec::new();
            file.take(old.bytes)
                .read_to_end(&mut bytes)
                .map_err(|_| "receipt_record_changed")?;
            if bytes.len() as u64 != old.bytes || hash(&bytes) != old.sha256 {
                return Err("receipt_record_changed");
            }
            if files.insert(old.path.clone(), bytes).is_some() {
                return Err("receipt_locator");
            }
        }
        Ok(files)
    };
    let files = prefixes()?;
    let current = verify_files(&proof.source, receipt, files.clone())?;
    if current != *proof || prefixes()? != files {
        return Err("receipt_record_changed");
    }
    Ok(current)
}

/// Extract the provider call ID only from the exact record already covered by the proof.
pub(crate) fn caller_id(proof: &Proof) -> Result<String> {
    let bytes = fs::read(proof.source.root.join(&proof.source.record))
        .map_err(|_| "receipt_record_changed")?;
    let start = usize::try_from(proof.offset).map_err(|_| "receipt_record_changed")?;
    let end = proof
        .offset
        .checked_add(proof.bytes)
        .and_then(|n| usize::try_from(n).ok())
        .ok_or("receipt_record_changed")?;
    let raw = bytes.get(start..end).ok_or("receipt_record_changed")?;
    if hash(raw) != proof.raw_sha256 {
        return Err("receipt_record_changed");
    }
    let v: Value = crate::strict::parse(raw).map_err(|_| "receipt_shape_unknown")?;
    let call = if proof.source.vendor == "codex" {
        &v["payload"]["item"]["id"]
    } else {
        &v["message"]["content"][0]["tool_use_id"]
    };
    call.as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or("receipt_tool")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cited_mail_id_in_earlier_body_does_not_claim_target_delivery() {
        let receipt = Receipt {
            mail_id: "target-mail".into(),
            recipient: "worker".into(),
            native_id: "parent".into(),
            endpoint: "fixture".into(),
            turn_id: "later".into(),
            body_hash: hash(b"actual message"),
            record_owner: "parent".into(),
        };
        let source = Source {
            vendor: "codex".into(),
            root: "/fixture".into(),
            record: "parent.jsonl".into(),
        };
        let event = |mail: &str, turn: &str, message: &str| {
            let content = json!({"crew_mail":{"mail_id":mail,"recipient":"worker","native_id":"parent",
                "endpoint":"fixture","turn_id":turn,"body_hash":hash(message.as_bytes()),"body":message}});
            let call = json!({"type":"response_item","payload":{"type":"function_call","namespace":"mcp__crew_fixture",
                "name":"inbox","call_id":turn,"arguments":"{}","internal_chat_message_metadata_passthrough":{"turn_id":turn}}});
            let output = json!({"type":"event_msg","payload":{"type":"item_completed","thread_id":"parent","turn_id":turn,
                "item":{"type":"McpToolCall","id":turn,"status":"completed","server":"crew_fixture","tool":"inbox","arguments":{},
                "result":{"isError":false,"content":[{"type":"text","text":content.to_string()}]}}}});
            format!("{call}\n{output}\n")
        };
        let meta = json!({"type":"session_meta","payload":{"id":"parent","cli_version":"0.171.0","source":"cli"}});
        let first = event("earlier", "first", "Please inspect target-mail");
        let actual = event("target-mail", "later", "actual message");
        let verify = |suffix: &str| {
            let data = format!("{meta}\n{first}{suffix}");
            verify_files(
                &source,
                &receipt,
                BTreeMap::from([(source.record.clone(), data.into_bytes())]),
            )
        };
        assert!(verify(&actual).is_ok());
        assert_eq!(verify("").unwrap_err(), "receipt_missing");
        assert_eq!(
            verify(&event("target-mail", "foreign", "actual message")).unwrap_err(),
            "receipt_native_binding"
        );
        assert_eq!(
            verify(&(actual.clone() + &actual)).unwrap_err(),
            "receipt_duplicate"
        );
    }
}
