//! Generated-fixture driver; not a production CLI or provider adapter.
use crew_store::mail::{self, Binding, Receipt, ReceiptCore};
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    path::PathBuf,
};
fn main() {
    let mut input = String::new();
    std::io::stdin()
        .take(4 * 1024 * 1024)
        .read_to_string(&mut input)
        .unwrap();
    let command: Value = serde_json::from_str(&input).unwrap();
    let state = PathBuf::from(std::env::var_os("CREW_STATE").expect("explicit fixture state"));
    let s = |k: &str| command[k].as_str().unwrap_or("");
    let action = || -> Result<Value, mail::Error> {
        if s("op") == "admit" {
            return mail::admit(&state, s("id"), s("recipient"), s("sender"), s("body"));
        }
        if s("op") == "inspect" {
            return mail::inspect(&state, s("id"));
        }
        let mut core = ReceiptCore::open(&state)?;
        match s("op") {
            "register" => core.register(s("recipient"), s("native_id"), s("endpoint")),
            "register_native" => {
                // Explicit owned-source fixture registration; never an operational command.
                let root = PathBuf::from(s("record_root"));
                if !root.is_absolute()
                    || std::fs::canonicalize(&root).ok().as_ref() != Some(&root)
                    || s("generation").is_empty()
                {
                    return Err(mail::Error {
                        reason: "native_owner".into(),
                    });
                }
                let db = core.database_mut();
                let exists: bool = db
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM sessions WHERE native_id=?)",
                        [s("native_id")],
                        |r| r.get(0),
                    )
                    .map_err(|_| mail::Error {
                        reason: "storage".into(),
                    })?;
                if exists {
                    let same: bool = db.query_row("SELECT generation=? AND record_root=? AND recipient=? FROM sessions WHERE native_id=?",
                        rusqlite::params![s("generation"),s("record_root"),s("recipient"),s("native_id")], |r| r.get(0))
                        .map_err(|_| mail::Error { reason:"storage".into() })?;
                    if !same {
                        return Err(mail::Error {
                            reason: "native_owner_conflict".into(),
                        });
                    }
                } else {
                    db.execute("INSERT INTO sessions(native_id,spec,state,recipient,generation,record_root) VALUES(?,'{}','running',?,?,?)",
                        rusqlite::params![s("native_id"),s("recipient"),s("generation"),s("record_root")])
                        .map_err(|_| mail::Error { reason:"native_owner_conflict".into() })?;
                }
                Ok(
                    json!({"outcome":"native_owned","native_id":s("native_id"),"generation":s("generation")}),
                )
            }
            "boundary" => core.boundary(
                s("native_id"),
                s("event_id"),
                s("kind"),
                command["at_ms"].as_i64().unwrap(),
            ),

            "wake" => core.wake(s("id"), s("recipient"), s("native_id"), s("endpoint")),
            "wake_delivered" => core.wake_delivered(s("id"), s("native_id"), s("endpoint")),
            "pull" => {
                let binding: Binding = serde_json::from_value(command["binding"].clone()).unwrap();
                Ok(serde_json::to_value(core.pull(s("id"), &binding)?).unwrap())
            }
            "accept" => {
                let receipt: Receipt = serde_json::from_value(command["receipt"].clone()).unwrap();
                core.accept(&receipt)
            }
            "accept_native" => core.accept_native(
                s("id"),
                &serde_json::from_value(command["source"].clone()).unwrap(),
            ),
            "audit_native" => core.audit_native(s("id")),
            "observe" => core.observe(s("id"), s("kind")),
            "complete" => core.complete(
                s("native_id"),
                s("turn_id"),
                command["at_ms"].as_i64().unwrap(),
            ),
            "expire" => core.expire(command["at_ms"].as_i64().unwrap()),
            "hold" => {
                println!("{}", json!({"outcome":"authority_held"}));
                std::io::stdout().flush().unwrap();
                loop {
                    std::thread::park();
                }
            }
            _ => panic!("fixture operation"),
        }
    };
    let result = action();
    if command["pause_before_output"] == true && result.is_ok() {
        eprintln!("committed");
        loop {
            std::thread::park();
        }
    }
    let (code, value) = match result {
        Ok(value) => (0, value),
        Err(error) => (2, json!({"outcome":"refused","reason":error.reason})),
    };
    println!("{value}");
    std::io::stdout().flush().unwrap();
    if command["pause_after_output"] == true {
        loop {
            std::thread::park();
        }
    }
    std::process::exit(code);
}
