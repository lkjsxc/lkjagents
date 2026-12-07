//! Provider availability is not a receipt or process-lifetime transition.
//! The holder writes a bounded, atomic observation before any local recycle;
//! Core can consume it even if the holder has already exited.
use crate::{
    Core, Error, Result,
    commands::{meta, post, put_meta},
    hash, stamp,
};
use crew_session::LaunchSpec;
use rusqlite::{Connection, TransactionBehavior};
use serde_json::{Value, json};
use std::{fs::OpenOptions, io::Read, os::unix::fs::OpenOptionsExt};

fn key(native: &str) -> String {
    format!("native-auth:{native}")
}

fn observation(spec: &LaunchSpec, now: i64) -> Option<Value> {
    let path = spec.endpoint.parent()?.join("auth-state.json");
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(4097).read_to_end(&mut bytes).ok()?;
    if bytes.len() > 4096 {
        return None;
    }
    let row: Value = serde_json::from_slice(&bytes).ok()?;
    let at = row["at_ms"].as_i64()?;
    if row["native_id"] != spec.native_id
        || row["generation"] != spec.generation
        || row["provider"] != spec.provider
        || !matches!(spec.provider.as_str(), "claude" | "codex")
        || !(0..=now).contains(&at)
        || !row["boundary"]
            .as_str()
            .is_some_and(|s| !s.is_empty() && s.len() < 128)
        || !matches!(
            row["reason"].as_str(),
            Some(
                "oauth_token_revoked"
                    | "oauth_token_expired"
                    | "login_required"
                    | "provider_authentication_failed"
                    | "provider_authorization_failed"
            )
        )
        || match row["state"].as_str() {
            Some("failed") => false,
            Some("recovered") => !row["recovered_at_ms"]
                .as_i64()
                .is_some_and(|ms| (at..=now).contains(&ms)),
            _ => true,
        }
    {
        return None;
    }
    Some(row)
}

pub(crate) fn failure(db: &Connection, native: &str) -> Result<Option<Value>> {
    let row = meta(db, &key(native), Value::Null)?;
    Ok((row["state"] == "failed").then_some(row))
}

/// Host identity is an inode/stat witness, never the credential contents.
pub(crate) fn claude_credential_identity() -> Value {
    use std::os::unix::fs::MetadataExt;
    if let Ok(file) = std::fs::symlink_metadata("/home/agent/.claude/.credentials.json")
        && file.is_file()
    {
        return json!([file.dev(), file.ino(), file.mtime(), file.mtime_nsec()]);
    }
    Value::Null
}

pub(crate) fn wake_allowed(db: &Connection, spec: &LaunchSpec, identity: &Value) -> Result<bool> {
    let Some(row) = failure(db, &spec.native_id)? else {
        return Ok(true);
    };
    // A changed host login allows the bridge to recycle its projection;
    // recovery is recorded only after a subsequent successful turn.
    Ok(spec.claude_included() && !identity.is_null() && *identity != row["credential_identity"])
}

impl Core {
    pub(crate) fn observe_native_auth(&mut self, now: i64) -> Result<()> {
        // Only the currently routed generation is eligible. A holder exit
        // does not delete its route, but a replacement or close supersedes it.
        let specs: Vec<String> = {
            let mut q = self.receipt.database().prepare(
                "SELECT s.spec FROM sessions s JOIN mail_routes r
                 ON r.native_id=s.native_id AND r.recipient=s.recipient
                 WHERE s.state IN ('running','dead')",
            )?;
            q.query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        for raw in specs {
            let spec: LaunchSpec =
                serde_json::from_str(&raw).map_err(|_| Error::from("stored_spec"))?;
            let Some(row) = observation(&spec, now) else {
                continue;
            };
            let key = key(&spec.native_id);
            if meta(self.receipt.database(), &key, Value::Null)? == row {
                continue;
            }
            let at = stamp(row["at_ms"].as_i64().unwrap())?;
            let reason = row["reason"].as_str().unwrap();
            let boundary = row["boundary"].as_str().unwrap();
            let workspace = if spec.claude_api() {
                spec.environment
                    .get("CREW_NATIVE_CONFIG")
                    .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                    .and_then(|config| config["workspace"].as_str().map(str::to_owned))
                    .unwrap_or_else(|| spec.cwd.display().to_string())
            } else {
                spec.cwd.display().to_string()
            };
            let id = format!(
                "native-auth:{}",
                hash(&format!(
                    "{}\0{}\0{}",
                    spec.native_id, spec.generation, boundary
                ))
            );
            let body = format!(
                "Native worker {}: {} ({}) in worktree {}. {}",
                spec.recipient,
                reason,
                spec.provider,
                workspace,
                if row["state"] == "recovered" {
                    "A later turn succeeded."
                } else {
                    "Provider input is parked until credentials change or the seat is replaced."
                }
            );
            let tx = self
                .receipt
                .database_mut()
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            post(
                &tx,
                &id,
                "lead",
                "crew-core",
                &body,
                &at,
                crew_store::mail::Kind::Blocked,
            )?;
            crew_store::mail::alarm_once(
                &tx,
                &format!("alarm:{id}"),
                "native_auth_failed",
                &json!({"name":spec.recipient,"native_id":spec.native_id,"generation":spec.generation,
                        "reason":reason,"worktree":workspace}),
                &at,
            )?;
            put_meta(&tx, &key, &row)?;
            tx.commit()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crew_store::clock::Clock;
    use rusqlite::params;
    use std::fs;

    #[test]
    fn bound_auth_episode_is_durable_not_a_receipt_and_clears_only_on_success() {
        const NOW: i64 = 1_700_000_000_000;
        let state = std::env::temp_dir().join(format!("crew-native-auth-{}", std::process::id()));
        fs::create_dir(&state).unwrap();
        let control = state.join("control");
        fs::create_dir(&control).unwrap();
        let endpoint = control.join("input.sock");
        let workspace = state.join("worktree");
        let root = state.join("records");
        let spec = json!({"recipient":"worker","native_id":"n1","generation":"g1",
            "provider":"claude","model":"claude-opus-5-5","mode":"bypassPermissions",
            "cwd":workspace,"endpoint":endpoint,"record_root":root,"executable":"/bin/false",
            "argv":[],"environment":{"CREW_NATIVE_CONFIG":"{\"included\":true}"},"unit":"fixture.service"});
        let clock = Clock::manual(NOW);
        let mut core = Core::open(&state, clock.clone()).unwrap();
        let db = core.receipt.database();
        db.execute(
            "INSERT INTO sessions(native_id,spec,state,recipient,generation,endpoint,record_root)
                    VALUES('n1',?,'dead','worker','g1',?,?)",
            params![spec.to_string(), endpoint.to_str(), root.to_str()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO mail_routes(recipient,native_id,endpoint) VALUES('worker','n1',?)",
            [endpoint.to_str()],
        )
        .unwrap();
        let marker = control.join("auth-state.json");
        let mut row = json!({"native_id":"n1","generation":"foreign","provider":"claude",
            "boundary":"b1","state":"failed","reason":"oauth_token_revoked","at_ms":NOW,
            "credential_identity":[1,2,3,4]});
        fs::write(&marker, row.to_string()).unwrap();
        core.observe_native_auth(NOW).unwrap();
        assert!(failure(core.receipt.database(), "n1").unwrap().is_none());
        row["generation"] = json!("g1");
        fs::write(&marker, row.to_string()).unwrap();
        core.observe_native_auth(NOW).unwrap();
        core.observe_native_auth(NOW).unwrap();
        assert_eq!(core.status().unwrap()["sessions"][0]["state"], "failed");
        let launch: LaunchSpec = serde_json::from_value(spec).unwrap();
        assert!(!wake_allowed(core.receipt.database(), &launch, &json!([1, 2, 3, 4])).unwrap());
        assert!(!wake_allowed(core.receipt.database(), &launch, &Value::Null).unwrap());
        assert!(wake_allowed(core.receipt.database(), &launch, &json!([1, 2, 3, 5])).unwrap());

        assert_eq!(
            core.status().unwrap()["native_failures"],
            json!([{"name":"worker","outcome":"oauth_token_revoked"}])
        );
        let mail: String = core.receipt.database().query_row(
            "SELECT row FROM mail WHERE recipient='lead' AND id LIKE 'native-auth:%' AND delivery='admitted'",
            [], |r| r.get(0)).unwrap();
        assert!(
            mail.contains("oauth_token_revoked")
                && mail.contains("worker")
                && mail.contains(workspace.to_str().unwrap())
        );
        drop(core);
        let mut core = Core::open(&state, clock).unwrap();
        core.observe_native_auth(NOW).unwrap();
        assert_eq!(core.status().unwrap()["sessions"][0]["state"], "failed");
        core.receipt
            .database()
            .execute(
                "UPDATE sessions SET state='running' WHERE native_id='n1'",
                [],
            )
            .unwrap();
        row["state"] = json!("recovered");
        row["recovered_at_ms"] = json!(NOW);
        fs::write(&marker, row.to_string()).unwrap();
        core.observe_native_auth(NOW).unwrap();
        assert_eq!(core.status().unwrap()["sessions"][0]["state"], "running");
        assert!(wake_allowed(core.receipt.database(), &launch, &Value::Null).unwrap());
        assert_eq!(core.status().unwrap()["native_failures"], json!([]));
        for query in [
            "SELECT count(*) FROM mail WHERE id LIKE 'native-auth:%'",
            "SELECT count(*) FROM events WHERE kind='native_auth_failed'",
        ] {
            assert_eq!(
                core.receipt
                    .database()
                    .query_row(query, [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                1
            );
        }
        assert_eq!(
            core.receipt
                .database()
                .query_row("SELECT count(*) FROM turn_completions", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
        drop(core);
        fs::remove_dir_all(state).unwrap();
    }
}
