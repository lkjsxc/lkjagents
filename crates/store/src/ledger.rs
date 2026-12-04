use crate::strict;
use chrono::{DateTime, FixedOffset};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};
#[derive(Clone, Debug, Serialize)]
pub struct Reject {
    pub id: String,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}
impl Reject {
    pub fn new(id: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            reason: reason.into(),
            key: None,
        }
    }
    pub fn field(id: impl Into<String>, reason: &str, key: &str) -> Self {
        Self {
            id: id.into(),
            reason: reason.into(),
            key: Some(key.into()),
        }
    }
}
#[derive(Clone, Debug, Serialize)]
pub struct Change {
    pub id: String,
    pub keys: Vec<String>,
    pub marks: Vec<String>,
}
#[derive(Clone, Debug, Serialize)]
pub struct Report {
    pub outcome: String,
    pub sha256: Option<String>,
    pub source_sha256: Option<String>,
    pub generated_at: Option<String>,
    pub inserted: usize,
    pub updated: usize,
    pub task_rows_written: usize,
    pub changes: Vec<Change>,
    pub rejects: Vec<Reject>,
    pub sealed_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
}
impl Default for Report {
    fn default() -> Self {
        Self {
            outcome: "applied".into(),
            sha256: None,
            source_sha256: None,
            generated_at: None,
            inserted: 0,
            updated: 0,
            task_rows_written: 0,
            changes: Vec::new(),
            rejects: Vec::new(),
            sealed_sha256: None,
            refused: None,
        }
    }
}
impl Report {
    pub fn rejected(rejects: Vec<Reject>) -> Self {
        Self {
            outcome: "rejected".into(),
            rejects,
            ..Self::default()
        }
    }
    pub fn refused(reason: &str) -> Self {
        Self {
            outcome: "refused".into(),
            refused: Some(reason.into()),
            ..Self::default()
        }
    }
    pub fn exit_code(&self) -> i32 {
        match self.outcome.as_str() {
            "rejected" => 1,
            "refused" => 2,
            _ => 0,
        }
    }
}
pub struct Ledger {
    pub raw: Vec<u8>,
    pub value: Value,
    pub sha256: String,
    pub generated_at: String,
    pub time: DateTime<FixedOffset>,
    pub tasks: Vec<Value>,
}
pub fn id(row: &Value) -> &str {
    row["id"].as_str().unwrap_or("-")
}
// Value equality ignores object key order; canonical text deliberately does not.
#[allow(clippy::cmp_owned)]
pub fn same(a: &Value, b: &Value) -> bool {
    a.to_string() == b.to_string()
}
impl Ledger {
    pub fn parse(bytes: &[u8]) -> Result<Self, Report> {
        let value = strict::parse(bytes)
            .map_err(|reason| Report::rejected(vec![Reject::new("-", reason)]))?;
        if !value.is_object() {
            return Err(Report::rejected(vec![Reject::new("-", "parse")]));
        }
        if value["schema_version"].as_u64() != Some(1) {
            return Err(Report::rejected(vec![Reject::new("-", "schema_version")]));
        }
        let Some(tasks) = value["tasks"].as_array().cloned() else {
            return Err(Report::rejected(vec![Reject::new("-", "tasks")]));
        };
        let generated = value["generated_at"]
            .as_str()
            .ok_or_else(|| Report::rejected(vec![Reject::new("-", "generated_at")]))?;
        let time = DateTime::parse_from_rfc3339(generated)
            .map_err(|_| Report::rejected(vec![Reject::new("-", "generated_at")]))?;
        Ok(Self {
            raw: bytes.to_vec(),
            sha256: format!("{:x}", Sha256::digest(bytes)),
            generated_at: generated.into(),
            time,
            value,
            tasks,
        })
    }
    pub fn base_report(&self) -> Report {
        Report {
            sha256: Some(self.sha256.clone()),
            generated_at: Some(self.generated_at.clone()),
            ..Report::default()
        }
    }
    pub fn structural_rejects(&self) -> Vec<Reject> {
        let mut rejects = Vec::new();
        let mut ids = HashSet::new();
        for row in &self.tasks {
            let name = id(row);
            if !row.is_object() {
                rejects.push(Reject::new("-", "row"));
                continue;
            }
            if name.is_empty() || !row["id"].is_string() {
                rejects.push(Reject::new(name, "id_empty"));
            } else {
                let valid = name.split_once(':').is_some_and(|(p, s)| {
                    ["task", "queue", "timer", "stream"].contains(&p)
                        && !s.is_empty()
                        && !s.chars().any(char::is_whitespace)
                });
                if !valid {
                    rejects.push(Reject::new(name, "id_prefix"));
                }
                if !ids.insert(name.to_owned()) {
                    rejects.push(Reject::new(name, "dup_id"));
                }
            }
            let known = [
                "id",
                "project",
                "status",
                "owner",
                "title",
                "next_action",
                "source_refs",
                "due_at",
                "interval_seconds",
                "execution_owner",
                "archive",
                "depends_on",
                "capacity_provider",
                "legacy_status",
                "legacy_stream",
                "sender",
                "step_back",
                "fence",
            ];
            for key in row.as_object().unwrap().keys() {
                let normalized: String = key
                    .bytes()
                    .filter(u8::is_ascii_alphanumeric)
                    .map(|b| b.to_ascii_lowercase() as char)
                    .collect();
                let looks_known = known.iter().any(|known| {
                    known
                        .bytes()
                        .filter(u8::is_ascii_alphanumeric)
                        .map(|b| b.to_ascii_lowercase() as char)
                        .eq(normalized.chars())
                });
                if !known.contains(&key.as_str())
                    && (!key.is_ascii() || looks_known || normalized.contains("fence"))
                {
                    rejects.push(Reject::field(name, "near_miss_key", key));
                }
            }
            if row["owner"].as_str().is_none_or(|s| s.is_empty()) {
                rejects.push(Reject::new(name, "owner_empty"));
            }
            if row["status"].as_str().is_none_or(|s| {
                !["active", "ready", "paused", "monitoring", "done", "blocked"].contains(&s)
            }) {
                rejects.push(Reject::new(name, "status_unknown"));
            }
            if let Some(due) = row.get("due_at").filter(|v| !v.is_null())
                && due
                    .as_str()
                    .is_none_or(|s| DateTime::parse_from_rfc3339(s).is_err())
            {
                rejects.push(Reject::new(name, "due_at"));
            }
            if let Some(interval) = row.get("interval_seconds").filter(|v| !v.is_null())
                && interval.as_number().is_none_or(|number| {
                    let text = number.to_string();
                    text == "0" || !text.bytes().all(|b| b.is_ascii_digit())
                })
            {
                rejects.push(Reject::new(name, "interval_seconds"));
            }
            if row["source_refs"]
                .as_array()
                .is_none_or(|a| a.iter().any(|v| !v.is_string()))
            {
                rejects.push(Reject::new(name, "source_refs"));
            }
            if let Some(dependencies) = row.get("depends_on")
                && dependencies
                    .as_array()
                    .is_none_or(|ids| ids.iter().any(|id| id.as_str().is_none_or(str::is_empty)))
            {
                rejects.push(Reject::new(name, "depends_on"));
            }
            if let Some(provider) = row.get("capacity_provider")
                && !matches!(
                    provider.as_str(),
                    Some("codex" | "claude" | "pro" | "xhigh")
                )
            {
                rejects.push(Reject::new(name, "capacity_provider"));
            }
            if let Some(fence) = row.get("fence") {
                if !fence_valid(fence) {
                    rejects.push(Reject::new(name, "fence_shape"));
                }
                if row["status"] == "ready" {
                    rejects.push(Reject::new(name, "fence_ready"));
                }
            }
        }
        rejects
    }
}
pub fn fence_valid(fence: &Value) -> bool {
    fence.as_object().is_some_and(|o| {
        o.len() == 3
            && ["provider", "delivery", "receipt_ref"].iter().all(|k| {
                o.get(*k)
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
            })
            && matches!(fence["delivery"].as_str(), Some("accepted" | "uncertain"))
    })
}
pub fn diff(previous: &Ledger, next: &Ledger) -> Result<Report, Report> {
    let mut rejects = previous.structural_rejects();
    rejects.extend(next.structural_rejects());
    if !rejects.is_empty() {
        return Err(Report {
            rejects,
            outcome: "rejected".into(),
            ..next.base_report()
        });
    }
    if previous.sha256 == next.sha256 {
        return Ok(Report {
            outcome: "noop".into(),
            ..next.base_report()
        });
    }
    if next.time <= previous.time {
        return Err(Report {
            outcome: "refused".into(),
            refused: Some("stale_ledger".into()),
            ..next.base_report()
        });
    }
    let old: BTreeMap<_, _> = previous.tasks.iter().map(|r| (id(r), r)).collect();
    let new: BTreeMap<_, _> = next.tasks.iter().map(|r| (id(r), r)).collect();
    for name in old.keys() {
        if !new.contains_key(name) {
            rejects.push(Reject::new(*name, "task_disappeared"));
        }
    }
    let mut report = next.base_report();
    for (name, row) in &new {
        let Some(before) = old.get(name) else {
            report.inserted += 1;
            report.changes.push(Change {
                id: (*name).into(),
                keys: row.as_object().unwrap().keys().cloned().collect(),
                marks: vec!["inserted".into()],
            });
            continue;
        };
        if same(before, row) {
            continue;
        }
        if before.get("fence").is_some() && before.get("fence") != row.get("fence") {
            let old_ref = before.pointer("/fence/receipt_ref").and_then(Value::as_str);
            let new_ref = row.pointer("/fence/receipt_ref").and_then(Value::as_str);
            if new_ref.is_none() || new_ref == old_ref {
                rejects.push(Reject::new(*name, "fence_cleared"));
            }
        }
        report.updated += 1;
        let a = before.as_object().unwrap();
        let b = row.as_object().unwrap();
        let keys: BTreeSet<_> = a.keys().chain(b.keys()).cloned().collect();
        let changed: Vec<_> = keys
            .into_iter()
            .filter(|k| match (a.get(k), b.get(k)) {
                (Some(a), Some(b)) => !same(a, b),
                _ => true,
            })
            .collect();
        let mut marks = Vec::new();
        for (field, mark) in [
            ("owner", "owner_changed"),
            ("status", "status_changed"),
            ("fence", "fence_changed"),
        ] {
            if before.get(field) != row.get(field) {
                marks.push(mark.into());
            }
        }
        if changed.is_empty() {
            marks.push("key_order".into());
        }
        report.changes.push(Change {
            id: (*name).into(),
            keys: changed,
            marks,
        });
    }
    if !rejects.is_empty() {
        return Err(Report {
            outcome: "rejected".into(),
            rejects,
            ..report
        });
    }
    Ok(report)
}
pub fn initial(ledger: &Ledger) -> Report {
    let mut report = ledger.base_report();
    report.inserted = ledger.tasks.len();
    report.changes = ledger
        .tasks
        .iter()
        .map(|r| Change {
            id: id(r).into(),
            keys: r
                .as_object()
                .map(|o| o.keys().cloned().collect())
                .unwrap_or_default(),
            marks: vec!["inserted".into()],
        })
        .collect();
    report
}

mod archive;
pub use archive::{ArchiveManifest, apply_archive, archived, plan_archive, try_archive_offline};
