use super::{Error, Result, event, hash, save_task, text};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

fn assigned_task(c: &Connection, id: &str, worker: &str) -> Result<Value> {
    let row: Option<String> = c
        .query_row(
            "SELECT t.row FROM task_policy t JOIN principals p ON p.name=?2
         WHERE t.id=?1 AND t.id GLOB 'task:*' AND NOT t.historical AND t.unfenced
           AND ((p.kind='helper' AND p.state='running') OR (p.kind='stream' AND p.state='working'))
           AND t.recipient=p.name AND NOT t.pending_delivery",
            params![id, worker],
            |r| r.get(0),
        )
        .optional()?;
    let row = row.ok_or_else(|| Error::from("handoff_task_unavailable"))?;
    crew_store::strict::parse(row.as_bytes()).map_err(Error::from)
}

pub(super) fn apply(c: &Connection, id: &str, body: &Value, at: &str) -> Result<Value> {
    let sender = text(body, "from")?;
    let successor = text(body, "to")?;
    let task = text(body, "task")?;
    let next = text(body, "next_task")?;
    let commit = text(body, "commit")?;
    if sender == successor || task == next {
        return Err("handoff_relationship".into());
    }
    if !id
        .strip_prefix("handoff:")
        .is_some_and(|key| !key.is_empty())
    {
        return Err("handoff_id".into());
    }
    if !matches!(commit.len(), 40 | 64)
        || !commit
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err("handoff_commit".into());
    }
    let mut source = assigned_task(c, task, sender)?;
    let mut destination = assigned_task(c, next, successor)?;
    let prerequisites: bool = c.query_row(
        "SELECT dependencies_met FROM task_policy WHERE id=?",
        [task],
        |r| r.get(0),
    )?;
    if source["status"] != "active"
        || !prerequisites
        || !matches!(destination["status"].as_str(), Some("ready" | "blocked"))
        || source["project"].as_str().is_none_or(str::is_empty)
        || source["project"] != destination["project"]
        || !destination["depends_on"]
            .as_array()
            .is_some_and(|ids| ids.iter().any(|id| id == task))
    {
        return Err("handoff_relationship".into());
    }
    if ["resume_when", "blocked_reason", "pause_reason"]
        .iter()
        .any(|key| !destination[*key].is_null())
    {
        return Err("handoff_destination_held".into());
    }
    let action = text(&destination, "next_action")?;
    let message =
        format!("Handoff from {sender}. {task} completed at commit {commit}.\n{next}\n{action}");
    let mail_id = format!("handoff-mail:{}", hash(id));
    source["status"] = json!("done");
    source["ended"] = json!(at);
    source["completion_commit"] = json!(commit);
    save_task(c, &source)?;
    // The source just completed. Every other dependency must already be complete.
    let ready: bool = c.query_row(
        "SELECT dependencies_met FROM task_policy WHERE id=?",
        [next],
        |r| r.get(0),
    )?;
    if !ready {
        return Err("handoff_prerequisites".into());
    }
    // Mail admission is the dispatch transition. Leaving this ready would
    // authorize the regular dispatcher to produce a second assignment.
    destination["status"] = json!("active");
    let row = json!({"id":mail_id,"from":sender,"to":successor,"text":message,"admitted_at":at,"task_id":next});
    save_task(c, &destination)?;
    c.execute("INSERT INTO mail(id,recipient,row,body_hash,delivery,task_id) VALUES(?,?,?,?,'admitted',?)",
        params![mail_id,successor,row.to_string(),hash(&message),next])?;
    event(
        c,
        at,
        "direct_handoff",
        &json!({"request_id":id,"from":sender,"to":successor,
        "task":task,"next_task":next,"commit":commit,"mail_id":mail_id}),
    )?;
    Ok(json!({"outcome":"handoff","task":task,"next_task":next,"mail_id":mail_id}))
}
