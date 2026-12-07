use super::*;
use crate::Core;
use crate::checkouts::{apply, capture, history, resolve};
use crew_store::{Store, clock::Clock, commands};
use std::{
    os::unix::fs::{DirBuilderExt, symlink},
    sync::atomic::{AtomicU64, Ordering},
};
use std::{path::PathBuf, process::Command};

const NOW: i64 = 1_795_558_800_000;
struct Fixture {
    root: PathBuf,
    state: PathBuf,
    main: PathBuf,
    linked: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "crew-checkout-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let state = root.join("state");
        fs::DirBuilder::new().mode(0o700).create(&state).unwrap();
        let main = root.join("canonical");
        let linked = root.join("linked worktree");
        for args in [
            vec!["init", "-q", main.to_str().unwrap()],
            vec![
                "-C",
                main.to_str().unwrap(),
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--allow-empty",
                "-qm",
                "fixture",
            ],
            vec![
                "-C",
                main.to_str().unwrap(),
                "worktree",
                "add",
                "-q",
                "--detach",
                linked.to_str().unwrap(),
            ],
        ] {
            let output = Command::new("git").args(args).output().unwrap();
            assert!(output.status.success(), "{output:?}");
        }
        fs::create_dir(linked.join("nested")).unwrap();
        Self {
            root,
            state,
            main,
            linked,
        }
    }
    fn core(&self) -> Core {
        Core::open_with_bootstrap(&self.state, Clock::manual(NOW), None, false, true).unwrap()
    }
    fn submit(&self, core: &mut Core, id: &str, body: Value) -> Value {
        commands::admit(&self.state, id, &body).unwrap();
        core.process_commands(NOW).unwrap();
        commands::read(&self.state, id).unwrap()
    }
    fn row(&self, owner: &str) -> Value {
        let reader = Store::read(&self.state).unwrap();
        if let Some(owner) = owner.strip_prefix("chatgpt:") {
            stream(&reader.connection, owner).unwrap()
        } else {
            meta(&reader.connection, "snapshot:agents.json", json!({})).unwrap()[owner].clone()
        }
    }
    fn capture(&self, owner: &str, path: &Path, source: &str) -> Value {
        let reader = Store::read(&self.state).unwrap();
        capture(&reader.connection, owner, path, source).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.root).unwrap();
    }
}

#[test]
fn native_checkout_survives_close_and_archive_without_changing_launch_cwd() {
    let f = Fixture::new();
    let mut core = f.core();
    let spawn = json!({"op":"spawn","name":"worker","kind":"codex","model":"gpt-6.2-sol",
            "cwd":f.main,"brief":"fixture.md"});
    assert_eq!(
        f.submit(&mut core, "spawn-a", spawn.clone())["outcome"],
        "spawn_admitted"
    );
    let alias = f.root.join("alias");
    symlink(f.linked.join("nested"), &alias).unwrap();
    let observation = f.capture("worker", &alias, "explicit");
    assert_eq!(observation["path"], json!(f.linked));
    assert_eq!(
        f.submit(
            &mut core,
            "checkout-a",
            json!({"op":"checkout","from":"worker","checkout":observation})
        )["outcome"],
        "checkout_recorded"
    );
    let row = f.row("worker");
    assert_eq!(row["cwd"], json!(f.main));
    assert_eq!(row["checkout"], json!(f.linked));
    assert_eq!(row["checkout_lifetime"]["id"], "spawn-a");
    let auto = f.capture("worker", &f.main, "done");
    assert_eq!(
        f.submit(
            &mut core,
            "done-a",
            json!({"op":"done","from":"worker","summary":"complete","checkout":auto})
        )["outcome"],
        "done"
    );
    assert_eq!(f.row("worker")["checkout"], json!(f.linked));

    let close = json!({"op":"close","name":"worker"});
    commands::admit(&f.state, "close-a", &close).unwrap();
    assert_eq!(
        core.close_requested("close-a", &close, |_| Ok(())).unwrap()["outcome"],
        "closed"
    );
    let reader = Store::read(&f.state).unwrap();
    let closed = meta(&reader.connection, "snapshot:agents.json", json!({})).unwrap();
    assert_eq!(closed["worker"]["checkout"], json!(f.linked));
    assert_eq!(
        apply(&reader.connection, "worker", &observation, "now")
            .unwrap_err()
            .reason,
        "checkout_closed"
    );
    assert_eq!(
        f.submit(&mut core, "spawn-b", spawn)["outcome"],
        "spawn_admitted"
    );
    assert!(f.row("worker")["checkout"].is_null());
    let archive = history(&reader.connection).unwrap();
    assert_eq!(archive.as_array().unwrap().len(), 1);
    assert_eq!(archive[0]["spawn_request"], "spawn-a");
    assert_eq!(archive[0]["checkout"], json!(f.linked));
    let stale = f.submit(
        &mut core,
        "stale",
        json!({"op":"checkout","from":"worker","checkout":observation}),
    );
    assert_eq!(stale["reason"], "checkout_lifetime");
    assert!(f.row("worker")["checkout"].is_null());
}

#[test]
fn stream_job_done_and_retracking_keep_checkout_with_its_lifetime() {
    let f = Fixture::new();
    let mut core = f.core();
    let track = json!({"op":"stream_track","name":"fixture",
            "row":{"url":"https://chatgpt.com/c/aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa","state":"working","mode":"pro"}});
    assert_eq!(
        f.submit(&mut core, "track-a", track.clone())["outcome"],
        "stream_tracked"
    );
    let observed = f.capture("chatgpt:fixture", &f.linked.join("nested"), "job_run");
    let job = f.submit(
        &mut core,
        "job-a",
        json!({"op":"job_run","owner":"chatgpt:fixture",
            "name":"build","worktree":f.linked,"argv":["/usr/bin/true"],"checkout":observed,
            "conversation":"track-a"}),
    );
    assert_eq!(job["outcome"], "job");
    assert_eq!(f.row("chatgpt:fixture")["checkout"], json!(f.linked));
    let explicit = f.capture("chatgpt:fixture", &f.linked, "explicit");
    assert_eq!(
        f.submit(
            &mut core,
            "checkout-a",
            json!({"op":"checkout","from":"chatgpt:fixture","checkout":explicit})
        )["outcome"],
        "checkout_recorded"
    );
    let mut continued = f.row("chatgpt:fixture");
    crate::project_watch::adopt_continuation(
        &mut continued,
        &json!({"id":"continued","count":0}),
        "https://chatgpt.com/c/bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb",
        "2026-11-28T00:00:00Z",
    )
    .unwrap();
    assert_eq!(
        continued["history"][0]["checkout_lifetime"]["id"],
        "track-a"
    );
    assert_eq!(continued["checkout_lifetime"]["id"], "continued");
    assert_eq!(continued["checkout_inherited_from"], "track-a");
    put_stream(core.receipt.database(), "fixture", &continued).unwrap();
    let done = f.capture("chatgpt:fixture", &f.main, "done");
    assert_eq!(
        f.submit(
            &mut core,
            "done-a",
            json!({"op":"done","from":"chatgpt:fixture",
            "sender_conversation":"continued","summary":"complete","checkout":done})
        )["outcome"],
        "done"
    );
    assert_eq!(
        f.submit(&mut core, "track-b", track)["outcome"],
        "stream_tracked"
    );
    let row = f.row("chatgpt:fixture");
    assert_eq!(row["tracking_id"], "track-b");
    assert!(row["checkout"].is_null());
    assert_eq!(row["history"][0]["tracking_id"], "track-a");
    assert_eq!(row["history"][0]["checkout"], json!(f.linked));
    let stale = f.submit(
        &mut core,
        "stale",
        json!({"op":"checkout","from":"chatgpt:fixture","checkout":explicit}),
    );
    assert_eq!(stale["reason"], "checkout_lifetime");
    let reader = Store::read(&f.state).unwrap();
    assert_eq!(
        capture(&reader.connection, "chatgpt:missing", &f.linked, "explicit")
            .unwrap_err()
            .reason,
        "stream_missing"
    );
    assert_eq!(resolve(&f.root).unwrap_err().reason, "checkout_git");
    assert_eq!(
        resolve(&f.root.join("missing")).unwrap_err().reason,
        "checkout_path"
    );
}

#[test]
fn late_done_leaves_the_replacement_checkout_and_state_intact() {
    use crate::checkouts::apply_automatic;

    let f = Fixture::new();
    let mut core = f.core();
    let track = json!({"op":"stream_track","name":"fixture",
        "row":{"url":"https://chatgpt.com/c/aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
        "state":"working","mode":"project"}});
    assert_eq!(
        f.submit(&mut core, "track-a", track)["outcome"],
        "stream_tracked"
    );
    let old_explicit = f.capture("chatgpt:fixture", &f.linked, "explicit");
    apply(
        core.receipt.database(),
        "chatgpt:fixture",
        &old_explicit,
        "before",
    )
    .unwrap();
    let old_automatic = f.capture("chatgpt:fixture", &f.linked, "done");
    commands::admit(
        &f.state,
        "raced-done",
        &json!({"op":"done","from":"chatgpt:fixture",
        "sender_conversation":"track-a","summary":"completed across continuation","checkout":old_automatic}),
    )
    .unwrap();

    // Core can settle a continuation after CLI admission but before processing done.
    let mut continued = f.row("chatgpt:fixture");
    crate::project_watch::adopt_continuation(
        &mut continued,
        &json!({"id":"continued","count":0}),
        "https://chatgpt.com/c/bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb",
        "2026-11-28T00:00:00Z",
    )
    .unwrap();
    put_stream(core.receipt.database(), "fixture", &continued).unwrap();
    let current_explicit = f.capture("chatgpt:fixture", &f.main, "explicit");
    apply(
        core.receipt.database(),
        "chatgpt:fixture",
        &current_explicit,
        "current",
    )
    .unwrap();
    core.process_commands(NOW).unwrap();
    assert_eq!(
        commands::read(&f.state, "raced-done").unwrap()["outcome"],
        "late_report"
    );
    let current = f.row("chatgpt:fixture");
    assert_eq!(current["state"], "working");
    assert_eq!(current["tracking_id"], "continued");
    assert_eq!(current["checkout"], json!(f.main));
    assert_eq!(current["checkout_lifetime"]["id"], "continued");
    assert_eq!(current["checkout_source"], "explicit");
    assert_eq!(current["history"][0]["checkout"], json!(f.linked));
    assert_eq!(
        f.submit(
            &mut core,
            "stale-explicit",
            json!({"op":"checkout",
            "from":"chatgpt:fixture","checkout":old_explicit})
        )["reason"],
        "checkout_lifetime"
    );

    // The optional path swallows no malformed input or owner/storage refusal.
    let valid = f.capture("chatgpt:fixture", &f.linked, "done");
    let mut invalid_path = valid.clone();
    invalid_path["path"] = json!("relative/path");
    let mut invalid_lifetime = valid.clone();
    invalid_lifetime["lifetime"]["field"] = json!("spawn_request");
    let mut invalid_source = valid.clone();
    invalid_source["source"] = json!("explicit");
    for (observation, reason) in [
        (invalid_path, "checkout_path"),
        (invalid_lifetime, "checkout_lifetime"),
        (invalid_source, "checkout_source"),
    ] {
        assert_eq!(
            apply_automatic(
                core.receipt.database(),
                "chatgpt:fixture",
                &observation,
                "invalid"
            )
            .unwrap_err()
            .reason,
            reason
        );
    }
    assert_eq!(
        apply_automatic(
            core.receipt.database(),
            "chatgpt:missing",
            &valid,
            "invalid"
        )
        .unwrap_err()
        .reason,
        "stream_missing"
    );
    assert_eq!(f.row("chatgpt:fixture"), current);
}

#[test]
fn checkout_priority_only_applies_to_evidence_for_the_current_lifetime() {
    use crate::checkouts::apply_automatic;

    let f = Fixture::new();
    let core = f.core();
    for source in ["done", "job_run"] {
        for recorded_lifetime in [
            json!({"field":"spawn_request","id":"current"}),
            json!({"field":"spawn_request","id":"previous"}),
            Value::Null,
        ] {
            let row = json!({"name":"worker","kind":"codex","status":"running",
                "cwd":f.main,"spawn_request":"current","checkout":f.linked,
                "checkout_source":"explicit","checkout_lifetime":recorded_lifetime});
            put_meta(
                core.receipt.database(),
                "snapshot:agents.json",
                &json!({"worker":row}),
            )
            .unwrap();
            let observation = f.capture("worker", &f.main, source);
            apply_automatic(core.receipt.database(), "worker", &observation, "now").unwrap();
            let actual = f.row("worker");
            assert_eq!(actual["cwd"], json!(f.main));
            if recorded_lifetime["id"] == "current" {
                assert_eq!(actual["checkout"], json!(f.linked));
                assert_eq!(actual["checkout_source"], "explicit");
            } else {
                assert_eq!(actual["checkout"], json!(f.main));
                assert_eq!(actual["checkout_source"], source);
                assert_eq!(actual["checkout_lifetime"]["id"], "current");
            }
        }
    }
}

#[test]
fn retracking_the_same_conversation_archives_and_clears_checkout() {
    let f = Fixture::new();
    let mut core = f.core();
    let track = json!({"op":"stream_track","name":"fixture",
        "row":{"url":"https://chatgpt.com/c/aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
        "state":"working","mode":"project"}});
    assert_eq!(
        f.submit(&mut core, "track-a", track.clone())["outcome"],
        "stream_tracked"
    );
    let observed = f.capture("chatgpt:fixture", &f.linked, "explicit");
    apply(
        core.receipt.database(),
        "chatgpt:fixture",
        &observed,
        "before",
    )
    .unwrap();
    assert_eq!(
        f.submit(
            &mut core,
            "done-a",
            json!({"op":"done","from":"chatgpt:fixture",
        "sender_conversation":"track-a","summary":"complete"})
        )["outcome"],
        "done"
    );
    assert_eq!(
        f.submit(&mut core, "track-b", track)["outcome"],
        "stream_tracked"
    );
    let row = f.row("chatgpt:fixture");
    assert_eq!(row["tracking_id"], "track-b");
    for field in [
        "checkout",
        "checkout_lifetime",
        "checkout_source",
        "checkout_recorded_at",
        "checkout_inherited_from",
    ] {
        assert!(row.get(field).is_none(), "{field}");
    }
    assert_eq!(row["history"][0]["checkout"], json!(f.linked));
    assert_eq!(row["history"][0]["checkout_lifetime"]["id"], "track-a");
}
