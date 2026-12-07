//! Kernel witness for intentional retirement of one explicitly configured unit.
use crate::{Error, Result, units::Unit};
use crew_session::LaunchSpec;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::Path,
};

type Process = (u32, u32, String);

fn process(pid: u32) -> Result<Process> {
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

fn idle_mcp_worker(
    proc: &Path,
    processes: &BTreeMap<u32, Process>,
    chain: &BTreeSet<u32>,
    native: u32,
    mcp_worker: &Value,
    spec: &LaunchSpec,
) -> Result<Option<u32>> {
    // The idle stdio MCP worker is runtime infrastructure. Bind exactly that
    // peer through native SO_PEERCRED, kernel ancestry, birth time and argv.
    // Detached commands remain work even when the native reports idle.
    // Claude can have no surviving MCP child between turns, including after
    // a quota refusal. The complete kernel inventory then proves absence;
    // never exempt an unidentified live descendant merely because it is idle.
    if spec.provider == "claude" && processes.keys().all(|pid| chain.contains(pid)) {
        return Ok(None);
    }
    let worker_namespace = mcp_worker["pid"].as_u64().ok_or("refresh_mcp_peer")?;
    let worker_start = mcp_worker["start"].as_str().ok_or("refresh_mcp_peer")?;
    let workers: Vec<_> = processes
        .iter()
        .filter(|(_, p)| u64::from(p.1) == worker_namespace && p.0 == native && p.2 == worker_start)
        .map(|(pid, _)| *pid)
        .collect();
    if workers.len() != 1
        || spec.argv.len() != 1
        || spec.executable != Path::new("/usr/bin/python3")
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
    if fs::read(proc.join(worker.to_string()).join("cmdline"))
        .ok()
        .as_deref()
        != Some(expected.as_slice())
        || fs::canonicalize(proc.join(worker.to_string()).join("exe"))
            .map_err(|_| Error::from("refresh_mcp_peer"))?
            != fs::canonicalize(&spec.executable).map_err(|_| Error::from("refresh_mcp_peer"))?
    {
        return Err("refresh_mcp_peer".into());
    }
    Ok(Some(worker))
}

fn check_descendants(
    proc: &Path,
    processes: &BTreeMap<u32, Process>,
    chain: &BTreeSet<u32>,
    native: u32,
    spec: &LaunchSpec,
) -> Result<Option<u32>> {
    let mut extra = processes.keys().filter(|pid| !chain.contains(pid));
    let Some(&pid) = extra.next() else {
        return Ok(None);
    };
    // A child of the helper would also be outside the verified chain.
    if extra.next().is_none()
        && spec.provider == "codex"
        && processes[&pid].0 == native
        && idle_codex_helper(proc, native, pid, &spec.endpoint)
    {
        return Ok(Some(pid));
    }
    Err("refresh_native_descendants_busy".into())
}

fn idle_codex_helper(proc: &Path, native: u32, pid: u32, endpoint: &Path) -> bool {
    let Some(root) = endpoint.parent().and_then(Path::parent) else {
        return false;
    };
    let native_proc = proc.join(native.to_string());
    let helper_proc = proc.join(pid.to_string());
    let package_bin = root.join("package/bin");
    let helper = package_bin.join("codex-code-mode-host");
    let Ok(relative) = helper.strip_prefix("/") else {
        return false;
    };
    let helper_exe = helper_proc.join("exe");
    let mut argv = helper.as_os_str().as_bytes().to_vec();
    argv.extend_from_slice(b"\0--listen\0grpc+stdio://\0");
    if fs::read_link(native_proc.join("exe")).ok().as_deref() != Some(&package_bin.join("codex"))
        || fs::read_link(&helper_exe).ok().as_deref() != Some(&helper)
        || fs::read(helper_proc.join("cmdline")).ok().as_deref() != Some(argv.as_slice())
    {
        return false;
    }
    // The package is bind-mounted read-only in the worker's mount namespace.
    // Compare against that mount; the host-side mountpoint can be empty.
    let identity = |path| fs::metadata(path).ok().map(|m| (m.dev(), m.ino()));
    let mounted = identity(native_proc.join("root").join(relative));
    mounted.is_some()
        && mounted == identity(helper_exe)
        && fs::read_dir(helper_proc.join("task")).is_ok_and(|mut tasks| {
            tasks.all(|task| {
                task.and_then(|entry| fs::read(entry.path().join("children")))
                    .is_ok_and(|children| children.is_empty())
            })
        })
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
        let worker = idle_mcp_worker(
            Path::new("/proc"),
            &processes,
            &chain,
            native,
            mcp_worker,
            spec,
        )?;
        if let Some(pid) = worker {
            chain.insert(pid);
        }
        let helper = check_descendants(Path::new("/proc"), &processes, &chain, native, spec)?;
        let mut proof = json!({"control_group":group,"main_pid":main,"main_start":processes[&main].2,
            "holder_pid":holder,"holder_start":processes[&holder].2,"native_pid":native,
            "native_start":processes[&native].2,"members":pids,
            "mcp_worker":worker.map(|pid| json!({"pid":pid,"start":processes[&pid].2}))});
        if let Some(pid) = helper {
            proof["codex_code_mode_host"] = json!({"pid":pid,"start":processes[&pid].2});
        }
        Ok(proof)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::symlink,
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
            let path = std::env::temp_dir().join(format!(
                "crew-refresh-processes-{}-{}",
                std::process::id(),
                nonce.as_nanos()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    #[test]
    fn claude_park_binds_live_mcp_or_proves_it_absent() {
        let fixture = Fixture::new();
        let proc = &fixture.0;
        let script = proc.join("crew_native.py");
        let endpoint = proc.join("control/input.sock");
        let mut spec: LaunchSpec = serde_json::from_value(json!({
            "recipient":"fixture","native_id":"fixture","generation":"g1","provider":"claude",
            "model":"claude-mythos-5-2","mode":"bypassPermissions","cwd":"/tmp",
            "endpoint":endpoint,"record_root":proc.join("records"),
            "executable":"/usr/bin/python3","argv":[script],"environment":{},"unit":"crew-agent-fixture"
        })).unwrap();
        let mut chain = BTreeSet::from([1, 2, 3]);
        let mut processes = BTreeMap::from([
            (1, (0, 1, "1".into())),
            (2, (1, 2, "2".into())),
            (3, (2, 3, "3".into())),
        ]);
        let peer = json!({"pid":4,"start":"4"});
        let check = |processes: &_, chain: &_, peer: &_, spec: &_| {
            idle_mcp_worker(proc, processes, chain, 3, peer, spec)
        };
        // Quota/refusal may leave no MCP process. Stale peer evidence is not
        // needed to prove that there is nothing outside the owned chain.
        assert_eq!(
            check(&processes, &chain, &Value::Null, &spec).unwrap(),
            None
        );
        assert_eq!(check(&processes, &chain, &peer, &spec).unwrap(), None);
        spec.provider = "codex".into();
        assert!(check(&processes, &chain, &Value::Null, &spec).is_err());
        spec.provider = "claude".into();
        processes.insert(4, (3, 4, "4".into()));
        fs::create_dir(proc.join("4")).unwrap();
        symlink("/usr/bin/python3", proc.join("4/exe")).unwrap();
        fs::write(
            proc.join("4/cmdline"),
            format!(
                "/usr/bin/python3\0{}\0mcp\0{}\0",
                script.display(),
                endpoint.with_file_name("inbox.sock").display()
            ),
        )
        .unwrap();
        assert!(check(&processes, &chain, &Value::Null, &spec).is_err());
        assert!(check(&processes, &chain, &json!({"pid":4,"start":"stale"}), &spec).is_err());
        assert_eq!(check(&processes, &chain, &peer, &spec).unwrap(), Some(4));
        chain.insert(4);
        assert_eq!(
            check_descendants(proc, &processes, &chain, 3, &spec).unwrap(),
            None
        );
        // A command child is never exempted by the peer proof.
        processes.insert(5, (4, 5, "5".into()));
        assert_eq!(
            check_descendants(proc, &processes, &chain, 3, &spec)
                .unwrap_err()
                .reason,
            "refresh_native_descendants_busy"
        );
        chain.remove(&4);
        fs::write(proc.join("4/cmdline"), b"/usr/bin/python3\0other\0").unwrap();
        assert!(check(&processes, &chain, &peer, &spec).is_err());
    }

    #[test]
    fn only_one_direct_idle_codex_helper_may_remain() {
        let fixture = Fixture::new();
        let proc = &fixture.0;
        let root = fixture.0.join("seat");
        let package = root.join("package/bin");
        let helper = package.join("codex-code-mode-host");
        let mounted_helper = proc.join("3/root").join(helper.strip_prefix("/").unwrap());
        fs::create_dir_all(mounted_helper.parent().unwrap()).unwrap();
        fs::create_dir_all(&package).unwrap();
        fs::create_dir_all(proc.join("5/task/5")).unwrap();
        let children = proc.join("5/task/5/children");
        fs::write(&children, b"").unwrap();
        fs::write(&helper, b"owned fixture").unwrap();
        fs::hard_link(&helper, &mounted_helper).unwrap();
        symlink(package.join("codex"), proc.join("3/exe")).unwrap();
        symlink(&helper, proc.join("5/exe")).unwrap();

        let argv = format!("{}\0--listen\0grpc+stdio://\0", helper.display());
        let cmdline = proc.join("5/cmdline");
        fs::write(&cmdline, &argv).unwrap();
        let mut spec: LaunchSpec = serde_json::from_value(json!({
            "recipient":"fixture","native_id":"fixture","generation":"g1","provider":"codex",
            "model":"gpt-6.2-sol","mode":"never/danger-full-access","cwd":"/tmp",
            "endpoint":root.join("control/input.sock"),"record_root":root.join("records"),
            "executable":"/usr/bin/python3","argv":[],"environment":{},"unit":"crew-agent-fixture"
        }))
        .unwrap();
        let chain = BTreeSet::from([1, 2, 3, 4]);
        let mut processes = BTreeMap::from([
            (1, (0, 1, "1".into())),
            (2, (1, 2, "2".into())),
            (3, (2, 3, "3".into())),
            (4, (3, 4, "4".into())),
        ]);
        assert_eq!(
            check_descendants(proc, &processes, &chain, 3, &spec).unwrap(),
            None
        );
        processes.insert(5, (3, 5, "5".into()));
        let busy = |processes: &_, spec: &_| {
            assert_eq!(
                check_descendants(proc, processes, &chain, 3, spec)
                    .unwrap_err()
                    .reason,
                "refresh_native_descendants_busy"
            );
        };
        assert_eq!(
            check_descendants(proc, &processes, &chain, 3, &spec).unwrap(),
            Some(5)
        );
        processes.insert(6, (5, 6, "6".into()));
        busy(&processes, &spec);
        processes.get_mut(&6).unwrap().0 = 3;
        busy(&processes, &spec);
        processes.remove(&6);
        fs::write(&children, b"7 ").unwrap();
        busy(&processes, &spec);
        fs::write(&children, b"").unwrap();

        processes.get_mut(&5).unwrap().0 = 2;
        busy(&processes, &spec);
        processes.get_mut(&5).unwrap().0 = 3;
        spec.provider = "claude".into();
        busy(&processes, &spec);
        spec.provider = "codex".into();

        fs::write(&cmdline, format!("{argv}extra\0")).unwrap();
        busy(&processes, &spec);
        fs::write(&cmdline, &argv).unwrap();
        fs::remove_file(proc.join("5/exe")).unwrap();
        let wrong_exe = package.join("other");
        fs::hard_link(&helper, &wrong_exe).unwrap();
        symlink(wrong_exe, proc.join("5/exe")).unwrap();
        busy(&processes, &spec);
        fs::remove_file(proc.join("5/exe")).unwrap();
        symlink(&helper, proc.join("5/exe")).unwrap();
        fs::remove_file(&mounted_helper).unwrap();
        fs::write(&mounted_helper, b"owned fixture").unwrap();
        busy(&processes, &spec);
    }
}
