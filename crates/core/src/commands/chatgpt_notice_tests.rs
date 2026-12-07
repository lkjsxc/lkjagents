use super::{Core, json, put_stream, stamp, stream};
use crate::Clock;
use crew_store::commands;
use serde_json::Value;
use std::{fs, path::Path};

const NOW: i64 = 1_796_536_800_000;
const URL: &str = "https://chatgpt.com/c/01234567-89ab-cdef-0123-456789abcdef";

fn seed(core: &Core, name: &str, mode: &str) {
    put_stream(
        core.receipt.database(),
        name,
        &json!({
            "state":"working", "url":URL, "tracking_id":name, "mode":mode,
            "prompt":"fixture.md", "browser":"local-extension", "parent":"lead", "hold":true,
            "started":stamp(NOW).unwrap()
        }),
    )
    .unwrap();
}

fn notice(kind: &str, scope: Option<&str>, reset: Option<&str>, relative: bool) -> Value {
    // Plausible synthetic provider strings, not captured live copy.
    let text = format!(
        "{}{}",
        match kind {
            "pro_usage_limit" => "GPT-6 Pro usage limit reached.",
            "other_provider_limit" => "Extra High usage limit reached.",
            "verification_plan" => "Verify your account.",
            _ => "Something went wrong.",
        },
        reset.map(|r| format!(" {r}")).unwrap_or_default()
    );
    json!({"kind":kind,"scope":scope,"reset":reset,"relative_reset":relative,
        "text":text,"observed_at":stamp(NOW-1000).unwrap()})
}

fn observe(core: &mut Core, root: &Path, id: &str, name: &str, notices: Value) -> Value {
    let body = json!({"op":"stream_observe","name":name,"tracking_id":name,"watch":true,
        "observation":{"ok":false,"url":URL,"observed_at":stamp(NOW).unwrap(),"provider_notices":notices}});
    commands::admit(root, id, &body).unwrap();
    core.process_commands(NOW).unwrap();
    commands::read(root, id).unwrap()
}

fn mail(core: &Core) -> Vec<(String, String, String, String)> {
    let mut q = core.receipt.database().prepare(
        "SELECT recipient,json_extract(row,'$.kind'),delivery,json_extract(row,'$.text')
         FROM mail WHERE json_extract(row,'$.text') LIKE 'ChatGPT provider notice (%' ORDER BY rowid"
    ).unwrap();
    q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
}

#[test]
fn chatgpt_notices_route_deduplicate_and_survive_core_restart() {
    let root = std::env::temp_dir().join(format!("crew-notice-restart-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let mut core = Core::open(&root, Clock::manual(NOW)).unwrap();
    seed(&core, "fixture", "project");
    let mut pro = notice(
        "pro_usage_limit",
        Some("GPT-6 Pro"),
        Some("12月7日 9:00 にリセットされます。"),
        false,
    );
    pro["reset_window"] = json!("12月|7日|9:00");
    let other = notice("other_provider_limit", Some("Extra High"), None, false);
    let all = json!([
        pro,
        other,
        notice("verification_plan", None, None, false),
        notice("unknown", None, None, false)
    ]);
    assert_eq!(
        observe(&mut core, &root, "observe-1", "fixture", all.clone())["outcome"],
        "stream_observed"
    );
    let first = mail(&core);
    assert_eq!(first.len(), 4);
    assert_eq!(
        (&*first[0].0, &*first[0].1, &*first[0].2),
        ("concierge", "question", "admitted")
    );
    let message = &first[0].3;
    assert!(message.contains("chatgpt:fixture"));
    assert!(message.contains("project (Pro requested)"));
    assert!(message.contains("GPT-6 Pro"));
    assert!(message.contains("2026-12-06 14:59:59 JST"), "{message}");
    assert!(message.contains("12月7日 9:00 にリセットされます。"));
    assert!(
        first[1..]
            .iter()
            .all(|m| (&*m.0, &*m.1, &*m.2) == ("lead", "fyi", "passive"))
    );
    assert_eq!(
        stream(core.receipt.database(), "fixture").unwrap()["state"],
        "working"
    );
    observe(&mut core, &root, "observe-2", "fixture", all.clone());
    assert_eq!(mail(&core), first);
    let mut paraphrase = notice(
        "pro_usage_limit",
        Some("GPT-6 Pro"),
        Some("12月7日 9:00 以降に再度利用できます。"),
        false,
    );
    paraphrase["reset_window"] = pro["reset_window"].clone();
    observe(
        &mut core,
        &root,
        "observe-same-window",
        "fixture",
        json!([paraphrase]),
    );
    assert_eq!(mail(&core), first);
    drop(core);
    let mut core = Core::open(&root, Clock::manual(NOW)).unwrap();
    observe(&mut core, &root, "observe-3", "fixture", all);
    assert_eq!(mail(&core), first);
    // A different displayed reset window is a new owner notification.
    let next = notice(
        "pro_usage_limit",
        Some("GPT-6 Pro"),
        Some("12月8日 9:00 にリセットされます。"),
        false,
    );
    observe(&mut core, &root, "observe-4", "fixture", json!([next]));
    assert_eq!(mail(&core).len(), 5);
    seed(&core, "second", "project");
    observe(&mut core, &root, "observe-5", "second", json!([pro]));
    assert_eq!(mail(&core).len(), 6);
    // A countdown has no stable displayed window; changing minutes must not spam.
    seed(&core, "relative", "project");
    for (id, reset) in [
        ("observe-6", "Try again in 45 minutes."),
        ("observe-7", "Try again in 44 minutes."),
    ] {
        observe(
            &mut core,
            &root,
            id,
            "relative",
            json!([notice(
                "pro_usage_limit",
                Some("GPT-6 Pro"),
                Some(reset),
                true
            )]),
        );
    }
    assert_eq!(mail(&core).len(), 7);
    // The production xhigh command path has its own typed observation.
    seed(&core, "extra", "xhigh");
    let response = observe(&mut core, &root, "observe-8", "extra", json!([other]));
    assert_eq!(response["outcome"], "xhigh_observed", "{response}");
    let messages = mail(&core);
    assert_eq!(messages.len(), 8);
    assert_eq!((&*messages[7].0, &*messages[7].1), ("lead", "fyi"));
    assert!(messages[7].3.contains("xhigh (Extra High requested)"));
    drop(core);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn chatgpt_launch_refusal_notifies_even_without_conversation_and_local_errors_do_not() {
    let root = std::env::temp_dir().join(format!("crew-notice-launch-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let mut core = Core::open(&root, Clock::manual(NOW)).unwrap();
    let begin = |name| {
        json!({"op":"stream_begin","name":name,"mode":"project",
        "browser":"local","prompt":"fixture.md","prompt_sha256":"a".repeat(64),"parent":"lead"})
    };
    assert_eq!(
        core.apply_command("launch", &begin("fixture"), NOW)
            .unwrap()["outcome"],
        "stream_reserved"
    );
    assert_eq!(
        core.apply_command(
            "grant",
            &json!({"op":"stream_dispatch","launch":"launch"}),
            NOW
        )
        .unwrap()["permit"],
        true
    );
    let result = json!({"op":"stream_result","launch":"launch","result":{"ok":false,"sent":false,
        "why":"a notice near the composer","provider_notices":[notice("pro_usage_limit",Some("GPT-6 Pro"),None,false)]}});
    assert_eq!(
        core.apply_command("settle", &result, NOW).unwrap()["stage"],
        "refused"
    );
    assert_eq!(
        core.apply_command("settle-replay", &result, NOW).unwrap()["stage"],
        "refused"
    );
    let first = mail(&core);
    assert_eq!(first.len(), 1);
    assert!(first[0].3.contains("Reset text: not shown"));
    // Neither a connector failure nor a local admission refusal has notice metadata.
    assert_eq!(
        core.apply_command("launch2", &begin("connector"), NOW)
            .unwrap()["outcome"],
        "stream_reserved"
    );
    assert_eq!(
        core.apply_command(
            "grant2",
            &json!({"op":"stream_dispatch","launch":"launch2"}),
            NOW
        )
        .unwrap()["permit"],
        true
    );
    assert_eq!(
        core.apply_command(
            "settle2",
            &json!({"op":"stream_result","launch":"launch2",
        "result":{"ok":false,"sent":false,"why":"Coder upstream returned HTTP 429"}}),
            NOW
        )
        .unwrap()["stage"],
        "refused"
    );
    for (i, name) in ["occupied-one", "occupied-two"].into_iter().enumerate() {
        seed(&core, name, "project");
        let url = format!("https://chatgpt.com/c/0123456789abcdef012{i}");
        let mut row = stream(core.receipt.database(), name).unwrap();
        row["url"] = json!(url);
        put_stream(core.receipt.database(), name, &row).unwrap();
        let check = json!({"op":"stream_observe","name":name,"tracking_id":name,"watch":false,
            "observation":{"url":url,"ok":true,"state":"working","turn_state":"in_progress",
                "stop_button":true,"observed_at":stamp(NOW).unwrap()}});
        core.apply_command(name, &check, NOW).unwrap();
    }
    let refusal = core
        .apply_command("local-cap", &begin("not-admitted"), NOW)
        .unwrap();
    assert_eq!(refusal["reason"], "chatgpt_capacity");
    assert_eq!(mail(&core), first);
    drop(core);
    fs::remove_dir_all(root).unwrap();
}
