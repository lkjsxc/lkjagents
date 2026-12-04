//! Independently supervised units from an explicit operator-owned configuration.
use super::{Core, Error, Result, hash, stamp};
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use serde_json::json;
use std::{
    fs,
    io::ErrorKind,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Unit {
    pub name: String,
    pub recipient: String,
    #[serde(default)]
    pub system: bool,
}
impl Unit {
    pub(crate) fn stop_fenced(db: &rusqlite::Connection, name: &str) -> Result<bool> {
        Ok(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM meta WHERE key=?)",
            [format!("unit-stop:{name}")],
            |row| row.get(0),
        )?)
    }
    pub fn validate(&self) -> Result<()> {
        if self.name.len() > 160
            || !self.name.ends_with(".service")
            || self.name.starts_with('-')
            || !self
                .name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_.-@".contains(&c))
            || self.recipient.is_empty()
            || self.recipient.len() > 120
        {
            return Err("unit_config".into());
        }
        Ok(())
    }
    pub(crate) fn command(&self) -> Command {
        let mut command = if self.system {
            let mut c = Command::new("/usr/bin/sudo");
            c.args(["-n", "/usr/bin/systemctl"]);
            c
        } else {
            let mut c = Command::new("/usr/bin/systemctl");
            c.arg("--user");
            c
        };
        command.stdin(Stdio::null()).stderr(Stdio::null());
        command
    }
    fn active_state(&self) -> Result<String> {
        let result = self
            .command()
            .args(["show", &self.name, "--property=ActiveState", "--value"])
            .output()
            .map_err(|_| Error::from("unit_status"))?;
        if !result.status.success() {
            return Err("unit_status".into());
        }
        Ok(String::from_utf8_lossy(&result.stdout).trim().to_owned())
    }
    pub(crate) fn active(&self) -> Result<bool> {
        Ok(matches!(
            self.active_state()?.as_str(),
            "active" | "activating" | "reloading"
        ))
    }
    pub(crate) fn stop(&self) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = self
            .command()
            .args(["stop", "--no-block", &self.name])
            .stdout(Stdio::null())
            .status()
            .map_err(|_| Error::from("unit_stop"))?;
        // A transient unit may be collected after show and before stop.
        if !status.success() && !self.down()? {
            return Err("unit_stop".into());
        }
        while !self.down()? {
            if Instant::now() >= deadline {
                return Err("unit_stopping".into());
            }
            thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }
    fn down(&self) -> Result<bool> {
        if !matches!(self.active_state()?.as_str(), "inactive" | "failed") {
            return Ok(false);
        }
        if self.system && self.name.starts_with("crew-agent-") {
            let group = Path::new("/sys/fs/cgroup/system.slice").join(&self.name);
            match fs::read_to_string(group.join("cgroup.events")) {
                Ok(events) => return Ok(events.lines().any(|line| line == "populated 0")),
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(_) => return Err("unit_cgroup".into()),
            }
        }
        Ok(true)
    }
    pub(crate) fn start(&self) -> Result<()> {
        let status = self
            .command()
            .args(["start", "--no-block", &self.name])
            .stdout(Stdio::null())
            .status()
            .map_err(|_| Error::from("unit_start"))?;
        if status.success() {
            Ok(())
        } else {
            Err("unit_start".into())
        }
    }
}
impl Core {
    pub(crate) fn ensure_units(&mut self, units: &[Unit]) -> Result<()> {
        let held:bool=self.receipt.database().query_row(
            "SELECT EXISTS(SELECT 1 FROM meta WHERE (key='hold' AND value='1') OR (key='snapshot:capacity.json' AND json_extract(value,'$.paused')=1))",[],|r|r.get(0))?;
        if held {
            return Ok(());
        }
        for unit in units {
            if Unit::stop_fenced(self.receipt.database(), &unit.name)? {
                continue;
            }
            let need:bool=self.receipt.database().query_row(
                "SELECT EXISTS(SELECT 1 FROM mail m LEFT JOIN task_policy t ON t.id=m.task_id WHERE m.recipient=? AND m.delivery='admitted' AND m.read_at IS NULL AND NOT EXISTS(SELECT 1 FROM meta WHERE key='mail-output:'||m.id) AND (m.task_id IS NULL OR t.mail_eligible))",
                [&unit.recipient],|r|r.get(0))?;
            if !need {
                continue;
            }
            match unit.active() {
                Ok(true) => continue,
                Err(_) => {
                    self.alarm("session_recovery", &unit.recipient, "unit_status_unknown")?;
                    continue;
                }
                _ => {}
            }
            let key = format!("unit-start:{}", hash(&unit.name));
            let previous: Option<String> = self
                .receipt
                .database()
                .query_row("SELECT value FROM meta WHERE key=?", [&key], |r| r.get(0))
                .optional()?;
            let now = self.clock.now_ms();
            if previous
                .and_then(|v| v.parse::<i64>().ok())
                .is_some_and(|at| now.saturating_sub(at) < 5000)
            {
                continue;
            }
            self.receipt.database().execute("INSERT INTO meta(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![key,now.to_string()])?;
            if unit.start().is_err() {
                self.alarm("session_recovery", &unit.recipient, "unit_start_failed")?;
            }
        }
        Ok(())
    }
    pub(crate) fn native_exit(
        &mut self,
        native: &str,
        generation: &str,
        value: &serde_json::Value,
    ) -> Result<()> {
        let at = stamp(self.clock.now_ms())?;
        let saved: String = self.receipt.database().query_row(
            "SELECT effective_spec FROM sessions WHERE native_id=?",
            [native],
            |r| r.get(0),
        )?;
        let saved: serde_json::Value =
            serde_json::from_str(&saved).map_err(|_| Error::from("effective_spec"))?;
        let instance = value["runtime_instance"]
            .as_str()
            .or_else(|| saved["runtime_instance"].as_str())
            .unwrap_or(generation);
        let key = format!(
            "native-exit:{}",
            hash(&format!("{native}\0{generation}\0{instance}"))
        );
        crew_store::mail::alarm_once(
            self.receipt.database(),
            &key,
            "native_exit",
            &json!({"native_id":native,"generation":generation,"runtime_instance":instance,"status":"interrupted",
                "exit_code":if value["code"] == 0 { serde_json::Value::Null } else { value["code"].clone() },
                "native_exit_code":value["code"],"signal":value["signal"],"reason":value["exit_reason"]}),
            &at,
        )?;
        self.boundary(native, &format!("death:{instance}"), "death")?;
        Ok(())
    }
}
