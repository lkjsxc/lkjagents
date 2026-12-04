//! The owner chat timeline: committed owner messages and concierge messages, each an
//! independent row ordered by the command journal sequence. Nothing pairs them.
use crate::{
    files::now,
    store_view::{connection, failure},
};
use crew_web::{
    dto::{Failure, Snapshot, SourceState},
    hub::Hub,
};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const POSTS: &str = "FROM commands c LEFT JOIN mail m ON m.id=json_extract(c.result,'$.mail_id')
    AND m.recipient='concierge' AND c.id GLOB 'owner-post:*'
    WHERE ((c.id GLOB 'owner-post:*' AND json_extract(c.body,'$.owner')=?1
      AND json_extract(c.result,'$.outcome')='owner_post_received' AND m.id IS NOT NULL)
    OR (c.id GLOB 'concierge-reply:*'
      AND json_extract(c.result,'$.outcome')='concierge_reply_recorded'))";

const PAGE_BUDGET: usize = 1536 * 1024;

pub(crate) struct OwnerPosts {
    root: PathBuf,
    owner: String,
    hub: Arc<Hub>,
    cut: Mutex<Cut>,
}

struct Cut {
    versions: BTreeMap<i64, [u8; 32]>,
    source: SourceState,
    announced: Option<Instant>,
}

impl OwnerPosts {
    pub(crate) fn new(root: PathBuf, owner: String, hub: Arc<Hub>) -> Self {
        Self {
            root,
            owner,
            hub,
            cut: Mutex::new(Cut {
                versions: BTreeMap::new(),
                source: SourceState::missing("crew.db/owner_posts"),
                announced: None,
            }),
        }
    }

    pub(crate) fn poll(&self) -> Result<(), Failure> {
        let mut cut = self.cut.lock().unwrap();
        match self.refresh(&mut cut) {
            Ok(()) => Ok(()),
            Err(error) => {
                if cut.source.state != "unavailable" {
                    cut.source.state = "unavailable".into();
                    cut.source.error = Some("store_unavailable".into());
                    self.publish_source(&mut cut);
                }
                Err(error)
            }
        }
    }

    fn refresh(&self, cut: &mut Cut) -> Result<(), Failure> {
        let mut db = connection(&self.root)?;
        let tx = db.transaction().map_err(failure)?;
        self.refresh_from(cut, &tx)
    }

    fn refresh_from(&self, cut: &mut Cut, db: &Connection) -> Result<(), Failure> {
        // Message words are immutable; only an owner message's read time changes.
        let versions: BTreeMap<_, _> = db
            .prepare(&format!("SELECT c.seq,m.read_at {POSTS}"))
            .map_err(failure)?
            .query_map([&self.owner], |row| {
                let id: i64 = row.get(0)?;
                let at: Option<String> = row.get(1)?;
                Ok((id, Sha256::digest(json!([at]).to_string()).into()))
            })
            .map_err(failure)?
            .collect::<rusqlite::Result<_>>()
            .map_err(failure)?;

        let changed: Vec<_> = versions
            .iter()
            .filter(|(id, version)| cut.versions.get(id) != Some(version))
            .map(|(id, _)| *id)
            .take(9)
            .collect();
        let replaced =
            changed.len() > 8 || cut.versions.keys().any(|id| !versions.contains_key(id));
        let updates = if replaced {
            Vec::new()
        } else {
            changed
                .into_iter()
                .map(|id| self.row(db, id))
                .collect::<Result<_, _>>()?
        };
        let at = now();
        let announce = cut.source.state != "ok"
            || replaced
            || !updates.is_empty()
            || cut
                .announced
                .is_none_or(|last| last.elapsed() >= Duration::from_secs(2));
        cut.source.state = "ok".into();
        cut.source.read_at = Some(at.clone());
        cut.source.error = None;
        if replaced || !updates.is_empty() {
            cut.source.changed_at = Some(at);
        }
        cut.versions = versions;
        if replaced {
            self.hub.replaced("posts");
        }
        for row in updates {
            self.hub
                .publish("posts", "upsert", &row["id"].to_string(), row);
        }
        if announce {
            self.publish_source(cut);
        }
        Ok(())
    }

    fn publish_source(&self, cut: &mut Cut) {
        self.hub
            .publish("posts", "status", "posts", json!(cut.source));
        cut.announced = Some(Instant::now());
    }

    pub(crate) fn snapshot(&self, before: Option<i64>, limit: usize) -> Result<Snapshot, Failure> {
        let mut cut = self.cut.lock().unwrap();
        let mut db = connection(&self.root)?;
        let tx = db.transaction().map_err(failure)?;
        if before.is_none() {
            // Publish this database cut before assigning its SSE cursor.
            self.refresh_from(&mut cut, &tx)?;
        }
        let total: i64 = tx
            .query_row(&format!("SELECT count(*) {POSTS}"), [&self.owner], |row| {
                row.get(0)
            })
            .map_err(failure)?;
        let sql = format!(
            "{} {POSTS} AND c.seq<?2 ORDER BY c.seq DESC LIMIT ?3",
            select_row()
        );
        let mut query = tx.prepare(&sql).map_err(failure)?;
        let rows = query
            .query_map(
                params![self.owner, before.unwrap_or(i64::MAX), limit as i64],
                post_row,
            )
            .map_err(failure)?;
        let mut page = Vec::new();
        let mut bytes = 0;
        for row in rows {
            let row = row.map_err(failure)?;
            bytes += row.to_string().len() + 1;
            if bytes > PAGE_BUDGET {
                if page.is_empty() {
                    return Err(Failure::new(413, "Post row exceeds the snapshot budget"));
                }
                break;
            }
            page.push(row);
        }
        page.reverse();
        Ok(Snapshot {
            generation: self.hub.generation.clone(),
            seq: self.hub.seq(),
            taken_at: now(),
            view: "posts".into(),
            name: None,
            sources: BTreeMap::from([("posts".into(), cut.source.clone())]),
            data: json!({"posts":page,"total":total}),
        })
    }

    pub(crate) fn item(&self, id: i64) -> Result<Value, Failure> {
        let mut db = connection(&self.root)?;
        let tx = db.transaction().map_err(failure)?;
        self.row(&tx, id)
    }

    fn row(&self, db: &Connection, id: i64) -> Result<Value, Failure> {
        db.query_row(
            &format!("{} {POSTS} AND c.seq=?2", select_row()),
            params![self.owner, id],
            post_row,
        )
        .optional()
        .map_err(failure)?
        .ok_or_else(|| Failure::new(404, "not found"))
    }
}

fn select_row() -> &'static str {
    "SELECT c.seq,CASE WHEN c.id GLOB 'owner-post:*' THEN 'owner' ELSE 'concierge' END,
        json_extract(c.body,'$.key'),json_extract(c.result,'$.at'),json_extract(c.body,'$.text'),m.read_at,json_extract(c.body,'$.attachments')"
}

fn post_row(row: &Row<'_>) -> rusqlite::Result<Value> {
    let from: String = row.get(1)?;
    let mut value = json!({
        "id":row.get::<_, i64>(0)?,
        "from":from,
        "key":row.get::<_, String>(2)?,
        "at":row.get::<_, String>(3)?,
        "text":row.get::<_, String>(4)?,
    });
    if from == "owner" {
        value["read_at"] = json!(row.get::<_, Option<String>>(5)?);
        if let Some(files) = row.get::<_, Option<String>>(6)? {
            value["attachments"] = serde_json::from_str(&files).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    6,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?;
        }
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::OwnerPosts;
    use crew_store::{Store, commands, owner_posts};
    use crew_web::hub::Hub;
    use serde_json::{Value, json};
    use std::{fs, path::Path, sync::Arc};

    /// Apply one admitted command the way the resident Core does.
    fn settle(state: &Path, id: &str, body: &Value) {
        commands::admit(state, id, body).unwrap();
        let mut db = Store::open(state).unwrap().connection;
        let tx = db.transaction().unwrap();
        let at = "2026-11-25T00:00:00.000Z";
        let mut result = if body["op"] == owner_posts::OPERATION {
            owner_posts::apply(&tx, state, id, body, at).unwrap()
        } else {
            owner_posts::apply_reply(&tx, id, body, at).unwrap()
        };
        result["request_id"] = json!(id);
        tx.execute(
            "UPDATE commands SET result=? WHERE id=?",
            [result.to_string(), id.to_owned()],
        )
        .unwrap();
        tx.commit().unwrap();
    }

    #[test]
    fn one_timeline_holds_independent_owner_and_concierge_messages() {
        let state = std::env::temp_dir().join(format!("crew-chat-view-{}", std::process::id()));
        let _ = fs::remove_dir_all(&state);
        fs::create_dir(&state).unwrap();
        let send = |who: &str, key: &str, text: &str| {
            let body = json!({"op":owner_posts::OPERATION,"owner":who,"key":key,"text":text});
            let id = format!(
                "owner-post:{:x}",
                <sha2::Sha256 as sha2::Digest>::digest(json!([who, key]).to_string())
            );
            settle(&state, &id, &body);
        };
        let owner = |key: &str, text: &str| send("owner-a", key, text);
        let reply = |key: &str, text: &str| {
            let (id, body) = owner_posts::reply_intent(key, text).unwrap();
            settle(&state, &id, &body);
        };
        owner("o1", "一つ目");
        owner("o2", "二つ目");
        reply("c1", "受け取りました");
        owner("o3", "三つ目");
        reply("c2", "別件です");
        // Another owner's message never appears in this owner's timeline.
        send("owner-b", "o9", "他人");
        Store::open(&state)
            .unwrap()
            .connection
            .execute(
                "UPDATE mail SET read_at='2026-11-25T00:00:01.000Z' WHERE id='owner-post-mail:1'",
                [],
            )
            .unwrap();

        let view = OwnerPosts::new(state.clone(), "owner-a".into(), Arc::new(Hub::new()));
        let snapshot = view.snapshot(None, 50).unwrap();
        let rows = snapshot.data["posts"].as_array().unwrap();
        let shape: Vec<_> = rows
            .iter()
            .map(|r| (r["from"].as_str().unwrap(), r["text"].as_str().unwrap()))
            .collect();
        assert_eq!(
            shape,
            [
                ("owner", "一つ目"),
                ("owner", "二つ目"),
                ("concierge", "受け取りました"),
                ("owner", "三つ目"),
                ("concierge", "別件です"),
            ]
        );
        assert_eq!(snapshot.data["total"], 5);
        assert_eq!(rows[0]["read_at"], "2026-11-25T00:00:01.000Z");
        assert!(rows[1]["read_at"].is_null());
        assert!(rows[2].get("read_at").is_none());
        for row in rows {
            assert!(row.get("reading").is_none() && row.get("closed").is_none());
        }
        let last = rows[4]["id"].as_i64().unwrap();
        let page = view.snapshot(Some(last), 2).unwrap();
        let older: Vec<_> = page.data["posts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].clone())
            .collect();
        assert_eq!(older, [rows[2]["id"].clone(), rows[3]["id"].clone()]);
        assert_eq!(view.item(rows[2]["id"].as_i64().unwrap()).unwrap(), rows[2]);
        assert_eq!(view.item(6).unwrap_err().status, 404);
        fs::remove_dir_all(&state).unwrap();
    }
}
