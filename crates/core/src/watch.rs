//! Extra High suspicion is resource accounting, never a delivery receipt.
use super::{Core, Error, Result, commands::meta, hash, stamp, stream_commands};
use chrono::DateTime;
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const SUSPECT_MS: i64 = 120 * 60 * 1000;

/// Metadata supplied by an owned browser adapter. No answer body is accepted here.
/// Owned browser adapters submit this through durable Rust CLI requests.
#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct XhighObservation {
    pub url: String,
    pub ok: bool,
    pub state: String,
    pub turn_state: String,
    pub research_complete: bool,
    pub stop_button: bool,
    pub changing: bool,
    pub recovering: bool,
    pub user_message_id: Option<String>,
    pub notices: Vec<String>,
    pub provider_notices: Vec<Value>,
    pub observed_at: Option<String>,
}
impl XhighObservation {
    fn completed_turn(&self, url: &str) -> Option<&str> {
        if !self.ok
            || !self.research_complete
            || self.url != url
            || self.state != "stopped"
            || self.turn_state != "complete"
            || self.stop_button
            || self.changing
            || self.recovering
            || !self.notices.is_empty()
        {
            return None;
        }
        let turn = self.url.rsplit('/').next()?;
        (turn.len() >= 20
            && turn
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-'))
        .then_some(turn)
    }
}
fn active(row: &Value) -> bool {
    ["working", "unknown", "admitted", "unconfirmed"].contains(&row["state"].as_str().unwrap_or(""))
}
fn watch_for(row: &Value, url: &str) -> Value {
    if row["research_watch"]["url"] == url {
        row["research_watch"].clone()
    } else {
        json!({"url":url})
    }
}
fn timestamp(value: &Value) -> Option<i64> {
    DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|value| value.timestamp_millis())
        .filter(|value| *value > 0)
}
fn alive_ms(row: &Value) -> Option<i64> {
    ["started", "beat"]
        .iter()
        .filter_map(|field| timestamp(&row[*field]))
        .max()
}
impl Core {
    pub fn xhigh_capacity(&self) -> Result<Value> {
        let mut q = self.receipt.database().prepare("SELECT row FROM streams")?;
        let rows = q
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut occupied = std::collections::BTreeSet::new();
        let mut suspect = 0;
        let mut settled = 0;
        for text in rows {
            let row = crew_store::strict::parse(text.as_bytes()).map_err(Error::from)?;
            if row["mode"] != "xhigh" {
                continue;
            }
            let watch = watch_for(&row, row["url"].as_str().unwrap_or(""));
            if !watch["completion"].is_null() {
                settled += 1;
            } else if active(&row) {
                if stream_commands::verified_live(&row, self.clock.now_ms()) {
                    occupied.insert(
                        row["url"]
                            .as_str()
                            .unwrap_or("")
                            .rsplit('/')
                            .next()
                            .unwrap_or("")
                            .to_owned(),
                    );
                } else if !watch["suspect_at"].is_null() {
                    suspect += 1;
                }
            }
        }
        Ok(
            json!({"outcome":"xhigh_capacity","occupied":occupied.len(),"suspect":suspect,"settled":settled}),
        )
    }

    /// A missing callback is itself detectable. This scan has no browser or provider effects.
    pub(super) fn watch_xhigh(&mut self, ms: i64) -> Result<usize> {
        let names = {
            let mut q = self.receipt.database().prepare(
                "SELECT name FROM streams WHERE json_extract(row,'$.mode')='xhigh'
                 AND json_extract(row,'$.state') IN ('working','unknown','unconfirmed')
                 AND (json_extract(row,'$.research_watch.url') IS NOT COALESCE(json_extract(row,'$.url'),'')
                      OR json_extract(row,'$.research_watch.suspect_at') IS NULL) ORDER BY name",
            )?;
            q.query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut alarms = 0;
        for name in names {
            let result = self.transition_xhigh(&name, None, ms)?;
            alarms += usize::from(result["alarmed"] == true);
        }
        Ok(alarms)
    }

    pub fn observe_xhigh(&mut self, name: &str, observation: &XhighObservation) -> Result<Value> {
        let ms = self.check_clock()?;
        self.transition_xhigh(name, Some(observation), ms)
    }

    fn transition_xhigh(
        &mut self,
        name: &str,
        observation: Option<&XhighObservation>,
        ms: i64,
    ) -> Result<Value> {
        let tx = self
            .receipt
            .database_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let text: String = tx
            .query_row("SELECT row FROM streams WHERE name=?", [name], |r| r.get(0))
            .optional()?
            .ok_or_else(|| Error::from("stream_missing"))?;
        let mut row = crew_store::strict::parse(text.as_bytes()).map_err(Error::from)?;
        if row["mode"] != "xhigh" {
            return Err("xhigh_mode".into());
        }
        let url = row["url"].as_str().unwrap_or("").to_owned();
        if let Some(result) = observation
            && (url.is_empty() || result.url != url)
        {
            return Err("stream_binding".into());
        }
        let mut watch = watch_for(&row, &url);
        let at = stamp(ms)?;
        if !["retired", "closed"].contains(&row["state"].as_str().unwrap_or(""))
            && let Some(result) = observation
        {
            super::governors::chatgpt_notices(
                &tx,
                name,
                &row["mode"],
                &json!(result.provider_notices),
                &at,
                ms,
            )?;
        }
        if !watch["completion"].is_null() {
            tx.commit()?;
            return Ok(
                json!({"outcome":"xhigh_observed","settled":true,"alarmed":false,"changed":false}),
            );
        }
        if ["done", "retired", "closed"].contains(&row["state"].as_str().unwrap_or("")) {
            tx.commit()?;
            return Ok(
                json!({"outcome":"xhigh_observed","settled":false,"alarmed":false,"changed":false}),
            );
        }
        let parent = row["parent"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("lead")
            .to_owned();
        let mut settled = false;
        let mut alarmed = false;
        let mut changed = false;
        if let Some(result) = observation
            && !["admitted", "unconfirmed"].contains(&row["state"].as_str().unwrap_or(""))
        {
            let observation_hash = hash(&serde_json::to_string(result).unwrap());
            watch["last_observed_at"] = json!(at);
            watch["last_observation_sha256"] = json!(observation_hash);
            row["checked"] = json!(at);
            row["last_check"] = json!(if result.ok {
                result.state.as_str()
            } else {
                "unknown"
            });
            changed = true;
            if result.state == "working" {
                stream_commands::observe_liveness(
                    &mut row,
                    &serde_json::to_value(result).unwrap(),
                    ms,
                );
            }
            if let Some(turn) = result.completed_turn(&url)
                && (row["mail_user_message_id"].is_null()
                    || row["mail_user_message_id"].as_str() == result.user_message_id.as_deref())
            {
                let completion_id = format!(
                    "research-complete-{}",
                    hash(&format!("{name}\0{url}\0{}", row["tracking_id"]))
                );
                let conversation = crew_store::mail::conversation(&row);
                let meta_key = format!(
                    "meta-entry:{}",
                    super::commands::meta_digest(
                        &format!("chatgpt:{name}"),
                        conversation,
                        &format!("provider-meta:chatgpt:xhigh:{turn}")
                    )
                );
                let meta: Option<String> = tx
                    .query_row("SELECT value FROM meta WHERE key=?", [meta_key], |r| {
                        r.get(0)
                    })
                    .optional()?;
                let meta_id = meta
                    .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                    .and_then(|row| row["mail_id"].as_str().map(str::to_owned));
                let meta_bound = if let Some(id) = meta_id.as_deref()
                    && parent == "lead"
                    && row["mail_turns"].is_null()
                {
                    // The combined notice must wake the parent even though
                    // provider META was originally posted as passive mail.
                    tx.execute(
                        "UPDATE mail SET delivery='admitted' WHERE id=? AND recipient=?
                         AND delivery='passive' AND read_at IS NULL
                         AND json_extract(row,'$.sender_conversation')=?
                         AND json_extract(row,'$.late') IS NULL
                         AND NOT EXISTS(SELECT 1 FROM meta WHERE key='mail-output:'||mail.id)",
                        params![id, parent, conversation],
                    )? == 1
                } else {
                    false
                };
                let id = if meta_bound {
                    meta_id.unwrap()
                } else {
                    let body = format!("ChatGPT xhigh research {name} completed ({url}).");
                    super::commands::post(
                        &tx,
                        &completion_id,
                        &parent,
                        "chatgpt-watch",
                        &body,
                        &at,
                        crew_store::mail::Kind::Done,
                    )?;
                    completion_id
                };
                watch["completion"] =
                    json!({"turn_id":turn,"observed_at":at,"observation_sha256":observation_hash});
                row["state"] = json!("stopped");
                row.as_object_mut().unwrap().remove("liveness");
                // This stream transition and its principal change share the completion transaction.
                tx.execute(
                    "UPDATE principals SET state='stopped' WHERE name=? AND kind='stream'",
                    [format!("chatgpt:{name}")],
                )?;
                tx.execute(
                    "INSERT INTO events(at,kind,metadata) VALUES(?,'research_complete',?)",
                    params![
                        at,
                        json!({"stream":name,"turn_id":turn,"mail_id":id}).to_string()
                    ],
                )?;
                settled = true;
            }
        }
        if !settled
            && active(&row)
            && watch["suspect_at"].is_null()
            && !stream_commands::verified_live(&row, ms)
        {
            let launch_id = row["launch_pending"].as_str();
            let launch = match launch_id {
                Some(id) => meta(&tx, &format!("stream-launch:{id}"), Value::Null)?,
                None => Value::Null,
            };
            let since = timestamp(&launch["attempted_at"])
                .or_else(|| timestamp(&launch["reserved_at"]))
                .or_else(|| alive_ms(&row))
                .or_else(|| timestamp(&watch["waiting_since"]));
            let silence = ms.saturating_sub(since.unwrap_or(ms));
            if since.is_none() {
                watch["waiting_since"] = json!(at);
                changed = true;
            }
            if silence > SUSPECT_MS {
                let reason = if row["state"] == "unconfirmed" {
                    "send_unresolved"
                } else {
                    "completion_missing"
                };
                let lifetime = launch_id
                    .or_else(|| row["tracking_id"].as_str())
                    .unwrap_or(&url);
                let id = format!("research-suspect-{}", hash(&format!("{name}\0{lifetime}")));
                let detail = match reason {
                    "send_unresolved" if !url.is_empty() && launch["previous"]["url"] != url => {
                        format!(
                            "The send still needs readback. Use `crew chatgpt reconcile {name}` with the original prompt."
                        )
                    }
                    "send_unresolved" => {
                        "The send still needs readback and has no saved conversation URL."
                            .to_owned()
                    }
                    _ => {
                        format!("Use `crew chatgpt status {name}` to check the saved conversation.")
                    }
                };
                let minutes = silence / 60_000;
                let body = format!(
                    "ChatGPT Extra High {name} still needs a check after {minutes} minutes. {detail}"
                );
                let message = json!({"id":id,"from":"chatgpt-watch","to":parent,"text":body,"admitted_at":at});
                let inserted = tx.execute(
                "INSERT INTO mail(id,recipient,row,body_hash,delivery) VALUES(?,?,?,?,'admitted') ON CONFLICT(id) DO NOTHING",
                params![id,parent,message.to_string(),hash(&body)])?;
                watch["suspect_at"] = json!(at);
                watch["alarm_mail_id"] = json!(id);
                if inserted == 1 {
                    tx.execute(
                        "INSERT INTO events(at,kind,metadata) VALUES(?,'research_suspect',?)",
                        params![
                            at,
                            json!({"stream":name,"mail_id":id,"reason":reason}).to_string()
                        ],
                    )?;
                    alarmed = true;
                }
                changed = true;
            }
        }
        if changed {
            row["research_watch"] = watch;
            tx.execute(
                "UPDATE streams SET row=? WHERE name=?",
                params![row.to_string(), name],
            )?;
        }
        // The alarm/completion and the marker suppressing repeats are one durable fact.
        // No tasks, attempts, original receipt fields, resends or continuations are touched.
        tx.commit()?;
        Ok(
            json!({"outcome":"xhigh_observed","settled":settled,"alarmed":alarmed,"changed":changed}),
        )
    }
}
