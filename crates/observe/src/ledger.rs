//! One accepted Ledger revision shared by file and SQLite observation.
use crate::inventory::{HandleIndex, display_name, label, marked, preview, valid_handle};
use crew_web::dto::{Failure, LedgerOwners, LedgerRead, Snapshot};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub(crate) const STATUSES: [&str; 7] = [
    "active",
    "ready",
    "paused",
    "monitoring",
    "blocked",
    "done",
    "other",
];

#[derive(Clone)]
pub(crate) struct Task {
    pub value: Value,
    pub wire: String,
    pub rev: u64,
    pub key: String,
    pub owner: String,
    pub status: &'static str,
}

struct Owner {
    key: String,
    count: u64,
}

#[derive(Default)]
pub(crate) struct Ledger {
    pub rev: u64,
    pub metadata: Value,
    pub tasks: BTreeMap<String, Task>,
    pub counts: BTreeMap<String, u64>,
    source: Option<String>,
    ids: HandleIndex,
    owner_names: HandleIndex,
    owners: BTreeMap<Option<String>, Owner>,
}

fn status(value: &Value) -> &'static str {
    STATUSES[..6]
        .iter()
        .copied()
        .find(|s| value.as_str() == Some(*s))
        .unwrap_or("other")
}

fn owner_entry(key: &str, value: Option<&str>, count: u64) -> Value {
    let (label, shortened) = label(value);
    let mut entry = json!({"key":key,"label":label,"count":count});
    if shortened {
        entry["bytes"] = value.map_or(0, str::len).into();
    }
    entry
}

impl Ledger {
    /// Build every per-domain index and check distinct values before publishing a cut.
    /// The old accepted cut survives any malformed row or handle collision.
    pub fn replace(&mut self, value: &Value) -> Result<bool, String> {
        let rows = value
            .get("tasks")
            .and_then(Value::as_array)
            .ok_or("ledger tasks is not an array")?;
        let source = value.to_string();
        if self.source.as_deref() == Some(source.as_str()) {
            return Ok(false);
        }
        let rev = self.rev.checked_add(1).ok_or("ledger revision exhausted")?;
        let mut ids = HandleIndex::default();
        let mut owner_names = HandleIndex::default();
        let mut status_names = HandleIndex::default();
        let mut project_names = HandleIndex::default();
        let mut stream_names = HandleIndex::default();
        let mut tasks = BTreeMap::new();
        let mut owners = BTreeMap::<Option<String>, Owner>::new();
        let mut counts: BTreeMap<String, u64> = STATUSES.iter().map(|s| ((*s).into(), 0)).collect();
        for row in rows {
            let id = row
                .get("id")
                .and_then(Value::as_str)
                .ok_or("ledger task ID is not a string")?;
            let key = ids.insert(Some(id))?;
            let owner_value = row["owner"].as_str();
            let owner = owner_names.insert(owner_value)?;
            status_names.insert(row["status"].as_str())?;
            project_names.insert(row["project"].as_str())?;
            if id.starts_with("queue:") {
                stream_names.insert(row["legacy_stream"].as_str())?;
            }
            let bucket = status(&row["status"]);
            *counts.get_mut(bucket).expect("fixed status") += 1;
            owners
                .entry(owner_value.map(str::to_owned))
                .or_insert_with(|| Owner {
                    key: owner.clone(),
                    count: 0,
                })
                .count += 1;
            let wire = row.to_string();
            let task_rev = self
                .tasks
                .get(id)
                .filter(|old| old.wire == wire)
                .map_or(rev, |old| old.rev);
            let task = Task {
                value: row.clone(),
                wire,
                rev: task_rev,
                key,
                owner,
                status: bucket,
            };
            if tasks.insert(id.to_owned(), task).is_some() {
                return Err("ledger task ID is duplicated".into());
            }
        }
        let mut metadata = value.clone();
        metadata
            .as_object_mut()
            .ok_or("ledger is not an object")?
            .remove("tasks");
        self.rev = rev;
        self.metadata = metadata;
        self.tasks = tasks;
        self.counts = counts;
        self.ids = ids;
        self.owner_names = owner_names;
        self.owners = owners;
        self.source = Some(source);
        Ok(true)
    }

    pub fn check_cut(
        &self,
        generation: &str,
        expected_generation: &str,
        rev: u64,
    ) -> Result<(), Failure> {
        if generation != expected_generation || self.rev != rev {
            return Err(Failure::new(409, "ledger changed")
                .with_field("generation", generation)
                .with_field("rev", self.rev));
        }
        Ok(())
    }

    pub fn read(&self, mut snapshot: Snapshot, query: &LedgerRead) -> Result<Snapshot, Failure> {
        if self.rev == 0 {
            return Err(Failure::new(503, "Ledger source is unavailable"));
        }
        if query.limit == 0
            || query.limit > 200
            || query
                .filter
                .status
                .as_ref()
                .is_some_and(|s| !STATUSES.contains(&s.as_str()))
        {
            return Err(Failure::new(400, "invalid Ledger query"));
        }
        let owner = self.owner_filter(query.filter.owner.as_deref())?;
        if let Some(page) = &query.page {
            if !valid_handle(&page.after) {
                return Err(Failure::new(400, "invalid task cursor"));
            }
            self.check_cut(&snapshot.generation, &page.generation, page.rev)?;
        }
        let matching: Vec<_> = self
            .tasks
            .values()
            .filter(|task| {
                query
                    .filter
                    .status
                    .as_deref()
                    .is_none_or(|s| task.status == s)
                    && query
                        .filter
                        .owner
                        .as_deref()
                        .is_none_or(|o| task.owner == o)
            })
            .collect();
        let start = match &query.page {
            None => 0,
            Some(page) => matching
                .iter()
                .position(|task| task.key == page.after)
                .map(|n| n + 1)
                .ok_or_else(|| Failure::new(400, "task cursor is outside this filter"))?,
        };
        snapshot.data = json!({
            "rev":self.rev,
            "schema_version":marked(&self.metadata["schema_version"], 256),
            "generated_at":marked(&self.metadata["generated_at"], 256),
            "cutover":marked(&self.metadata["cutover"], 4096),
            "total":self.tasks.len(),
            "counts_by_status":self.counts,
            "owners":self.owner_head(),
            "filter":{"status":query.filter.status,"owner":owner},
            "matched":matching.len(),"tasks":[],"next":null
        });
        let mut rows = matching
            .iter()
            .skip(start)
            .take(query.limit)
            .map(|task| project(task))
            .collect::<Result<Vec<_>, _>>()?;
        let mut sizes: Vec<_> = rows.iter().map(|row| row.to_string().len()).collect();
        let mut row_bytes: usize = sizes.iter().sum();
        loop {
            snapshot.data["next"] = if start + rows.len() < matching.len() {
                rows.last()
                    .ok_or_else(|| Failure::new(500, "Ledger page made no progress"))?["key"]
                    .clone()
            } else {
                Value::Null
            };
            let head = serde_json::to_vec(&snapshot)
                .expect("Ledger snapshot")
                .len();
            if head > 65_024 {
                return Err(Failure::new(500, "Ledger head budget exceeded"));
            }
            if head + row_bytes + rows.len().saturating_sub(1) <= 262_144 {
                break;
            }
            rows.pop()
                .ok_or_else(|| Failure::new(500, "Ledger page budget exceeded"))?;
            row_bytes -= sizes.pop().expect("parallel row sizes");
        }
        let floor = (matching.len() - start).min(query.limit).min(12);
        if rows.len() < floor {
            return Err(Failure::new(500, "Ledger page floor violated"));
        }
        snapshot.data["tasks"] = rows.into();
        if serde_json::to_vec(&snapshot)
            .expect("Ledger snapshot")
            .len()
            > 262_144
        {
            return Err(Failure::new(500, "Ledger body budget exceeded"));
        }
        Ok(snapshot)
    }

    pub fn owner_filter(&self, key: Option<&str>) -> Result<Value, Failure> {
        let Some(key) = key else {
            return Ok(Value::Null);
        };
        if !valid_handle(key) {
            return Err(Failure::new(400, "invalid owner handle"));
        }
        if let Some(value) = self.owner_names.get(key) {
            let group = self.owners.get(value).expect("indexed owner");
            return Ok(owner_entry(key, value.as_deref(), group.count));
        }
        Ok(owner_entry(key, (!key.starts_with('~')).then_some(key), 0))
    }

    pub fn owner_head(&self) -> Value {
        let page = self
            .owner_window(None, None, 100)
            .expect("unfiltered owner head");
        json!({"groups":page["groups"],"values":page["values"],"next":page["next"]})
    }

    fn owner_window(
        &self,
        query: Option<&str>,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Value, Failure> {
        if limit == 0 || limit > 200 || query.is_some_and(|q| q.len() > 128) {
            return Err(Failure::new(400, "invalid owner page query"));
        }
        if after.is_some_and(|key| !valid_handle(key)) {
            return Err(Failure::new(400, "invalid owner cursor"));
        }
        let query = query.map(str::to_ascii_lowercase);
        let matching: Vec<_> = self
            .owners
            .iter()
            .filter(|(value, _)| {
                query.as_ref().is_none_or(|q| {
                    value
                        .as_ref()
                        .is_some_and(|v| v.to_ascii_lowercase().contains(q))
                })
            })
            .collect();
        let start = match after {
            None => 0,
            Some(key) => matching
                .iter()
                .position(|(_, owner)| owner.key == key)
                .map(|n| n + 1)
                .ok_or_else(|| Failure::new(400, "owner cursor is outside this search"))?,
        };
        let selected: Vec<_> = matching.iter().skip(start).take(limit).collect();
        let next = (start + selected.len() < matching.len())
            .then(|| selected.last().expect("nonempty owner page").1.key.clone());
        let values: Vec<_> = selected
            .iter()
            .map(|(value, owner)| owner_entry(&owner.key, value.as_deref(), owner.count))
            .collect();
        Ok(
            json!({"rev":self.rev,"groups":self.owners.len(),"matched_groups":matching.len(),
            "values":values,"next":next}),
        )
    }

    pub fn owner_page(&self, generation: &str, query: &LedgerOwners) -> Result<Value, Failure> {
        if self.rev == 0 {
            return Err(Failure::new(503, "Ledger source is unavailable"));
        }
        if query.limit == 0
            || query.limit > 200
            || query.query.as_ref().is_some_and(|q| q.len() > 128)
            || query.after.as_ref().is_some_and(|key| !valid_handle(key))
        {
            return Err(Failure::new(400, "invalid owner page query"));
        }
        self.check_cut(generation, &query.generation, query.rev)?;
        let page =
            self.owner_window(query.query.as_deref(), query.after.as_deref(), query.limit)?;
        if page.to_string().len() > 68 * 1024 {
            return Err(Failure::new(500, "owner page budget exceeded"));
        }
        Ok(page)
    }

    /// Items use the current cut and the row's last-change revision. A handle never
    /// indexes an unchecked or caller-supplied source name.
    pub fn task(&self, key: &str) -> Result<&Task, Failure> {
        if !valid_handle(key) {
            return Err(Failure::new(400, "invalid task handle"));
        }
        if self.rev == 0 {
            return Err(Failure::new(503, "Ledger source is unavailable"));
        }
        let missing = || Failure::new(404, "This task is no longer in the ledger.");
        let id = self
            .ids
            .get(key)
            .and_then(Option::as_deref)
            .ok_or_else(missing)?;
        self.tasks.get(id).ok_or_else(missing)
    }

    pub fn item(&self, generation: &str, key: &str) -> Result<Value, Failure> {
        let row = self.task(key)?;
        let bytes = row.wire.len();
        let too_large = |wire_bytes: usize| {
            Failure::new(
                413,
                format!(
                    "This task is {} MB; the browser limit is 8 MB.",
                    wire_bytes.div_ceil(1024 * 1024)
                ),
            )
            .with_field("bytes", bytes)
        };
        if bytes > crate::files::ITEM_LIMIT {
            return Err(too_large(bytes));
        }
        let item = json!({"generation":generation,"ledger_rev":self.rev,"key":key,"rev":row.rev,
            "task":row.value,"bytes":bytes,"truncated":false});
        let size = item.to_string().len();
        if size > crate::files::ITEM_LIMIT {
            return Err(too_large(size));
        }
        Ok(item)
    }
}

const ROW_LIMIT: usize = 16_384;
const SUMMARY_FIELDS: [&str; 10] = [
    "id",
    "owner",
    "status",
    "project",
    "title",
    "next_action",
    "resume_when",
    "due_at",
    "interval_seconds",
    "source_refs",
];
const TRUNCATION_RESERVE: [&str; 11] = [
    "id",
    "owner",
    "status",
    "project",
    "due_at",
    "interval_seconds",
    "title",
    "next_action",
    "resume_when",
    "source_refs",
    "other_fields",
];

fn project(task: &Task) -> Result<Value, Failure> {
    let mut shortened = Vec::new();
    let mut row = json!({"key":task.key,"id":null,"rev":task.rev,"owner":null,
        "status":null,"project":null,"title":null,"next_action":null,"resume_when":null,
        "due_at":null,"interval_seconds":null,"source_refs":null,
        "bytes":task.wire.len(),"truncated":TRUNCATION_RESERVE});
    for field in ["id", "owner", "status", "project"] {
        let (value, cut) = display_name(task.value[field].as_str());
        row[field] = value;
        if cut {
            shortened.push(field);
        }
    }
    for (field, limit) in [("due_at", 96), ("interval_seconds", 64)] {
        let (value, cut) = preview(&task.value[field], limit);
        row[field] = value;
        if cut {
            shortened.push(field);
        }
    }
    // The fixed fields, every possible truncation marker, and wire display suffixes
    // fit this reserve, leaving at least 15,104 encoded bytes to the four text fields.
    if row.to_string().len() > 1280 {
        return Err(Failure::new(500, "Ledger fixed row budget exceeded"));
    }
    for field in ["title", "next_action", "resume_when", "source_refs"] {
        let available = ROW_LIMIT - row.to_string().len() + row[field].to_string().len();
        let (value, cut) = preview(&task.value[field], available);
        row[field] = value;
        if cut {
            shortened.push(field);
        }
    }
    // Extension field names are source-controlled too: one bounded marker covers
    // oversized fields outside the summary projection, never a list of raw names.
    if task.wire.len() > ROW_LIMIT
        && task
            .value
            .as_object()
            .is_some_and(|o| o.keys().any(|key| !SUMMARY_FIELDS.contains(&key.as_str())))
    {
        shortened.push("other_fields");
    }
    row["truncated"] = json!(shortened);
    if row.to_string().len() > ROW_LIMIT {
        return Err(Failure::new(500, "Ledger row budget exceeded"));
    }
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crew_web::dto::{Config, InventoryPage, LedgerFilter, SourceState};
    use std::sync::Arc;

    const GENERATION: &str = "0123456789abcdef";

    fn envelope() -> Snapshot {
        Snapshot {
            generation: GENERATION.into(),
            seq: u64::MAX,
            taken_at: "2026-11-23T08:00:00.000Z".into(),
            view: "ledger".into(),
            name: None,
            sources: BTreeMap::from([(
                "ledger".into(),
                SourceState {
                    label: "task-ledger.json".into(),
                    state: "malformed".into(),
                    read_at: Some("2026-11-23T08:00:00.000Z".into()),
                    changed_at: Some("2026-11-23T08:00:00.000Z".into()),
                    error: Some(crate::inventory::prefix(
                        &"\\n\\\"日本語".repeat(1000),
                        1024,
                    )),
                },
            )]),
            data: Value::Null,
        }
    }

    #[test]
    fn invalid_replacement_cannot_publish_partial_indexes_or_advance_revision() {
        let mut ledger = Ledger::default();
        let original =
            json!({"tasks":[{"id":"task:a","owner":"first","status":"ready","title":"old"}]});
        assert!(ledger.replace(&original).unwrap());
        assert!(!ledger.replace(&original).unwrap());
        let old = ledger.item(GENERATION, "task:a").unwrap();
        let invalid = json!({"tasks":[
            {"id":"task:a","owner":"unpublished","status":"ready","title":"new"},
            {"id":"task:a","owner":"second","status":"ready"}
        ]});
        assert!(ledger.replace(&invalid).is_err());
        assert_eq!(ledger.rev, 1);
        assert_eq!(ledger.item(GENERATION, "task:a").unwrap(), old);
        assert_eq!(
            ledger.owner_filter(Some("unpublished")).unwrap()["count"],
            0
        );

        let mut metadata_only = original.clone();
        metadata_only["generated_at"] = "new source metadata".into();
        assert!(ledger.replace(&metadata_only).unwrap());
        assert_eq!(ledger.rev, 2);
        assert_eq!(ledger.item(GENERATION, "task:a").unwrap()["rev"], 1);

        let reordered: Value = serde_json::from_str(
            r#"{"tasks":[{"title":"old","status":"ready","owner":"first","id":"task:a"}],"generated_at":"new source metadata"}"#,
        ).unwrap();
        assert!(ledger.replace(&reordered).unwrap());
        let item = ledger.item(GENERATION, "task:a").unwrap();
        assert_eq!(item["rev"], 3);
        assert_eq!(item["task"].to_string(), reordered["tasks"][0].to_string());
    }

    #[test]
    fn maximum_name_envelopes_keep_progress_and_select_an_owner_outside_the_head() {
        let mut ledger = Ledger {
            rev: u64::MAX - 1,
            ..Ledger::default()
        };
        let rows: Vec<_> = (0..101).map(|i| json!({
            "id":format!("task:{}{i:05}", "i".repeat(118)),
            "owner":if i == 100 { "z".repeat(17000) } else { format!("o{}{i:05}", "x".repeat(122)) },
            "status":"\\n\\\"日本語".repeat(1000),
            "project":"\\\"🙂".repeat(1000),
            "due_at":"\\n".repeat(1000),
            "interval_seconds":"\\\\".repeat(1000),
            "title":"\\\"日本語".repeat(10000),
            "next_action":"n".repeat(16384),
            "resume_when":"r".repeat(16384),
            "source_refs":["s".repeat(16384)]
        })).collect();
        let value = json!({"schema_version":"v".repeat(10000),"generated_at":"g".repeat(10000),
                           "cutover":{"status":"c".repeat(10000)},"tasks":rows});
        ledger.replace(&value).unwrap();
        let snapshot = ledger.read(envelope(), &LedgerRead::default()).unwrap();
        assert_eq!(snapshot.data["total"], 101);
        let tasks = snapshot.data["tasks"].as_array().unwrap();
        assert!(tasks.len() >= 12 && tasks.len() < 101);
        assert_eq!(snapshot.data["next"], tasks.last().unwrap()["key"]);
        assert!(tasks.iter().all(|row| row.to_string().len() <= 16_384));
        assert!(serde_json::to_vec(&snapshot).unwrap().len() <= 262_144);
        let mut head = snapshot.clone();
        head.data["tasks"] = json!([]);
        assert!(serde_json::to_vec(&head).unwrap().len() <= 65_024);
        assert_eq!(head.data["owners"]["values"].as_array().unwrap().len(), 100);

        let selected = crate::inventory::handle(Some(&"z".repeat(17000)));
        let query = LedgerRead {
            filter: LedgerFilter {
                status: None,
                owner: Some(selected.clone()),
            },
            ..LedgerRead::default()
        };
        let snapshot = ledger.read(envelope(), &query).unwrap();
        assert_eq!(snapshot.data["matched"], 1);
        assert_eq!(snapshot.data["filter"]["owner"]["key"], selected);
        assert_eq!(snapshot.data["filter"]["owner"]["count"], 1);
        assert!(snapshot.data["filter"].to_string().len() <= 512);

        let first = ledger
            .read(
                envelope(),
                &LedgerRead {
                    limit: 1,
                    ..LedgerRead::default()
                },
            )
            .unwrap();
        assert_eq!(first.data["tasks"].as_array().unwrap().len(), 1);
        let next = LedgerRead {
            page: Some(InventoryPage {
                after: first.data["next"].as_str().unwrap().into(),
                rev: ledger.rev,
                generation: GENERATION.into(),
            }),
            limit: 1,
            ..LedgerRead::default()
        };
        let second = ledger.read(envelope(), &next).unwrap();
        assert_ne!(
            first.data["tasks"][0]["key"],
            second.data["tasks"][0]["key"]
        );
        let mut changed = value.clone();
        changed["schema_version"] = json!(2);
        assert!(ledger.replace(&changed).is_err());
        assert_eq!(ledger.rev, u64::MAX);
    }

    #[test]
    fn source_error_text_is_clipped_before_the_full_envelope_is_built() {
        let config: Config = serde_json::from_value(json!({
            "listen":"127.0.0.1:0","state_dir":"/owned-fixture-unused",
            "allowed_hosts":[],"allowed_origins":[]
        }))
        .unwrap();
        let mut model = crate::model::Model::new(config, Arc::new(crew_web::hub::Hub::new()));
        model
            .ledger
            .replace(&json!({"tasks":[{"id":"task:a","owner":"first","status":"ready"}]}))
            .unwrap();
        let source = &mut model.docs.get_mut("ledger").unwrap().state;
        source.state = "malformed".into();
        source.error = Some("\\\"\\n日本語".repeat(10000));
        let snapshot = model.ledger_read(&LedgerRead::default()).unwrap();
        let error = snapshot.sources["ledger"].error.as_ref().unwrap();
        assert!(serde_json::to_string(error).unwrap().len() <= 1024);
        assert!(snapshot.sources["ledger"].error.as_ref().unwrap().len() < 10000);
        assert_eq!(snapshot.data["total"], 1);
        let mut envelope = snapshot.clone();
        envelope.data = json!({});
        assert!(serde_json::to_vec(&envelope).unwrap().len() <= 2048);
    }
}
