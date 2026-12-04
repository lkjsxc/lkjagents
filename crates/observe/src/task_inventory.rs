//! Store task inventories reuse Ledger's accepted-cut machinery, handles and full-item reader.
//! Stream metadata travels with bounded rows, never as an unpaged source-keyed map.
use crate::{
    inventory::{HandleIndex, display_name, prefix, preview, valid_handle},
    ledger::{Ledger, Task},
};
use crew_web::dto::{Failure, InventoryRead, Snapshot};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub(crate) const ROW_LIMIT: usize = 16_384;
pub(crate) const HEAD_LIMIT: usize = 4096;
pub(crate) const BODY_LIMIT: usize = 262_144;

pub(crate) fn contains(view: &str, id: &str, task: &Task) -> bool {
    match view {
        "queues" => id.starts_with("queue:"),
        "timers" => id.starts_with("timer:") && task.value["status"] != "done",
        _ => false,
    }
}

pub(crate) fn instant(task: &Task) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    task.value["due_at"]
        .as_str()
        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
}

fn ticket(id: &str) -> Option<&str> {
    let value = id.rsplit(':').next()?;
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let digits = value.trim_start_matches('0');
    Some(if digits.is_empty() { "0" } else { digits })
}

fn ticket_order(a: &str, b: &str) -> std::cmp::Ordering {
    match (ticket(a), ticket(b)) {
        (Some(a), Some(b)) => b.len().cmp(&a.len()).then_with(|| b.cmp(a)),
        (a, b) => b.is_some().cmp(&a.is_some()),
    }
}

#[derive(Default)]
struct Stream {
    key: String,
    open: u64,
    total: u64,
}

pub(crate) fn read(
    ledger: &Ledger,
    mut snapshot: Snapshot,
    query: &InventoryRead,
) -> Result<Snapshot, Failure> {
    if ledger.rev == 0 {
        return Err(Failure::new(503, "Task source is unavailable"));
    }
    if query.limit == 0 || query.limit > 200 {
        return Err(Failure::new(400, "invalid inventory limit"));
    }
    if let Some(page) = &query.page {
        if !valid_handle(&page.after) {
            return Err(Failure::new(400, "invalid task cursor"));
        }
        ledger.check_cut(&snapshot.generation, &page.generation, page.rev)?;
    }
    let view = snapshot.view.as_str();
    let mut matching: Vec<_> = ledger
        .tasks
        .iter()
        .filter(|(id, task)| contains(view, id, task))
        .collect();
    let mut streams = BTreeMap::<Option<&str>, Stream>::new();
    let mut names = HandleIndex::default();
    if view == "queues" {
        for (_, task) in &matching {
            let value = task.value["legacy_stream"].as_str();
            let key = names
                .insert(value)
                .map_err(|_| Failure::new(503, "stream handle collision"))?;
            let stream = streams.entry(value).or_insert_with(|| Stream {
                key,
                ..Stream::default()
            });
            stream.total += 1;
            stream.open += u64::from(task.value["status"] == "ready");
        }
        matching.sort_by(|(aid, a), (bid, b)| {
            a.value["legacy_stream"]
                .as_str()
                .cmp(&b.value["legacy_stream"].as_str())
                .then_with(|| ticket_order(aid, bid))
                .then_with(|| aid.cmp(bid))
        });
    } else {
        // None sorts last. Different RFC3339 offsets at one instant tie by the full ID.
        matching.sort_by(|(aid, a), (bid, b)| {
            let (a, b) = (instant(a), instant(b));
            a.is_none()
                .cmp(&b.is_none())
                .then_with(|| a.cmp(&b))
                .then_with(|| aid.cmp(bid))
        });
    }
    let start = match &query.page {
        None => 0,
        Some(page) => matching
            .iter()
            .position(|(_, task)| task.key == page.after)
            .map(|at| at + 1)
            .ok_or_else(|| Failure::new(400, "task cursor is outside this inventory"))?,
    };
    snapshot.data = json!({"rev":ledger.rev,"total":matching.len(),"rows":[],"next":null});
    let mut rows = matching
        .iter()
        .skip(start)
        .take(query.limit)
        .map(|(id, task)| {
            if view == "queues" {
                project_queue(id, task, &streams[&task.value["legacy_stream"].as_str()])
            } else {
                project_timer(task)
            }
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut sizes: Vec<_> = rows.iter().map(|row| row.to_string().len()).collect();
    let mut row_bytes: usize = sizes.iter().sum();
    loop {
        snapshot.data["next"] = if start + rows.len() < matching.len() {
            rows.last()
                .ok_or_else(|| Failure::new(500, "Inventory page made no progress"))?["key"]
                .clone()
        } else {
            Value::Null
        };
        let head = serde_json::to_vec(&snapshot).expect("inventory head").len();
        if head > HEAD_LIMIT {
            return Err(Failure::new(500, "Inventory head budget exceeded"));
        }
        if head + row_bytes + rows.len().saturating_sub(1) <= BODY_LIMIT {
            break;
        }
        rows.pop()
            .ok_or_else(|| Failure::new(500, "Inventory page budget exceeded"))?;
        row_bytes -= sizes.pop().expect("row size");
    }
    // This view's own budget: 4,096 + 15*16,384 + 14 = 249,870.
    if rows.len() < (matching.len() - start).min(query.limit).min(15) {
        return Err(Failure::new(500, "Inventory page floor violated"));
    }
    snapshot.data["rows"] = rows.into();
    if serde_json::to_vec(&snapshot).expect("inventory page").len() > BODY_LIMIT {
        return Err(Failure::new(500, "Inventory body budget exceeded"));
    }
    Ok(snapshot)
}

fn name(
    row: &mut Value,
    field: &str,
    value: Option<&str>,
    shortened: &mut Vec<&'static str>,
    source: &'static str,
) {
    let (value, cut) = display_name(value);
    row[field] = value;
    if cut {
        shortened.push(source);
    }
}

fn field(
    row: &mut Value,
    field: &str,
    value: &Value,
    limit: usize,
    shortened: &mut Vec<&'static str>,
    source: &'static str,
) {
    let (value, cut) = preview(value, limit);
    row[field] = value;
    if cut {
        shortened.push(source);
    }
}

fn finish(
    mut row: Value,
    task: &Task,
    fields: &[(&str, &'static str)],
    mut shortened: Vec<&'static str>,
) -> Result<Value, Failure> {
    // Reserve all possible marker names before allocating space to large text.
    if row.to_string().len() > 2048 {
        return Err(Failure::new(500, "Inventory fixed row budget exceeded"));
    }
    for (target, source) in fields {
        let mut available = ROW_LIMIT - row.to_string().len() + row[target].to_string().len();
        if *target == "text" && fields.len() > 1 && task.value["summary"].is_string() {
            // A long action must not erase the visible done-report preview.
            available -= task.value["summary"]
                .to_string()
                .len()
                .min(available / 2)
                .saturating_sub(2);
        }
        if *target == "summary" && !task.value["summary"].is_string() {
            if !task.value["summary"].is_null() {
                shortened.push("summary");
            }
            continue;
        }
        field(
            &mut row,
            target,
            &task.value[source],
            available,
            &mut shortened,
            source,
        );
    }
    if task.wire.len() > ROW_LIMIT {
        shortened.push("other_fields");
    }
    row["truncated"] = json!(shortened);
    if row.to_string().len() > ROW_LIMIT {
        return Err(Failure::new(500, "Inventory row budget exceeded"));
    }
    Ok(row)
}

fn project_queue(id: &str, task: &Task, stream: &Stream) -> Result<Value, Failure> {
    let mut shortened = Vec::new();
    let status = match task.value["status"].as_str() {
        Some("ready") => "open",
        Some("active") => "taken",
        Some("done") => "done",
        _ => "paused",
    };
    let number = ticket(id).map(|number| {
        match number
            .parse::<u64>()
            .ok()
            .filter(|n| *n <= 9_007_199_254_740_991)
        {
            Some(number) => json!(number),
            None => json!(prefix(number, 130)),
        }
    });
    let mut row = json!({
        "key":task.key,"rev":task.rev,"bytes":task.wire.len(),"task_id":null,
        "id":number,"stream_key":stream.key,"stream":null,
        "stream_open":stream.open,"stream_total":stream.total,
        "status":status,"added":null,"done":null,"title":null,"text":null,"summary":null,
        "truncated":["id","legacy_stream","added","done","title","next_action","summary","other_fields"]
    });
    name(&mut row, "task_id", Some(id), &mut shortened, "id");
    name(
        &mut row,
        "stream",
        task.value["legacy_stream"].as_str(),
        &mut shortened,
        "legacy_stream",
    );
    for source in ["added", "done"] {
        field(
            &mut row,
            source,
            &task.value[source],
            96,
            &mut shortened,
            source,
        );
    }
    field(
        &mut row,
        "title",
        &task.value["title"],
        256,
        &mut shortened,
        "title",
    );
    finish(
        row,
        task,
        &[("text", "next_action"), ("summary", "summary")],
        shortened,
    )
}

fn project_timer(task: &Task) -> Result<Value, Failure> {
    let mut shortened = Vec::new();
    let at = instant(task);
    let mut row = json!({
        "key":task.key,"rev":task.rev,"bytes":task.wire.len(),"task_id":null,
        "at":at.map(|at| at.timestamp_millis() as f64 / 1000.),
        "at_iso":at.map(|at| at.to_rfc3339()),"from":null,"to":null,"status":null,
        "interval":null,"text":null,
        "truncated":["id","sender","owner","status","due_at","interval_seconds","step_back","next_action","other_fields"]
    });
    for (target, source) in [
        ("task_id", "id"),
        ("from", "sender"),
        ("to", "owner"),
        ("status", "status"),
    ] {
        name(
            &mut row,
            target,
            task.value[source].as_str(),
            &mut shortened,
            source,
        );
    }
    // Parsed instants are bounded; preserve malformed source values in the full item.
    if at.is_none() && !task.value["due_at"].is_null() {
        shortened.push("due_at");
    }
    field(
        &mut row,
        "interval",
        &task.value["interval_seconds"],
        64,
        &mut shortened,
        "interval_seconds",
    );
    // Zero is a real step-back rotation, and absent is different from present-null.
    if !task.value["step_back"].is_null() {
        field(
            &mut row,
            "step_back",
            &task.value["step_back"],
            64,
            &mut shortened,
            "step_back",
        );
    }
    finish(row, task, &[("text", "next_action")], shortened)
}

pub(crate) fn item(
    ledger: &Ledger,
    generation: &str,
    view: &str,
    key: &str,
) -> Result<Value, Failure> {
    // Resolve by the checked source-ID index, never by a displayed numeric ticket.
    let task = ledger.task(key)?;
    let id = task.value["id"].as_str().expect("accepted ID");
    if !contains(view, id, task) {
        return Err(Failure::new(404, "not found"));
    }
    ledger.item(generation, key)
}

#[cfg(test)]
#[path = "task_inventory_tests.rs"]
mod tests;
