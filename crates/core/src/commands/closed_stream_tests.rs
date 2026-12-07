use super::{Core, json, meta, put_meta, put_stream, save_task, stamp, stream};
use crate::{Clock, stream_commands};
use crew_store::commands;
use serde_json::Value;
use std::{fs, path::PathBuf};

const NOW: i64 = 1_795_558_800_000;
const URL: &str = "https://chatgpt.com/c/01234567-89ab-cdef-0123-456789abcdef";
const NEXT: &str = "https://chatgpt.com/c/01234567-89ab-cdef-0123-456789abcdee";

struct Fixture {
    core: Core,
    root: PathBuf,
    serial: u64,
}

impl Fixture {
    fn new(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!("crew-closed-{label}-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let core = Core::open(&root, Clock::manual(NOW)).unwrap();
        Self {
            core,
            root,
            serial: 0,
        }
    }

    fn seed(&self, state: &str) {
        put_stream(
            self.core.receipt.database(),
            "fixture",
            &json!({
                "state":state,"url":URL,"tracking_id":"original","mode":"project",
                "prompt":"fixture.md","browser":"local-extension","parent":"lead"
            }),
        )
        .unwrap();
    }

    fn command(&mut self, body: Value) -> Value {
        self.serial += 1;
        let id = format!("fixture-command:{}", self.serial);
        commands::admit(&self.root, &id, &body).unwrap();
        self.core.process_commands(NOW).unwrap();
        let mut response = commands::read(&self.root, &id).unwrap();
        response.as_object_mut().unwrap().remove("request_id");
        response
    }

    fn close(&mut self) {
        let result = self.command(json!({"op":"close","name":"chatgpt:fixture"}));
        assert!(matches!(
            result["outcome"].as_str(),
            Some("closed" | "stopping" | "still_running")
        ));
        assert_eq!(self.row()["state"], "closed");
        let principal: String = self
            .core
            .receipt
            .database()
            .query_row(
                "SELECT state FROM principals WHERE name='chatgpt:fixture' AND kind='stream'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(principal, "closed");
    }

    fn row(&self) -> Value {
        stream(self.core.receipt.database(), "fixture").unwrap()
    }

    fn observe(&mut self, state: &str) -> Value {
        self.command(json!({"op":"stream_observe","name":"fixture","tracking_id":"original","watch":true,
            "observation":{"ok":true,"url":URL,"state":state,"turn_state":if state=="stopped" {"complete"} else {"in_progress"},
                "observed_at":stamp(NOW).unwrap(),"stop_button":state=="working"}}))
    }

    fn reserve_continuation(&mut self) -> Value {
        assert!(self.observe("stopped")["action"].is_null());
        let decision = self.observe("stopped");
        assert_eq!(decision["action"], "continue");
        decision["action_id"].clone()
    }

    fn watch_mail(&self) -> i64 {
        self.core
            .receipt
            .database()
            .query_row(
                "SELECT count(*) FROM mail WHERE json_extract(row,'$.from')='chatgpt-watch'",
                [],
                |r| r.get(0),
            )
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn core_job_receipt_routes_to_inbox_after_stream_completion() {
    use crew_store::mail::Kind;

    let f = Fixture::new("job-receipt-routing");
    f.seed("done");
    let db = f.core.receipt.database();
    put_meta(
        db,
        "automation-config",
        &json!({"enabled":true,"workspace_open":true}),
    )
    .unwrap();
    let route = |id: &str| -> String {
        db.query_row(
            "SELECT json_extract(row,'$.delivery_route') FROM mail WHERE id=?",
            [id],
            |r| r.get(0),
        )
        .unwrap()
    };
    let post = |id, sender, kind| {
        super::post(
            db,
            id,
            "chatgpt:fixture",
            sender,
            "Fixture mail",
            &stamp(NOW).unwrap(),
            kind,
        )
        .unwrap()
    };
    post("job:after-done", "core", Kind::Done);
    assert_eq!(route("job:after-done"), "inbox");
    assert_eq!(f.row()["state"], "done");
    assert!(!crate::stream_mail::waiting(db, "fixture", &f.row()).unwrap());

    post("child-done", "child", Kind::Done);
    assert_eq!(route("child-done"), "chatgpt_prompt");
    post("lead-instruction", "lead", Kind::Question);
    assert_eq!(route("lead-instruction"), "chatgpt_prompt");

    f.seed("working");
    post("job:while-working", "core", Kind::Done);
    assert_eq!(route("job:while-working"), "chatgpt_prompt");
}

#[test]
fn close_running_stream_keeps_late_completion_quiet_and_pauses_its_task() {
    let mut f = Fixture::new("running");
    f.seed("working");
    save_task(
        f.core.receipt.database(),
        &json!({"id":"task:fixture","owner":"chatgpt:fixture","status":"active"}),
    )
    .unwrap();
    f.observe("working");
    f.close();
    let closed_at = f.row()["closed"].clone();
    for status in ["working", "stopped", "stopped"] {
        let observed = f.observe(status);
        assert_eq!(observed["state"], "closed");
        assert!(observed["action"].is_null());
    }
    assert_eq!(f.watch_mail(), 0);
    assert!(f.row()["continuation_request"].is_null());
    let task: String = f
        .core
        .receipt
        .database()
        .query_row("SELECT row FROM tasks WHERE id='task:fixture'", [], |r| {
            r.get(0)
        })
        .unwrap();
    let task: Value = serde_json::from_str(&task).unwrap();
    assert_eq!(task["status"], "paused");
    assert_eq!(task["pause_reason"], "worker_closed");
    let report = f.command(json!({"op":"done","from":"chatgpt:fixture",
        "sender_conversation":"original","summary":"late final answer"}));
    assert_eq!(report["outcome"], "late_report");
    assert!(f.row()["summary"].is_null());
    f.close();
    assert_eq!(f.row()["closed"], closed_at);
    assert_eq!(f.watch_mail(), 0);
}

#[test]
fn close_idle_stream_stays_closed_after_complete_checks_and_rearm() {
    let mut f = Fixture::new("idle");
    for state in ["stopped", "unknown", "done", "retired"] {
        f.seed(state);
        f.close();
        f.command(json!({"op":"stream_control","name":"fixture","action":"rearm"}));
        for _ in 0..2 {
            assert!(f.observe("stopped")["action"].is_null());
        }
        assert_eq!(f.row()["state"], "closed");
        assert_eq!(f.watch_mail(), 0);
    }
}

#[test]
fn open_stream_still_continues_once_after_consecutive_completed_checks() {
    let mut f = Fixture::new("open");
    f.seed("working");
    let action = f.reserve_continuation();
    let dispatch = json!({"op":"stream_continue","name":"fixture","action_id":action});
    assert_eq!(f.command(dispatch.clone())["permit"], true);
    let response = f.command(
        json!({"op":"stream_continue_result","name":"fixture","action_id":action,
        "result":{"ok":true,"sent":true,"url":NEXT}}),
    );
    assert_eq!(response["stage"], "confirmed");
    assert_eq!(f.row()["state"], "working");
    assert_eq!(f.row()["url"], NEXT);
    assert_eq!(f.row()["continuations"], 1);
    assert_eq!(f.command(dispatch)["permit"], false);
    assert_eq!(f.watch_mail(), 1);
}

#[test]
fn close_retires_only_unsent_reservations_and_denies_cached_decisions() {
    let mut f = Fixture::new("unsent");
    for (kind, stage) in [
        ("launch", "reserved"),
        ("continuation", "ready"),
        ("continuation", "needs_stop"),
    ] {
        f.seed("stopped");
        let id = format!("{kind}-{stage}");
        let key = format!("stream-{kind}:{id}");
        let pending = json!({"id":id,"name":"fixture","url":URL,"stage":stage});
        put_meta(f.core.receipt.database(), &key, &pending).unwrap();
        let mut row = f.row();
        if kind == "launch" {
            row["launch_pending"] = json!(id);
            row["state"] = json!("admitted");
        } else {
            row["continuation_request"] = pending;
        }
        put_stream(f.core.receipt.database(), "fixture", &row).unwrap();
        f.close();
        let saved = meta(f.core.receipt.database(), &key, Value::Null).unwrap();
        assert_eq!(saved["stage"], "refused");
        assert_eq!(saved["settled_by"], "closed");
        let dispatch = if kind == "launch" {
            json!({"op":"stream_dispatch","launch":id})
        } else {
            json!({"op":"stream_continue","name":"fixture","action_id":id})
        };
        assert_eq!(f.command(dispatch)["permit"], false);
        assert!(!stream_commands::fenced(f.core.receipt.database(), "fixture", &f.row()).unwrap());
        assert_eq!(f.watch_mail(), 0);
    }
}

#[test]
fn close_preserves_attempts_and_settles_late_results_without_reopening_or_mail() {
    for kind in ["launch", "continuation"] {
        for (stage, result) in [
            (
                "confirmed",
                json!({"ok":true,"sent":true,"url":NEXT,"activity":"working","observed_at":stamp(NOW).unwrap()}),
            ),
            ("refused", json!({"ok":false,"sent":false})),
            ("uncertain", json!({"ok":false,"url":NEXT})),
        ] {
            let mut f = Fixture::new(&format!("late-{kind}-{stage}"));
            f.seed("stopped");
            let (action, dispatch, callback) = if kind == "launch" {
                let action = f.command(json!({"op":"stream_begin","name":"fixture","prompt":"fixture.md",
                    "prompt_sha256":"a".repeat(64),"mode":"project","browser":"local-extension","parent":"lead"}))["launch"].clone();
                (
                    action.clone(),
                    json!({"op":"stream_dispatch","launch":action}),
                    json!({"op":"stream_result","launch":action,"result":result}),
                )
            } else {
                let action = f.reserve_continuation();
                (
                    action.clone(),
                    json!({"op":"stream_continue","name":"fixture","action_id":action}),
                    json!({"op":"stream_continue_result","name":"fixture","action_id":action,"result":result}),
                )
            };
            assert_eq!(f.command(dispatch.clone())["permit"], true);
            let key = format!("stream-{kind}:{}", action.as_str().unwrap());
            let before = meta(f.core.receipt.database(), &key, Value::Null).unwrap();
            f.close();
            let closed = f.row();
            assert_eq!(
                meta(f.core.receipt.database(), &key, Value::Null).unwrap(),
                before
            );
            let reply = f.command(callback.clone());
            assert_eq!(reply["state"], "closed");
            assert_eq!(reply["stage"], stage);
            assert_eq!(
                meta(f.core.receipt.database(), &key, Value::Null).unwrap()["result"],
                result
            );
            for field in [
                "state",
                "closed",
                "url",
                "tracking_id",
                "liveness",
                "pending_url",
            ] {
                assert_eq!(f.row()[field], closed[field], "{kind}/{stage}/{field}");
            }
            let settled = f.row();
            assert_eq!(f.command(callback), reply);
            assert_eq!(f.row(), settled);
            assert_eq!(f.command(dispatch)["permit"], false);
            assert_eq!(
                stream_commands::probe(f.core.receipt.database(), "fixture", NOW + 600_000)
                    .unwrap()
                    .is_null(),
                !(kind == "launch" && stage == "uncertain")
            );
            assert_eq!(
                stream_commands::fenced(f.core.receipt.database(), "fixture", &f.row()).unwrap(),
                stage == "uncertain"
            );
            assert_eq!(f.watch_mail(), 0);
        }
    }
}

#[test]
fn close_without_a_stream_still_finishes_worker_and_task_cleanup() {
    let mut f = Fixture::new("missing");
    put_meta(
        f.core.receipt.database(),
        "snapshot:agents.json",
        &json!({"chatgpt:fixture":{"status":"working"}}),
    )
    .unwrap();
    f.core
        .receipt
        .database()
        .execute(
            "INSERT INTO principals(name,kind,state) VALUES('chatgpt:fixture','helper','active')",
            [],
        )
        .unwrap();
    save_task(
        f.core.receipt.database(),
        &json!({"id":"task:fixture","owner":"chatgpt:fixture","status":"active"}),
    )
    .unwrap();
    assert_eq!(
        f.command(json!({"op":"close","name":"chatgpt:fixture"}))["outcome"],
        "closed"
    );
    let db = f.core.receipt.database();
    assert_eq!(stream(db, "fixture").unwrap_err().reason, "stream_missing");
    assert_eq!(
        meta(db, "snapshot:agents.json", Value::Null).unwrap()["chatgpt:fixture"]["status"],
        "closed"
    );
    let principal: (String, String) = db
        .query_row(
            "SELECT kind,state FROM principals WHERE name='chatgpt:fixture'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(principal, ("helper".to_owned(), "closed".to_owned()));
    let task: String = db
        .query_row(
            "SELECT status FROM tasks WHERE id='task:fixture'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(task, "paused");
}

#[test]
fn closed_launch_reconcile_preserves_existing_locator_and_callback_evidence() {
    for callback_first in [false, true] {
        let mut f = Fixture::new(&format!("closed-reconcile-{callback_first}"));
        f.seed("stopped");
        let mut history = f.row();
        history["history"] = json!([{"url":UNUSED,"tracking_id":"historical","prompt":"older.md"}]);
        put_stream(f.core.receipt.database(), "fixture", &history).unwrap();
        save_task(
            f.core.receipt.database(),
            &json!({"id":"task:fixture","owner":"chatgpt:fixture","status":"active"}),
        )
        .unwrap();
        let launch = f.command(json!({"op":"stream_begin","name":"fixture","prompt":"fixture.md",
            "prompt_sha256":"a".repeat(64),"mode":"project","browser":"local-extension","parent":"lead"}))["launch"].clone();
        let dispatch = json!({"op":"stream_dispatch","launch":launch});
        assert_eq!(f.command(dispatch.clone())["permit"], true);
        let callback = json!({"op":"stream_result","launch":launch,"result":{"ok":false,"why":"uncertain","url":null}});
        let original = if callback_first {
            Some(f.command(callback.clone()))
        } else {
            None
        };
        f.close();
        let closed = f.row();
        let key = format!("stream-launch:{}", launch.as_str().unwrap());
        let before = meta(f.core.receipt.database(), &key, Value::Null).unwrap();
        let at = NOW + 600_000;
        let probe = stream_commands::probe(f.core.receipt.database(), "fixture", at).unwrap();
        assert_eq!(probe["attempt"], launch);
        assert_eq!(probe["prompt_sha256"], "a".repeat(64));
        assert!(probe["url"].is_null());
        let reconcile = json!({"op":"stream_reconcile","name":"fixture","kind":"launch","launch":launch,
            "prompt_sha256":"a".repeat(64),"readback":{"url":NEXT,"state":"working","user_message_id":"saved-user",
                "observed_at":stamp(at).unwrap()}});
        for (field, value) in [
            ("prompt_sha256", json!("b".repeat(64))),
            ("launch", json!("another")),
        ] {
            let mut wrong = reconcile.clone();
            wrong[field] = value;
            assert!(f.core.apply_command("wrong-proof", &wrong, at).is_err());
        }
        let mut previous = reconcile.clone();
        previous["readback"]["url"] = json!(URL);
        assert!(f.core.apply_command("previous-url", &previous, at).is_err());
        assert_eq!(f.row(), closed);
        let result = f
            .core
            .apply_command("closed-readback", &reconcile, at)
            .unwrap();
        assert_eq!(result["state"], "closed");
        let expected = closed.clone();
        assert_eq!(f.row(), expected);
        let confirmed = meta(f.core.receipt.database(), &key, Value::Null).unwrap();
        assert_eq!(confirmed["stage"], "confirmed");
        for field in ["result", "result_hash", "response"] {
            assert_eq!(confirmed[field], before[field]);
        }
        let mut replay = f
            .core
            .apply_command("readback-replay", &reconcile, at)
            .unwrap();
        let mut original_readback = result.clone();
        replay.as_object_mut().unwrap().remove("request_id");
        original_readback
            .as_object_mut()
            .unwrap()
            .remove("request_id");
        assert_eq!(replay, original_readback);
        let mut conflict = reconcile.clone();
        conflict["readback"]["user_message_id"] = json!("different-user");
        assert!(
            f.core
                .apply_command("readback-conflict", &conflict, at)
                .is_err()
        );
        let late = f.command(callback.clone());
        if let Some(original) = original {
            assert_eq!(late, original);
        } else {
            assert_eq!(late["state"], "closed");
            assert_eq!(late["stage"], "confirmed");
        }
        assert_eq!(f.command(callback), late);
        assert_eq!(f.command(dispatch)["permit"], false);
        for state in ["working", "stopped"] {
            let result = f.command(json!({"op":"stream_observe","name":"fixture","watch":true,
                "tracking_id":expected["tracking_id"],"observation":{"ok":true,"url":expected["url"],"state":state,
                "turn_state":if state=="working" {"in_progress"} else {"complete"},"observed_at":stamp(at).unwrap()}}));
            assert_eq!(result["state"], "closed");
            assert!(result["action"].is_null());
        }
        assert_eq!(f.row()["state"], "closed");
        let principal: String = f
            .core
            .receipt
            .database()
            .query_row(
                "SELECT state FROM principals WHERE name='chatgpt:fixture'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(principal, "closed");
        let task: String = f
            .core
            .receipt
            .database()
            .query_row("SELECT row FROM tasks WHERE id='task:fixture'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&task).unwrap()["status"],
            "paused"
        );
        assert_eq!(f.watch_mail(), 0);
        assert!(
            stream_commands::probe(f.core.receipt.database(), "fixture", at)
                .unwrap()
                .is_null()
        );
    }
}

const SAVED: &str = "https://chatgpt.com/g/g-p-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-project/c/01234567-89ab-cdef-0123-456789abcdee";
const SAVED_ALIAS: &str = "https://chatgpt.com/g/g-p-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/c/01234567-89ab-cdef-0123-456789abcdee";
const UNUSED: &str = "https://chatgpt.com/c/01234567-89ab-cdef-0123-456789abcddd";

fn attempted_launch(f: &mut Fixture) -> Value {
    let launch = f.command(json!({"op":"stream_begin","name":"fixture","prompt":"new-fixture.md",
        "prompt_sha256":"a".repeat(64),"mode":"project","browser":"local-extension","parent":"lead"}))["launch"].clone();
    assert_eq!(
        f.command(json!({"op":"stream_dispatch","launch":launch}))["permit"],
        true
    );
    launch
}

fn launch_readback(launch: &Value, url: &str, at: i64) -> Value {
    json!({"op":"stream_reconcile","name":"fixture","kind":"launch","launch":launch,
        "prompt_sha256":"a".repeat(64),"readback":{"url":url,"state":"working","user_message_id":"saved-user",
            "observed_at":stamp(at).unwrap()}})
}

#[test]
fn launch_settlement_preserves_a_completion_from_its_saved_conversation() {
    for confirmed in [true, false] {
        let mut f = Fixture::new(&format!("early-done-{confirmed}"));
        f.seed("stopped");
        let launch = attempted_launch(&mut f);
        f.command(json!({"op":"stream_locator","launch":launch,"url":SAVED}));
        assert_eq!(f.row()["tracking_id"], launch);
        let done = f.command(json!({"op":"done","from":"chatgpt:fixture",
            "sender_conversation":launch,"summary":"Finished before dispatch settled."}));
        assert_eq!(done["outcome"], "done");
        let effect = f.command(json!({"op":"stream_result","launch":launch,
            "result":{"ok":confirmed,"url":SAVED}}));
        assert_eq!(effect["state"], "done");
        if !confirmed {
            let replay = f.command(launch_readback(&launch, SAVED, NOW));
            assert_eq!(replay["state"], "done");
        }
        let row = f.row();
        assert!(row["launch_pending"].is_null());
        assert_eq!(row["state"], "done");
        assert_eq!(row["hold"], false);
        assert_eq!(row["summary"], "Finished before dispatch settled.");
    }
}

#[test]
fn closed_launch_reconcile_fills_only_a_missing_locator() {
    for missing in [false, true] {
        let mut f = Fixture::new(&format!("missing-closed-locator-{missing}"));
        f.seed("stopped");
        let mut row = f.row();
        if missing {
            row.as_object_mut().unwrap().remove("url");
        } else {
            row["url"] = Value::Null;
        }
        row["history"] = json!([{"url":URL,"tracking_id":"historical"}]);
        put_stream(f.core.receipt.database(), "fixture", &row).unwrap();
        let launch = attempted_launch(&mut f);
        f.close();
        let closed = f.row();
        let at = NOW + 600_000;
        let result = f
            .core
            .apply_command(
                "fill-missing-locator",
                &launch_readback(&launch, NEXT, at),
                at,
            )
            .unwrap();
        assert_eq!(result["state"], "closed");
        let mut expected = closed;
        expected["url"] = json!(NEXT);
        assert_eq!(f.row(), expected);
        let pending = meta(
            f.core.receipt.database(),
            &format!("stream-launch:{}", launch.as_str().unwrap()),
            Value::Null,
        )
        .unwrap();
        assert_eq!(pending["stage"], "confirmed");
        assert_eq!(pending["readback"]["url"], NEXT);
        assert_eq!(f.watch_mail(), 0);
    }
}

#[test]
fn launch_reconcile_enforces_reported_locator_and_preserves_normalized_replays() {
    for closed in [false, true] {
        let mut f = Fixture::new(&format!("reported-locator-{closed}"));
        f.seed("stopped");
        let launch = attempted_launch(&mut f);
        if closed {
            f.close();
        }
        let callback = json!({"op":"stream_result","launch":launch,"result":{"ok":false,"why":"uncertain","url":SAVED}});
        let original = f.command(callback.clone());
        let before = f.row();
        let key = format!("stream-launch:{}", launch.as_str().unwrap());
        let before_pending = meta(f.core.receipt.database(), &key, Value::Null).unwrap();
        let at = NOW + 600_000;
        let wrong = launch_readback(&launch, UNUSED, at);
        assert_eq!(
            f.core
                .apply_command("wrong-reported-locator", &wrong, at)
                .unwrap_err()
                .reason,
            "stream_readback_binding"
        );
        assert_eq!(f.row(), before);
        assert_eq!(
            meta(f.core.receipt.database(), &key, Value::Null).unwrap(),
            before_pending
        );
        let proof = launch_readback(&launch, SAVED_ALIAS, at);
        let mut result = f.core.apply_command("saved-locator", &proof, at).unwrap();
        result.as_object_mut().unwrap().remove("request_id");
        if closed {
            assert_eq!(f.row(), before);
            assert_eq!(result["state"], "closed");
        } else {
            assert_eq!(f.row()["url"], SAVED_ALIAS);
            assert_eq!(f.row()["tracking_id"], launch);
        }
        assert_eq!(
            meta(f.core.receipt.database(), &key, Value::Null).unwrap()["readback"]["url"],
            SAVED_ALIAS
        );
        // A later independent tracking row cannot revoke the durable original
        // acknowledgement; project slug aliases are the same saved locator.
        put_stream(
            f.core.receipt.database(),
            "later-owner",
            &json!({"url":SAVED,"state":"closed","tracking_id":"later"}),
        )
        .unwrap();
        let replay = launch_readback(&launch, SAVED, at);
        let mut replay_result = f.core.apply_command("saved-replay", &replay, at).unwrap();
        replay_result.as_object_mut().unwrap().remove("request_id");
        assert_eq!(replay_result, result);
        let mut changed_id = replay;
        changed_id["readback"]["user_message_id"] = json!("different-user");
        assert_eq!(
            f.core
                .apply_command("changed-saved-user", &changed_id, at)
                .unwrap_err()
                .reason,
            "stream_readback_conflict"
        );
        assert_eq!(f.command(callback), original);
    }
}

#[test]
fn launch_reconcile_rejects_historical_and_other_stream_locators_atomically() {
    for closed in [false, true] {
        for historical in [false, true] {
            let mut f = Fixture::new(&format!("owned-locator-{closed}-{historical}"));
            f.seed("stopped");
            if historical {
                let mut row = f.row();
                row["history"] =
                    json!([{"url":SAVED,"tracking_id":"historical","prompt":"older.md"}]);
                put_stream(f.core.receipt.database(), "fixture", &row).unwrap();
            } else {
                put_stream(
                    f.core.receipt.database(),
                    "another",
                    &json!({"url":SAVED,"state":"closed","tracking_id":"another-lifetime"}),
                )
                .unwrap();
            }
            let launch = attempted_launch(&mut f);
            f.command(json!({"op":"stream_result","launch":launch,"result":{"ok":false,"why":"uncertain","url":null}}));
            if closed {
                f.close();
            }
            let before = f.row();
            let key = format!("stream-launch:{}", launch.as_str().unwrap());
            let before_pending = meta(f.core.receipt.database(), &key, Value::Null).unwrap();
            let at = NOW + 600_000;
            let proof = launch_readback(&launch, SAVED_ALIAS, at);
            assert_eq!(
                f.core
                    .apply_command("reject-owned-locator", &proof, at)
                    .unwrap_err()
                    .reason,
                "stream_readback_binding"
            );
            assert_eq!(f.row(), before);
            assert_eq!(
                meta(f.core.receipt.database(), &key, Value::Null).unwrap(),
                before_pending
            );
            assert_eq!(f.watch_mail(), 0);
            // Rejection does not consume the attempt or its later valid proof.
            let result = f
                .core
                .apply_command("fresh-locator", &launch_readback(&launch, UNUSED, at), at)
                .unwrap();
            assert_eq!(result["state"], if closed { "closed" } else { "working" });
            assert_eq!(
                meta(f.core.receipt.database(), &key, Value::Null).unwrap()["stage"],
                "confirmed"
            );
        }
    }
}
