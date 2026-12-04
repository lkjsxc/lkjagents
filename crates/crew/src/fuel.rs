//! Read-only accounting over observed holder inputs, turns and audit events.
use chrono::{DateTime, SecondsFormat, Utc};
use crew_records::{TurnUsage, turn_usage};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

type Result<T> = std::result::Result<T, String>;

fn db<T>(result: rusqlite::Result<T>) -> Result<T> {
    result.map_err(|_| "fuel_store".into())
}

fn duration(text: &str) -> Result<i64> {
    let invalid = || "fuel_since".to_owned();
    let (amount, unit) = text
        .split_at_checked(text.len().saturating_sub(1))
        .ok_or_else(invalid)?;
    let factor = match unit {
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return Err(invalid()),
    };
    amount
        .parse::<i64>()
        .ok()
        .filter(|n| *n > 0)
        .and_then(|n| n.checked_mul(factor))
        .ok_or_else(invalid)
}

#[derive(Default)]
struct Usage {
    turns: u64,
    measured: u64,
    tokens: u128,
}

impl Usage {
    fn add(&mut self, tokens: Option<u64>) {
        self.turns += 1;
        if let Some(tokens) = tokens {
            self.measured += 1;
            self.tokens += u128::from(tokens);
        }
    }

    fn measured_tokens(&self) -> Option<u128> {
        (self.measured != 0).then_some(self.tokens)
    }
}

fn observed_usage(c: &Connection, start: i64, end: i64) -> Result<(Usage, Usage)> {
    let mut query = db(c.prepare(
        "SELECT provider,session_id,turn_id,recipient,at_ms,usage FROM fuel_invocations
         WHERE observed=1 AND at_ms<=?2 AND (at_ms>=?1 OR provider='codex')
         ORDER BY at_ms,rowid",
    ))?;
    let mut rows = db(query.query(params![start, end]))?;
    let mut known = HashSet::new();
    let mut cumulative = HashMap::new();
    let mut lead = Usage::default();
    let mut crew = Usage::default();
    while let Some(row) = db(rows.next())? {
        let provider: String = db(row.get(0))?;
        let session: Option<String> = db(row.get(1))?;
        let turn: Option<String> = db(row.get(2))?;
        let recipient: String = db(row.get(3))?;
        let at: i64 = db(row.get(4))?;
        let usage: Option<String> = db(row.get(5))?;
        if let Some((session, turn)) = session.as_ref().zip(turn.as_ref())
            && !known.insert((provider.clone(), session.clone(), turn.clone()))
        {
            continue;
        }
        let observation = usage
            .as_deref()
            .and_then(|raw| crew_store::strict::parse(raw.as_bytes()).ok())
            .and_then(|value| turn_usage(&provider, &value));
        let scope = session.map(|session| (provider, session));
        let tokens = match observation {
            Some(TurnUsage::Total(tokens)) => {
                if let Some(scope) = scope {
                    cumulative.remove(&scope);
                }
                Some(tokens)
            }
            Some(TurnUsage::Cumulative(total)) => scope
                .and_then(|scope| cumulative.insert(scope, total))
                .and_then(|previous| total.checked_sub(previous)),
            None => {
                // A missing intermediate reading cannot be allocated to one
                // turn when the next cumulative sample arrives.
                if let Some(scope) = scope {
                    cumulative.remove(&scope);
                }
                None
            }
        };
        if at >= start {
            if recipient == "lead" {
                lead.add(tokens);
            }
            crew.add(tokens);
        }
    }
    Ok((lead, crew))
}

pub fn report(state: &Path, since: &str) -> Result<Value> {
    let elapsed = duration(since)?;
    let mut store = crew_store::Store::read(state).map_err(|_| "fuel_store")?;
    let now = Utc::now().timestamp_millis();
    let start = now.checked_sub(elapsed).ok_or("fuel_since")?;
    let stamp = |ms| {
        DateTime::<Utc>::from_timestamp_millis(ms)
            .filter(|date| date.year_ce().1 <= 9999 && date.year_ce().0)
            .map(|date| date.to_rfc3339_opts(SecondsFormat::Millis, true))
            .ok_or("fuel_since")
    };
    use chrono::Datelike;
    let at = stamp(start)?;
    let until = stamp(now)?;
    let tx = db(store.connection.transaction())?;
    let (mut lead, mut crew) = observed_usage(&tx, start, now)?;
    // Include historical native completions before the holder meter was
    // installed. The completion itself witnesses the turn, without token data.
    let mut native = db(tx.prepare(
        "SELECT coalesce(s.recipient,''),count(*) FROM turn_completions t
         LEFT JOIN sessions s ON s.native_id=t.native_id
         WHERE t.completed_ms BETWEEN ?1 AND ?2
           AND NOT EXISTS(SELECT 1 FROM fuel_invocations f WHERE f.session_id=t.native_id
                          AND f.turn_id=t.turn_id AND f.observed=1)
         GROUP BY s.recipient",
    ))?;
    for item in db(native.query_map(params![start, now], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
    }))? {
        let (recipient, count) = db(item)?;
        crew.turns += count as u64;
        if recipient == "lead" {
            lead.turns += count as u64;
        }
    }

    let lead_wakes: i64 = db(tx.query_row(
        "SELECT (SELECT count(*) FROM fuel_invocations WHERE recipient='lead' AND cause='wake'
                 AND at_ms BETWEEN ?1 AND ?2)
                +(SELECT count(*) FROM wakes WHERE recipient='lead' AND delivered_at BETWEEN ?3 AND ?4)",
        params![start,now,at,until], |r| r.get(0),
    ))?;
    let count_event = |sql| db(tx.query_row(sql, params![at, until], |r| r.get::<_, i64>(0)));
    let startup_false_wakes = count_event(
        "SELECT count(DISTINCT l.spawn_request) FROM events e JOIN native_lifecycle l
           ON l.spawn_request=json_extract(e.metadata,'$.request_id')
         WHERE e.kind='spawn_not_started' AND e.at BETWEEN ?1 AND ?2
           AND l.started_at_ms <= CAST(ROUND(unixepoch(e.at,'subsec')*1000) AS INTEGER)",
    )?;
    let browser_busy = count_event(
        "SELECT count(*) FROM (
           SELECT json_extract(metadata,'$.id') FROM events
           WHERE kind='browser_busy' AND at<=?2 AND json_type(metadata,'$.id')='text'
           GROUP BY json_extract(metadata,'$.id') HAVING min(at)>=?1
         )",
    )?;
    let direct_handoffs = count_event(
        "SELECT count(*) FROM events WHERE kind='direct_handoff' AND at BETWEEN ?1 AND ?2",
    )?;
    let shipped = count_event(
        "WITH accepted AS (
            SELECT json_extract(metadata,'$.commit') AS commit_id, at FROM events
            WHERE kind='integration_accepted' AND json_type(metadata,'$.verified')='true'
              AND json_type(metadata,'$.project')='text' AND json_extract(metadata,'$.project')!=''
              AND json_type(metadata,'$.branch')='text' AND json_extract(metadata,'$.branch')!=''
              AND at<=?2
         ) SELECT count(*) FROM (
           SELECT commit_id FROM accepted WHERE length(commit_id) IN (40,64)
             AND commit_id NOT GLOB '*[^a-f0-9]*'
           GROUP BY commit_id HAVING min(at)>=?1
         )",
    )?;
    let browser_turns = count_event(
        "SELECT count(*) FROM (
             SELECT json_extract(metadata,'$.session_id'),json_extract(metadata,'$.turn_id')
             FROM events WHERE kind='browser_turn' AND at<=?2
               AND json_type(metadata,'$.session_id')='text' AND json_type(metadata,'$.turn_id')='text'
             GROUP BY 1,2 HAVING min(at)>=?1
         )",
    )?;
    crew.turns += browser_turns as u64;
    let lead_tokens = lead.measured_tokens();
    let crew_tokens = crew.measured_tokens();
    Ok(json!({
        "outcome":"fuel","since":at,"until":until,
        "lead_wakes":lead_wakes,"lead_turns":lead.turns,
        "startup_false_wakes":startup_false_wakes,"browser_busy":browser_busy,
        "direct_handoffs":direct_handoffs,"shipped_commits":shipped,
        "lead_tokens":lead_tokens,"crew_tokens":crew_tokens,
        "usage_coverage":(crew.turns != 0).then(|| crew.measured as f64 / crew.turns as f64),
        "usage":{"lead_unknown":lead.turns-lead.measured,"crew_unknown":crew.turns-crew.measured,
                 "crew_measured":crew.measured,"crew_turns":crew.turns},
        "wake_cost":(shipped != 0).then(|| lead_wakes as f64 / shipped as f64),
        "token_cost":crew_tokens.filter(|_| shipped != 0).map(|tokens| tokens as f64 / shipped as f64),
        "throughput":shipped as f64 / (elapsed as f64 / 3_600_000.0),
    }))
}

pub(crate) fn worker_line(row: &Value) -> String {
    let count = |key: &str| row[key].as_u64().map_or("?".into(), |n| n.to_string());
    let minutes = |key: &str| {
        row[key]
            .as_u64()
            .map_or("?".into(), |ms| format!("{}m", ms / 60_000))
    };
    format!(
        "{} ({}/{}) age={} turns={} context={} cache-read={} uncached-input={} output={} active={} commits={}",
        row["name"].as_str().unwrap_or("?"),
        row["provider"].as_str().unwrap_or("?"),
        row["model"].as_str().unwrap_or("?"),
        minutes("age_ms"),
        count("turns"),
        count("context"),
        count("cache_read"),
        count("uncached_input"),
        count("output"),
        minutes("active_ms"),
        count("commits"),
    )
}
