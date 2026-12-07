//! One model policy per crew agent, plus the live model each agent actually runs.
//!
//! Core owns `model-policy:<name>` rows in `meta`. Seat holders (`lead`, `concierge`
//! and detached `agy-worker` runs) read the row before each turn and record what they
//! applied in their `model-state.json`. Native Codex/Claude workers take a new policy at
//! their next generation. See `docs/models.md`.
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Map, Value, json};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

pub const PREFIX: &str = "model-policy:";
pub const MODES: [&str; 3] = ["auto", "prefer", "pin"];
pub const EFFORTS: [&str; 4] = ["low", "medium", "high", "xhigh"];
/// Models a Core-launched native unit can run without a seat holder.
pub const NATIVE: [(&str, &str); 8] = [
    ("codex", "gpt-6.2-sol"),
    ("codex", "gpt-6.2-astra"),
    ("claude", "claude-mythos-5-2"),
    ("claude", "claude-opus-5-5"),
    ("claude", "claude-sonnet-5-5"),
    ("claude-api", "claude-mythos-5-2"),
    ("claude-api", "claude-opus-5-5"),
    ("claude-api", "claude-sonnet-5-5"),
];

pub fn key(name: &str) -> String {
    format!("{PREFIX}{name}")
}

/// The floor role of an agent: seats by name, Claude-only native workers as `worker:claude`,
/// every other worker as `worker:codex` (whose chain may cross into Claude and Antigravity).
pub fn role(name: &str, kind: Option<&str>) -> String {
    match name {
        "lead" | "concierge" => name.into(),
        _ if kind == Some("claude") => "worker:claude".into(),
        _ => "worker:codex".into(),
    }
}

/// Mirror of `crew_seat.Model.parse`: refuse anything below the crew model floor.
pub fn parse(value: &str, role: &str) -> Result<(String, String), &'static str> {
    let value = value.trim().to_ascii_lowercase();
    let (backend, name) = value.split_once(':').ok_or("model_format")?;
    if !["agy", "claude", "claude-api", "codex"].contains(&backend)
        || name.is_empty()
        || name.len() > 128
        || !name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b".-".contains(&b))
    {
        return Err("model_format");
    }
    let parts: Vec<&str> = name.split(['.', '-']).collect();
    if name.contains("fable")
        || name.contains("haiku")
        || name.contains("deepseek")
        || name.contains("deep-seek")
        || parts.contains(&"pi")
    {
        return Err("model_floor");
    }
    let gpt = name.contains("gpt") || backend == "codex";
    if gpt {
        let ok = name
            .strip_prefix("gpt-")
            .and_then(|rest| rest.split_once('-'))
            .filter(|(_, tier)| ["sol", "astra"].contains(tier))
            .and_then(|(version, _)| version.split_once('.'))
            .and_then(|(a, b)| {
                let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
                (digits(a) && digits(b)).then(|| (a.parse::<u64>().ok(), b.parse::<u64>().ok()))
            })
            .and_then(|(a, b)| a.zip(b))
            .is_some_and(|version| version >= (6, 2));
        let role_allows_gpt = matches!(role, "lead" | "worker:codex")
            || (role == "concierge" && backend == "codex" && name == "gpt-6.2-sol");
        if !ok || !role_allows_gpt {
            return Err("model_floor");
        }
    }
    if ["claude", "claude-api"].contains(&backend) && !name.starts_with("claude-")
        || backend == "agy" && !(gpt || name.starts_with("claude-") || name.starts_with("gemini-"))
    {
        return Err("model_floor");
    }
    Ok((backend.into(), name.into()))
}

/// Build the next policy row from a validated `model` command body.
pub fn next(previous: &Value, body: &Value, role: &str, at: &str) -> Result<Value, &'static str> {
    let mode = body["mode"].as_str().unwrap_or("prefer");
    if !MODES.contains(&mode) {
        return Err("model_mode");
    }
    let model = match (mode, body["model"].as_str()) {
        ("auto", None) => None,
        ("auto", Some(_)) => return Err("model_auto_has_no_model"),
        (_, Some(value)) => Some(parse(value, role)?),
        (_, None) => return Err("model_required"),
    };
    let chain = match &body["chain"] {
        Value::Null => None,
        Value::Array(values) if mode != "pin" && !values.is_empty() && values.len() <= 8 => Some(
            values
                .iter()
                .map(|v| {
                    let (b, m) = parse(v.as_str().ok_or("model_format")?, role)?;
                    Ok(format!("{b}:{m}"))
                })
                .collect::<Result<Vec<_>, &'static str>>()?,
        ),
        _ => return Err("model_chain"),
    };
    let effort = match body["effort"].as_str() {
        None => None,
        Some(e) if !EFFORTS.contains(&e) => return Err("model_effort"),
        // Effort is a Codex reasoning setting. Other providers never display or receive it.
        Some(e) if model.as_ref().is_some_and(|(b, _)| b == "codex") => Some(e),
        Some(_) => return Err("effort_not_applicable"),
    };
    let reason = body["reason"]
        .as_str()
        .map(|r| r.chars().take(200).collect::<String>());
    Ok(json!({
        "name": body["name"],
        "mode": mode,
        "model": model.map(|(b, m)| format!("{b}:{m}")),
        "chain": chain,
        "effort": effort,
        "revision": previous["revision"].as_u64().unwrap_or(0) + 1,
        "set_by": body["from"].as_str().unwrap_or("unknown"),
        "set_at": at,
        "reason": reason,
    }))
}

pub fn read(c: &Connection, name: &str) -> rusqlite::Result<Value> {
    let raw: Option<String> = c
        .query_row("SELECT value FROM meta WHERE key=?", [key(name)], |r| {
            r.get(0)
        })
        .optional()?;
    Ok(raw
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null))
}

pub fn all(c: &Connection) -> rusqlite::Result<Map<String, Value>> {
    let mut out = Map::new();
    let mut query =
        c.prepare("SELECT key,value FROM meta WHERE key GLOB 'model-policy:*' ORDER BY key")?;
    for row in query.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (key, value) = row?;
        if let Ok(value) = serde_json::from_str(&value) {
            out.insert(key[PREFIX.len()..].to_owned(), value);
        }
    }
    Ok(out)
}

/// Where a seat holder keeps its `model-state.json`.
pub fn seat_home(state: &Path, name: &str) -> PathBuf {
    match name {
        "lead" => state.join("lead-agy"),
        "concierge" => state.join("concierge-claude"),
        _ => state.join("agy-workers").join(name),
    }
}

fn bounded_json(path: &Path) -> Option<Value> {
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(64 * 1024 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= 64 * 1024)
        .then(|| serde_json::from_slice(&bytes).ok())
        .flatten()
}

fn split(value: &Value) -> Option<(String, String)> {
    let (backend, model) = value.as_str()?.split_once(':')?;
    parse(&format!("{backend}:{model}"), "lead")
        .or_else(|_| parse(&format!("{backend}:{model}"), "worker:codex"))
        .ok()
}

/// A seat holder's own report of what it runs. `None` when the file is absent or malformed.
pub fn seat_state(state: &Path, name: &str) -> Option<Value> {
    let saved = bounded_json(&seat_home(state, name).join("model-state.json"))?;
    let active = split(&saved["active"]);
    let primary = split(&saved["primary"]);
    let mode = saved["mode"]
        .as_str()
        .filter(|m| MODES.contains(m))
        .unwrap_or("auto");
    let effort = saved["effort"]
        .as_str()
        .filter(|e| EFFORTS.contains(e) && active.as_ref().is_some_and(|(b, _)| b == "codex"));
    Some(json!({
        "backend": active.as_ref().map(|(b, _)| b.clone()),
        "model": active.as_ref().map(|(_, m)| m.clone()),
        "effort": effort,
        "primary": primary.as_ref().map(|(b, m)| format!("{b}:{m}")),
        "mode": mode,
        // Without a recorded primary the holder has not claimed a failover.
        "failover": active.is_some() && primary.is_some() && active != primary,
        "waiting_until": saved["waiting"].as_f64().filter(|w| *w > 0.),
        "failover_reason": saved["failover_reason"].as_str().map(|s| s.chars().take(4096).collect::<String>()),
        "applied_revision": saved["policy_revision"].as_u64().unwrap_or(0),
        "policy_error": saved["policy_error"].as_str().map(|s| s.chars().take(200).collect::<String>()),
        "context_tokens": saved["context_tokens"].as_u64(),
    }))
}

/// Requested policy and running model for every agent Core knows about.
pub fn live(
    state: &Path,
    c: &Connection,
    registry: &Value,
) -> rusqlite::Result<Map<String, Value>> {
    let policies = all(c)?;
    let mut names: Vec<String> = ["lead", "concierge"].map(String::from).to_vec();
    if let Some(rows) = registry.as_object() {
        names.extend(
            rows.iter()
                .filter(|(_, r)| !["closed", "done"].contains(&r["status"].as_str().unwrap_or("")))
                .map(|(n, _)| n.clone()),
        );
    }
    names.extend(policies.keys().cloned());
    names.sort();
    names.dedup();
    let mut out = Map::new();
    for name in names {
        let policy = policies.get(&name).cloned().unwrap_or(Value::Null);
        let reg = &registry[&name];
        let native = reg["spawn_request"].is_string();
        let mut running = if native {
            let backend = if reg["claude_api"] == true {
                Some("claude-api")
            } else {
                reg["kind"].as_str()
            };
            json!({"source":"native","backend":backend,"model":reg["model"],
                "effort":if backend == Some("codex") { reg["effort"].clone() } else { Value::Null },
                "mode":"generation","failover":false,"applied_revision":reg["policy_revision"].as_u64().unwrap_or(0)})
        } else if let Some(seat) = seat_state(state, &name) {
            let mut seat = seat;
            seat["source"] = json!("seat");
            seat
        } else {
            json!({"source":"none"})
        };
        let revision = policy["revision"].as_u64().unwrap_or(0);
        let wanted = policy["model"].as_str();
        let current = running["backend"]
            .as_str()
            .zip(running["model"].as_str())
            .map(|(b, m)| format!("{b}:{m}"));
        let pending = if native {
            policy["mode"] != "auto"
                && wanted.is_some()
                && (wanted != current.as_deref()
                    || policy["effort"]
                        .as_str()
                        .is_some_and(|effort| running["effort"] != effort))
        } else {
            running["source"] == "seat"
                && revision > running["applied_revision"].as_u64().unwrap_or(0)
        };
        running["switch_pending"] = json!(pending);
        running["applies"] = json!(if native {
            "next_generation"
        } else {
            "next_turn"
        });
        out.insert(name, json!({"policy": policy, "live": running}));
    }
    Ok(out)
}

/// The bounded display fields for one agent (every value is an enum, a bool, a
/// floor-checked model name, numeric deadline, or bounded diagnostic string).
pub fn summary(entry: &Value) -> Value {
    let policy = &entry["policy"];
    let live = &entry["live"];
    json!({
        "running": live["backend"].as_str().zip(live["model"].as_str()).map(|(b, m)| format!("{b}:{m}")),
        "effort": live["effort"],
        "mode": policy["mode"].as_str().filter(|m| MODES.contains(m)).unwrap_or("auto"),
        "policy_model": policy["model"],
        "primary": live["primary"],
        "failover": live["failover"] == true,
        "failover_reason": live["failover_reason"],
        "waiting_until": live["waiting_until"],
        "switch_pending": live["switch_pending"] == true,
        "applies": live["applies"],
        "policy_error": live["policy_error"],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floor_matches_the_seat_holder() {
        for (value, role) in [
            ("agy:gemini-pro-orchestrator-neon", "lead"),
            ("claude:claude-opus-5-5", "concierge"),
            ("codex:gpt-6.2-sol", "concierge"),
            ("codex:gpt-6.2-sol", "worker:codex"),
            ("agy:gpt-6.3-astra", "lead"),
            ("CLAUDE:claude-mythos-5-2 ", "worker:claude"),
        ] {
            assert!(parse(value, role).is_ok(), "{value} {role}");
        }
        for (value, role) in [
            ("codex:gpt-6.1-sol", "worker:codex"),
            ("codex:gpt-6.2-luna", "worker:codex"),
            ("claude:claude-fable-5", "lead"),
            ("claude:claude-haiku", "lead"),
            ("agy:deepseek", "lead"),
            ("agy:pi", "lead"),
            ("codex:gpt-6.2-astra", "concierge"),
            ("agy:gpt-6.2-sol", "concierge"),
            ("codex:gpt-6.2-astra", "worker:claude"),
            ("claude:gemini-4", "lead"),
            ("agy:mistral-large", "lead"),
            ("openai:gpt-6.2-sol", "lead"),
            ("claude", "lead"),
        ] {
            assert!(parse(value, role).is_err(), "{value} {role}");
        }
    }

    #[test]
    fn policy_rows_reject_bogus_effort_and_count_revisions() {
        let body = |v: Value| {
            let mut b = json!({"name":"lead","from":"concierge"});
            b.as_object_mut()
                .unwrap()
                .extend(v.as_object().unwrap().clone());
            b
        };
        let first = next(
            &Value::Null,
            &body(json!({"mode":"pin","model":"codex:gpt-6.2-sol","effort":"xhigh"})),
            "lead",
            "t",
        )
        .unwrap();
        assert_eq!(first["revision"], 1);
        assert_eq!(first["effort"], "xhigh");
        let second = next(&first, &body(json!({"mode":"auto"})), "lead", "t").unwrap();
        assert_eq!(second["revision"], 2);
        assert!(second["model"].is_null());
        assert_eq!(
            next(
                &first,
                &body(json!({"model":"claude:claude-opus-5-5","effort":"high"})),
                "lead",
                "t"
            ),
            Err("effort_not_applicable")
        );
        assert_eq!(
            next(
                &first,
                &body(
                    json!({"mode":"pin","model":"claude:claude-opus-5-5","chain":["claude:claude-sonnet-5-5"]})
                ),
                "lead",
                "t"
            ),
            Err("model_chain")
        );
        assert_eq!(
            next(
                &first,
                &body(json!({"mode":"auto","model":"claude:claude-opus-5-5"})),
                "lead",
                "t"
            ),
            Err("model_auto_has_no_model")
        );
        assert_eq!(
            next(&first, &body(json!({"mode":"prefer"})), "lead", "t"),
            Err("model_required")
        );
        let chain = next(&first, &body(json!({"mode":"prefer","model":"claude:claude-opus-5-5","chain":["agy:claude-opus-5-5-high"]})), "lead", "t").unwrap();
        assert_eq!(chain["chain"], json!(["agy:claude-opus-5-5-high"]));
    }

    #[test]
    fn waiting_summary_preserves_a_bounded_reason() {
        let dir = std::env::temp_dir().join(format!("crew-model-reason-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("lead-agy")).unwrap();
        let path = dir.join("lead-agy/model-state.json");
        fs::write(
            &path,
            json!({
                "active":null,"primary":"agy:gemini-4-neon-high","mode":"prefer",
                "waiting":1234.5,"failover_reason":"x".repeat(5000)
            })
            .to_string(),
        )
        .unwrap();
        let seat = seat_state(&dir, "lead").unwrap();
        let view = summary(&json!({"live":seat,"policy":{"mode":"prefer"}}));
        assert!(view["running"].is_null());
        assert_eq!(view["failover"], false);
        assert_eq!(view["waiting_until"], 1234.5);
        assert_eq!(
            view["failover_reason"].as_str().unwrap().chars().count(),
            4096
        );
        fs::write(&path, r#"{"failover_reason":42,"waiting":"invalid"}"#).unwrap();
        let seat = seat_state(&dir, "lead").unwrap();
        assert!(seat["failover_reason"].is_null());
        assert!(seat["waiting_until"].is_null());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn live_view_reports_seat_failover_and_pending_revisions() {
        let dir = std::env::temp_dir().join(format!("crew-model-live-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("lead-agy")).unwrap();
        fs::write(
            dir.join("lead-agy/model-state.json"),
            r#"{"active":"claude:claude-opus-5-5","primary":"agy:gemini-pro-orchestrator-neon","mode":"auto","policy_revision":1,"effort":"high"}"#,
        )
        .unwrap();
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT)")
            .unwrap();
        c.execute(
            "INSERT INTO meta VALUES('model-policy:lead',?)",
            [json!({"mode":"pin","model":"claude:claude-opus-5-5","revision":2}).to_string()],
        )
        .unwrap();
        c.execute(
            "INSERT INTO meta VALUES('model-policy:w1',?)",
            [json!({"mode":"pin","model":"codex:gpt-6.2-astra","revision":1}).to_string()],
        )
        .unwrap();
        let registry = json!({"w1":{"kind":"codex","model":"gpt-6.2-sol","effort":"high","status":"running","spawn_request":"s"},
            "old":{"kind":"codex","status":"closed","spawn_request":"x"}});
        let view = live(&dir, &c, &registry).unwrap();
        let lead = &view["lead"]["live"];
        assert_eq!(lead["model"], "claude-opus-5-5");
        assert_eq!(lead["failover"], true);
        assert!(lead["effort"].is_null(), "no effort on a Claude seat");
        assert_eq!(lead["switch_pending"], true);
        assert_eq!(view["concierge"]["live"]["source"], "none");
        assert_eq!(view["w1"]["live"]["switch_pending"], true);
        assert_eq!(view["w1"]["live"]["applies"], "next_generation");
        assert_eq!(view["w1"]["live"]["effort"], "high");
        c.execute(
            "UPDATE meta SET value=? WHERE key='model-policy:w1'",
            [
                json!({"mode":"pin","model":"codex:gpt-6.2-sol","effort":"xhigh","revision":2})
                    .to_string(),
            ],
        )
        .unwrap();
        assert_eq!(
            live(&dir, &c, &registry).unwrap()["w1"]["live"]["switch_pending"],
            true
        );
        let mut applied = registry.clone();
        applied["w1"]["effort"] = json!("xhigh");
        applied["w1"]["policy_revision"] = json!(2);
        assert_eq!(
            live(&dir, &c, &applied).unwrap()["w1"]["live"]["switch_pending"],
            false
        );
        assert!(!view.contains_key("old"));
        fs::remove_dir_all(&dir).unwrap();
    }
}
