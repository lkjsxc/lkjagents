use super::*;
use crew_web::dto::{InventoryPage, SourceState};
use std::collections::BTreeSet;

const GENERATION: &str = "0123456789abcdef";

fn envelope(view: &str) -> Snapshot {
    Snapshot {
        generation: GENERATION.into(),
        seq: u64::MAX,
        taken_at: "2026-11-28T00:00:00.000Z".into(),
        view: view.into(),
        name: None,
        sources: BTreeMap::from([(
            view.into(),
            SourceState {
                label: "crew.db/tasks".into(),
                state: "malformed".into(),
                read_at: Some("2026-11-28T00:00:00.000Z".into()),
                changed_at: Some("2026-11-28T00:00:00.000Z".into()),
                error: Some(prefix(&"\\\"\n日本語".repeat(1000), 1024)),
            },
        )]),
        data: Value::Null,
    }
}

#[test]
fn queues_keep_source_identity_order_history_and_complete_stream_counts() {
    let rows: Vec<_> = (1..=260).map(|i| {
        let stream = if i < 230 { "alpha" } else { "z-late" };
        json!({"id":format!("queue:{stream}:{i}"),"legacy_stream":stream,"owner":"test",
            "status":if i % 4 == 0 { "ready" } else { "done" },"next_action":"x".repeat(1024),
            "added":"2026-11-28T00:00:00Z","done":"2026-11-28T01:00:00Z"})
    }).chain([
        json!({"id":"queue:alpha:01","legacy_stream":"alpha","status":"done","owner":"test"}),
        json!({"id":"queue:done-only:1","legacy_stream":"done-only","status":"done","owner":"test","summary":"s".repeat(17*1024)}),
    ]).collect();
    let expected: BTreeSet<_> = rows
        .iter()
        .map(|row| row["id"].as_str().unwrap().to_owned())
        .collect();
    let mut ledger = Ledger::default();
    ledger.replace(&json!({"tasks":rows})).unwrap();
    let mut query = InventoryRead {
        page: None,
        limit: 17,
    };
    let mut seen = BTreeSet::new();
    let mut alpha_numbers = Vec::new();
    loop {
        let snapshot = read(&ledger, envelope("queues"), &query).unwrap();
        assert!(serde_json::to_vec(&snapshot).unwrap().len() <= BODY_LIMIT);
        assert_eq!(snapshot.data["total"], expected.len());
        for row in snapshot.data["rows"].as_array().unwrap() {
            assert!(seen.insert(row["key"].as_str().unwrap().to_owned()));
            if row["stream"] == "alpha" {
                assert_eq!(row["stream_open"], 57);
                assert_eq!(row["stream_total"], 230);
                alpha_numbers.push(row["id"].as_u64().unwrap());
            }
            if row["stream"] == "done-only" {
                assert_eq!(row["stream_open"], 0);
            }
        }
        let Some(after) = snapshot.data["next"].as_str() else {
            break;
        };
        query.page = Some(InventoryPage {
            after: after.into(),
            rev: ledger.rev,
            generation: GENERATION.into(),
        });
    }
    assert_eq!(seen, expected);
    assert!(alpha_numbers.windows(2).all(|pair| pair[0] >= pair[1]));
    assert_eq!(
        alpha_numbers.iter().filter(|number| **number == 1).count(),
        2
    );
    assert_eq!(
        item(&ledger, GENERATION, "queues", "queue:alpha:1").unwrap()["task"]["added"],
        "2026-11-28T00:00:00Z"
    );
}

#[test]
fn timer_instants_recurrence_and_identity_survive_mutation() {
    let mut value = json!({"tasks":[
        {"id":"timer:z","status":"paused","owner":"test","due_at":"2026-11-28T01:00:00+09:00","interval_seconds":3600,"step_back":0},
        {"id":"timer:a","status":"blocked","owner":"test","due_at":"2026-11-27T16:00:00Z"},
        {"id":"timer:earlier","status":"ready","owner":"test","due_at":"2026-11-27T15:30:00Z","step_back":null},
        {"id":"timer:gone","status":"done","owner":"test","due_at":"2020-01-01T00:00:00Z"},
        {"id":"timer:invalid","status":"ready","owner":"test","due_at":"not a time"}
    ]});
    let mut ledger = Ledger::default();
    ledger.replace(&value).unwrap();
    let head = read(&ledger, envelope("timers"), &InventoryRead::default()).unwrap();
    let rows = head.data["rows"].as_array().unwrap();
    assert_eq!(
        rows.iter()
            .map(|r| r["key"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["timer:earlier", "timer:a", "timer:z", "timer:invalid"]
    );
    assert_eq!(rows[2]["interval"], 3600);
    assert_eq!(rows[2]["step_back"], 0);
    assert!(rows[0].get("step_back").is_none());
    assert!(rows[3]["at"].is_null());
    assert_eq!(rows[1]["at"], rows[2]["at"]);
    let page = InventoryRead {
        page: Some(InventoryPage {
            generation: GENERATION.into(),
            rev: 1,
            after: "timer:a".into(),
        }),
        limit: 1,
    };
    value["tasks"][0]["due_at"] = "2028-01-01T00:00:00Z".into();
    ledger.replace(&value).unwrap();
    assert_eq!(
        read(&ledger, envelope("timers"), &page).unwrap_err().status,
        409
    );
    assert_eq!(
        item(&ledger, GENERATION, "timers", "timer:z").unwrap()["rev"],
        2
    );
    assert_eq!(
        item(&ledger, GENERATION, "timers", "timer:a").unwrap()["rev"],
        1
    );
    assert_eq!(
        item(&ledger, GENERATION, "timers", "timer:gone")
            .unwrap_err()
            .status,
        404
    );
}

#[test]
fn maximum_source_fields_compose_and_whole_items_remain_explicit() {
    for view in ["queues", "timers"] {
        let mut ledger = Ledger::default();
        let rows: Vec<_> = (0..205).map(|i| json!({
            "id":format!("{}:{}{i:04}", if view == "queues" { "queue" } else { "timer" }, "\"\n日".repeat(100)),
            "legacy_stream":format!("{}{i}", "stream\\\"\n🙂".repeat(1000)),
            "owner":"o".repeat(17000),"sender":"s".repeat(17000),"status":"ready",
            "due_at":"d".repeat(17000),"added":"a".repeat(17000),"done":"d".repeat(17000),
            "interval_seconds":"i".repeat(17000),"step_back":"s".repeat(17000),
            "title":"t".repeat(17000),"next_action":"n".repeat(17000),"summary":"s".repeat(17000),
        })).collect();
        ledger.replace(&json!({"tasks":rows})).unwrap();
        let snapshot = read(&ledger, envelope(view), &InventoryRead::default()).unwrap();
        let values = snapshot.data["rows"].as_array().unwrap();
        assert!(values.len() >= 15 && values.len() < 205);
        assert!(values.iter().all(|row| row.to_string().len() <= ROW_LIMIT));
        assert!(serde_json::to_vec(&snapshot).unwrap().len() <= BODY_LIMIT);
        let mut head = snapshot.clone();
        head.data["rows"] = json!([]);
        assert!(serde_json::to_vec(&head).unwrap().len() <= HEAD_LIMIT);
        for row in values {
            assert!(valid_handle(row["key"].as_str().unwrap()));
            if view == "queues" {
                assert!(!row["summary"].as_str().unwrap().is_empty());
                assert_eq!(row["stream_open"], 1);
            }
        }
        let key = values[0]["key"].as_str().unwrap();
        let full = item(&ledger, GENERATION, view, key).unwrap();
        assert_eq!(full["task"]["next_action"].as_str().unwrap().len(), 17000);
        let task_id = full["task"]["id"].as_str().unwrap().to_owned();
        let mut huge = full["task"].clone();
        huge["next_action"] = "h".repeat(crate::files::ITEM_LIMIT + 1).into();
        ledger.replace(&json!({"tasks":[huge]})).unwrap();
        let snapshot = read(&ledger, envelope(view), &InventoryRead::default()).unwrap();
        assert_eq!(snapshot.data["total"], 1, "oversize task remains reachable");
        assert_eq!(snapshot.data["rows"][0]["key"], key);
        assert_eq!(
            item(&ledger, GENERATION, view, key).unwrap_err().status,
            413
        );
        assert_eq!(ledger.tasks[&task_id].key, key);
        assert_eq!(
            item(&ledger, GENERATION, view, "missing")
                .unwrap_err()
                .status,
            404
        );
        ledger.replace(&json!({"tasks":[]})).unwrap();
        assert_eq!(
            item(&ledger, GENERATION, view, key).unwrap_err().status,
            404
        );
    }
}

#[test]
fn wide_tickets_sort_numerically_without_changing_source_identity() {
    let mut ledger = Ledger::default();
    ledger
        .replace(&json!({"tasks":[
            {"id":"queue:a:9007199254740993","owner":"a","legacy_stream":"a","status":"done"},
            {"id":"queue:a:9007199254740992","owner":"a","legacy_stream":"a","status":"done"},
            {"id":"queue:a:01","owner":"a","legacy_stream":"a","status":"done"},
            {"id":"queue:a:1","owner":"a","legacy_stream":"a","status":"done"},
            {"id":"queue:a:+1","owner":"a","legacy_stream":"a","status":"done"}
        ]}))
        .unwrap();
    let snapshot = read(&ledger, envelope("queues"), &InventoryRead::default()).unwrap();
    let rows = snapshot.data["rows"].as_array().unwrap();
    assert_eq!(rows[0]["id"], "9007199254740993");
    assert_eq!(rows[1]["id"], "9007199254740992");
    assert_eq!(rows[2]["key"], "queue:a:01");
    assert_eq!(rows[3]["key"], "queue:a:1");
    assert!(rows[4]["id"].is_null());
}

#[test]
fn whole_item_envelope_accepts_exact_limit_and_refuses_one_byte_over() {
    for view in ["queues", "timers"] {
        let id = if view == "queues" {
            "queue:boundary:1"
        } else {
            "timer:boundary"
        };
        let initial_padding = crate::files::ITEM_LIMIT - 4096;
        let mut value = json!({"tasks":[{
            "id":id,"owner":"synthetic","legacy_stream":"boundary","status":"ready",
            "due_at":"2099-01-01T00:00:00Z","next_action":"x".repeat(initial_padding)
        }]});
        let mut ledger = Ledger::default();
        ledger.replace(&value).unwrap();

        // Calibrate from the actual encoded response. Both raw byte counts keep
        // seven digits and revisions keep one digit across these three cuts.
        let initial = item(&ledger, GENERATION, view, id).unwrap();
        let available = crate::files::ITEM_LIMIT - initial.to_string().len();
        value["tasks"][0]["next_action"] = "x".repeat(initial_padding + available).into();
        ledger.replace(&value).unwrap();
        let exact = item(&ledger, GENERATION, view, id).unwrap();
        assert_eq!(exact.to_string().len(), crate::files::ITEM_LIMIT);
        assert!(ledger.tasks[id].wire.len() < crate::files::ITEM_LIMIT);
        assert_eq!(exact["task"], value["tasks"][0]);

        if let Value::String(text) = &mut value["tasks"][0]["next_action"] {
            text.push('x');
        } else {
            panic!("fixture action must remain a string");
        }
        ledger.replace(&value).unwrap();
        let raw_bytes = ledger.tasks[id].wire.len();
        assert!(
            raw_bytes < crate::files::ITEM_LIMIT,
            "only the complete item envelope crosses the limit"
        );
        let error = item(&ledger, GENERATION, view, id).unwrap_err();
        assert_eq!(error.status, 413);
        assert_eq!(error.fields["bytes"], json!(raw_bytes));
        let snapshot = read(&ledger, envelope(view), &InventoryRead::default()).unwrap();
        assert_eq!(snapshot.data["total"], 1);
        assert_eq!(snapshot.data["rows"][0]["key"], id);
    }
}
