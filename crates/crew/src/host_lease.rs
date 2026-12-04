use chrono::{DateTime, Utc};
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Write},
    mem::{MaybeUninit, transmute},
    os::{
        fd::{AsRawFd, FromRawFd, RawFd},
        unix::{
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::Command,
};

type Result<T> = std::result::Result<T, String>;

#[derive(Subcommand)]
pub enum LeaseCommand {
    /// Show the booking and whether the host lease is available.
    Status,
    /// Reserve one timing slot using a reviewed schedule receipt.
    Book(Booking),
    /// Cancel a booking that has not started.
    Cancel { id: String },
    /// Run the timing and cleanup command inside its reserved slot.
    Timing {
        id: String,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<OsString>,
    },
}

#[derive(Args, Serialize, Deserialize)]
pub struct Booking {
    #[arg(long)]
    id: String,
    #[arg(long)]
    schedule_sha256: String,
    #[arg(long)]
    drain_at: DateTime<Utc>,
    #[arg(long)]
    start_at: DateTime<Utc>,
    #[arg(long)]
    start_by: DateTime<Utc>,
    #[arg(long)]
    cleanup_by: DateTime<Utc>,
    #[arg(skip)]
    started: bool,
}

impl Booking {
    fn draining(&self, now: DateTime<Utc>) -> bool {
        !self.started && self.drain_at <= now && now <= self.start_by
    }

    fn validate(&self, now: DateTime<Utc>) -> Result<()> {
        if self.id.is_empty()
            || self.schedule_sha256.len() != 64
            || !self
                .schedule_sha256
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
            || !(now <= self.drain_at
                && self.drain_at <= self.start_at
                && self.start_at <= self.start_by
                && self.start_by < self.cleanup_by)
        {
            return Err("host lease: invalid booking identity, schedule digest, or window".into());
        }
        Ok(())
    }
}

struct Admission {
    root: PathBuf,
    _mutex: File,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Pin {
    device: u64,
    inode: u64,
    btrfs_fsid: Option<u64>,
}

impl Pin {
    fn read(file: &File) -> Result<Self> {
        let (device, inode) = inode(&file.metadata().map_err(lease_io)?);
        let mut stats = MaybeUninit::<libc::statfs>::uninit();
        if unsafe { libc::fstatfs(file.as_raw_fd(), stats.as_mut_ptr()) } == -1 {
            return Err(lease_io(io::Error::last_os_error()));
        }
        let stats = unsafe { stats.assume_init() };
        let btrfs_fsid = if stats.f_type == libc::BTRFS_SUPER_MAGIC {
            // Linux fsid_t is two 32-bit words. Pack them in glibc statvfs order.
            let [low, high] = unsafe { transmute::<libc::fsid_t, [u32; 2]>(stats.f_fsid) };
            let fsid = u64::from(low) | (u64::from(high) << 32);
            (fsid != 0).then_some(fsid)
        } else {
            None
        };
        Ok(Self {
            device,
            inode,
            btrfs_fsid,
        })
    }

    fn matches(self, saved: Self) -> bool {
        // Btrfs can renumber its anonymous devices after reboot. Its statfs ID
        // incorporates the filesystem UUID and subvolume ID, so allow renumbering
        // only with a matching nonzero Btrfs ID for each changed device. Every
        // inode must still match. Persist the observed device numbers atomically
        // while the same admission mutex is held.
        self.inode == saved.inode
            && self.btrfs_fsid == saved.btrfs_fsid
            && (self.device == saved.device || self.btrfs_fsid.is_some())
    }
}

impl Admission {
    fn lock() -> Result<(Self, File)> {
        Self::at(&lease_root())
    }

    fn at(root: &Path) -> Result<(Self, File)> {
        // A disposable build can use its own root. Runtime HOME and CREW_STATE cannot split it.
        if !root.is_absolute() {
            return Err("host lease root must be an absolute path".into());
        }
        let root = root.to_owned();
        match fs::DirBuilder::new().mode(0o700).create(&root) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
            Err(error) => return Err(format!("host lease root: {error}")),
        }
        let directory = File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&root)
            .map_err(lease_io)?;
        if !private(&directory.metadata().map_err(lease_io)?) {
            return Err("host lease: unsafe directory".into());
        }
        let mutex = open_lock(&root.join("admission.lock"))?;
        mutex.lock().map_err(lease_io)?;
        let host = open_lock(&root.join("host.lock"))?;
        let pins = [
            Pin::read(&directory)?,
            Pin::read(&mutex)?,
            Pin::read(&host)?,
        ];
        let admission = Self {
            root,
            _mutex: mutex,
        };
        admission.check_pins(pins)?;
        Ok((admission, host))
    }

    fn check_pins(&self, pins: [Pin; 3]) -> Result<()> {
        if let Some(saved) = self.read_json::<[Pin; 3]>("identity.json")? {
            if pins == saved {
                return Ok(());
            }
            if !pins
                .iter()
                .zip(saved)
                .all(|(pin, saved)| pin.matches(saved))
            {
                return Err("host lease: pinned device or inode changed".into());
            }
        }
        self.write_json("identity.json", &pins)
    }

    fn read_json<T: DeserializeOwned>(&self, name: &str) -> Result<Option<T>> {
        let file = match File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.root.join(name))
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(lease_io(error)),
        };
        check_file(&file)?;
        serde_json::from_reader(file)
            .map(Some)
            .map_err(|error| format!("host lease {name}: {error}"))
    }

    fn write_json(&self, name: &str, value: &impl Serialize) -> Result<()> {
        let path = self.root.join(format!("{name}.next"));
        let mut file = open_lock(&path)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(lease_io)?;
        file.set_len(0).map_err(lease_io)?;
        serde_json::to_writer(&mut file, value)
            .map_err(|error| format!("host lease {name}: {error}"))?;
        file.flush()
            .and_then(|()| file.sync_all())
            .map_err(lease_io)?;
        fs::rename(path, self.root.join(name)).map_err(lease_io)?;
        self.sync()
    }

    fn sync(&self) -> Result<()> {
        File::open(&self.root)
            .and_then(|directory| directory.sync_all())
            .map_err(lease_io)
    }
}

fn inode(metadata: &fs::Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}

fn private(metadata: &fs::Metadata) -> bool {
    metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o077 == 0
}

fn check_file(file: &File) -> Result<()> {
    let metadata = file.metadata().map_err(lease_io)?;
    if !metadata.is_file() || metadata.nlink() != 1 || !private(&metadata) {
        return Err("host lease: unsafe file".into());
    }
    Ok(())
}

fn open_lock(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(lease_io)?;
    check_file(&file)?;
    if file.as_raw_fd() < 3 {
        return duplicate_lease_fd(file.as_raw_fd());
    }
    Ok(file)
}

fn duplicate_lease_fd(fd: RawFd) -> Result<File> {
    let duplicate = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
    if duplicate == -1 {
        return Err(lease_io(io::Error::last_os_error()));
    }
    // The returned descriptor owns a reference to the same open description.
    Ok(unsafe { File::from_raw_fd(duplicate) })
}

fn lease_io(error: io::Error) -> String {
    format!("host lease: {error}")
}

fn available(result: std::result::Result<(), TryLockError>) -> Result<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(error)) => Err(lease_io(error)),
    }
}

fn held(reason: &str) -> ! {
    eprintln!("crew: host lease held: {reason}");
    std::process::exit(75);
}

fn lease_root() -> PathBuf {
    // Runtime HOME and CREW_STATE cannot split the host-wide inode. Only a
    // separately compiled disposable binary can select a different root.
    option_env!("CREW_HOST_LEASE_PILOT_ROOT").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(format!("/var/tmp/lkjagents-host-lease-{}", unsafe { libc::geteuid() })))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Shared,
    Exclusive,
}

// An open descriptor is not necessarily a held lease. Linux fdinfo identifies
// the flock on the exact open file description, including inherited carriers
// after the original acquiring PID has exited. Compare the stat identity too
// (the row in fdinfo can name the backing inode on overlayfs).
fn fd_mode(info: &str) -> Option<Mode> {
    info.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        if fields.next()? != "lock:" || fields.nth(1)? != "FLOCK" || fields.next()? != "ADVISORY" {
            return None;
        }
        match fields.next()? {
            "READ" => Some(Mode::Shared),
            "WRITE" => Some(Mode::Exclusive),
            _ => None,
        }
    })
}

fn carriers(proc: &Path, id: (u64, u64)) -> io::Result<Vec<(RawFd, Mode)>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(proc.join("fd"))? {
        let entry = entry?;
        let Some(fd) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<RawFd>().ok())
        else {
            continue;
        };
        let path = entry.path();
        if fs::metadata(&path).ok().map(|m| inode(&m)) != Some(id) {
            continue;
        }
        let info = match fs::read_to_string(proc.join("fdinfo").join(entry.file_name())) {
            Ok(info) => info,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if fs::metadata(&path).ok().map(|m| inode(&m)) == Some(id)
            && let Some(mode) = fd_mode(&info)
        {
            found.push((fd, mode));
        }
    }
    Ok(found)
}

fn inherited(host: &File) -> Result<Option<(RawFd, Mode)>> {
    let id = inode(&host.metadata().map_err(lease_io)?);
    Ok(carriers(Path::new("/proc/self"), id)
        .map_err(lease_io)?
        .into_iter()
        .next())
}

fn visible_holders(host: &File) -> Result<Vec<Value>> {
    let id = inode(&host.metadata().map_err(lease_io)?);
    let mut holders = Vec::new();
    for entry in fs::read_dir("/proc").map_err(lease_io)?.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let path = entry.path();
        // A PID may be reused during the walk. Bind the observation to start ticks.
        let start = || -> Option<u64> {
            fs::read_to_string(path.join("stat"))
                .ok()?
                .rsplit_once(')')?
                .1
                .split_whitespace()
                .nth(19)?
                .parse()
                .ok()
        };
        let Some(ticks) = start() else {
            continue;
        };
        let Ok(fds) = carriers(&path, id) else {
            continue;
        };
        let Ok(comm) = fs::read_to_string(path.join("comm")) else {
            continue;
        };
        if let Some((_, mode)) = fds.first()
            && start() == Some(ticks)
        {
            holders.push(json!({"pid":pid,"start_ticks":ticks,"comm":comm.trim_end(),"mode":mode}));
        }
    }
    holders.sort_by_key(|row| row["pid"].as_u64());
    Ok(holders)
}

// Never unlock an inherited open description or convert its flock mode.
// The owned descriptor closes on error; the borrowed one remains with its
// enclosing tree. In both cases exec inherits the original description.
pub struct Lease {
    fd: RawFd,
    identity: (u64, u64),
    _owned: Option<File>,
}

#[derive(Debug)]
pub struct AdmissionError {
    pub code: i32,
    pub reason: String,
}

impl From<String> for AdmissionError {
    fn from(reason: String) -> Self {
        Self { code: 2, reason }
    }
}

fn busy(reason: &str) -> AdmissionError {
    AdmissionError {
        code: 75,
        reason: format!("host lease held: {reason}"),
    }
}

fn shared_at(admission: Admission, host: File) -> std::result::Result<Lease, AdmissionError> {
    let identity = inode(&host.metadata().map_err(lease_io)?);
    if let Some((fd, _)) = inherited(&host)? {
        // Nested work belongs to the already admitted tree, including cleanup
        // after drain begins or inside an exclusive timing command.
        if fd < 3 {
            let file = duplicate_lease_fd(fd)?;
            return Ok(Lease {
                fd: file.as_raw_fd(),
                identity,
                _owned: Some(file),
            });
        }
        return Ok(Lease {
            fd,
            identity,
            _owned: None,
        });
    }
    let booking: Option<Booking> = admission.read_json("booking.json")?;
    if booking.is_some_and(|slot| slot.draining(Utc::now())) {
        return Err(busy("timing slot is draining"));
    }
    if !available(host.try_lock_shared())? {
        return Err(busy("exclusive timing in progress"));
    }
    Ok(Lease {
        fd: host.as_raw_fd(),
        identity,
        _owned: Some(host),
    })
}

/// Check admission without keeping a newly acquired flock across a project-lock wait.
/// Borrowed descriptors are left untouched; launch must still recheck admission.
pub fn shared_precheck() -> std::result::Result<(), AdmissionError> {
    let (admission, host) = Admission::lock()?;
    drop(shared_at(admission, host)?);
    Ok(())
}

pub fn shared_for_exec() -> std::result::Result<Lease, AdmissionError> {
    let (admission, host) = Admission::lock()?;
    let lease = shared_at(admission, host)?;
    inherit(lease.fd)?;
    Ok(lease)
}

impl Lease {
    pub fn fd(&self) -> RawFd {
        self.fd
    }

    pub fn identity(&self) -> (u64, u64) {
        self.identity
    }
}

pub fn shared_or_exit() -> Result<Lease> {
    match shared_for_exec() {
        Ok(lease) => Ok(lease),
        Err(error) if error.code == 75 => {
            eprintln!("crew: {}", error.reason);
            std::process::exit(75);
        }
        Err(error) => Err(error.reason),
    }
}

fn inherit(fd: RawFd) -> Result<()> {
    // Flock follows this open file description into exec and its descendants.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, 0) } == -1 {
        return Err(lease_io(io::Error::last_os_error()));
    }
    Ok(())
}

fn current_mode(host: &File) -> Result<Option<Mode>> {
    if available(host.try_lock())? {
        host.unlock().map_err(lease_io)?;
        Ok(None)
    } else if available(host.try_lock_shared())? {
        host.unlock().map_err(lease_io)?;
        Ok(Some(Mode::Shared))
    } else {
        Ok(Some(Mode::Exclusive))
    }
}

pub fn run(command: LeaseCommand) -> Result<Value> {
    let (admission, host) = Admission::lock()?;
    let booking: Option<Booking> = admission.read_json("booking.json")?;
    let now = Utc::now();
    match command {
        LeaseCommand::Status => {
            let metadata = host.metadata().map_err(lease_io)?;
            let mode = current_mode(&host)?;
            Ok(json!({"at":now,"available":mode.is_none(),"mode":mode,
                      "draining":booking.as_ref().is_some_and(|slot| slot.draining(now)),
                      "booking":booking,"holders":visible_holders(&host)?,
                      "holder_scope":"visible_pid_namespace; kernel contention is authoritative",
                      "schedule_review_required":["cron", "systemd timers", "listeners", "queued detached jobs", "direct workloads"],
                      "host_lock":admission.root.join("host.lock"),
                      "device":metadata.dev(),"inode":metadata.ino()}))
        }
        LeaseCommand::Book(slot) => {
            slot.validate(now)?;
            if booking.is_some_and(|prior| !prior.started && now <= prior.start_by)
                || current_mode(&host)? == Some(Mode::Exclusive)
            {
                held("another timing slot is booked or running");
            }
            admission.write_json("booking.json", &slot)?;
            Ok(json!({"outcome":"booked","booking":slot}))
        }
        LeaseCommand::Cancel { id } => {
            if !booking.is_some_and(|slot| slot.id == id && !slot.started) {
                return Err("host lease: no matching unstarted booking".into());
            }
            fs::remove_file(admission.root.join("booking.json")).map_err(lease_io)?;
            admission.sync()?;
            Ok(json!({"outcome":"cancelled","id":id}))
        }
        LeaseCommand::Timing { id, command } => {
            if let Some((_, mode)) = inherited(&host)? {
                return Err(match mode {
                    Mode::Shared => "host lease: nested shared-to-exclusive upgrade refused",
                    Mode::Exclusive => "host lease: nested exclusive timing refused",
                }
                .into());
            }
            let Some(mut slot) = booking.filter(|slot| slot.id == id && !slot.started) else {
                return Err("host lease: no matching unstarted booking".into());
            };
            if now < slot.start_at || now > slot.start_by {
                held("outside the booked start window");
            }
            if !available(host.try_lock())? {
                held("competing work still holds the host lease");
            }
            let (exe, args) = command
                .split_first()
                .ok_or("host lease: missing timing command")?;
            inherit(host.as_raw_fd())?;
            slot.started = true;
            admission.write_json("booking.json", &slot)?;
            if Utc::now() > slot.start_by {
                held("booked start window expired before exec");
            }
            drop(admission);
            Err(format!(
                "host timing exec: {}",
                Command::new(exe).args(args).exec()
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            Self(std::env::temp_dir().join(format!(
                "crew-host-lease-unit-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            )))
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn exact_open_description_and_nested_shared_reuse() {
        let root = Fixture::new();
        let (admission, host) = Admission::at(&root.0).unwrap();
        assert_eq!(inherited(&host).unwrap(), None); // just opening is not a lease
        assert_eq!(current_mode(&host).unwrap(), None);
        host.try_lock_shared().unwrap();
        assert_eq!(
            inherited(&host).unwrap(),
            Some((host.as_raw_fd(), Mode::Shared))
        );
        let now = Utc::now();
        admission
            .write_json(
                "booking.json",
                &Booking {
                    id: "fixture".into(),
                    schedule_sha256: "a".repeat(64),
                    drain_at: now - Duration::seconds(1),
                    start_at: now,
                    start_by: now + Duration::seconds(60),
                    cleanup_by: now + Duration::seconds(120),
                    started: false,
                },
            )
            .unwrap();
        drop(admission);
        let (admission, probe) = Admission::at(&root.0).unwrap();
        assert_eq!(current_mode(&probe).unwrap(), Some(Mode::Shared));
        let nested = shared_at(admission, probe).unwrap();
        assert_eq!(nested.fd(), host.as_raw_fd());
        drop(nested);
        let probe = open_lock(&root.0.join("host.lock")).unwrap();
        assert_eq!(current_mode(&probe).unwrap(), Some(Mode::Shared));
        drop(host);
        assert_eq!(current_mode(&probe).unwrap(), None);
        let (admission, probe) = Admission::at(&root.0).unwrap();
        assert!(matches!(
            shared_at(admission, probe),
            Err(AdmissionError { code: 75, .. })
        ));
    }

    #[test]
    fn exclusive_is_never_converted_by_nested_shared() {
        let root = Fixture::new();
        let (admission, host) = Admission::at(&root.0).unwrap();
        host.try_lock().unwrap();
        drop(admission);
        let (admission, probe) = Admission::at(&root.0).unwrap();
        assert_eq!(
            inherited(&probe).unwrap(),
            Some((host.as_raw_fd(), Mode::Exclusive))
        );
        let nested = shared_at(admission, probe).unwrap();
        assert_eq!(nested.fd(), host.as_raw_fd());
        drop(nested);
        let probe = open_lock(&root.0.join("host.lock")).unwrap();
        assert_eq!(current_mode(&probe).unwrap(), Some(Mode::Exclusive));
        drop(host);
        assert_eq!(current_mode(&probe).unwrap(), None);
    }

    #[test]
    fn pinned_inode_and_booking_validation() {
        let root = Fixture::new();
        let (admission, host) = Admission::at(&root.0).unwrap();
        let now = Utc::now();
        let mut slot = Booking {
            id: "fixture".into(),
            schedule_sha256: "a".repeat(64),
            drain_at: now + Duration::seconds(1),
            start_at: now + Duration::seconds(2),
            start_by: now + Duration::seconds(3),
            cleanup_by: now + Duration::seconds(4),
            started: false,
        };
        assert!(slot.validate(now).is_ok());
        assert!(!slot.draining(now));
        assert!(slot.draining(slot.start_by));
        slot.started = true;
        assert!(!slot.draining(slot.start_by));
        slot.cleanup_by = slot.start_by;
        assert!(slot.validate(now).is_err());
        drop(admission);
        drop(host);
        fs::rename(root.0.join("host.lock"), root.0.join("original")).unwrap();
        assert!(
            matches!(Admission::at(&root.0), Err(reason) if reason.contains("pinned device or inode changed"))
        );
    }

    #[test]
    fn btrfs_device_renumbering_refreshes_the_pin() {
        let root = Fixture::new();
        let (admission, _) = Admission::at(&root.0).unwrap();
        let saved = [
            Pin {
                device: 144,
                inode: 100,
                btrfs_fsid: Some(42),
            },
            Pin {
                device: 144,
                inode: 101,
                btrfs_fsid: Some(42),
            },
            Pin {
                device: 144,
                inode: 102,
                btrfs_fsid: Some(42),
            },
        ];
        admission.write_json("identity.json", &saved).unwrap();
        let current = saved.map(|pin| Pin { device: 154, ..pin });

        for index in 0..saved.len() {
            let mut replacement = current;
            replacement[index].inode += 100;
            assert!(admission.check_pins(replacement).is_err());

            let mut foreign = current;
            foreign[index].btrfs_fsid = Some(43);
            assert!(admission.check_pins(foreign).is_err());
        }
        assert_eq!(admission.read_json("identity.json").unwrap(), Some(saved));

        let path = root.0.join("identity.json");
        let original = File::open(&path).unwrap();
        admission.check_pins(current).unwrap();
        assert_eq!(admission.read_json("identity.json").unwrap(), Some(current));
        let metadata = path.metadata().unwrap();
        assert_ne!(metadata.ino(), original.metadata().unwrap().ino());
        assert_eq!(metadata.mode() & 0o777, 0o600);
        assert!(admission.check_pins(current).is_ok());
        assert_eq!(path.metadata().unwrap().ino(), metadata.ino());
    }

    #[test]
    fn changed_device_requires_btrfs_evidence() {
        let saved = Pin {
            device: 144,
            inode: 100,
            btrfs_fsid: None,
        };
        assert!(
            !Pin {
                device: 154,
                ..saved
            }
            .matches(saved)
        );
    }

    #[test]
    fn root_must_be_absolute() {
        for root in ["", "relative-pilot"] {
            assert!(
                matches!(Admission::at(Path::new(root)), Err(reason) if reason.contains("absolute path"))
            );
        }
    }

    #[test]
    fn fdinfo_requires_flock_not_posix_or_open_fd() {
        assert_eq!(fd_mode("pos:\t0\nflags:\t0100002\n"), None);
        assert_eq!(
            fd_mode("lock: 1: OFDLCK ADVISORY WRITE -1 00:1:42 0 0"),
            None
        );
        assert_eq!(
            fd_mode("lock: 1: FLOCK ADVISORY READ 1 00:1:42 0 EOF"),
            Some(Mode::Shared)
        );
        assert_eq!(
            fd_mode("lock: 1: FLOCK ADVISORY WRITE 1 00:1:42 0 EOF"),
            Some(Mode::Exclusive)
        );
    }
}
