//! Owner #4473: pace the independent subscription buckets before Claude work.
//! The provider seam observes usage; this module alone chooses the crew model.
use serde_json::{Value, json};

pub const MYTHOS: &str = "claude-mythos-5-2";
pub const OPUS: &str = "claude-opus-5-5";
pub const SONNET: &str = "claude-sonnet-5-5";
pub const MAX_AGE_SECONDS: f64 = 75. * 60.;
const LEAD: f64 = 3.;
const BUCKETS: [&str; 5] = ["session", "weekly", "fable", "opus", "mythos"];

fn period(key: &str) -> f64 {
    if key == "session" {
        5. * 3600.
    } else {
        7. * 86400.
    }
}
fn number(row: &Value, key: &str) -> Option<f64> {
    row[key].as_f64().filter(|v| v.is_finite())
}
/// Intake permits an absent Fable row so the board can show it as unknown.
/// Such a sample can never admit work. Future, malformed and stale samples fail.
pub fn valid_sample(sample: &Value, ms: i64) -> bool {
    let now = ms as f64 / 1000.;
    let Some(observed) = number(sample, "observed_at") else {
        return false;
    };
    let Some(rows) = sample["buckets"].as_object() else {
        return false;
    };
    sample["source"] == "Claude Code /usage"
        && observed >= 0.
        && (0.0..MAX_AGE_SECONDS).contains(&(now - observed))
        && ["session", "weekly"].iter().all(|k| rows.contains_key(*k))
        && rows.iter().all(|(key, row)| {
            BUCKETS.contains(&key.as_str())
                && number(row, "used").is_some_and(|v| (0.0..=100.0).contains(&v))
                && number(row, "period_seconds") == Some(period(key))
                && number(row, "resets_at")
                    .is_some_and(|v| v > observed && v <= observed + period(key) + 60.)
        })
}
fn unavailable(reason: &str) -> Value {
    json!({"model":null,"selected_model":null,"admitted":false,"reason":reason,"block":reason,
        "intensity":"hold Claude; route work to ChatGPT and Neon"})
}

fn reported_exhaustion(rows: &Value, model: &str, now: f64) -> bool {
    let buckets: &[&str] = match model {
        MYTHOS => &["session", "weekly", "mythos", "fable"],
        OPUS => &["session", "weekly", "opus"],
        _ => &["session", "weekly"],
    };
    buckets.iter().any(|key| {
        number(&rows[key], "resets_at").is_some_and(|v| v > now)
            && number(&rows[key], "used").is_some_and(|v| v >= 100.)
    })
}

fn provider_limit(limits: &Value, model: &str, now: f64) -> Option<String> {
    let buckets: &[&str] = match model {
        MYTHOS => &["session", "5-hour", "weekly", "fable", "mythos"],
        OPUS => &["session", "5-hour", "weekly", "opus"],
        SONNET => &["session", "5-hour", "weekly"],
        _ => return Some("unsupported Claude model".into()),
    };
    buckets
        .iter()
        .find(|key| number(&limits[key], "until").is_some_and(|v| v > now))
        .map(|key| {
            let reset = limits[key]["resets"].as_str().unwrap_or("recorded reset");
            format!("provider {key} limit until {reset}")
        })
}

/// Missing telemetry does not prove exhaustion. Current observations and
/// provider limit notices still apply to the model that will receive work.
pub(super) fn outage_block(sample: &Value, limits: &Value, model: &str, ms: i64) -> Option<String> {
    let now = ms as f64 / 1000.;
    if valid_sample(sample, ms) && reported_exhaustion(&sample["buckets"], model, now) {
        return Some("selected allowance exhausted".into());
    }
    provider_limit(limits, model, now)
}

/// An existing worker spends the allowance for the model pinned into its native generation.
pub(super) fn native_block(
    sample: &Value,
    limits: &Value,
    model: &str,
    refresh_failed: bool,
    ms: i64,
) -> Option<String> {
    let required: &[&str] = if model == MYTHOS {
        &["session", "weekly", "fable"]
    } else {
        &["session", "weekly"]
    };
    if !refresh_failed
        && (!valid_sample(sample, ms)
            || required.iter().any(|key| {
                number(&sample["buckets"][key], "resets_at")
                    .is_none_or(|reset| reset <= ms as f64 / 1000.)
            }))
    {
        return Some("applicable Claude usage must be current".into());
    }
    outage_block(sample, limits, model, ms)
}
/// Mirrors the pinned incumbent's three-point lead, earlier-reset target and
/// independent optional per-model caps. A missing row never means zero usage.
pub fn evaluate(sample: &Value, limits: &Value, ms: i64) -> Value {
    let now = ms as f64 / 1000.;
    if !valid_sample(sample, ms) {
        return unavailable("session, weekly and Fable usage must be current");
    }
    let rows = &sample["buckets"];
    if ["session", "weekly", "fable"]
        .iter()
        .any(|key| number(&rows[key], "resets_at").is_none_or(|v| v <= now))
    {
        return unavailable("session, weekly and Fable usage must be current");
    }
    let weekly = rows["weekly"]["used"].as_f64().unwrap();
    let fable = rows["fable"]["used"].as_f64().unwrap();
    let first = if rows["fable"]["resets_at"].as_f64().unwrap()
        <= rows["weekly"]["resets_at"].as_f64().unwrap()
    {
        &rows["fable"]
    } else {
        &rows["weekly"]
    };
    let target = 100.
        * (1.
            - (first["resets_at"].as_f64().unwrap() - now)
                / first["period_seconds"].as_f64().unwrap())
        .max(0.);
    let selected = if fable < 100. && fable < weekly + LEAD {
        MYTHOS
    } else {
        OPUS
    };
    let forecast = weekly + (100. - fable) / 2.;
    let line = format!("fable {fable}% / weekly {weekly}% / target {target:.0}%");
    let block = if reported_exhaustion(rows, selected, now) {
        Some("selected allowance exhausted".into())
    } else {
        provider_limit(limits, selected, now)
    };
    let admitted = block.is_none();
    let reason = block
        .as_ref()
        .map_or_else(|| line.clone(), |reason| format!("{line}. {reason}"));
    let intensity = if !admitted {
        "hold Claude; route work to ChatGPT and Neon"
    } else if forecast >= 100. || weekly > target + LEAD {
        "reduce Claude starts; prioritize work that needs the selected model"
    } else if weekly < target && (fable < target || selected == OPUS) {
        "raise valuable work on the selected model as capacity permits"
    } else {
        "maintain current pace"
    };
    json!({"fable":fable,"weekly":weekly,"target":target,"model":if admitted {Some(selected)} else {None},
        "selected_model":selected,"admitted":admitted,"intensity":intensity,"reason":reason,"pace_line":line,"block":block,
        "weekly_at_fable_end":forecast,"observed_at":sample["observed_at"],"checked_at_ms":ms})
}

/// Continue on the last current model choice during a refresh failure. Opus is
/// the fallback when a current pacing decision is unavailable.
pub fn evaluate_observation(sample: &Value, limits: &Value, refresh: &Value, ms: i64) -> Value {
    let mut decision = evaluate(sample, limits, ms);
    if refresh["ok"] == false {
        let current = decision["selected_model"].is_string();
        let selected = if decision["selected_model"] == MYTHOS {
            MYTHOS
        } else {
            OPUS
        };
        let block = outage_block(sample, limits, selected, ms);
        let admitted = block.is_none();
        let reason = block.as_deref().unwrap_or(if current {
            "using the last current Claude model choice"
        } else {
            "using the Opus fallback"
        });
        decision["model"] = json!(admitted.then_some(selected));
        decision["selected_model"] = json!(selected);
        decision["admitted"] = json!(admitted);
        decision["refresh_failed"] = json!(true);
        decision["reason"] = json!(format!("Claude usage refresh failed. {reason}"));
        if admitted && !current {
            decision["intensity"] = json!("continue Claude while usage refresh recovers");
        }
    }
    decision
}

pub fn bucket_view(sample: &Value, ms: i64) -> Value {
    let now = ms as f64 / 1000.;
    let fresh = valid_sample(sample, ms);
    let mut result = json!({});
    for key in BUCKETS {
        let row = &sample["buckets"][key];
        result[key] = if let (Some(used), Some(reset), Some(period)) = (
            number(row, "used").filter(|v| (0.0..=100.0).contains(v)),
            number(row, "resets_at"),
            number(row, "period_seconds").filter(|v| *v == period(key)),
        ) {
            json!({"used":used,"resets_at":reset,"even_pace":100.*(1.-(reset-now)/period).max(0.),
                "status":if reset<=now {"expired"}else if !fresh {"stale"}else{"current"}})
        } else {
            json!({"status":"not reported"})
        };
    }
    result
}
