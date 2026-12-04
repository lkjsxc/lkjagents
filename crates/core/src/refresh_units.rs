//! Kernel witness for intentional retirement of one explicitly configured unit.
use crate::{Error, Result, units::Unit};
use crew_session::LaunchSpec;
use serde_json::{Value, json};
use std::os::unix::ffi::OsStrExt;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
};

fn process(pid: u32) -> Result<(u32, u32, String)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))
        .map_err(|_| Error::from("refresh_process_unknown"))?;
    let fields: Vec<_> = stat
        .rsplit_once(')')
        .ok_or_else(|| Error::from("refresh_process_unknown"))?
        .1
        .split_whitespace()
        .collect();
    let ppid = fields
        .get(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| Error::from("refresh_process_unknown"))?;
    let start = fields
        .get(19)
        .ok_or_else(|| Error::from("refresh_process_unknown"))?
        .to_string();
    let status = fs::read_to_string(format!("/proc/{pid}/status"))
        .map_err(|_| Error::from("refresh_process_unknown"))?;
    let namespace = status
        .lines()
        .find(|s| s.starts_with("NSpid:"))
        .and_then(|s| s.split_whitespace().last())
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| Error::from("refresh_process_unknown"))?;
    Ok((ppid, namespace, start))
}

fn members(group: &str) -> Result<BTreeSet<u32>> {
    if !group.starts_with('/') || group == "/" || group.contains("..") || group.contains('\n') {
        return Err("refresh_cgroup".into());
    }
    let mut found = BTreeSet::new();
    for entry in fs::read_dir("/proc").map_err(|_| Error::from("refresh_cgroup"))? {
        let entry = entry.map_err(|_| Error::from("refresh_cgroup"))?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let text = match fs::read_to_string(entry.path().join("cgroup")) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err("refresh_cgroup_unknown".into()),
        };
        if text.lines().any(|line| {
            line.splitn(3, ':')
                .nth(2)
                .is_some_and(|path| path == group || path.starts_with(&format!("{group}/")))
        }) {
            found.insert(pid);
        }
    }
    Ok(found)
}

impl Unit {
    fn refresh_status(&self) -> Result<BTreeMap<String, String>> {
        self.validate()?;
        let output = self
            .command()
            .args([
                "show",
                &self.name,
                "--property=LoadState",
                "--property=ActiveState",
                "--property=MainPID",
                "--property=ControlGroup",
                "--property=KillMode",
            ])
            .output()
            .map_err(|_| Error::from("refresh_unit_status"))?;
        let values: BTreeMap<_, _> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| {
                line.split_once('=')
                    .map(|(k, v)| (k.to_owned(), v.to_owned()))
            })
            .collect();
        if !output.status.success()
            && values.get("LoadState").map(String::as_str) != Some("not-found")
        {
            return Err("refresh_unit_status".into());
        }
        Ok(values)
    }

    pub(crate) fn refresh_quiescent(
        &self,
        holder: u32,
        native_namespace_pid: u32,
        mcp_worker: &Value,
        spec: &LaunchSpec,
    ) -> Result<Value> {
        let status = self.refresh_status()?;
        if status.get("ActiveState").map(String::as_str) != Some("active")
            || status.get("KillMode").map(String::as_str) != Some("control-group")
        {
            return Err("refresh_unit_not_ready".into());
        }
        let group = status
            .get("ControlGroup")
            .ok_or_else(|| Error::from("refresh_cgroup"))?;
        let main: u32 = status
            .get("MainPID")
            .and_then(|p| p.parse().ok())
            .filter(|pid| *pid > 0)
            .ok_or_else(|| Error::from("refresh_unit_status"))?;
        let pids = members(group)?;
        if !pids.contains(&holder) || !pids.contains(&main) {
            return Err("refresh_holder_unit_binding".into());
        }
        let mut processes = BTreeMap::new();
        for pid in &pids {
            processes.insert(*pid, process(*pid)?);
        }
        let natives: Vec<_> = processes
            .iter()
            .filter(|(_, p)| p.1 == native_namespace_pid)
            .map(|(pid, _)| *pid)
            .collect();
        if natives.len() != 1 {
            return Err("refresh_native_unit_binding".into());
        }
        let native = natives[0];
        let mut chain = BTreeSet::new();
        let mut current = native;
        loop {
            if !chain.insert(current) {
                return Err("refresh_process_cycle".into());
            }
            if current == main {
                break;
            }
            current = processes
                .get(&current)
                .ok_or_else(|| Error::from("refresh_process_ancestry"))?
                .0;
        }
        if !chain.contains(&holder) {
            return Err("refresh_holder_unit_binding".into());
        }
        // The idle stdio MCP worker is runtime infrastructure. Bind exactly that
        // peer through native SO_PEERCRED, kernel ancestry, birth time and argv.
        // All other descendants, including detached commands, remain work.
        let worker_namespace = mcp_worker["pid"].as_u64().ok_or("refresh_mcp_peer")?;
        let worker_start = mcp_worker["start"].as_str().ok_or("refresh_mcp_peer")?;
        let workers: Vec<_> = processes
            .iter()
            .filter(|(_, p)| {
                u64::from(p.1) == worker_namespace && p.0 == native && p.2 == worker_start
            })
            .map(|(pid, _)| *pid)
            .collect();
        if workers.len() != 1
            || spec.argv.len() != 1
            || spec.executable != std::path::Path::new("/usr/bin/python3")
        {
            return Err("refresh_mcp_peer".into());
        }
        let worker = workers[0];
        let socket = spec.endpoint.with_file_name("inbox.sock");
        let mut expected = Vec::new();
        for argument in [
            spec.executable.as_os_str().as_bytes(),
            spec.argv[0].as_bytes(),
            b"mcp",
            socket.as_os_str().as_bytes(),
        ] {
            expected.extend_from_slice(argument);
            expected.push(0);
        }
        if fs::read(format!("/proc/{worker}/cmdline")).ok().as_deref() != Some(expected.as_slice())
            || fs::canonicalize(format!("/proc/{worker}/exe"))
                .map_err(|_| Error::from("refresh_mcp_peer"))?
                != fs::canonicalize(&spec.executable)
                    .map_err(|_| Error::from("refresh_mcp_peer"))?
        {
            return Err("refresh_mcp_peer".into());
        }
        chain.insert(worker);
        if chain != pids {
            return Err("refresh_native_descendants_busy".into());
        }
        Ok(
            json!({"control_group":group,"main_pid":main,"main_start":processes[&main].2,
            "holder_pid":holder,"holder_start":processes[&holder].2,"native_pid":native,
            "native_start":processes[&native].2,"members":pids,
            "mcp_worker":{"pid":worker,"start":processes[&worker].2}}),
        )
    }

    pub(crate) fn refresh_stop(&self, proof: &Value) -> Result<bool> {
        let group = proof["control_group"]
            .as_str()
            .ok_or_else(|| Error::from("refresh_stop_binding"))?;
        let status = self.refresh_status()?;
        let active = status.get("ActiveState").map(String::as_str);
        let main: u32 = status
            .get("MainPID")
            .and_then(|p| p.parse().ok())
            .unwrap_or(0);
        if matches!(active, Some("inactive" | "failed")) && main == 0 && members(group)?.is_empty()
        {
            return Ok(true);
        }
        if status.get("ControlGroup").map(String::as_str) != Some(group)
            || status.get("KillMode").map(String::as_str) != Some("control-group")
            || proof["main_pid"].as_u64() != Some(u64::from(main))
            || proof["main_start"].as_str() != Some(process(main)?.2.as_str())
        {
            return Err("refresh_stop_instance_changed".into());
        }
        let result = self
            .command()
            .args(["stop", "--no-block", &self.name])
            .output()
            .map_err(|_| Error::from("refresh_unit_stop"))?;
        if !result.status.success() {
            return Err("refresh_unit_stop".into());
        }
        Ok(false)
    }
}
