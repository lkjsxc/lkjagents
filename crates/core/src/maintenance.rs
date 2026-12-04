use super::{Core, Error, Result, hash, stamp};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};

impl Core {
    pub(crate) fn lift_rest(&mut self, held: bool) -> Result<bool> {
        let ms = self.clock.now_ms();
        let tx = self
            .receipt
            .database_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let text: Option<String> = tx
            .query_row(
                "SELECT value FROM meta WHERE key='snapshot:capacity.json'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let Some(text) = text else {
            return Ok(false);
        };
        let mut value: Value =
            serde_json::from_str(&text).map_err(|_| Error::from("capacity_state"))?;
        if value["paused"] != true {
            return Ok(false);
        }
        let until = value["paused_until"]
            .as_f64()
            .filter(|n| n.is_finite() && *n >= 0.);
        if held || until.is_none_or(|at| at * 1000. > ms as f64) {
            return Ok(true);
        }
        let identity = hash(&json!([value["paused_until"], value["paused_reason"]]).to_string());
        let id = format!("rest-lift:{identity}");
        let reason = value["paused_reason"].as_str().unwrap_or("Claude limit");
        let body = format!("Rest over ({reason} has reset): resume normal work and fill capacity.");
        let at = stamp(ms)?;
        let mail = json!({"id":id,"from":"crew-keep","to":"lead","text":body,"admitted_at":at});
        tx.execute("INSERT INTO mail(id,recipient,row,body_hash,delivery) VALUES(?,'lead',?,?,'admitted') ON CONFLICT DO NOTHING",
            params![id,mail.to_string(),hash(&body)])?;
        value["paused"] = false.into();
        value
            .as_object_mut()
            .ok_or_else(|| Error::from("capacity_state"))?
            .remove("paused_until");
        value.as_object_mut().unwrap().remove("paused_reason");
        tx.execute(
            "UPDATE meta SET value=? WHERE key='snapshot:capacity.json'",
            [value.to_string()],
        )?;
        crew_store::mail::alarm_once(
            &tx,
            &format!("rest-lift-event:{identity}"),
            "rest_lift",
            &json!({"mail_id":id}),
            &at,
        )?;
        tx.commit()?;
        Ok(false)
    }
}
