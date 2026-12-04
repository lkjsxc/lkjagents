use crate::claude_policy::{
    MAX_AGE_SECONDS, MYTHOS, OPUS, bucket_view, evaluate, evaluate_observation,
};
use serde_json::{Value, json};

const MS: i64 = 1_700_000_000_000;

fn sample(weekly: f64, fable: f64) -> Value {
    let now = MS as f64 / 1000.;
    json!({"source":"Claude Code /usage","observed_at":now,"buckets":{
        "session":{"used":10,"resets_at":now+3600.,"period_seconds":18000},
        "weekly":{"used":weekly,"resets_at":now+453600.,"period_seconds":604800},
        "fable":{"used":fable,"resets_at":now+151200.,"period_seconds":604800}
    }})
}

#[test]
fn owner_three_point_boundary_and_fable_headroom() {
    for (weekly, fable, expected) in [
        (20., 22.999, MYTHOS),
        (20., 23., OPUS),
        (20., 23.001, OPUS),
        (98., 99.999, MYTHOS),
        (98., 100., OPUS),
    ] {
        let decision = evaluate(&sample(weekly, fable), &json!({}), MS);
        assert_eq!(decision["model"], expected);
        assert_eq!(decision["admitted"], true);
    }
}

#[test]
fn missing_stale_future_expired_and_malformed_required_usage_refuse() {
    let good = sample(20., 22.);
    let mut missing = good.clone();
    missing["buckets"].as_object_mut().unwrap().remove("fable");
    let mut future = good.clone();
    future["observed_at"] = json!(MS as f64 / 1000. + 1.);
    let mut expired = good.clone();
    expired["buckets"]["session"]["resets_at"] = good["observed_at"].clone();
    let mut malformed = good.clone();
    malformed["buckets"]["weekly"]["used"] = json!(-1);
    let mut wrong_source = good.clone();
    wrong_source["source"] = json!("unknown");
    for observation in [
        missing,
        future,
        expired,
        malformed,
        wrong_source,
        Value::Null,
    ] {
        let decision = evaluate(&observation, &json!({}), MS);
        assert_eq!(decision["admitted"], false);
        assert!(decision["model"].is_null());
    }
    assert!(evaluate(&good, &json!({}), MS + (MAX_AGE_SECONDS * 1000.) as i64)["model"].is_null());
    assert_eq!(
        bucket_view(&json!({}), MS)["fable"]["status"],
        "not reported"
    );
}

#[test]
fn session_weekly_and_selected_optional_caps_hold_without_model_fallback() {
    for (weekly, fable, bucket, selected) in [
        (20., 22., "session", MYTHOS),
        (100., 22., "weekly", MYTHOS),
        (20., 22., "mythos", MYTHOS),
        (20., 23., "opus", OPUS),
    ] {
        let mut observation = sample(weekly, fable);
        if matches!(bucket, "mythos" | "opus") {
            observation["buckets"][bucket] = json!({
                "used":100,"resets_at":MS as f64 / 1000.+100.,"period_seconds":604800
            });
        } else {
            observation["buckets"][bucket]["used"] = json!(100);
        }
        let decision = evaluate(&observation, &json!({}), MS);
        assert_eq!(decision["selected_model"], selected);
        assert_eq!(decision["admitted"], false);
        assert!(decision["model"].is_null());
    }
    let mut observation = sample(20., 23.);
    observation["buckets"]["mythos"] = json!({
        "used":100,"resets_at":MS as f64 / 1000.+100.,"period_seconds":604800
    });
    assert_eq!(evaluate(&observation, &json!({}), MS)["model"], OPUS);
    observation["buckets"]["opus"] = json!({
        "used":100,"resets_at":MS as f64 / 1000.+1.,"period_seconds":604800
    });
    assert_eq!(evaluate(&observation, &json!({}), MS + 2000)["model"], OPUS);
}

#[test]
fn provider_notices_gate_only_the_selected_model_and_account_buckets() {
    let now = MS as f64 / 1000.;
    for key in ["session", "5-hour", "weekly", "fable", "mythos"] {
        let limits = json!({key:{"until":now+60.}});
        assert!(
            evaluate(&sample(20., 22.), &limits, MS)["model"].is_null(),
            "{key}"
        );
    }
    for key in ["session", "5-hour", "weekly", "opus"] {
        let limits = json!({key:{"until":now+60.}});
        assert!(
            evaluate(&sample(20., 23.), &limits, MS)["model"].is_null(),
            "{key}"
        );
    }
    assert_eq!(
        evaluate(&sample(20., 23.), &json!({"fable":{"until":now+60.}}), MS)["model"],
        OPUS
    );
    assert_eq!(
        evaluate(&sample(20., 22.), &json!({"mythos":{"until":now}}), MS)["model"],
        MYTHOS
    );
}

#[test]
fn earlier_reset_target_and_two_to_one_forecast_are_independent() {
    let decision = evaluate(&sample(20., 22.), &json!({}), MS);
    assert_eq!(decision["target"], 75.);
    assert_eq!(decision["weekly_at_fable_end"], 59.);
    let buckets = bucket_view(&sample(20., 22.), MS);
    assert_eq!(buckets["weekly"]["even_pace"], 25.);
    assert_eq!(buckets["fable"]["even_pace"], 75.);
    assert_eq!(buckets["opus"]["status"], "not reported");
    let mut observation = sample(20., 22.);
    observation["buckets"]["session"]["period_seconds"] = json!(0);
    assert_eq!(
        bucket_view(&observation, MS)["session"]["status"],
        "not reported"
    );
}

#[test]
fn failed_refresh_uses_current_choice_or_opus_and_keeps_known_limits() {
    let failed = json!({"ok":false});
    let current = sample(20., 22.);
    let empty = json!({});
    for (observation, now, model) in [
        (&current, MS, MYTHOS),
        (&current, MS + (MAX_AGE_SECONDS * 1000.) as i64, OPUS),
        (&Value::Null, MS, OPUS),
    ] {
        let policy = evaluate_observation(observation, &empty, &failed, now);
        assert_eq!(policy["model"], model);
        assert_eq!(policy["refresh_failed"], true);
    }

    let notice = json!({"opus":{"until":MS as f64 / 1000. + 60.}});
    assert_eq!(
        evaluate_observation(&Value::Null, &notice, &failed, MS)["admitted"],
        false
    );
    assert_eq!(
        evaluate_observation(&sample(100., 22.), &empty, &failed, MS)["admitted"],
        false
    );
    assert_eq!(
        evaluate_observation(&Value::Null, &empty, &json!({"ok":true}), MS)["admitted"],
        false
    );
}
