use clap::{Args as ClapArgs, Subcommand};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
            process::ExitStatusExt,
        },
    },
    path::{Path, PathBuf},
    process::{self, Command},
    thread,
    time::{Duration, Instant},
};

#[derive(ClapArgs)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
pub struct Args {
    #[arg(value_name = "NAME", value_parser = lock_name)]
    name: Option<String>,
    /// Maximum seconds to wait. Zero tries once. By default, wait until acquired.
    #[arg(long, value_name = "SECONDS")]
    wait: Option<u64>,
    /// Join the priority lane ahead of ordinary blocking waiters.
    #[arg(long)]
    priority: bool,
    #[arg(last = true, required = true, requires = "name", value_name = "CMD")]
    command: Vec<OsString>,
    #[command(subcommand)]
    action: Option<Action>,
}

#[derive(Subcommand)]
enum Action {
    /// Show the current holders and waiters.
    Status {
        #[arg(value_name = "NAME", value_parser = lock_name)]
        name: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

fn lock_name(name: &str) -> Result<String, &'static str> {
    if name.len() <= 128
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    {
        Ok(name.to_owned())
    } else {
        Err("use an ASCII lock name beginning with a letter or digit")
    }
}

#[derive(Clone, Copy, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
struct FileId {
    device: u64,
    inode: u64,
}

impl From<fs::Metadata> for FileId {
    fn from(m: fs::Metadata) -> Self {
        Self {
            device: m.dev(),
            inode: m.ino(),
        }
    }
}

#[derive(Deserialize, Serialize)]
struct Participant {
    pid: u32,
    seat: String,
    cwd: String,
    command: Vec<String>,
    started_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Deserialize, Serialize)]
struct Record {
    file: FileId,
    since_ns: u128,
    holding: bool,
    #[serde(default)]
    priority: bool,
    participant: Participant,
    // Derived from the OFD-witnessed filename, never trusted from its JSON.
    #[serde(skip)]
    identity: Option<(u64, u64)>,
}

#[derive(Serialize)]
struct Observed {
    #[serde(flatten)]
    participant: Participant,
    elapsed_seconds: u128,
    priority: bool,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Holder {
    Crew(Observed),
    Unknown { pid: Option<u32> },
}

#[derive(Serialize)]
struct Snapshot {
    name: String,
    holder: Option<Holder>,
    waiters: Vec<Observed>,
}

struct RecordPath(PathBuf);

impl RecordPath {
    fn new(dir: &Path, file: &File, boot: &str, pid: u32) -> io::Result<Self> {
        private_dir(dir)?;
        let namespace = fs::metadata("/proc/self/ns/pid")?.ino();
        let ticks = process_start(pid)?.ok_or_else(|| io::Error::other("own PID unavailable"))?;
        let stem = format!("{boot}_{namespace}_{pid}_{ticks}");
        if !record_lock(file, &stem, libc::F_OFD_SETLK)? {
            return Err(io::Error::other("lock participant identity already in use"));
        }
        Ok(Self(dir.join(format!("{stem}.json"))))
    }

    fn publish(&self, record: &Record) -> io::Result<()> {
        let temporary = self.0.with_extension("tmp");
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        serde_json::to_writer(&mut file, record)?;
        fs::rename(temporary, &self.0)
    }
}

impl Drop for RecordPath {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0.with_extension("tmp"));
        let _ = fs::remove_file(&self.0);
    }
}

fn private_dir(path: &Path) -> io::Result<()> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => check_private_dir(path),
        Err(error) => Err(error),
    }
}

fn check_private_dir(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.is_dir()
        && metadata.uid() == unsafe { libc::geteuid() }
        && metadata.mode() & 0o077 == 0
    {
        Ok(())
    } else {
        Err(io::Error::other("lock records directory must be private"))
    }
}

fn process_start(pid: u32) -> io::Result<Option<u64>> {
    let bytes = match fs::read(format!("/proc/{pid}/stat")) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let stat = String::from_utf8_lossy(&bytes);
    let mut fields = stat
        .rsplit_once(')')
        .ok_or_else(|| io::Error::other("invalid process stat"))?
        .1
        .split_whitespace();
    if matches!(fields.next(), Some("Z" | "X")) {
        return Ok(None);
    }
    // The state is field 3 and the process start time is field 22.
    fields
        .nth(18)
        .and_then(|ticks| ticks.parse().ok())
        .map(Some)
        .ok_or_else(|| io::Error::other("invalid process start time"))
}

fn boottime_ns() -> io::Result<u128> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut time) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(time.tv_sec as u128 * 1_000_000_000 + time.tv_nsec as u128)
}

// Linux filters /proc/locks by PID namespace. A one-byte OFD lock on the
// same open description provides a participant witness without a PID lookup.
// flock and fcntl locks are independent on the host filesystem.
fn record_lock(file: &File, stem: &str, operation: libc::c_int) -> io::Result<bool> {
    let digest = Sha256::digest(stem.as_bytes());
    // Participant witnesses occupy even offsets. Byte 1 serializes queue entry.
    let offset = i64::from_le_bytes(digest[..8].try_into().unwrap()) & (i64::MAX - 1);
    let Some(range) = byte_lock(file, operation, offset, libc::F_WRLCK)? else {
        return Ok(false);
    };
    Ok(operation == libc::F_OFD_SETLK
        || (range.l_type == libc::F_WRLCK as libc::c_short
            && range.l_pid == -1
            && range.l_start == offset
            && range.l_len == 1))
}

fn byte_lock(
    file: &File,
    operation: libc::c_int,
    offset: i64,
    lock_type: libc::c_int,
) -> io::Result<Option<libc::flock>> {
    let mut range = libc::flock {
        l_type: lock_type as libc::c_short,
        l_whence: libc::SEEK_SET as libc::c_short,
        l_start: offset,
        l_len: 1,
        l_pid: 0,
    };
    if unsafe { libc::fcntl(file.as_raw_fd(), operation, &mut range) } == -1 {
        let error = io::Error::last_os_error();
        if matches!(operation, libc::F_SETLK | libc::F_OFD_SETLK)
            && matches!(error.raw_os_error(), Some(libc::EACCES | libc::EAGAIN))
        {
            return Ok(None);
        }
        return Err(error);
    }
    Ok(Some(range))
}

fn records(dir: &Path, file: &File, own: Option<&RecordPath>) -> io::Result<Vec<Record>> {
    read_records(dir, file, own, true)
}

fn read_records(
    dir: &Path,
    file: &File,
    own: Option<&RecordPath>,
    cleanup: bool,
) -> io::Result<Vec<Record>> {
    match check_private_dir(dir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    }
    let id = FileId::from(file.metadata()?);
    let mut records = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some((stem, ext @ ("tmp" | "json"))) =
            name.to_str().and_then(|name| name.rsplit_once('.'))
        else {
            continue;
        };
        let path = entry.path();
        if own.is_some_and(|own| path == own.0 || path == own.0.with_extension("tmp")) {
            continue;
        }
        let parts: Vec<_> = stem.split('_').collect();
        let [record_boot, namespace, pid, ticks] = parts.as_slice() else {
            // Old telemetry has no cross-namespace ownership witness.
            if cleanup {
                let _ = fs::remove_file(path);
            }
            continue;
        };
        let Ok(pid) = pid.parse::<u32>() else {
            continue;
        };
        // A sandbox may virtualize boot_id across PID namespaces. The
        // exact OFD witness on this inode, salted by the entire stem, is
        // authoritative: it cannot survive a reboot or its owner closing.
        if record_boot.is_empty()
            || namespace.parse::<u64>().is_err()
            || ticks.parse::<u64>().is_err()
            || !record_lock(file, stem, libc::F_OFD_GETLK)?
        {
            if cleanup {
                let _ = fs::remove_file(path);
            }
            continue;
        }
        if ext == "json" {
            let opened = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&path);
            let bytes = match opened {
                Ok(opened) if opened.metadata()?.is_file() => opened,
                Ok(_) => continue,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let mut record: Record = serde_json::from_reader(io::BufReader::new(bytes))?;
            if record.file == id && record.participant.pid == pid {
                record.identity = namespace.parse().ok().zip(ticks.parse().ok());
                records.push(record);
            }
        }
    }
    Ok(records)
}

// /proc/locks identifies the original acquirer by PID and the open file by device/inode.
// An arrow entry represents a blocked request, and POSIX record locks are a different lock class.
fn flock_row(line: &str) -> Option<(FileId, Option<u32>)> {
    let mut fields = line.split_whitespace();
    fields.next()?;
    if fields.next()? != "FLOCK" {
        return None;
    }
    let pid = fields.nth(2)?.parse::<u32>().ok().filter(|pid| *pid > 0);
    let mut file = fields.next()?.split(':');
    let major = u32::from_str_radix(file.next()?, 16).ok()?;
    let minor = u32::from_str_radix(file.next()?, 16).ok()?;
    let inode = file.next()?.parse().ok()?;
    Some((
        FileId {
            device: libc::makedev(major, minor),
            inode,
        },
        pid,
    ))
}

fn kernel_holders() -> io::Result<BTreeMap<FileId, Option<u32>>> {
    Ok(fs::read_to_string("/proc/locks")?
        .lines()
        .filter_map(flock_row)
        .collect())
}

// A raw `flock FD` can exit immediately. Match a surviving descriptor's own
// kernel lock row, since an ordinary open on the same inode proves no ownership.
fn carrier_pid(id: FileId) -> Option<u32> {
    let mut fallback = None;
    for entry in fs::read_dir("/proc").ok()?.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let path = entry.path();
        let Ok(fds) = fs::read_dir(path.join("fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            if fs::metadata(fd.path()).ok().map(FileId::from) != Some(id) {
                continue;
            }
            let Ok(info) = fs::read_to_string(path.join("fdinfo").join(fd.file_name())) else {
                continue;
            };
            if fs::metadata(fd.path()).ok().map(FileId::from) != Some(id) {
                continue;
            }
            // fdinfo reports locks belonging to this open file description.
            // On overlayfs the lock row describes the backing filesystem,
            // while stat on both the pathname and descriptor describes the
            // overlay. Use the descriptor's identity, not the row's device.
            for (_, owner) in info
                .lines()
                .filter_map(|line| flock_row(line.strip_prefix("lock:")?))
            {
                // Prefer the original acquirer if it still carries the lock.
                // Otherwise report a deterministic surviving carrier, never
                // an unrelated PID merely mentioned by a stale kernel row.
                if owner == Some(pid) {
                    return Some(pid);
                }
                fallback = Some(fallback.map_or(pid, |previous: u32| previous.min(pid)));
            }
        }
    }
    fallback
}

fn try_lock(file: &File) -> io::Result<bool> {
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::WouldBlock => return Ok(false),
            io::ErrorKind::Interrupted => continue,
            _ => return Err(error),
        }
    }
}

fn observe(record: Record, now: u128) -> Observed {
    Observed {
        participant: record.participant,
        elapsed_seconds: (now.saturating_sub(record.since_ns)) / 1_000_000_000,
        priority: record.priority,
    }
}

fn waiter_order(record: &Record) -> (bool, u128, u32) {
    (!record.priority, record.since_ns, record.participant.pid)
}

fn recorded_holder(records: &mut Vec<Record>, id: FileId, pid: Option<u32>, now: u128) -> Holder {
    let mut holding = records
        .iter()
        .enumerate()
        .filter(|(_, record)| record.holding);
    if let Some((index, _)) = holding.next()
        && holding.next().is_none()
    {
        return Holder::Crew(observe(records.swap_remove(index), now));
    }
    Holder::Unknown {
        pid: pid.or_else(|| carrier_pid(id)),
    }
}

fn open_lock(path: &Path, create: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    if create {
        options.write(true).create(true).truncate(false).mode(0o600);
    }
    let file = options.open(path)?;
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(io::Error::other("lock path must be a regular file"))
    }
}

fn snapshot(
    dir: &Path,
    name: String,
    owners: &BTreeMap<FileId, Option<u32>>,
) -> io::Result<Snapshot> {
    let file = match open_lock(&dir.join(format!("{name}.lock")), false) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(Snapshot {
                name,
                holder: None,
                waiters: Vec::new(),
            });
        }
        Err(error) => return Err(error),
    };
    let id = file.metadata()?.into();
    let mut records = records(&dir.join(format!("{name}.lock.records")), &file, None)?;
    let now = boottime_ns()?;
    let holder = match owners.get(&id) {
        Some(pid) => Some(recorded_holder(&mut records, id, *pid, now)),
        // The lock row can be hidden by a PID namespace or lost after the acquirer exits.
        None if !try_lock(&file)? => Some(recorded_holder(&mut records, id, None, now)),
        None => None,
    };
    drop(file);
    records.sort_unstable_by_key(waiter_order);
    let waiters = records
        .into_iter()
        .filter(|record| !record.holding)
        .map(|record| observe(record, now))
        .collect();
    Ok(Snapshot {
        name,
        holder,
        waiters,
    })
}

fn roster_job_id(cgroup: &str) -> Option<&str> {
    cgroup.lines().find_map(|line| {
        let unit = line.strip_prefix("0::/system.slice/")?.split('/').next()?;
        let id = unit.strip_prefix("crew-job-")?.strip_suffix(".service")?;
        (id.len() == 64
            && id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
        .then_some(id)
    })
}

// A native seat can run in a child PID namespace. Resolve the recorded
// namespace-local PID before checking its cgroup from the observer's /proc.
fn waiter_cgroup(waiter: &Record) -> Option<String> {
    let (namespace, ticks) = waiter.identity?;
    let pid = waiter.participant.pid;
    let for_pid = |visible: u32| {
        let proc = PathBuf::from(format!("/proc/{visible}"));
        if fs::metadata(proc.join("ns/pid")).ok()?.ino() != namespace
            || process_start(visible).ok()?? != ticks
        {
            return None;
        }
        let status = fs::read_to_string(proc.join("status")).ok()?;
        let local = status
            .lines()
            .find_map(|line| line.strip_prefix("NSpid:"))?
            .split_whitespace()
            .last()?
            .parse::<u32>()
            .ok()?;
        if local != pid {
            return None;
        }
        let group = fs::read_to_string(proc.join("cgroup")).ok()?;
        (process_start(visible).ok().flatten() == Some(ticks)).then_some(group)
    };
    if fs::metadata("/proc/self/ns/pid").ok()?.ino() == namespace {
        return for_pid(pid);
    }
    fs::read_dir("/proc")
        .ok()?
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .find_map(for_pid)
}

/// Read-only lock roster projection. Never exposes the participant argv, cwd,
/// PID, or raw metadata; never acquires the lock or removes stale records.
pub(crate) fn roster_waits(state: &Path) -> crew_observe::LockWaits {
    let mut result = BTreeMap::new();
    let Some(home) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    else {
        return result;
    };
    if state != home.join(".local/state/crew") {
        return result;
    }
    let dir = home.join(".local/state/crew/locks");
    let Ok(owners) = kernel_holders() else {
        return result;
    };
    let Ok(entries) = fs::read_dir(&dir) else {
        return result;
    };
    let Ok(now) = boottime_ns() else {
        return result;
    };
    for entry in entries.flatten() {
        let filename = entry.file_name();
        let Some(name) = filename
            .to_str()
            .and_then(|s| s.strip_suffix(".lock"))
            .and_then(|s| lock_name(s).ok())
        else {
            continue;
        };
        let Ok(file) = open_lock(&entry.path(), false) else {
            continue;
        };
        let Ok(metadata) = file.metadata() else {
            continue;
        };
        let kernel_holder = owners.contains_key(&FileId::from(metadata));
        let Ok(records) = read_records(
            &dir.join(format!("{name}.lock.records")),
            &file,
            None,
            false,
        ) else {
            continue;
        };
        // Each retained holding record is independently fenced by its OFD byte lock;
        // /proc/locks can be filtered by PID namespace. Never probe by taking flock.
        if !kernel_holder && !records.iter().any(|r| r.holding) {
            continue;
        }
        let mut holders = records.iter().filter(|r| r.holding);
        let owner = holders
            .next()
            .filter(|r| crew_web::dto::valid_name(&r.participant.seat));
        let owner = owner.filter(|_| holders.next().is_none());
        let reason = if let Some(owner) = owner {
            let seconds = now.saturating_sub(owner.since_ns) / 1_000_000_000;
            let elapsed = if seconds >= 60 {
                format!("{} min", seconds / 60)
            } else {
                format!("{seconds} s")
            };
            format!(
                "waiting for lock {name} (held by {}, {elapsed})",
                owner.participant.seat
            )
        } else {
            format!("waiting for lock {name} (holder unobserved)")
        };
        for waiter in records
            .iter()
            .filter(|r| !r.holding && crew_web::dto::valid_name(&r.participant.seat))
        {
            // A job inherits CREW_NAME from its submitting seat. Attribute by
            // the witnessed process identity and its kernel unit, not that name.
            let Some(group) = waiter_cgroup(waiter) else {
                continue;
            };
            let key = match roster_job_id(&group) {
                Some(id) => format!("job:{id}"),
                None => waiter.participant.seat.clone(),
            };
            result.entry(key).or_insert_with(|| crew_observe::LockWait {
                reason: reason.clone(),
                since: waiter.participant.started_at.to_rfc3339(),
            });
        }
    }
    result
}

fn describe(person: &Observed) -> String {
    let p = &person.participant;
    format!(
        "{:?}, pid {}, {}s, cwd {:?}, command {:?}",
        p.seat, p.pid, person.elapsed_seconds, p.cwd, p.command
    )
}

fn describe_holder(holder: &Holder) -> String {
    match holder {
        Holder::Crew(person) => format!("holder {}", describe(person)),
        Holder::Unknown { pid: Some(pid) } => format!("unknown holder, pid {pid}"),
        Holder::Unknown { pid: None } => "unknown holder".into(),
    }
}

fn print_status(dir: &Path, name: Option<String>, json: bool) -> io::Result<()> {
    let named = name.is_some();
    let names = match name {
        Some(name) => vec![name],
        None => match fs::read_dir(dir) {
            Ok(entries) => {
                let mut names = Vec::new();
                for entry in entries {
                    let entry = entry?;
                    let filename = entry.file_name();
                    if entry.file_type()?.is_file()
                        && let Some(name) = filename
                            .to_str()
                            .and_then(|name| name.strip_suffix(".lock"))
                        && let Ok(name) = lock_name(name)
                    {
                        names.push(name);
                    }
                }
                names.sort_unstable();
                names
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        },
    };
    let owners = kernel_holders()?;
    let statuses = names
        .into_iter()
        .map(|name| snapshot(dir, name, &owners))
        .collect::<io::Result<Vec<_>>>()?;
    let mut stdout = io::stdout().lock();
    if json {
        if named {
            serde_json::to_writer(&mut stdout, &statuses[0])?;
        } else {
            serde_json::to_writer(&mut stdout, &statuses)?;
        }
        writeln!(stdout)?;
    } else {
        for status in statuses {
            let holder = status
                .holder
                .as_ref()
                .map_or_else(|| "free".into(), describe_holder);
            writeln!(stdout, "{}: {holder}", status.name)?;
            for waiter in status.waiters {
                let lane = if waiter.priority {
                    "priority"
                } else {
                    "ordinary"
                };
                writeln!(stdout, "  waiter [{lane}] {}", describe(&waiter))?;
            }
        }
    }
    stdout.flush()
}

fn poll_queue(
    file: &File,
    records_dir: &Path,
    path: &RecordPath,
    record: &mut Record,
    queued: bool,
    remaining: impl FnOnce() -> bool,
) -> io::Result<Option<bool>> {
    const QUEUE_BYTE: i64 = 1;
    // Serialize publication and the head's flock attempt. Otherwise a waiter
    // could use an earlier queue snapshot after a priority waiter joins.
    if byte_lock(file, libc::F_SETLK, QUEUE_BYTE, libc::F_WRLCK)?.is_none() {
        return Ok(None);
    }
    let polled = (|| {
        let records = records(records_dir, file, Some(path))?;
        let mut waiters = records.iter().filter(|other| !other.holding);
        if queued {
            let head = waiters.all(|other| waiter_order(record) < waiter_order(other));
            return Ok(head && remaining() && try_lock(file)?);
        }
        let latest = waiters.map(|other| other.since_ns).max();
        if !remaining() {
            return Ok(false);
        }
        if latest.is_none() && try_lock(file)? {
            return Ok(true);
        }
        // Assign the order and publish together so an unpublished waiter
        // cannot later appear ahead of an already visible one.
        record.since_ns = boottime_ns()?.max(latest.map_or(0, |time| time.saturating_add(1)));
        record.participant.started_at = chrono::Utc::now();
        path.publish(record)?;
        Ok(false)
    })();
    byte_lock(file, libc::F_SETLK, QUEUE_BYTE, libc::F_UNLCK)?;
    polled.map(Some)
}

fn report_contention(
    file: &File,
    records_dir: &Path,
    path: &RecordPath,
    record: &Record,
    name: &str,
) {
    let holder = (|| {
        let mut records = records(records_dir, file, Some(path))?;
        let pid = kernel_holders()?.get(&record.file).copied().flatten();
        Ok::<_, io::Error>(recorded_holder(
            &mut records,
            record.file,
            pid,
            boottime_ns()?,
        ))
    })()
    .unwrap_or(Holder::Unknown { pid: None });
    eprintln!("{name}: {}", describe_holder(&holder));
}

fn acquire(
    file: &File,
    records_dir: &Path,
    path: &RecordPath,
    record: &mut Record,
    name: &str,
    limit: Option<Duration>,
) -> io::Result<bool> {
    if limit == Some(Duration::ZERO) {
        let acquired = try_lock(file)?;
        if !acquired {
            report_contention(file, records_dir, path, record, name);
        }
        return Ok(acquired);
    }
    let start = Instant::now();
    let limit = limit.unwrap_or(Duration::MAX);
    let mut queued = false;
    while start.elapsed() < limit {
        if let Some(acquired) = poll_queue(file, records_dir, path, record, queued, || {
            start.elapsed() < limit
        })? {
            if acquired {
                return Ok(true);
            }
            if !queued && start.elapsed() < limit {
                queued = true;
                report_contention(file, records_dir, path, record, name);
                continue;
            }
        }
        thread::sleep(
            limit
                .saturating_sub(start.elapsed())
                .min(Duration::from_millis(50)),
        );
    }
    Ok(false)
}

fn run_command<L>(
    dir: &Path,
    boot: &str,
    args: Args,
    admit: impl FnOnce() -> Result<L, crate::host_lease::AdmissionError>,
) -> io::Result<i32> {
    let name = args.name.expect("clap requires the lock name with CMD");
    DirBuilder::new().mode(0o700).recursive(true).create(dir)?;
    let file = open_lock(&dir.join(format!("{name}.lock")), true)?;
    let records_dir = dir.join(format!("{name}.lock.records"));
    let pid = process::id();
    let path = RecordPath::new(&records_dir, &file, boot, pid)?;
    let mut record = Record {
        file: file.metadata()?.into(),
        since_ns: boottime_ns()?,
        holding: false,
        priority: args.priority
            || std::env::var_os("CREW_LOCK_PRIORITY").is_some_and(|lock| lock == name.as_str()),
        identity: None,
        participant: Participant {
            pid,
            seat: crate::operations::whoami(),
            cwd: std::env::current_dir()?.to_string_lossy().into_owned(),
            command: args
                .command
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect(),
            started_at: chrono::Utc::now(),
        },
    };
    if !acquire(
        &file,
        &records_dir,
        &path,
        &mut record,
        &name,
        args.wait.map(Duration::from_secs),
    )? {
        eprintln!("{name}: timed out waiting for lock");
        return Ok(1);
    }
    // Prune dead records even when the next acquisition is uncontended.
    records(&records_dir, &file, Some(&path))?;
    record.holding = true;
    record.since_ns = boottime_ns()?;
    record.participant.started_at = chrono::Utc::now();
    path.publish(&record)?;

    let mut child = Command::new(&args.command[0]);
    child.args(&args.command[1..]);
    // A queued waiter is not an admitted workload. Recheck after acquiring
    // the project lock; on refusal both its descriptor and record drop.
    let _lease = match admit() {
        Ok(lease) => lease,
        Err(error) => {
            eprintln!("crew lock: {}", error.reason);
            return Ok(error.code);
        }
    };
    // The supervisor holds both leases and the ownership witness until the foreground child exits.
    let status = match child.status() {
        Ok(status) => status,
        Err(error) => {
            eprintln!("crew lock: {:?}: {error}", args.command[0]);
            return Ok(if error.kind() == io::ErrorKind::NotFound {
                127
            } else {
                126
            });
        }
    };
    Ok(status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or_default()))
}

pub fn run(args: Args) -> i32 {
    let result = (|| {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|home| home.is_absolute())
            .ok_or_else(|| io::Error::other("HOME must name an absolute directory"))?;
        let dir = home.join(".local/state/crew/locks");
        match args.action {
            Some(Action::Status { name, json }) => print_status(&dir, name, json).map(|()| 0),
            None => {
                // Fail fast if admission is closed, without retaining a fresh
                // host lease while waiting for the project lock.
                if let Err(error) = crate::host_lease::shared_precheck() {
                    eprintln!("crew lock: {}", error.reason);
                    return Ok(error.code);
                }
                let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
                run_command(&dir, boot.trim(), args, crate::host_lease::shared_for_exec)
            }
        }
    })();
    result.unwrap_or_else(|error| {
        eprintln!("crew lock: {error}");
        2
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    // `nested_command` forks child processes that inherit open descriptors
    // until `execve`, which can briefly hold an OFD lock open across
    // `drop(file)` in a sibling test thread.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn record_liveness_uses_exact_ofd_witness_not_observers_boot_view() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("crew-lock-boot-view-{}", process::id()));
        DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let records_dir = dir.join("fixture.lock.records");
        let lock = dir.join("fixture.lock");
        let file = open_lock(&lock, true).unwrap();
        assert!(try_lock(&file).unwrap());
        let foreign_boot = "00000000-0000-0000-0000-000000000000";
        let path = RecordPath::new(&records_dir, &file, foreign_boot, process::id()).unwrap();
        let record = Record {
            file: file.metadata().unwrap().into(),
            since_ns: boottime_ns().unwrap(),
            holding: true,
            priority: false,
            identity: None,
            participant: Participant {
                pid: process::id(),
                seat: "fixture".into(),
                cwd: dir.to_string_lossy().into_owned(),
                command: vec!["true".into()],
                started_at: chrono::Utc::now(),
            },
        };
        path.publish(&record).unwrap();
        // Same record bytes and inode, but a different stem with no OFD
        // witness. The foreign boot view is neither sufficient nor disqualifying.
        let stale = records_dir.join(path.0.file_name().unwrap().to_str().unwrap().replacen(
            foreign_boot,
            "11111111-1111-1111-1111-111111111111",
            1,
        ));
        fs::copy(&path.0, &stale).unwrap();
        let observer = open_lock(&lock, false).unwrap();
        let observed = records(&records_dir, &observer, None).unwrap();
        assert_eq!(observed.len(), 1);
        assert_eq!(observed[0].participant.seat, "fixture");
        assert!(observed[0].holding);
        assert!(path.0.exists());
        assert!(!stale.exists());
        drop(file);
        assert!(records(&records_dir, &observer, None).unwrap().is_empty());
        assert!(!path.0.exists());
        drop(path);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn nested_command_has_no_lock_fd_while_supervisor_holds_flock() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("crew-lock-cloexec-{}", process::id()));
        DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let ready = dir.join("ready");
        let release = dir.join("release");
        let lock = dir.join("fixture.lock");
        let command = r#"
import os, sys, time
from pathlib import Path

ready, release, lock = map(Path, sys.argv[1:])
lock_fds = []
for fd in Path('/proc/self/fd').iterdir():
    try:
        if fd.samefile(lock):
            lock_fds.append(fd.name)
    except FileNotFoundError:
        continue
witness = ready.with_suffix('.pending')
witness.write_text(','.join(sorted(lock_fds)))
witness.rename(ready)
deadline = time.monotonic() + 5
while not release.exists():
    if time.monotonic() >= deadline:
        sys.exit(1)
    time.sleep(0.01)
"#;
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
        thread::scope(|scope| {
            let supervisor = scope.spawn(|| {
                run_command(
                    &dir,
                    boot.trim(),
                    Args {
                        name: Some("fixture".into()),
                        wait: None,
                        priority: false,
                        action: None,
                        command: [
                            "/usr/bin/env".into(),
                            "/bin/sh".into(),
                            "-c".into(),
                            "exec /usr/bin/python3 -c \"$@\"".into(),
                            "sh".into(),
                            command.into(),
                            ready.as_os_str().into(),
                            release.as_os_str().into(),
                            lock.as_os_str().into(),
                        ]
                        .into(),
                    },
                    // Isolate the named-lock CLOEXEC unit from the host-wide root.
                    // The native replay separately exercises real host admission.
                    || Ok(()),
                )
            });
            let start = Instant::now();
            while !ready.exists() && start.elapsed() < Duration::from_secs(5) {
                thread::sleep(Duration::from_millis(10));
            }
            let raw_flock = || {
                Command::new("/usr/bin/flock")
                    .arg("--nonblock")
                    .arg(&lock)
                    .arg("/usr/bin/true")
                    .status()
                    .unwrap()
                    .code()
            };
            let observed = fs::read_to_string(&ready);
            let contended = raw_flock();
            File::create(&release).unwrap();
            let status = supervisor.join().unwrap().unwrap();
            let free = raw_flock();
            fs::remove_dir_all(&dir).unwrap();

            assert_eq!(
                observed.unwrap(),
                "",
                "named lock descriptor reached the child"
            );
            assert_eq!(contended, Some(1));
            assert_eq!(status, 0);
            assert_eq!(free, Some(0));
        });
    }
}
