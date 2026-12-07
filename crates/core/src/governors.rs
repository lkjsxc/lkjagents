//! Quota and maintenance decisions. Observers return metadata; Core owns changes.
use crate::{
    Error, Result,
    commands::{meta, put_meta, text},
    hash,
};
use rusqlite::Connection;
use serde_json::{Value, json};

use crew_store::mail::Kind;

fn post(c: &Connection, id: &str, recipient: &str, body: &str, at: &str, kind: Kind) -> Result<()> {
    crate::commands::post(c, id, recipient, "crew-core", body, at, kind)
}

/// An owned ChatGPT browser read is the only source of these observations.
/// Mail and suppression commit in the enclosing Core transaction; neither
/// the provider adapter nor a seat-cap refusal can generate a provider notice.
pub(super) fn chatgpt_notices(
    c: &Connection,
    name: &str,
    mode: &Value,
    notices: &Value,
    at: &str,
    ms: i64,
) -> Result<()> {
    let Some(notices) = notices.as_array() else {
        return Ok(());
    };
    let mode = match mode.as_str() {
        Some("project") => "project (Pro requested)",
        Some("xhigh") => "xhigh (Extra High requested)",
        _ => return Ok(()),
    };
    for notice in notices.iter().take(12) {
        let Some(
            kind @ ("pro_usage_limit" | "other_provider_limit" | "verification_plan" | "unknown"),
        ) = notice["kind"].as_str()
        else {
            continue;
        };
        let Some(raw) = notice["text"]
            .as_str()
            .filter(|t| !t.trim().is_empty() && t.len() <= 4800)
        else {
            continue;
        };
        let scope = notice["scope"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 128 && raw.contains(s));
        // Even a Pro stream does not establish Pro scope on its own.
        if kind == "pro_usage_limit" && scope.is_none() {
            continue;
        }
        let reset = notice["reset"]
            .as_str()
            .filter(|s| !s.is_empty() && raw.contains(s));
        // A changing countdown is not a new reset window. If the provider
        // supplies no stable reset label, remember one notice per stream/class.
        // Never guess the timezone or expiry of an ambiguous provider label.
        let window = reset.filter(|_| notice["relative_reset"] != true).map(|s| {
            let label = notice["reset_window"]
                .as_str()
                .filter(|w| !w.is_empty() && w.len() <= 256)
                .unwrap_or(s);
            label
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase()
        });
        let identity = hash(&json!([name, kind, window]).to_string());
        let key = format!("chatgpt-notice:{identity}");
        if !meta(c, &key, Value::Null)?.is_null() {
            continue;
        }
        let seen = notice["observed_at"]
            .as_str()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .filter(|t| t.timestamp_millis() <= ms)
            .or_else(|| chrono::DateTime::parse_from_rfc3339(at).ok())
            .ok_or("chatgpt_notice_time")?;
        let jst = seen
            .with_timezone(&chrono::FixedOffset::east_opt(9 * 3600).unwrap())
            .format("%Y-%m-%d %H:%M:%S JST");
        let (to, mail_kind) = if kind == "pro_usage_limit" {
            // Like the owner-facing Edge cleanup notice: an actionable mail
            // wakes concierge; a passive lead FYI would not notify the owner now.
            ("concierge", Kind::Question)
        } else {
            ("lead", Kind::Fyi)
        };
        let body = format!(
            "ChatGPT provider notice ({kind}). Stream: chatgpt:{name}. Mode: {mode}. Provider scope: {}. Observed: {jst}.\nReset text: {}\nProvider notice: {raw}{}",
            scope.unwrap_or("not explicitly shown"),
            reset.unwrap_or("not shown"),
            if kind == "pro_usage_limit" {
                "\nPlease inform the owner now."
            } else {
                ""
            }
        );
        post(c, &key, to, &body, at, mail_kind)?;
        put_meta(
            c,
            &key,
            &json!({"observed_at":seen.to_rfc3339(),"reset":reset,"kind":kind}),
        )?;
    }
    Ok(())
}

pub(super) fn limit(c: &Connection, body: &Value, at: &str, ms: i64) -> Result<Value> {
    let kind = text(body, "kind")?;
    if !["mythos", "fable", "opus", "weekly", "5-hour", "session"].contains(&kind) {
        return Err("limit_kind".into());
    }
    let until = body["until"]
        .as_f64()
        .filter(|x| x.is_finite() && *x >= 0.)
        .ok_or_else(|| Error::from("limit_until"))?;
    let identity = hash(&json!([kind, body["native_id"], body["identity"]]).to_string());
    let handled = format!("limit-observed:{identity}");
    if body["identity"].is_string() && !meta(c, &handled, Value::Null)?.is_null() {
        return Ok(json!({"outcome":"limit_recorded","unchanged":true}));
    }
    let mut limits = meta(c, "snapshot:claude-limits.json", json!({}))?;
    limits[kind] = json!({"until":until,"resets":body["resets"],"seen":at,"by":body["by"]});
    put_meta(c, "snapshot:claude-limits.json", &limits)?;
    if body["identity"].is_string() {
        put_meta(c, &handled, &json!(at))?;
    }
    if ["weekly", "5-hour", "session"].contains(&kind) {
        let mut capacity = meta(c, "snapshot:capacity.json", json!({}))?;
        let was = capacity["paused"] == true;
        let end = ["weekly", "5-hour", "session"]
            .iter()
            .filter_map(|k| limits[k]["until"].as_f64())
            .fold(until, f64::max);
        capacity["paused"] = json!(end * 1000. > ms as f64);
        capacity["paused_until"] = json!(end);
        capacity["paused_reason"] = json!(format!("Claude {kind} limit"));
        put_meta(c, "snapshot:capacity.json", &capacity)?;
        if !was && end * 1000. > ms as f64 {
            let id = format!("rest-start:{}", hash(&json!([kind, end]).to_string()));
            post(
                c,
                &id,
                "lead",
                &format!(
                    "REST: Claude {kind} limit. Finish only work already in hand and start no new work until the reset. Core will lift the rest and wake lead."
                ),
                at,
                Kind::Question,
            )?;
        }
    } else if until * 1000. > ms as f64 {
        post(
            c,
            &format!("claude-limit:{identity}"),
            "lead",
            &format!(
                "Claude's {kind} limit was observed. Preserve the current handoff and use fresh quota policy for the next seat."
            ),
            at,
            Kind::Question,
        )?;
    }
    Ok(json!({"outcome":"limit_recorded"}))
}
pub(super) fn observe(c: &Connection, body: &Value, at: &str, ms: i64) -> Result<Value> {
    if !body["pace"].is_null() {
        let pace = &body["pace"];
        for key in ["used", "pace", "ahead", "resets_at"] {
            if pace[key].as_f64().is_none_or(|n| !n.is_finite()) {
                return Err("pace_observation".into());
            }
        }
        put_meta(c, "codex_pace", pace)?;
    }
    if let Some(limits) = body["limits"].as_array() {
        for row in limits {
            limit(c, row, at, ms)?;
        }
    }
    if !body["claude_usage"].is_null() {
        crate::claude_admission::record(c, &body["claude_usage"], ms)?;
        claude_pace(c, at, ms)?;
    }
    if !body["counts"].is_null() {
        put_meta(c, "provider-counts", &body["counts"])?;
    }
    if !body["lead_context"].is_null() {
        super::refresh::observe(c, &body["lead_context"], ms)?;
    }
    Ok(json!({"outcome":"maintenance_observed"}))
}
pub(super) fn storage(c: &Connection, bytes: u64, at: &str, ms: i64) -> Result<()> {
    let band = if crate::storage::heavy_launch_held(bytes) {
        "paused"
    } else if bytes < crate::storage::WARNING_FLOOR {
        "warning"
    } else {
        "normal"
    };
    let previous = meta(c, "snapshot:storage-alert.json", json!({}))?;
    if previous["state"] != band && band != "normal" {
        let serial = previous["serial"].as_u64().unwrap_or(0) + 1;
        post(
            c,
            &format!("storage:{serial}:{ms}"),
            "lead",
            &format!(
                "Workspace pool has {:.1} GiB free. {}",
                bytes as f64 / crate::storage::GIB as f64,
                if band == "paused" {
                    "New GPU captures, large builds and media jobs are held."
                } else {
                    "Review worktree and media storage before scheduling more."
                }
            ),
            at,
            Kind::Fyi,
        )?;
    }
    let serial = previous["serial"].as_u64().unwrap_or(0) + u64::from(previous["state"] != band);
    put_meta(
        c,
        "snapshot:storage-alert.json",
        &json!({"state":band,"available_bytes":bytes,
        "observed_at":at,"serial":serial}),
    )?;
    Ok(())
}
pub(super) fn edge(c: &Connection, count: u64, at: &str, ms: i64) -> Result<Value> {
    let prior = meta(c, "snapshot:edge-tab-alert.json", Value::Null)?;
    if count <= 10 {
        put_meta(c, "snapshot:edge-tab-alert.json", &Value::Null)?;
    } else if prior.is_null()
        || count >= prior["count"].as_u64().unwrap_or(0) + 5
        || ms as f64 / 1000. - prior["sent_at"].as_f64().unwrap_or(0.) >= 3600.
    {
        let id = format!("edge-tabs:{ms}:{count}");
        post(
            c,
            &id,
            "concierge",
            &format!("Edge example-project has {count} tabs. Please ask the owner about cleanup."),
            at,
            Kind::Question,
        )?;
        put_meta(
            c,
            "snapshot:edge-tab-alert.json",
            &json!({"count":count,"sent_at":ms as f64/1000.}),
        )?;
    }
    Ok(json!({"outcome":"edge_observed"}))
}
pub(super) fn capacity(c: &Connection, at: &str, ms: i64) -> Result<()> {
    let targets = meta(c, "snapshot:capacity.json", json!({}))?;
    let held: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM meta WHERE key='hold' AND value='1')",
        [],
        |r| r.get(0),
    )?;
    let mut demand = std::collections::BTreeMap::<String, Vec<String>>::new();
    if !held && targets["paused"] != true {
        let mut q = c.prepare(
            "SELECT id,json_extract(row,'$.capacity_provider') FROM task_policy
             WHERE actionable AND id GLOB 'task:*' AND owner='lead'
               AND coalesce(json_type(row,'$.execution_owner'),'null')='null'
               AND json_extract(row,'$.capacity_provider') IN ('codex','claude','pro','xhigh')
             ORDER BY id",
        )?;
        for item in q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (id, provider) = item?;
            demand.entry(provider).or_default().push(id);
        }
    }

    let agents = meta(c, "snapshot:agents.json", json!({}))?;
    let occupied = |kind: &str| {
        agents
            .as_object()
            .into_iter()
            .flat_map(|o| o.iter())
            .filter(|(name, row)| {
                !["lead", "concierge"].contains(&name.as_str())
                    && row["kind"] == kind
                    && !["closed", "done"].contains(&row["status"].as_str().unwrap_or(""))
            })
            .count() as u64
    };
    let mut compatible = std::collections::BTreeMap::new();
    for (provider, ids) in demand {
        let available = match provider.as_str() {
            "codex" => {
                occupied("codex")
                    < targets["codex"]
                        .as_u64()
                        .unwrap_or(3)
                        .min(targets["codex_max"].as_u64().unwrap_or(5))
            }
            "claude" => {
                occupied("claude") < targets["claude"].as_u64().unwrap_or(1)
                    && crate::claude_admission::decision(c, ms)?["model"].is_string()
            }
            "pro" | "xhigh" => {
                super::stream_commands::capacity_refusal(c, &provider, "", ms)?.is_none()
            }
            _ => unreachable!("capacity query only returns configured provider kinds"),
        };
        if available {
            compatible.insert(provider, ids);
        }
    }

    let current = json!(compatible);
    let previous = meta(c, "capacity-demand", json!({"serial":0,"compatible":{}}))?;
    if current == previous["compatible"] {
        return Ok(());
    }
    let serial = previous["serial"]
        .as_u64()
        .and_then(|n| n.checked_add(1))
        .ok_or_else(|| Error::from("capacity_serial"))?;
    // A workload dropping out rearms it if it becomes eligible again. Post
    // only when the new state includes work that was absent from the prior one.
    let has_new_work = compatible.iter().any(|(provider, ids)| {
        ids.iter().any(|id| {
            !previous["compatible"][provider]
                .as_array()
                .is_some_and(|prior| prior.iter().any(|p| p == id.as_str()))
        })
    });
    if has_new_work {
        let work = compatible
            .iter()
            .map(|(provider, ids)| {
                let preview = ids
                    .iter()
                    .take(12)
                    .map(|id| id.chars().take(128).collect::<String>())
                    .collect::<Vec<_>>()
                    .join(", ");
                let extra = ids.len().saturating_sub(12);
                if extra == 0 {
                    format!("{provider}: {preview}")
                } else {
                    format!("{provider}: {preview} ({extra} more)")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        post(
            c,
            &format!("capacity-demand:{serial}"),
            "lead",
            &format!("Ready work with compatible capacity awaits assignment.\n{work}"),
            at,
            Kind::Question,
        )?;
    }
    put_meta(
        c,
        "capacity-demand",
        &json!({"serial":serial,"compatible":current}),
    )?;
    Ok(())
}

/// Persist each change together with its mail, in the caller's transaction.
pub(super) fn claude_pace(c: &Connection, at: &str, ms: i64) -> Result<()> {
    let held: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM meta WHERE key='hold' AND value='1')",
        [],
        |r| r.get(0),
    )?;
    let limits = meta(c, "snapshot:claude-limits.json", json!({}))?;
    if held
        || meta(c, "snapshot:capacity.json", json!({}))?["paused"] == true
        || ["weekly", "5-hour", "session"]
            .iter()
            .any(|k| limits[k]["until"].as_f64().unwrap_or(0.) * 1000. > ms as f64)
    {
        return Ok(());
    }
    let policy = crate::claude_admission::decision(c, ms)?;
    let refresh_failed = policy["refresh_failed"] == true;
    let state = json!({
        "model": policy["model"],
        "intensity": policy["intensity"],
        "refresh_failed": refresh_failed,
        "reason": if refresh_failed { &policy["reason"] } else { &policy["block"] },
    });
    let key = "claude-pace-state";
    let previous = meta(c, key, Value::Null)?;
    if previous["state"] == state {
        return Ok(());
    }
    let serial = previous["serial"].as_u64().unwrap_or(0) + 1;
    let status = if let Some(model) = policy["model"].as_str() {
        let basis = if refresh_failed {
            &policy["reason"]
        } else {
            &policy["pace_line"]
        };
        format!(
            "{}. {model}. {}.",
            basis.as_str().unwrap_or(""),
            policy["intensity"].as_str().unwrap_or("")
        )
    } else {
        format!(
            "Claude worker admission held: {}. Continue with ChatGPT and Neon.",
            policy["reason"].as_str().unwrap_or("usage unavailable")
        )
    };
    post(
        c,
        &format!("claude-pace:change:{serial}"),
        "lead",
        &format!("[claude pace] {status}"),
        at,
        Kind::Fyi,
    )?;
    put_meta(c, key, &json!({"serial":serial,"state":state}))
}
