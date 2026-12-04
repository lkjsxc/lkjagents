//! Real Store cuts, with a deliberately undrained subscriber. SQL is the final oracle.
use super::*;
use crew_store::Store;
use crew_web::{
    dto::{InventoryPage, InventoryRead},
    hub::{Message, Want},
};
use std::{
    fs,
    time::{SystemTime, UNIX_EPOCH},
};

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn each_store_inventory_invalidates_without_bodies_and_recovers_from_overflow_and_restart() {
    for kind in ["queues", "timers"] {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let fixture = Fixture(
            std::env::temp_dir().join(format!("crew-inventory-{}-{nonce}", std::process::id())),
        );
        fs::create_dir(&fixture.0).unwrap();
        let db = Store::open(&fixture.0).unwrap().connection;
        let id = if kind == "queues" {
            "queue:alpha:01"
        } else {
            "timer:stable"
        };
        let mut row = json!({"id":id,"owner":"synthetic","status":"ready","legacy_stream":"alpha",
            "due_at":"2099-01-01T00:00:00Z","next_action":"body".repeat(5000),"interval_seconds":3600,"step_back":0});
        db.execute("INSERT INTO tasks(row) VALUES(?)", [row.to_string()])
            .unwrap();
        let config = Config {
            listen: "127.0.0.1:0".parse().unwrap(),
            state_dir: fixture.0.clone(),
            allowed_hosts: vec![],
            allowed_origins: vec![],
            owner_post: None,
            reports_dir: None,
            ui_tabs_dir: None,
        };
        let source = StoreObserver::open(config.clone(), false).unwrap();
        source.poll().unwrap();
        let view = View::from_key(kind).unwrap();
        let head = source.snapshot(&view).unwrap();
        let hub = source.hub();
        let wants = [
            Want {
                view: view.clone(),
                after: head.seq,
            },
            Want {
                view: View::from_key("feed").unwrap(),
                after: head.seq,
            },
        ];
        let connection = hub.subscribe(&wants, &head.generation);
        row["next_action"] = json!("changed action");
        db.execute(
            "UPDATE tasks SET row=? WHERE id=?",
            params![row.to_string(), id],
        )
        .unwrap();
        source.poll().unwrap();
        let patch = loop {
            let message = tokio::time::timeout(Duration::from_secs(1), connection.next())
                .await
                .unwrap()
                .unwrap();
            if let Message::Patch(patch, to) = message {
                assert!(to.iter().any(|key| key == kind));
                if patch.op != "status" {
                    break patch;
                }
            } else {
                panic!("normal update gapped");
            }
        };
        assert_eq!(patch.source, kind);
        assert_eq!(patch.key, "_meta");
        assert_eq!(patch.op, "upsert");
        assert_eq!(
            patch.value.as_object().unwrap().keys().collect::<Vec<_>>(),
            vec!["rev"]
        );
        assert!(serde_json::to_vec(patch.as_ref()).unwrap().len() < 256);
        let stale = InventoryRead {
            page: Some(InventoryPage {
                after: id.into(),
                rev: head.data["rev"].as_u64().unwrap(),
                generation: head.generation.clone(),
            }),
            limit: 1,
        };
        assert_eq!(source.inventory(&view, &stale).unwrap_err().status, 409);

        // Do not drain this actual Hub subscriber while distinct SQL commits publish >1024 updates.
        for turn in 0..1200 {
            row["turn"] = turn.into();
            db.execute(
                "UPDATE tasks SET row=? WHERE id=?",
                params![row.to_string(), id],
            )
            .unwrap();
            source.poll().unwrap();
            if !connection.live().iter().any(|view| view.kind == kind) {
                break;
            }
        }
        assert!(connection.live().iter().any(|view| view.kind == "feed"));
        assert!(!connection.live().iter().any(|view| view.kind == kind));
        db.execute("INSERT INTO events(at,kind,metadata) VALUES('2026-11-28T00:00:00Z','inventory-neighbor','{}')", []).unwrap();
        source.poll().unwrap();
        assert!(
            matches!(connection.next().await, Some(Message::Gap(Some(key), "overflow")) if key == kind)
        );
        loop {
            match connection.next().await {
                Some(Message::Patch(patch, to))
                    if patch.source == "feed" && patch.op == "append" =>
                {
                    assert_eq!(to, vec!["feed"]);
                    break;
                }
                Some(Message::Patch(patch, _)) => assert_eq!(patch.op, "status"),
                other => panic!("neighbor stopped: {other:?}"),
            }
        }
        let frozen: String = db
            .query_row("SELECT row FROM tasks WHERE id=?", [id], |r| r.get(0))
            .unwrap();
        let frozen: Value = serde_json::from_str(&frozen).unwrap();
        let fresh = source.snapshot(&view).unwrap();
        assert_eq!(fresh.data["rows"].as_array().unwrap().len(), 1);
        assert_eq!(fresh.data["rows"][0]["key"], frozen["id"]);
        assert_eq!(fresh.data["rows"][0]["text"], frozen["next_action"]);
        assert_eq!(source.item(&view, id).unwrap()["task"], frozen);
        let reconnect = hub.subscribe(
            &[Want {
                view: view.clone(),
                after: fresh.seq,
            }],
            &fresh.generation,
        );
        row["next_action"] = "after reconnect".into();
        db.execute(
            "UPDATE tasks SET row=? WHERE id=?",
            params![row.to_string(), id],
        )
        .unwrap();
        source.poll().unwrap();
        assert!(
            matches!(reconnect.next().await, Some(Message::Patch(patch, _)) if patch.key == "_meta")
        );

        let restarted = StoreObserver::open(config, false).unwrap();
        restarted.poll().unwrap();
        let next = restarted.snapshot(&view).unwrap();
        assert_ne!(next.generation, fresh.generation);
        assert_eq!(next.data["rows"][0]["key"], id);
        assert_eq!(next.data["rows"][0]["text"], "after reconnect");
        assert_eq!(restarted.inventory(&view, &stale).unwrap_err().status, 409);
        let gap = restarted.hub().subscribe(&wants, &fresh.generation);
        assert!(matches!(
            gap.next().await,
            Some(Message::Gap(None, "generation"))
        ));
    }
}

fn isolated_store(label: &str) -> (Fixture, Connection, Config) {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "crew-inventory-{label}-{}-{nonce}",
        std::process::id()
    )));
    fs::create_dir(&fixture.0).unwrap();
    let db = Store::open(&fixture.0).unwrap().connection;
    let config = Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        state_dir: fixture.0.clone(),
        allowed_hosts: vec![],
        allowed_origins: vec![],
        owner_post: None,
        reports_dir: None,
        ui_tabs_dir: None,
    };
    (fixture, db, config)
}

#[tokio::test]
async fn malformed_unrelated_ledger_does_not_freeze_task_inventories_or_feed() {
    let (_fixture, db, config) = isolated_store("unrelated-ledger");
    let mut queue = json!({"id":"queue:alpha:1","owner":"synthetic","legacy_stream":"alpha",
        "status":"ready","next_action":"initial queue"});
    let mut timer = json!({"id":"timer:independent","owner":"synthetic","status":"ready",
        "due_at":"2099-01-01T00:00:00Z","next_action":"initial timer","interval_seconds":3600,"step_back":0});
    for row in [&queue, &timer] {
        db.execute("INSERT INTO tasks(row) VALUES(?)", [row.to_string()])
            .unwrap();
    }
    let source = StoreObserver::open(config, false).unwrap();
    source.poll().unwrap();
    let ledger_query = crew_web::dto::LedgerRead::default();
    let held = source.ledger(&ledger_query).unwrap();
    let queues = View::from_key("queues").unwrap();
    let timers = View::from_key("timers").unwrap();
    let original = source.snapshot(&queues).unwrap();
    let events = source.hub().subscribe(
        &["queues", "timers", "feed"].map(|kind| Want {
            view: View::from_key(kind).unwrap(),
            after: original.seq,
        }),
        &original.generation,
    );

    // The real schema admits this JSON number as the unrelated SQL ID "17".
    db.execute(
        "INSERT INTO tasks(row) VALUES(?)",
        [json!({"id":17,"owner":"synthetic-invalid","status":"ready"}).to_string()],
    )
    .unwrap();
    source.poll().unwrap();
    let malformed = source.ledger(&ledger_query).unwrap();
    assert_eq!(malformed.data, held.data);
    assert_eq!(malformed.sources["ledger"].state, "malformed");
    let independent = source.snapshot(&queues).unwrap();
    assert_eq!(independent.data, original.data);
    assert_eq!(independent.sources["queues"].state, "ok");

    queue["status"] = "active".into();
    queue["next_action"] = "queue advances beside malformed Ledger".into();
    timer["next_action"] = "timer advances beside malformed Ledger".into();
    timer["interval_seconds"] = 7200.into();
    let tx = db.unchecked_transaction().unwrap();
    for row in [&queue, &timer] {
        tx.execute(
            "UPDATE tasks SET row=? WHERE id=?",
            params![row.to_string(), row["id"].as_str().unwrap()],
        )
        .unwrap();
    }
    tx.execute(
        "INSERT INTO events(at,kind,metadata) VALUES('2026-11-28T00:00:00Z','isolated-inventory','{}')",
        [],
    )
    .unwrap();
    tx.commit().unwrap();
    source.poll().unwrap();

    let updated = source.snapshot(&queues).unwrap();
    let timer_head = source.snapshot(&timers).unwrap();
    let revision = updated.data["rev"].as_u64().unwrap();
    assert!(revision > original.data["rev"].as_u64().unwrap());
    assert_eq!(timer_head.data["rev"], revision);
    assert_eq!(updated.sources["queues"].state, "ok");
    assert_eq!(timer_head.sources["timers"].state, "ok");
    assert_eq!(updated.data["rows"][0]["text"], queue["next_action"]);
    assert_eq!(updated.data["rows"][0]["stream_open"], 0);
    assert_eq!(timer_head.data["rows"][0]["text"], timer["next_action"]);
    assert_eq!(timer_head.data["rows"][0]["interval"], 7200);
    assert_eq!(timer_head.data["rows"][0]["step_back"], 0);
    let still_held = source.ledger(&ledger_query).unwrap();
    assert_eq!(still_held.data, held.data);
    assert_eq!(still_held.sources["ledger"].state, "malformed");
    for (view, row) in [(&queues, &queue), (&timers, &timer)] {
        let id = row["id"].as_str().unwrap();
        let raw: String = db
            .query_row("SELECT row FROM tasks WHERE id=?", [id], |r| r.get(0))
            .unwrap();
        let expected: Value = serde_json::from_str(&raw).unwrap();
        let item = source.item(view, id).unwrap();
        assert_eq!(item["task"], expected);
        assert_eq!(item["ledger_rev"], revision);
        let stale = InventoryRead {
            page: Some(InventoryPage {
                generation: original.generation.clone(),
                rev: original.data["rev"].as_u64().unwrap(),
                after: id.into(),
            }),
            limit: 1,
        };
        assert_eq!(source.inventory(view, &stale).unwrap_err().status, 409);
    }

    let mut observed = BTreeSet::new();
    while observed.len() < 3 {
        match tokio::time::timeout(Duration::from_secs(1), events.next())
            .await
            .unwrap()
            .unwrap()
        {
            Message::Patch(patch, to) if patch.op != "status" => {
                assert!(to.contains(&patch.source));
                if patch.source == "feed" {
                    assert_eq!(patch.op, "append");
                } else {
                    assert!(matches!(patch.source.as_str(), "queues" | "timers"));
                    assert_eq!(patch.key, "_meta");
                    assert_eq!(patch.value, json!({"rev":revision}));
                }
                observed.insert(patch.source.clone());
            }
            Message::Patch(_, _) => {}
            other => panic!("independent source stopped: {other:?}"),
        }
    }
}

#[test]
fn mismatched_relevant_sql_identity_rejects_the_whole_namespace_cut() {
    for kind in ["queues", "timers"] {
        let (_fixture, db, config) = isolated_store(kind);
        let mut queue = json!({"id":"queue:alpha:1","owner":"synthetic","legacy_stream":"alpha",
            "status":"ready","next_action":"accepted queue"});
        let mut timer = json!({"id":"timer:accepted","owner":"synthetic","status":"ready",
            "due_at":"2020-01-01T00:00:00Z","next_action":"accepted timer"});
        for row in [&queue, &timer] {
            db.execute("INSERT INTO tasks(row) VALUES(?)", [row.to_string()])
                .unwrap();
        }
        let source = StoreObserver::open(config, false).unwrap();
        source.poll().unwrap();
        let queues = View::from_key("queues").unwrap();
        let timers = View::from_key("timers").unwrap();
        let accepted = [
            source.snapshot(&queues).unwrap(),
            source.snapshot(&timers).unwrap(),
        ];
        let board = View::from_key("board").unwrap();
        let board_before = source.snapshot(&board).unwrap();
        assert_eq!(board_before.data["timers_next_6h_total"], 1);
        let old_queue = queue.clone();
        let old_timer = timer.clone();
        queue["next_action"] = "must wait for the whole source cut".into();
        timer["next_action"] = "must also wait for the whole source cut".into();
        let source_id = if kind == "queues" {
            "queue:malformed:2"
        } else {
            "timer:malformed"
        };
        let shadow_id = if kind == "queues" {
            "queue:shadow:2"
        } else {
            "timer:shadow"
        };
        // SQLite json_extract uses the first ID, while serde_json sees the last.
        // Both are valid string IDs, so filtering decoded tasks alone would admit
        // a false identity instead of rejecting this relevant source row.
        let malformed = format!(
            r#"{{"id":"{source_id}","id":"{shadow_id}","owner":"synthetic","status":"ready","next_action":"identity mismatch"}}"#
        );
        let tx = db.unchecked_transaction().unwrap();
        for row in [&queue, &timer] {
            tx.execute(
                "UPDATE tasks SET row=? WHERE id=?",
                params![row.to_string(), row["id"].as_str().unwrap()],
            )
            .unwrap();
        }
        tx.execute("INSERT INTO tasks(row) VALUES(?)", [&malformed])
            .unwrap();
        let stored_id: String = tx
            .query_row("SELECT id FROM tasks WHERE row=?", [&malformed], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(stored_id, source_id);
        tx.commit().unwrap();
        source.poll().unwrap();

        for (view, held, row) in [
            (&queues, &accepted[0], &old_queue),
            (&timers, &accepted[1], &old_timer),
        ] {
            let snapshot = source.snapshot(view).unwrap();
            assert_eq!(
                snapshot.data, held.data,
                "candidate cannot partially publish"
            );
            assert_eq!(snapshot.sources[&view.kind].state, "malformed");
            assert_eq!(
                snapshot.sources[&view.kind].error.as_deref(),
                Some("task ID disagrees with SQLite identity")
            );
            assert_eq!(
                source.item(view, row["id"].as_str().unwrap()).unwrap()["task"],
                *row
            );
        }

        let board_held = source.snapshot(&board).unwrap();
        assert_eq!(board_held.sources["timers"].state, "malformed");
        assert_eq!(
            board_held.data["timers_next_6h"],
            board_before.data["timers_next_6h"]
        );
        assert_eq!(board_held.data["timers_next_6h_total"], 1);

        let repaired = json!({"id":source_id,"owner":"synthetic","legacy_stream":"malformed",
            "status":"ready","due_at":"2099-01-01T00:00:00Z","next_action":"repaired identity"});
        db.execute(
            "UPDATE tasks SET row=? WHERE id=?",
            params![repaired.to_string(), source_id],
        )
        .unwrap();
        source.poll().unwrap();
        let queue_head = source.snapshot(&queues).unwrap();
        let timer_head = source.snapshot(&timers).unwrap();
        assert!(queue_head.data["rev"].as_u64() > accepted[0].data["rev"].as_u64());
        assert_eq!(queue_head.data["rev"], timer_head.data["rev"]);
        for (view, row) in [(&queues, &queue), (&timers, &timer)] {
            let snapshot = source.snapshot(view).unwrap();
            assert_eq!(snapshot.sources[&view.kind].state, "ok");
            assert_eq!(
                source.item(view, row["id"].as_str().unwrap()).unwrap()["task"],
                *row
            );
        }
        let board_after = source.snapshot(&board).unwrap();
        assert_eq!(board_after.sources["timers"].state, "ok");
        assert_eq!(
            board_after.data["timers_next_6h"][0]["text"],
            timer["next_action"]
        );
        let view = View::from_key(kind).unwrap();
        assert_eq!(source.item(&view, source_id).unwrap()["task"], repaired);
        assert_eq!(source.item(&view, shadow_id).unwrap_err().status, 404);
    }
}

async fn board_http(addr: std::net::SocketAddr) -> (u16, Vec<u8>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut stream = loop {
            match tokio::net::TcpStream::connect(addr).await {
                Ok(stream) => break stream,
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        };
        stream.write_all(format!("GET /api/snapshot?view=board HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).await.unwrap();
        let split = bytes.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let header = std::str::from_utf8(&bytes[..split]).unwrap();
        let status = header.split_whitespace().nth(1).unwrap().parse().unwrap();
        (status, bytes[split + 4..].to_vec())
    }).await.unwrap()
}

// The oracle is a separate SQLite query over a frozen read transaction. In
// particular it never uses the accepted-cut or Board timer projection code.
fn board_sql_ids(db: &Connection, at: chrono::DateTime<chrono::Utc>) -> Vec<String> {
    let tx = db.unchecked_transaction().unwrap();
    let end = (at + chrono::TimeDelta::hours(6)).to_rfc3339();
    let ids = tx
        .prepare(
            "SELECT id FROM tasks
         WHERE substr(id,1,6)='timer:'
           AND json_extract(row,'$.status') IS NOT 'done'
           AND julianday(json_extract(row,'$.due_at')) <= julianday(?)
         ORDER BY julianday(json_extract(row,'$.due_at')), id COLLATE BINARY",
        )
        .unwrap()
        .query_map([end], |row| row.get(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    tx.commit().unwrap();
    ids
}

fn insert_board_timer(db: &Connection, id: &str, due: Value, status: &str, text: &str) {
    let row = json!({"id":id,"status":status,"owner":"synthetic","sender":"fixture",
        "due_at":due,"next_action":text});
    db.execute("INSERT INTO tasks(row) VALUES(?)", [row.to_string()])
        .unwrap();
}

fn assert_board_projection(data: &Value, expected: &[String], complete: bool) {
    let rows = data["timers_next_6h"].as_array().unwrap();
    assert_eq!(data["timers_next_6h_total"], expected.len());
    assert!(rows.len() <= crate::board_timers::ROW_COUNT);
    assert!(serde_json::to_vec(rows).unwrap().len() <= crate::board_timers::ARRAY_LIMIT);
    if complete {
        assert_eq!(rows.len(), expected.len());
    }
    assert!(rows.len() <= expected.len());
    for (row, id) in rows.iter().zip(expected) {
        assert_eq!(&row["key"], id);
        assert_eq!(&row["task_id"], id);
        assert!(serde_json::to_vec(row).unwrap().len() <= crate::board_timers::ROW_LIMIT);
    }
}

async fn next_board_patch(connection: &crew_web::hub::Queue) -> Arc<crew_web::dto::Patch> {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match connection.next().await {
                Some(Message::Patch(patch, to))
                    if patch.source == "board" && patch.op == "upsert" =>
                {
                    assert!(to.contains(&"board".into()));
                    break patch;
                }
                Some(Message::Patch(_, _)) => {}
                other => panic!("Board stream stopped: {other:?}"),
            }
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn board_timer_encoded_body() {
    let (_fixture, db, mut config) = isolated_store("board");
    let due = (chrono::Utc::now() + chrono::TimeDelta::hours(1)).to_rfc3339();
    for i in 0..260 {
        insert_board_timer(
            &db,
            &format!("timer:{i:03}"),
            json!(due),
            "ready",
            &"x".repeat(1024),
        );
    }
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    config.listen = port.local_addr().unwrap();
    drop(port);
    config.allowed_hosts = vec![config.listen.to_string()];
    let source = StoreObserver::open(config.clone(), false).unwrap();
    source.poll().unwrap();
    let server = tokio::spawn({
        let source = source.clone();
        let config = config.clone();
        async move { crew_web::server::serve(&config, source).await }
    });
    let (status, body) = board_http(config.listen).await;
    assert_eq!(status, 200);
    assert!(body.len() <= 262_144);
    let head: Value = serde_json::from_slice(&body).unwrap();
    let cut_at = chrono::DateTime::parse_from_rfc3339(head["taken_at"].as_str().unwrap())
        .unwrap()
        .to_utc();
    let expected = board_sql_ids(&db, cut_at);
    assert_board_projection(&head["data"], &expected, false);
    let rows = head["data"]["timers_next_6h"].as_array().unwrap();
    assert!(!rows.is_empty() && rows.len() < expected.len());
    assert_eq!(rows[0]["truncated"], json!(["text"]));
    eprintln!(
        "Board 260 timers: HTTP {status}, {} bytes, {}/{} rows",
        body.len(),
        rows.len(),
        expected.len()
    );

    // A single due-soon action larger than the shared replay ring, even after
    // JSON escaping. No Board (or other view) subscribed during publication.
    let old_seq = head["seq"].as_u64().unwrap();
    let old_gen = head["generation"].as_str().unwrap();
    let big_action = "\u{0001}".repeat(1_500_000);
    let big_due = (cut_at - chrono::TimeDelta::hours(1)).to_rfc3339();
    insert_board_timer(&db, "timer:giant", json!(big_due), "paused", &big_action);
    db.execute(
        "INSERT INTO events(at,kind,metadata) VALUES('2026-11-28T00:00:00Z','board-neighbor','{}')",
        [],
    )
    .unwrap();
    source.poll().unwrap();
    let connection = source.hub().subscribe(
        &["board", "queues", "timers", "feed"].map(|kind| Want {
            view: View::from_key(kind).unwrap(),
            after: old_seq,
        }),
        old_gen,
    );
    assert_eq!(
        connection.live().len(),
        4,
        "giant timer must not evict replay"
    );
    let mut got = BTreeSet::new();
    let patch = tokio::time::timeout(Duration::from_secs(3), async {
        let mut board = None;
        while got.len() < 4 {
            match connection.next().await {
                Some(Message::Patch(patch, _)) if patch.op != "status" => {
                    got.insert(patch.source.clone());
                    if patch.source == "board" {
                        board = Some(patch);
                    }
                }
                Some(Message::Patch(_, _)) => {}
                other => panic!("neighbor replay stopped: {other:?}"),
            }
        }
        board.unwrap()
    })
    .await
    .unwrap();
    let patch_size = serde_json::to_vec(patch.as_ref()).unwrap().len();
    assert!(patch_size < 40 * 1024);
    let (status, body) = board_http(config.listen).await;
    assert_eq!(status, 200);
    assert!(body.len() <= 262_144);
    let latest: Value = serde_json::from_slice(&body).unwrap();
    let expected = board_sql_ids(&db, cut_at);
    assert_board_projection(&patch.value, &expected, false);
    assert_board_projection(&latest["data"], &expected, false);
    assert_eq!(
        patch.value["timers_next_6h"],
        latest["data"]["timers_next_6h"]
    );
    assert_eq!(latest["data"]["timers_next_6h"][0]["key"], "timer:giant");
    assert_eq!(
        latest["data"]["timers_next_6h"][0]["truncated"],
        json!(["text"])
    );
    let timers = View::from_key("timers").unwrap();
    let inventory = source.snapshot(&timers).unwrap();
    assert_eq!(inventory.data["total"], expected.len());
    assert_eq!(inventory.data["rows"][0]["key"], "timer:giant");
    assert_eq!(source.item(&timers, "timer:giant").unwrap_err().status, 413);
    eprintln!(
        "Board giant timer: HTTP {status}, {} bytes; Board patch {patch_size} bytes; all four replay views live",
        body.len()
    );

    // A near-cap non-timer head leaves less than the usual array budget. Use
    // the actual envelope's available bytes, not a guessed fixed head size.
    let capacity = json!({"padding":"p".repeat(245_000)});
    db.execute(
        "INSERT INTO meta(key,value) VALUES('snapshot:capacity.json',?)",
        [capacity.to_string()],
    )
    .unwrap();
    source.poll().unwrap();
    let (status, body) = board_http(config.listen).await;
    assert_eq!(status, 200);
    assert!(body.len() <= 262_144);
    let near: Value = serde_json::from_slice(&body).unwrap();
    assert_board_projection(&near["data"], &expected, false);
    assert!(
        near["data"]["timers_next_6h"].as_array().unwrap().len()
            < latest["data"]["timers_next_6h"].as_array().unwrap().len()
    );
    eprintln!("Board near-cap head: HTTP {status}, {} bytes", body.len());

    // Leave a little headroom, but less than the first row. A nonempty
    // inventory must then have an empty preview, not a false "None due".
    let mut empty = near.clone();
    empty["data"]["timers_next_6h"] = json!([]);
    let head_bytes = serde_json::to_vec(&empty).unwrap().len();
    let padding = 245_000 + crate::task_inventory::BODY_LIMIT - head_bytes - 128;
    let capacity = json!({"padding":"p".repeat(padding)});
    db.execute(
        "UPDATE meta SET value=? WHERE key='snapshot:capacity.json'",
        [capacity.to_string()],
    )
    .unwrap();
    source.poll().unwrap();
    let (status, body) = board_http(config.listen).await;
    assert_eq!(status, 200);
    let empty: Value = serde_json::from_slice(&body).unwrap();
    let first_size = serde_json::to_vec(&latest["data"]["timers_next_6h"][0])
        .unwrap()
        .len();
    assert!(body.len() <= crate::task_inventory::BODY_LIMIT);
    assert!(crate::task_inventory::BODY_LIMIT - body.len() < first_size);
    assert_board_projection(&empty["data"], &expected, false);
    assert_eq!(empty["data"]["timers_next_6h"], json!([]));
    assert!(empty["data"]["timers_next_6h_total"].as_u64().unwrap() > 0);
    eprintln!(
        "Board empty prefix: HTTP {status}, {} bytes, total {}",
        body.len(),
        expected.len()
    );

    let capacity = json!({"padding":"p".repeat(262_144)});
    db.execute(
        "UPDATE meta SET value=? WHERE key='snapshot:capacity.json'",
        [capacity.to_string()],
    )
    .unwrap();
    source.poll().unwrap();
    let (status, body) = board_http(config.listen).await;
    assert_eq!(status, 413);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["error"],
        "snapshot exceeds 256 KB"
    );

    // Actual eviction still produces a gap and the inventory can reload. This
    // uses bounded, independent Hub traffic, not the retired giant Board patch.
    let old = source.snapshot(&timers).unwrap();
    let hub = source.hub();
    for i in 0..140 {
        hub.publish(
            "feed",
            "append",
            &i.to_string(),
            json!({"line":i,"text":"f".repeat(64*1024-100)}),
        );
    }
    let gap = hub.subscribe(
        &[Want {
            view: timers.clone(),
            after: old.seq,
        }],
        &old.generation,
    );
    assert!(
        matches!(gap.next().await, Some(Message::Gap(Some(key), "evicted")) if key == "timers")
    );
    let fresh = source.snapshot(&timers).unwrap();
    assert_eq!(fresh.data, old.data);
    assert_eq!(fresh.data["total"], expected.len());
    server.abort();
}

#[tokio::test]
async fn board_timer_count_cap_with_short_rows() {
    let (_fixture, db, config) = isolated_store("board-count");
    let at = chrono::DateTime::parse_from_rfc3339("2026-11-28T00:00:00Z")
        .unwrap()
        .to_utc();
    for i in 0..201 {
        let row = json!({"id":format!("timer:{i:03}"),"status":"ready","owner":"o",
            "due_at":"2026-11-28T00:00:00Z","next_action":"x"});
        db.execute("INSERT INTO tasks(row) VALUES(?)", [row.to_string()])
            .unwrap();
    }
    let source = StoreObserver::open(config, false).unwrap();
    let snapshot = source.model.lock().unwrap().board_snapshot_at(at);
    let expected = board_sql_ids(&db, at);
    assert_eq!(expected.len(), 201);
    assert_board_projection(&snapshot.data, &expected, false);
    let rows = snapshot.data["timers_next_6h"].as_array().unwrap();
    assert_eq!(rows.len(), 200);
    // All 201 rows have the same encoded width (fixed-width IDs and
    // identical other fields), so the byte budget cannot explain the cut.
    let row_bytes = serde_json::to_vec(&rows[0]).unwrap().len();
    assert!(
        rows.iter()
            .all(|row| serde_json::to_vec(row).unwrap().len() == row_bytes)
    );
    assert!(2 + expected.len() * (row_bytes + 1) - 1 < 32 * 1024);
}

#[tokio::test]
async fn board_window_order_and_boundary_convergence() {
    let (_fixture, db, config) = isolated_store("board-window");
    let at = chrono::DateTime::parse_from_rfc3339("2026-11-28T00:00:00Z")
        .unwrap()
        .to_utc();
    // Equal instants use full ID order (not the offset string), overdue rows
    // remain visible, and done/non-timer/invalid/missing timestamps do not.
    for (id, due, status) in [
        ("timer:overdue", "2026-11-27T20:00:00Z", "blocked"),
        ("timer:b-tie", "2026-11-28T14:00:00+09:00", "paused"),
        ("timer:a-tie", "2026-11-28T01:00:00-04:00", "ready"),
        ("timer:later", "2026-11-28T05:30:00Z", "active"),
        ("timer:edge", "2026-11-28T06:00:00Z", "ready"),
        ("timer:enter", "2026-11-28T06:00:01Z", "ready"),
        ("timer:outside", "2026-11-28T07:00:00Z", "ready"),
        ("timer:done", "2026-11-28T01:00:00Z", "done"),
        ("queue:not-timer:1", "2026-11-28T01:00:00Z", "ready"),
        ("timer:invalid", "not a time", "ready"),
    ] {
        insert_board_timer(&db, id, json!(due), status, "action");
    }
    insert_board_timer(&db, "timer:missing", Value::Null, "ready", "action");
    let source = StoreObserver::open(config, false).unwrap();
    source.poll().unwrap();
    let original = {
        let mut model = source.model.lock().unwrap();
        model.emit_derived_at(at);
        model.board_snapshot_at(at)
    };
    let expected = board_sql_ids(&db, at);
    assert_eq!(
        expected,
        [
            "timer:overdue",
            "timer:a-tie",
            "timer:b-tie",
            "timer:later",
            "timer:edge"
        ]
    );
    assert_board_projection(&original.data, &expected, true);
    let board = View::from_key("board").unwrap();
    let connection = source.hub().subscribe(
        &[Want {
            view: board,
            after: original.seq,
        }],
        &original.generation,
    );
    let later = at + chrono::TimeDelta::seconds(1);
    // No Store mutation or namespace revision change: wall clock advancement
    // alone must publish a newly due timer.
    let revision = source.model.lock().unwrap().task_inventory.rev;
    {
        let mut model = source.model.lock().unwrap();
        model.emit_derived_at(later);
        assert_eq!(model.task_inventory.rev, revision);
    }
    let patch = next_board_patch(&connection).await;
    let expected = board_sql_ids(&db, later);
    assert!(expected.contains(&"timer:enter".into()));
    assert_board_projection(&patch.value, &expected, true);
    let reload = source.model.lock().unwrap().board_snapshot_at(later);
    assert_eq!(patch.value["timers_next_6h"], reload.data["timers_next_6h"]);

    // A real SQL reschedule moves one timer out of the window and a different
    // one in. Install the cut, then publish at the same deterministic clock.
    let tx = db.unchecked_transaction().unwrap();
    tx.execute("UPDATE tasks SET row=json_set(row,'$.due_at','2026-11-28T07:30:00Z') WHERE id='timer:edge'", []).unwrap();
    tx.execute("UPDATE tasks SET row=json_set(row,'$.due_at','2026-11-28T02:00:00Z') WHERE id='timer:outside'", []).unwrap();
    tx.commit().unwrap();
    source.install(cut(&source.state).unwrap()).unwrap();
    source.model.lock().unwrap().emit_derived_at(later);
    let patch = next_board_patch(&connection).await;
    let expected = board_sql_ids(&db, later);
    assert!(!expected.contains(&"timer:edge".into()));
    assert!(expected.contains(&"timer:outside".into()));
    assert_board_projection(&patch.value, &expected, true);
    let reload = source.model.lock().unwrap().board_snapshot_at(later);
    assert_eq!(patch.value["timers_next_6h"], reload.data["timers_next_6h"]);
    assert_eq!(
        patch.value["timers_next_6h_total"],
        reload.data["timers_next_6h_total"]
    );
}
