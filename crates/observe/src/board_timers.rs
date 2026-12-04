//! A bounded, chronological preview for the Board card, not a second timer inventory.
use crate::{
    inventory::{display_name, handle, prefix, valid_handle},
    ledger::Ledger,
    task_inventory::{contains, instant},
};
use chrono::{DateTime, Utc};
use crew_web::dto::Snapshot;
use serde_json::{Value, json};

pub(crate) const ARRAY_LIMIT: usize = 32 * 1024;
pub(crate) const ROW_LIMIT: usize = 2048;
pub(crate) const ROW_COUNT: usize = 200;
const TEXT_LIMIT: usize = 1024;
const ISO_LIMIT: usize = 64;

pub(crate) fn store(snapshot: &mut Snapshot, ledger: &Ledger, end: DateTime<Utc>) {
    let mut due: Vec<_> = ledger
        .tasks
        .iter()
        .filter(|(id, task)| contains("timers", id, task))
        .filter_map(|(id, task)| {
            let at = instant(task)?;
            (at <= end).then_some((at, id, task))
        })
        .collect();
    due.sort_unstable_by(|(a, aid, _), (b, bid, _)| a.cmp(b).then_with(|| aid.cmp(bid)));
    fill(
        snapshot,
        due.len(),
        due.into_iter().map(|(at, _, task)| {
            project(
                &task.key,
                at.timestamp_millis() as f64 / 1000.,
                Some(at.to_rfc3339()),
                &task.value["id"],
                &task.value["sender"],
                &task.value["owner"],
                &task.value["next_action"],
            )
        }),
    );
}

pub(crate) fn fixture(snapshot: &mut Snapshot, mut rows: Vec<Value>, end: DateTime<Utc>) {
    let end = end.timestamp_millis() as f64 / 1000.;
    rows.retain(|row| row["at"].as_f64().is_some_and(|at| at <= end));
    rows.sort_by(|a, b| {
        a["at"]
            .as_f64()
            .unwrap()
            .total_cmp(&b["at"].as_f64().unwrap())
            .then_with(|| a["key"].as_str().cmp(&b["key"].as_str()))
    });
    fill(
        snapshot,
        rows.len(),
        rows.iter().map(|row| {
            project(
                row["key"].as_str().expect("fixture timer key"),
                row["at"].as_f64().unwrap(),
                row["at_iso"].as_str().map(str::to_owned),
                &row["task_id"],
                &row["from"],
                &row["to"],
                &row["text"],
            )
        }),
    );
}

fn project(
    key: &str,
    at: f64,
    at_iso: Option<String>,
    id: &Value,
    from: &Value,
    to: &Value,
    text: &Value,
) -> Value {
    let mut truncated = Vec::new();
    // Store keys are already bounded handles. Defend the fixture path too
    // without rehashing valid Store handles or clipping an identity.
    let key = if valid_handle(key) {
        key.to_owned()
    } else {
        truncated.push("key");
        handle(Some(key))
    };
    // An oversized ISO label is not a usable timestamp prefix. The numeric
    // instant remains authoritative and the UI can fall back to it.
    let at_iso = at_iso.filter(|iso| {
        if prefix(iso, ISO_LIMIT).len() == iso.len() {
            true
        } else {
            truncated.push("at_iso");
            false
        }
    });
    let mut row = json!({"key":key,"at":at,"at_iso":at_iso});
    for (field, value) in [("task_id", id), ("from", from), ("to", to)] {
        let (label, cut) = display_name(value.as_str());
        row[field] = label;
        if cut || (!value.is_null() && !value.is_string()) {
            truncated.push(field);
        }
    }
    row["text"] = match text.as_str() {
        Some(text) => {
            let clipped = prefix(text, TEXT_LIMIT);
            if clipped.len() != text.len() {
                truncated.push("text");
            }
            clipped.into()
        }
        None => {
            if !text.is_null() {
                truncated.push("text");
            }
            Value::Null
        }
    };
    row["truncated"] = json!(truncated);
    // Bounded handle (128 bytes), three display labels (<150 encoded bytes each),
    // one 1,024-byte encoded text, 64-byte ISO label, and fixed keys/markers.
    debug_assert!(row.to_string().len() <= ROW_LIMIT);
    row
}

fn fill(snapshot: &mut Snapshot, total: usize, rows: impl Iterator<Item = Value>) {
    snapshot.data["timers_next_6h"] = json!([]);
    snapshot.data["timers_next_6h_total"] = total.into();
    // The exact empty-array envelope reserves all other Board fields and source
    // metadata. If even that head is oversized, the ordinary 413 remains explicit.
    let head = serde_json::to_vec(snapshot).expect("Board head").len();
    let limit = ARRAY_LIMIT.min(crate::task_inventory::BODY_LIMIT.saturating_sub(head) + 2);
    let mut bytes = 2;
    let mut kept = Vec::new();
    for row in rows.take(ROW_COUNT) {
        let size = row.to_string().len();
        let next = bytes + size + usize::from(!kept.is_empty());
        if size > ROW_LIMIT || next > limit {
            break;
        }
        bytes = next;
        kept.push(row);
    }
    snapshot.data["timers_next_6h"] = kept.into();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_uses_key_tie_break_and_bounds_oversized_identity_and_iso() {
        let raw = "\u{0001}界\\\"".repeat(5_000);
        let mut snapshot = Snapshot {
            generation: "fixture".into(),
            seq: 0,
            taken_at: String::new(),
            view: "board".into(),
            name: None,
            sources: Default::default(),
            data: json!({}),
        };
        let at = 1_800_000_000.;
        fixture(
            &mut snapshot,
            vec![
                json!({"key":"z","at":at}),
                json!({"key":"a","at":at}),
                json!({"key":raw,"at":at+1.,"at_iso":raw,"task_id":raw,"from":raw,"to":raw,"text":raw}),
            ],
            DateTime::from_timestamp(1_800_000_002, 0).unwrap(),
        );
        let rows = snapshot.data["timers_next_6h"].as_array().unwrap();
        assert_eq!(snapshot.data["timers_next_6h_total"], 3);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["key"], "a");
        assert_eq!(rows[1]["key"], "z");
        assert_eq!(rows[2]["key"], handle(Some(&raw)));
        assert!(rows[2]["at_iso"].is_null());
        assert_eq!(rows[2]["at"], at + 1.);
        assert_eq!(
            rows[2]["truncated"],
            json!(["key", "at_iso", "task_id", "from", "to", "text"])
        );
        assert!(serde_json::to_vec(&rows[2]).unwrap().len() <= ROW_LIMIT);
    }

    #[test]
    fn board_preview_bounds_every_source_controlled_field() {
        let raw = Value::String("\u{0001}界\\\"".repeat(5_000));
        let row = project(
            &"k".repeat(128),
            1_800_000_000.,
            Some("2027-01-15T08:00:00.123456789+09:00".into()),
            &raw,
            &raw,
            &raw,
            &raw,
        );
        assert_eq!(row["truncated"], json!(["task_id", "from", "to", "text"]));
        assert!(serde_json::to_vec(&row).unwrap().len() <= ROW_LIMIT);
        assert!(serde_json::to_vec(&row["text"]).unwrap().len() <= TEXT_LIMIT);
    }
}
