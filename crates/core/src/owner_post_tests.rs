use crate::Core;
use crew_store::{Store, clock::Clock, owner_posts};
use serde_json::Value;
use std::{
    fs::{self, DirBuilder},
    os::unix::fs::DirBuilderExt,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

const ORIGINAL: &str = "投稿の確認です。  \nふたたび確認します。";
const NOW: i64 = 1_795_558_800_000;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let state = std::env::temp_dir().join(format!(
            "crew-post-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        DirBuilder::new().mode(0o700).create(&state).unwrap();
        Self(state)
    }

    fn core(&self, enabled: bool) -> Core {
        Core::open_with_bootstrap(&self.0, Clock::manual(NOW), None, enabled, false).unwrap()
    }

    fn read(&self) -> Store {
        Store::read(&self.0).unwrap()
    }

    fn submit(&self) -> Value {
        owner_posts::submit(&self.0, "owner-a", "key-a", ORIGINAL, &[]).unwrap()
    }

    fn handoffs(&self) -> i64 {
        self.read()
            .connection
            .query_row("SELECT count(*) FROM mail", [], |row| row.get(0))
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn owner_post_pending_restart_freeze_and_owner_isolation() {
    let fixture = Fixture::new();
    let mut core = fixture.core(false);
    let pending = fixture.submit();
    assert_eq!(pending["outcome"], "admitted");
    core.tick().unwrap();
    assert_eq!(fixture.handoffs(), 0);
    drop(core);

    let mut core = fixture.core(true);
    let receipt = fixture.submit();
    assert_eq!(receipt["outcome"], "owner_post_received");
    let mail_id = receipt["mail_id"].as_str().unwrap();
    let handoff: (String, String, String, Option<String>) = fixture
        .read()
        .connection
        .query_row(
            "SELECT recipient,json_extract(row,'$.text'),delivery,consuming_turn_id FROM mail WHERE id=?",
            [mail_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(
        handoff,
        ("concierge".into(), ORIGINAL.into(), "admitted".into(), None)
    );
    core.freeze("post-freeze", false).unwrap();
    assert_eq!(fixture.submit(), receipt);
    assert_eq!(
        owner_posts::submit(&fixture.0, "owner-a", "key-a", &format!("{ORIGINAL} "), &[])
            .unwrap_err()
            .reason,
        "command_id_conflict"
    );
    assert_eq!(
        owner_posts::submit(&fixture.0, "owner-b", "key-a", ORIGINAL, &[])
            .unwrap_err()
            .reason,
        "state_frozen"
    );
    assert_eq!(fixture.handoffs(), 1);
    core.freeze("post-freeze", true).unwrap();
    let intake = || owner_posts::submit(&fixture.0, "owner-b", "key-a", ORIGINAL, &[]).unwrap();
    std::thread::scope(|scope| {
        let other = scope.spawn(intake);
        assert_eq!(intake(), other.join().unwrap());
    });
    core.tick().unwrap();
    let other = intake();
    assert_eq!(other["outcome"], "owner_post_received");
    assert_ne!(other["mail_id"], receipt["mail_id"]);
    assert_eq!(fixture.handoffs(), 2);
}

#[test]
fn owner_post_handoff_rolls_back_when_receipt_write_fails() {
    let fixture = Fixture::new();
    let mut core = fixture.core(true);
    fixture.submit();
    core.receipt
        .database()
        .execute_batch(
            "CREATE TRIGGER fixture_without_receipt BEFORE UPDATE OF result ON commands
         BEGIN SELECT RAISE(ABORT,'fixture failure'); END;",
        )
        .unwrap();
    assert_eq!(core.tick().unwrap_err().reason, "storage");
    assert_eq!(fixture.submit()["outcome"], "admitted");
    assert_eq!(fixture.handoffs(), 0);
    core.receipt
        .database()
        .execute_batch("DROP TRIGGER fixture_without_receipt;")
        .unwrap();
    drop(core);
    let _core = fixture.core(true);
    assert_eq!(fixture.submit()["outcome"], "owner_post_received");
    assert_eq!(fixture.handoffs(), 1);
}

#[test]
fn owner_post_refuses_an_existing_foreign_mail_id() {
    let fixture = Fixture::new();
    let mut core = fixture.core(true);
    let pending = fixture.submit();
    let seq: i64 = fixture
        .read()
        .connection
        .query_row(
            "SELECT seq FROM commands WHERE id=?",
            [pending["request_id"].as_str().unwrap()],
            |r| r.get(0),
        )
        .unwrap();
    let mail_id = format!("owner-post-mail:{seq}");
    core.receipt.database().execute(
        "INSERT INTO mail(id,recipient,row,body_hash,delivery) VALUES(?,'lead','{}','fixture-hash','admitted')",
        [&mail_id],
    ).unwrap();
    core.tick().unwrap();
    let refused = fixture.submit();
    assert_eq!(refused["outcome"], "refused");
    assert_eq!(refused["reason"], "owner_post_mail_conflict");
    let recipient: String = fixture
        .read()
        .connection
        .query_row("SELECT recipient FROM mail WHERE id=?", [&mail_id], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(recipient, "lead");
    assert_eq!(fixture.handoffs(), 1);
}

#[test]
fn owner_chat_messages_and_concierge_replies_are_independent() {
    let fixture = Fixture::new();
    let mut core = fixture.core(true);
    let send =
        |key: &str, text: &str| owner_posts::submit(&fixture.0, "owner-a", key, text, &[]).unwrap();
    let reply = |key: &str, text: &str| {
        let (id, body) = owner_posts::reply_intent(key, text).unwrap();
        crew_store::commands::admit(&fixture.0, &id, &body).unwrap();
        id
    };
    // Two owner messages before concierge says anything, then two unprompted replies.
    assert_eq!(send("k1", "一つ目")["outcome"], "admitted");
    assert_eq!(send("k2", "二つ目")["outcome"], "admitted");
    let r1 = reply("r1", "受け取りました");
    let r2 = reply("r2", "別件のお知らせです");
    core.tick().unwrap();
    let first = send("k1", "一つ目");
    let second = send("k2", "二つ目");
    assert_eq!(first["outcome"], "owner_post_received");
    assert_eq!(second["outcome"], "owner_post_received");
    let replies: Vec<Value> = [&r1, &r2]
        .iter()
        .map(|id| crew_store::commands::read(&fixture.0, id).unwrap())
        .collect();
    for value in &replies {
        assert_eq!(value["outcome"], "concierge_reply_recorded");
    }
    let ids: Vec<i64> = [&first, &second, &replies[0], &replies[1]]
        .iter()
        .map(|v| v["id"].as_i64().unwrap())
        .collect();
    assert!(
        ids.windows(2).all(|w| w[0] < w[1]),
        "one journal order: {ids:?}"
    );
    // Each owner message wakes concierge with its own mail; replies send no mail.
    assert_eq!(fixture.handoffs(), 2);
    // A retried reply is the same message; reusing its key for other words is refused.
    assert_eq!(reply("r1", "受け取りました"), r1);
    let (id, body) = owner_posts::reply_intent("r1", "違う文").unwrap();
    assert_eq!(id, r1);
    assert_eq!(
        crew_store::commands::admit(&fixture.0, &id, &body)
            .unwrap_err()
            .reason,
        "command_id_conflict"
    );
    assert_eq!(
        owner_posts::reply_intent("r3", "  ").unwrap_err().reason,
        "concierge_reply_input"
    );
    core.freeze("chat-freeze", false).unwrap();
    let (id, body) = owner_posts::reply_intent("r4", "凍結中").unwrap();
    assert_eq!(
        crew_store::commands::admit(&fixture.0, &id, &body)
            .unwrap_err()
            .reason,
        "state_frozen"
    );
}
