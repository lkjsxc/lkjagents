//! Long-lived E1 gate process; deliberately absent from the operational crew CLI.
use crew_core::{Caller, Core, Error};
use crew_store::clock::Clock;
use serde_json::{Value, json};
use std::{
    io::{BufRead, Write},
    path::PathBuf,
};
fn main() {
    let state = PathBuf::from(std::env::var_os("CREW_STATE").expect("explicit isolated state"));
    let ms: i64 = std::env::var("CREW_FIXTURE_TIME_MS")
        .expect("explicit fixture time")
        .parse()
        .unwrap();
    let mut core = match Core::open(&state, Clock::manual(ms)) {
        Ok(core) => core,
        Err(e) => {
            println!("{}", json!({"outcome":"refused","reason":e.reason}));
            std::process::exit(2)
        }
    };
    println!("{}", core.status().unwrap());
    std::io::stdout().flush().unwrap();
    for line in std::io::stdin().lock().lines() {
        let line = line.unwrap();
        let q: Value = serde_json::from_str(&line).unwrap();
        let s = |key: &str| q[key].as_str().unwrap_or("");
        let caller = || {
            serde_json::from_value::<Caller>(q["caller"].clone()).map_err(|_| Error {
                reason: "caller".into(),
            })
        };
        let mut action = || -> Result<Value, Error> {
            match s("op") {
                "attach" => core.attach(serde_json::from_value(q["spec"].clone()).map_err(
                    |_| Error {
                        reason: "spec".into(),
                    },
                )?),
                "register_session" => core.register_session(
                    serde_json::from_value(q["spec"].clone()).map_err(|_| Error {
                        reason: "spec".into(),
                    })?,
                    s("kind"),
                ),
                "resume" => core.resume(serde_json::from_value(q["spec"].clone()).map_err(
                    |_| Error {
                        reason: "spec".into(),
                    },
                )?),
                "xhigh_capacity" => core.xhigh_capacity(),
                "observe_xhigh" => core.observe_xhigh(
                    s("name"),
                    &serde_json::from_value(q["observation"].clone()).map_err(|_| Error {
                        reason: "xhigh_observation".into(),
                    })?,
                ),
                "tick" => core.tick(),
                "status" => core.status(),
                "list" => core.list(&caller()?),
                "admit" => core.admit(
                    s("id"),
                    s("recipient"),
                    s("sender"),
                    s("body"),
                    q["task_id"].as_str(),
                ),
                "pull" => core.pull(&caller()?, s("id")),
                "complete" => core.complete(s("native_id"), s("turn_id")),
                "boundary" => core.boundary(s("native_id"), s("event_id"), s("kind")),
                "time" => core.advance(q["at_ms"].as_i64().unwrap()),
                "hold" => core.hold(q["on"].as_bool().unwrap()),
                "freeze" => core.freeze(s("id"), false),
                "thaw" => core.freeze(s("id"), true),
                _ => Err(Error {
                    reason: "fixture_operation".into(),
                }),
            }
        };
        let out = match action() {
            Ok(v) => v,
            Err(e) => json!({"outcome":"refused","reason":e.reason}),
        };
        println!("{out}");
        std::io::stdout().flush().unwrap();
    }
}
