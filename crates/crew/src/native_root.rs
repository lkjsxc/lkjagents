//! Offline F2 native-root qualification. This module never constructs a Core client or Store.
use clap::{Args, Subcommand};
use crew_store::native_root::{self as roots, Inspection, Overlap};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::CString,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

const INPUT_LIMIT: u64 = 64 * 1024 * 1024;
const CODE_LIMIT: u64 = 1024 * 1024 * 1024;
type Result<T> = std::result::Result<T, &'static str>;

#[derive(Args)]
pub struct Input {
    #[arg(long)]
    roster: PathBuf,
    #[arg(long)]
    roster_sha256: String,
    #[arg(long)]
    output: PathBuf,
}
#[derive(Subcommand)]
pub enum Command {
    /// Capture a complete census against lead's pinned origin provenance; never admits a native.
    Census {
        #[command(flatten)]
        input: Input,
    },
    /// Qualify the whole frozen roster against a separately pinned complete origin census.
    Qualify {
        #[command(flatten)]
        input: Input,
        #[arg(long)]
        origin: PathBuf,
        #[arg(long)]
        origin_sha256: String,
    },
    /// Recheck one not-yet-started row from an already qualified complete batch.
    Recheck {
        #[command(flatten)]
        input: Input,
        #[arg(long)]
        certificate: PathBuf,
        #[arg(long)]
        certificate_sha256: String,
        #[arg(long)]
        index: u32,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FilePin {
    path: PathBuf,
    sha256: String,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RosterRow {
    index: u32,
    recipient: String,
    native_id: String,
    provider: String,
    provider_home: PathBuf,
    record_root: PathBuf,
    unit: String,
    endpoint: PathBuf,
    generation: String,
    spec: FilePin,
    adapter: FilePin,
    runtime: FilePin,
    runtime_version: String,
    /// Lead-approved unit launcher/isolation files; execution and future mappings remain external.
    launcher_files: Vec<FilePin>,
    /// Produced and independently accepted by lead from the frozen original native-home witness.
    origin_provenance: Option<FilePin>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Roster {
    schema: String,
    candidate_commit: String,
    package_sha256: String,
    sealed_sha256: String,
    sealed_source_sha256: String,
    source_sha256: String,
    expected_moved_count: usize,
    holder_uid: u32,
    rows: Vec<RosterRow>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Provenance {
    schema: String,
    provider: String,
    native_id_sha256: String,
    provider_home_sha256: String,
    record_root_sha256: String,
    source_sha256: String,
    scope: String,
    /// Hash of lead's independent frozen native-ID/home observation. No environment is stored here.
    observation_sha256: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Binding {
    candidate_commit: String,
    package_sha256: String,
    frozen_roster_sha256: String,
    sealed_sha256: String,
    sealed_source_sha256: String,
    source_sha256: String,
    expected_moved_count: usize,
    holder_uid: u32,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct DirectorySurface {
    canonical_path_sha256: String,
    device: u64,
    inode: u64,
    uid: u32,
    gid: u32,
    mode: u32,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct EffectiveHome {
    home: DirectorySurface,
    records: DirectorySurface,
    scope: String,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct RowEvidence {
    index: u32,
    roster_row_sha256: String,
    native_id_sha256: String,
    origin_provenance_sha256: Option<String>,
    original_scope_sha256: Option<String>,
    origin_complete: bool,
    spec_sha256: String,
    expected_adapter_sha256: String,
    expected_runtime_sha256: String,
    expected_runtime_version: String,
    expected_launcher_pins: Vec<(String, String)>,
    endpoint_parent: Option<DirectorySurface>,
    effective_home: Option<EffectiveHome>,
    launch_namespace: String,
    holder_lease: String,
    inspection: Inspection,
    reasons: BTreeSet<String>,
}
impl RowEvidence {
    fn locally_qualified(&self) -> bool {
        self.origin_complete
            && self.inspection.qualified()
            && self.reasons.is_empty()
            && self.holder_lease == "not_yet_started"
            && self.endpoint_parent.is_some()
            && self.effective_home.is_some()
            && self.launch_namespace == "not_yet_witnessed"
    }
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Census {
    schema: String,
    captured_at: String,
    disposition: String,
    origin_authority: String,
    binding: Binding,
    rows: Vec<RowEvidence>,
    overlap: Overlap,
    reasons: BTreeSet<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Certificate {
    schema: String,
    qualified_at: String,
    overall: String,
    decision_scope: String,
    authority_transfer: bool,
    origin_authority: String,
    origin_witness_sha256: String,
    binding: Binding,
    qualified_count: usize,
    locally_qualified_count: usize,
    unique_native_count: usize,
    canonical_root_count: usize,
    physical_root_count: usize,
    origins_complete_count: usize,
    fail_closed_count: usize,
    rows: Vec<RowEvidence>,
    overlap: Overlap,
    reasons: BTreeSet<String>,
}
struct Loaded {
    roster: Roster,
    binding: Binding,
    reasons: BTreeSet<String>,
}

fn hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && s.bytes().any(|b| b != b'0')
}
fn path_digest(path: &Path) -> String {
    roots::digest(path.as_os_str().as_bytes())
}
fn row_digest(row: &RosterRow) -> String {
    roots::digest(&serde_json::to_vec(row).expect("roster row serializes"))
}
fn stamp(meta: &fs::Metadata) -> (u64, u64, u64, i64, i64, i64, i64, u32, u32, u64) {
    (
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec(),
        meta.uid(),
        meta.mode(),
        meta.nlink(),
    )
}
fn protected_bytes(path: &Path, uid: u32, limit: u64) -> Result<Vec<u8>> {
    if !path.is_absolute() || fs::canonicalize(path).ok().as_deref() != Some(path) {
        return Err("input_path");
    }
    let meta = fs::symlink_metadata(path).map_err(|_| "input_unreadable")?;
    if !meta.is_file()
        || meta.uid() != uid
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
        || meta.len() > limit
    {
        return Err("input_owner_type_or_limit");
    }
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| "input_unreadable")?;
    if stamp(&file.metadata().map_err(|_| "input_unreadable")?) != stamp(&meta) {
        return Err("input_changed");
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "input_unreadable")?;
    if bytes.len() as u64 != meta.len()
        || stamp(&file.metadata().map_err(|_| "input_unreadable")?) != stamp(&meta)
        || fs::symlink_metadata(path).ok().map(|m| stamp(&m)) != Some(stamp(&meta))
    {
        return Err("input_changed");
    }
    Ok(bytes)
}
fn pinned_with_limit<T: DeserializeOwned>(pin: &FilePin, uid: u32, limit: u64) -> Result<T> {
    if !hex(&pin.sha256, 64) {
        return Err("input_pin");
    }
    let bytes = protected_bytes(&pin.path, uid, limit)?;
    if roots::digest(&bytes) != pin.sha256 {
        return Err("input_pin");
    }
    let value = crew_store::strict::parse(&bytes).map_err(|_| "input_json")?;
    serde_json::from_value(value).map_err(|_| "input_shape")
}
fn pinned<T: DeserializeOwned>(pin: &FilePin, uid: u32) -> Result<T> {
    pinned_with_limit(pin, uid, INPUT_LIMIT)
}
fn hash_code_file(mut file: File) -> Result<String> {
    let metadata = file.metadata().map_err(|_| "code_unreadable")?;
    if !metadata.is_file() || metadata.len() > CODE_LIMIT {
        return Err("code_file_limit");
    }
    let before = stamp(&metadata);
    let mut sha = Sha256::new();
    let mut bytes = [0_u8; 64 * 1024];
    let mut bounded = (&mut file).take(metadata.len() + 1);
    loop {
        let n = bounded.read(&mut bytes).map_err(|_| "code_unreadable")?;
        if n == 0 {
            break;
        }
        sha.update(&bytes[..n]);
    }
    if stamp(&file.metadata().map_err(|_| "code_unreadable")?) != before {
        return Err("code_changed");
    }
    Ok(format!("{:x}", sha.finalize()))
}
fn executable_digest() -> Result<String> {
    hash_code_file(File::open("/proc/self/exe").map_err(|_| "package_unreadable")?)
}
fn code_pin(pin: &FilePin, uid: u32, executable: bool) -> Result<()> {
    if !hex(&pin.sha256, 64)
        || !pin.path.is_absolute()
        || fs::canonicalize(&pin.path).ok().as_ref() != Some(&pin.path)
    {
        return Err("code_pin");
    }
    let meta = fs::symlink_metadata(&pin.path).map_err(|_| "code_unreadable")?;
    if !meta.is_file() || ![0, uid].contains(&meta.uid()) || meta.mode() & 0o022 != 0 {
        return Err("code_owner_or_type");
    }
    if executable {
        let path = CString::new(pin.path.as_os_str().as_bytes()).map_err(|_| "code_pin")?;
        if unsafe { libc::access(path.as_ptr(), libc::X_OK) } != 0 {
            return Err("code_not_executable");
        }
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(&pin.path)
        .map_err(|_| "code_unreadable")?;
    if stamp(&file.metadata().map_err(|_| "code_unreadable")?) != stamp(&meta) {
        return Err("code_changed");
    }
    if hash_code_file(file)? != pin.sha256
        || fs::symlink_metadata(&pin.path).ok().map(|m| stamp(&m)) != Some(stamp(&meta))
    {
        return Err("code_pin");
    }
    Ok(())
}
fn load(input: &Input) -> Result<Loaded> {
    // Run as the future holder UID; do not accept a caller-declared ownership bypass.
    let uid = unsafe { libc::getuid() };
    let roster: Roster = pinned_with_limit(
        &FilePin {
            path: input.roster.clone(),
            sha256: input.roster_sha256.clone(),
        },
        uid,
        1024 * 1024,
    )?;
    let binding = Binding {
        candidate_commit: roster.candidate_commit.clone(),
        package_sha256: roster.package_sha256.clone(),
        frozen_roster_sha256: input.roster_sha256.clone(),
        sealed_sha256: roster.sealed_sha256.clone(),
        sealed_source_sha256: roster.sealed_source_sha256.clone(),
        source_sha256: roster.source_sha256.clone(),
        expected_moved_count: roster.expected_moved_count,
        holder_uid: roster.holder_uid,
    };
    let mut reasons = BTreeSet::new();
    if roster.schema != "native-root-roster/1" {
        reasons.insert("roster_schema".into());
    }
    if roster.holder_uid != uid {
        reasons.insert("effective_holder_uid".into());
    }
    if !hex(&roster.candidate_commit, 40)
        || [
            &roster.package_sha256,
            &roster.sealed_sha256,
            &roster.sealed_source_sha256,
            &roster.source_sha256,
        ]
        .iter()
        .any(|s| !hex(s, 64))
    {
        reasons.insert("binding_pin".into());
    }
    if roster.sealed_source_sha256 != roster.source_sha256 {
        reasons.insert("sealed_source_mismatch".into());
    }
    if executable_digest()? != roster.package_sha256 {
        reasons.insert("package_pin".into());
    }
    if roster.expected_moved_count == 0 || roster.rows.len() != roster.expected_moved_count {
        reasons.insert("moved_set_cardinality".into());
    }
    let mut indices = BTreeSet::new();
    let mut recipients = BTreeSet::new();
    let mut natives = BTreeSet::new();
    let mut units = BTreeSet::new();
    let mut endpoints = BTreeSet::new();
    for row in &roster.rows {
        if row.unit.is_empty() || row.generation.is_empty() || !units.insert(&row.unit) {
            reasons.insert("roster_unit_identity".into());
        }
        let parent = row.endpoint.parent();
        let name = row.endpoint.file_name();
        let physical = parent.and_then(|p| fs::symlink_metadata(p).ok());
        match (parent, name, physical) {
            (Some(parent), Some(name), Some(metadata))
                if row.endpoint.is_absolute()
                    && fs::canonicalize(parent).ok().as_deref() == Some(parent)
                    && metadata.is_dir()
                    && metadata.uid() == roster.holder_uid
                    && metadata.mode() & 0o077 == 0 =>
            {
                if !endpoints.insert((metadata.dev(), metadata.ino(), name.to_os_string())) {
                    reasons.insert("roster_endpoint_alias".into());
                }
            }
            _ => {
                reasons.insert("endpoint_parent_unqualified".into());
            }
        }
        if !indices.insert(row.index)
            || !recipients.insert(&row.recipient)
            || !natives.insert(&row.native_id)
            || row.recipient.is_empty()
            || row.native_id.is_empty()
            || row.recipient == "concierge"
        {
            reasons.insert("roster_identity".into());
        }
    }
    Ok(Loaded {
        roster,
        binding,
        reasons,
    })
}

fn provenance(row: &RosterRow, roster: &Roster) -> Result<String> {
    let suffix = match row.provider.as_str() {
        "codex" => "sessions",
        "claude" => "projects",
        _ => return Err("origin_provider"),
    };
    if !row.provider_home.is_absolute()
        || fs::canonicalize(&row.provider_home).ok().as_ref() != Some(&row.provider_home)
        || row.record_root != row.provider_home.join(suffix)
    {
        return Err("origin_scope_not_full");
    }
    let pin = row.origin_provenance.as_ref().ok_or("origin_unwitnessed")?;
    let witness: Provenance = pinned_with_limit(pin, roster.holder_uid, 64 * 1024)?;
    if witness.schema != "native-home-origin/1"
        || witness.scope != "entire-provider-record-namespace"
        || witness.provider != row.provider
        || witness.native_id_sha256 != roots::digest(row.native_id.as_bytes())
        || witness.provider_home_sha256 != path_digest(&row.provider_home)
        || witness.record_root_sha256 != path_digest(&row.record_root)
        || witness.source_sha256 != roster.source_sha256
        || !hex(&witness.observation_sha256, 64)
    {
        return Err("origin_binding");
    }
    Ok(roots::digest(
        &serde_json::to_vec(&witness).expect("origin metadata serializes"),
    ))
}
fn directory_surface(path: &Path, uid: u32, private: bool) -> Result<DirectorySurface> {
    if !path.is_absolute() || fs::canonicalize(path).ok().as_deref() != Some(path) {
        return Err("directory_surface_path");
    }
    let before = fs::symlink_metadata(path).map_err(|_| "directory_surface_unreadable")?;
    if !before.is_dir() || before.uid() != uid || (private && before.mode() & 0o077 != 0) {
        return Err("directory_surface_owner");
    }
    let open = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|_| "directory_surface_unreadable")?;
    let surface = |meta: &fs::Metadata| DirectorySurface {
        canonical_path_sha256: path_digest(path),
        device: meta.dev(),
        inode: meta.ino(),
        uid: meta.uid(),
        gid: meta.gid(),
        mode: meta.mode(),
    };
    let identity = surface(&before);
    if open.metadata().ok().map(|m| surface(&m)) != Some(identity.clone())
        || fs::symlink_metadata(path).ok().map(|m| surface(&m)) != Some(identity.clone())
        || fs::canonicalize(path).ok().as_deref() != Some(path)
    {
        return Err("directory_surface_changed");
    }
    Ok(identity)
}
fn endpoint_surface(row: &RosterRow, uid: u32) -> Result<DirectorySurface> {
    if !row.endpoint.is_absolute() || row.endpoint.file_name().is_none() {
        return Err("endpoint_parent_unqualified");
    }
    directory_surface(
        row.endpoint.parent().ok_or("endpoint_parent_unqualified")?,
        uid,
        true,
    )
    .map_err(|_| "endpoint_parent_unqualified")
}
fn check_spec(row: &RosterRow, roster: &Roster, scan: &Inspection) -> Result<EffectiveHome> {
    if !hex(&row.spec.sha256, 64) {
        return Err("spec_pin");
    }
    let bytes = protected_bytes(&row.spec.path, roster.holder_uid, 1024 * 1024)?;
    if roots::digest(&bytes) != row.spec.sha256 {
        return Err("spec_pin");
    }
    let value = crew_store::strict::parse(&bytes).map_err(|_| "spec_json")?;
    let spec: crew_session::LaunchSpec = serde_json::from_value(value).map_err(|_| "spec_shape")?;
    if spec.provider == "e1-fake"
        || spec.native_id == "pending"
        || spec.native_id != row.native_id
        || spec.recipient != row.recipient
        || spec.provider != row.provider
        || spec.record_root != row.record_root
        || spec.unit != row.unit
        || spec.endpoint != row.endpoint
        || spec.generation != row.generation
    {
        return Err("spec_binding");
    }
    match fs::symlink_metadata(&row.endpoint) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        _ => return Err("endpoint_not_reserved"),
    }
    if spec.argv != vec![row.adapter.path.to_str().ok_or("adapter_path")?.to_owned()] {
        return Err("runtime_spec_binding");
    }
    spec.validate_metadata().map_err(|_| "spec_invalid")?;
    code_pin(&row.adapter, roster.holder_uid, false).map_err(|_| "adapter_pin")?;
    code_pin(&row.runtime, roster.holder_uid, true).map_err(|_| "runtime_pin")?;
    if row.launcher_files.is_empty() || row.launcher_files.len() > 16 {
        return Err("launcher_files_unpinned");
    }
    let mut launchers = BTreeSet::new();
    for pin in &row.launcher_files {
        if !launchers.insert(&pin.path) {
            return Err("launcher_pin_duplicate");
        }
        code_pin(pin, roster.holder_uid, false).map_err(|_| "launcher_pin")?;
    }
    let runtime_version = match row.provider.as_str() {
        "codex" => "0.171.0",
        "claude" => "2.1.330",
        _ => return Err("runtime_provider"),
    };
    let config = spec
        .environment
        .get("CREW_NATIVE_CONFIG")
        .ok_or("native_config")?;
    let config = crew_store::strict::parse(config.as_bytes()).map_err(|_| "native_config")?;
    let interpreter = fs::canonicalize(&spec.executable).map_err(|_| "runtime_interpreter")?;
    let python = fs::canonicalize("/usr/bin/python3").map_err(|_| "runtime_interpreter")?;
    if row.runtime_version != runtime_version
        || spec.environment.get("CREW_NATIVE_ADAPTER_SHA256") != Some(&row.adapter.sha256)
        || config["runtime"].as_str() != row.runtime.path.to_str()
        || config["runtime_sha256"] != row.runtime.sha256
        || interpreter != python
    {
        return Err("runtime_spec_binding");
    }
    // A private mount namespace may expose the same original home at a different path.
    // Inspect only the declared metadata; never infer the process environment or a live default.
    let (home_key, home_suffix, record_suffix) = match row.provider.as_str() {
        "codex" => ("CODEX_HOME", ".codex", "sessions"),
        "claude" => ("CLAUDE_CONFIG_DIR", ".claude", "projects"),
        _ => return Err("runtime_provider"),
    };
    let provider_home = spec
        .environment
        .get(home_key)
        .map(PathBuf::from)
        .or_else(|| {
            spec.environment
                .get("HOME")
                .map(|home| PathBuf::from(home).join(home_suffix))
        })
        .ok_or("runtime_home_unbound")?;
    let native_records = provider_home.join(record_suffix);
    let effective_home = EffectiveHome {
        home: directory_surface(&provider_home, roster.holder_uid, false)
            .map_err(|_| "runtime_home_binding")?,
        records: directory_surface(&native_records, roster.holder_uid, true)
            .map_err(|_| "runtime_home_binding")?,
        scope: "current-inspection-namespace-only".into(),
    };
    if scan.root.as_ref().is_none_or(|root| {
        (effective_home.records.device, effective_home.records.inode) != root.physical()
    }) {
        return Err("runtime_home_binding");
    }
    for (name, expected_type) in [("spec", "file"), ("lock", "file"), ("fifo", "fifo")] {
        let entries: Vec<_> = scan
            .entries
            .iter()
            .filter(|e| e.holder_object.as_deref() == Some(name))
            .collect();
        if entries.len() != 1 {
            return Err("holder_object_missing");
        }
        let entry = entries[0];
        if entry.kind != expected_type
            || entry.identity.uid != roster.holder_uid
            || entry.identity.mode & 0o777 != 0o600
            || entry.identity.links != 1
        {
            return Err("holder_object_invalid");
        }
        if name == "spec" && entry.sha256.as_deref() != Some(row.spec.sha256.as_str()) {
            return Err("holder_spec_pin");
        }
    }
    match fs::symlink_metadata(&row.endpoint) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        _ => return Err("endpoint_not_reserved"),
    }
    Ok(effective_home)
}
fn inspect_row(row: &RosterRow, roster: &Roster) -> RowEvidence {
    let endpoint_before = endpoint_surface(row, roster.holder_uid);
    let inspection = roots::inspect(
        &row.record_root,
        &row.provider,
        &row.native_id,
        roster.holder_uid,
    );
    let mut reasons = inspection.reasons.clone();
    let scope = match provenance(row, roster) {
        Ok(scope) => Some(scope),
        Err(reason) => {
            reasons.insert(reason.into());
            None
        }
    };
    let effective_home = match check_spec(row, roster, &inspection) {
        Ok(home) => Some(home),
        Err(reason) => {
            reasons.insert(reason.into());
            None
        }
    };
    let endpoint_parent = match endpoint_before {
        Ok(surface) => {
            if endpoint_surface(row, roster.holder_uid).ok().as_ref() != Some(&surface) {
                reasons.insert("endpoint_parent_changed".into());
            }
            Some(surface)
        }
        Err(reason) => {
            reasons.insert(reason.into());
            None
        }
    };
    RowEvidence {
        index: row.index,
        roster_row_sha256: row_digest(row),
        native_id_sha256: roots::digest(row.native_id.as_bytes()),
        origin_provenance_sha256: row.origin_provenance.as_ref().map(|p| p.sha256.clone()),
        original_scope_sha256: scope.clone(),
        origin_complete: scope.is_some() && inspection.filesystem_complete && inspection.stable,
        spec_sha256: row.spec.sha256.clone(),
        expected_adapter_sha256: row.adapter.sha256.clone(),
        expected_runtime_sha256: row.runtime.sha256.clone(),
        expected_runtime_version: row.runtime_version.clone(),
        expected_launcher_pins: row
            .launcher_files
            .iter()
            .map(|pin| (path_digest(&pin.path), pin.sha256.clone()))
            .collect(),
        endpoint_parent,
        effective_home,
        launch_namespace: "not_yet_witnessed".into(),
        holder_lease: "not_yet_started".into(),
        inspection,
        reasons,
    }
}
fn overlap(roster: &Roster, rows: &[RowEvidence]) -> Overlap {
    roots::overlaps(
        &roster
            .rows
            .iter()
            .map(|r| r.record_root.clone())
            .collect::<Vec<_>>(),
        &rows
            .iter()
            .map(|r| r.inspection.clone())
            .collect::<Vec<_>>(),
    )
}
fn scan_rows(loaded: &Loaded) -> Result<Vec<RowEvidence>> {
    let mut rows = Vec::new();
    let mut bytes = 0_u64;
    for input in &loaded.roster.rows {
        let row = inspect_row(input, &loaded.roster);
        let size = serde_json::to_vec(&row).map_err(|_| "metadata_json")?.len() as u64;
        bytes = bytes.checked_add(size).ok_or("batch_metadata_limit")?;
        if bytes > INPUT_LIMIT / 2 {
            return Err("batch_metadata_limit");
        }
        rows.push(row);
    }
    Ok(rows)
}
fn census(loaded: &Loaded) -> Result<Census> {
    let rows = scan_rows(loaded)?;
    let overlap = overlap(&loaded.roster, &rows);
    let mut reasons = loaded.reasons.clone();
    if !overlap.qualified() {
        reasons.insert("roster_overlap_or_incomplete".into());
    }
    Ok(Census {
        schema: "native-root-origin-census/1".into(),
        captured_at: chrono::Utc::now().to_rfc3339(),
        disposition: "CENSUS_ONLY".into(),
        origin_authority: "lead-pinned-frozen-native-home".into(),
        binding: loaded.binding.clone(),
        rows,
        overlap,
        reasons,
    })
}
fn qualify(loaded: &Loaded, origin_pin: &FilePin) -> Result<Certificate> {
    let mut reasons = loaded.reasons.clone();
    let origin: Option<Census> = match pinned(origin_pin, loaded.roster.holder_uid) {
        Ok(v) => Some(v),
        Err(reason) => {
            reasons.insert(reason.into());
            None
        }
    };
    if origin.as_ref().is_none_or(|o| {
        o.schema != "native-root-origin-census/1"
            || o.disposition != "CENSUS_ONLY"
            || o.origin_authority != "lead-pinned-frozen-native-home"
            || o.binding != loaded.binding
            || !o.reasons.is_empty()
            || !o.overlap.qualified()
            || o.rows.len() != loaded.roster.expected_moved_count
    }) {
        reasons.insert("origin_witness_binding".into());
    }
    let mut rows = scan_rows(loaded)?;
    for row in &mut rows {
        let originals: Vec<_> = origin
            .as_ref()
            .into_iter()
            .flat_map(|o| o.rows.iter())
            .filter(|r| r.index == row.index)
            .collect();
        if originals.len() != 1 || !originals[0].origin_complete {
            row.origin_complete = false;
            row.reasons.insert("origin_incomplete".into());
        } else if originals[0] != &*row {
            if originals[0].endpoint_parent != row.endpoint_parent {
                row.reasons.insert("endpoint_parent_changed".into());
            }
            // Compare the entire file set, identity, digest, owner classification and holder reservation.
            row.origin_complete = false;
            row.reasons.insert("origin_inventory_changed".into());
        }
    }
    let overlap = overlap(&loaded.roster, &rows);
    if !overlap.qualified() {
        reasons.insert("roster_overlap_or_incomplete".into());
    }
    let locally_qualified_count = rows.iter().filter(|r| r.locally_qualified()).count();
    let expected = loaded.roster.expected_moved_count;
    let pass = expected > 0 && reasons.is_empty() && locally_qualified_count == expected;
    let unique_native_count = rows
        .iter()
        .map(|r| &r.native_id_sha256)
        .collect::<BTreeSet<_>>()
        .len();
    let canonical_root_count = rows
        .iter()
        .filter(|r| r.inspection.filesystem_complete)
        .map(|r| &r.inspection.root_path_sha256)
        .collect::<BTreeSet<_>>()
        .len();
    let physical_root_count = rows
        .iter()
        .filter_map(|r| r.inspection.root.as_ref().map(|m| m.physical()))
        .collect::<BTreeSet<_>>()
        .len();
    let origins_complete_count = rows.iter().filter(|r| r.origin_complete).count();
    Ok(Certificate {
        schema: "native-root-preflight/1".into(),
        qualified_at: chrono::Utc::now().to_rfc3339(),
        overall: if pass { "PASS" } else { "HOLD" }.into(),
        decision_scope: "native-roots-only; lead retains F2 seal join and X1 transfer".into(),
        authority_transfer: false,
        origin_authority: "lead-pinned-frozen-native-home".into(),
        origin_witness_sha256: origin_pin.sha256.clone(),
        binding: loaded.binding.clone(),
        qualified_count: if pass { expected } else { 0 },
        locally_qualified_count,
        unique_native_count,
        canonical_root_count,
        physical_root_count,
        origins_complete_count,
        fail_closed_count: if pass { 0 } else { expected },
        rows,
        overlap,
        reasons,
    })
}
fn recheck(loaded: &Loaded, pin: &FilePin, index: u32) -> Result<Value> {
    let certificate: Certificate = pinned(pin, loaded.roster.holder_uid)?;
    let expected = loaded.roster.expected_moved_count;
    let mut reasons = loaded.reasons.clone();
    if expected == 0
        || certificate.schema != "native-root-preflight/1"
        || certificate.overall != "PASS"
        || certificate.authority_transfer
        || certificate.origin_authority != "lead-pinned-frozen-native-home"
        || certificate.binding != loaded.binding
        || certificate.qualified_count != expected
        || certificate.locally_qualified_count != expected
        || certificate.fail_closed_count != 0
        || certificate.origins_complete_count != expected
        || certificate.unique_native_count != expected
        || certificate.canonical_root_count != expected
        || certificate.physical_root_count != expected
        || certificate.rows.len() != expected
        || !certificate.overlap.qualified()
        || !certificate.reasons.is_empty()
        || certificate.rows.iter().any(|r| !r.locally_qualified())
    {
        reasons.insert("batch_certificate_not_qualified".into());
    }
    let mut by_index = BTreeMap::new();
    for evidence in &certificate.rows {
        if by_index.insert(evidence.index, evidence).is_some() {
            reasons.insert("certificate_row_duplicate".into());
        }
    }
    // Already-started rows may append native output or replace their saved spec. Verify their
    // root identities, not stale whole-file hashes. The selected row gets a full inventory;
    // a fresh whole-roster physical census below also detects aliases introduced in another row.
    for row in &loaded.roster.rows {
        let Some(evidence) = by_index.get(&row.index) else {
            reasons.insert("certificate_roster_omission".into());
            continue;
        };
        if evidence.roster_row_sha256 != row_digest(row)
            || evidence.native_id_sha256 != roots::digest(row.native_id.as_bytes())
        {
            reasons.insert("certificate_row_binding".into());
        }
        let current = fs::symlink_metadata(&row.record_root).ok();
        let same = current
            .as_ref()
            .zip(evidence.inspection.root.as_ref())
            .is_some_and(|(a, b)| {
                a.is_dir()
                    && (a.dev(), a.ino()) == b.physical()
                    && a.uid() == b.uid
                    && a.mode() == b.mode
                    && fs::canonicalize(&row.record_root).ok().as_ref() == Some(&row.record_root)
            });
        if !same {
            reasons.insert("roster_root_changed".into());
        }
    }
    let row = loaded
        .roster
        .rows
        .iter()
        .find(|r| r.index == index)
        .ok_or("row_missing")?;
    let evidence = by_index.get(&index).ok_or("certificate_row_missing")?;
    let fresh = inspect_row(row, &loaded.roster);
    if fresh.endpoint_parent != evidence.endpoint_parent {
        reasons.insert("endpoint_parent_changed".into());
    }
    if !fresh.locally_qualified() || &fresh != *evidence {
        reasons.insert("prelaunch_root_changed".into());
    }
    let current_overlap = match roots::physical_overlap(
        &loaded
            .roster
            .rows
            .iter()
            .map(|row| row.record_root.clone())
            .collect::<Vec<_>>(),
    ) {
        Ok(overlap) => {
            if !overlap.qualified() {
                reasons.insert("prelaunch_physical_overlap".into());
            }
            Some(overlap)
        }
        Err(reason) => {
            reasons.insert(reason.into());
            None
        }
    };
    Ok(json!({
        "schema":"native-root-recheck/1", "checked_at":chrono::Utc::now().to_rfc3339(), "overall":if reasons.is_empty() {"PASS"} else {"HOLD"},
        "authority_transfer":false, "certificate_sha256":pin.sha256,
        "binding":loaded.binding, "index":index, "native_id_sha256":fresh.native_id_sha256,
        "holder_lease":"not_yet_started", "launch_namespace":"not_yet_witnessed",
        "row":fresh, "current_overlap":current_overlap, "reasons":reasons
    }))
}

fn write_artifact(path: &Path, value: &Value, roster: &Roster) -> Result<String> {
    let parent = path.parent().ok_or("output_path")?;
    if !path.is_absolute()
        || path.file_name().is_none()
        || fs::canonicalize(parent).ok().as_deref() != Some(parent)
    {
        return Err("output_path");
    }
    let meta = fs::symlink_metadata(parent).map_err(|_| "output_parent")?;
    if !meta.is_dir() || meta.uid() != roster.holder_uid || meta.mode() & 0o077 != 0 {
        return Err("output_parent_owner");
    }
    if roster.rows.iter().any(|r| path.starts_with(&r.record_root)) {
        return Err("output_inside_native_root");
    }
    roots::report_outside_roots(
        &roster
            .rows
            .iter()
            .map(|row| row.record_root.clone())
            .collect::<Vec<_>>(),
        (meta.dev(), meta.ino()),
    )?;
    let mut bytes = serde_json::to_vec_pretty(value).map_err(|_| "output_json")?;
    bytes.push(b'\n');
    if bytes.len() as u64 > INPUT_LIMIT {
        return Err("output_limit");
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|_| "output_create")?;
    file.write_all(&bytes).map_err(|_| "output_write")?;
    file.sync_all().map_err(|_| "output_sync")?;
    File::open(parent)
        .and_then(|f| f.sync_all())
        .map_err(|_| "output_sync")?;
    Ok(roots::digest(&bytes))
}
fn execute(command: Command) -> Result<(Value, bool)> {
    let (input, mode, pin, index) = match command {
        Command::Census { input } => (input, "census", None, None),
        Command::Qualify {
            input,
            origin,
            origin_sha256,
        } => (
            input,
            "qualify",
            Some(FilePin {
                path: origin,
                sha256: origin_sha256,
            }),
            None,
        ),
        Command::Recheck {
            input,
            certificate,
            certificate_sha256,
            index,
        } => (
            input,
            "recheck",
            Some(FilePin {
                path: certificate,
                sha256: certificate_sha256,
            }),
            Some(index),
        ),
    };
    let loaded = load(&input)?;
    let value = match mode {
        "census" => serde_json::to_value(census(&loaded)?).map_err(|_| "output_json")?,
        "qualify" => serde_json::to_value(qualify(&loaded, pin.as_ref().expect("origin pin"))?)
            .map_err(|_| "output_json")?,
        _ => recheck(
            &loaded,
            pin.as_ref().expect("certificate pin"),
            index.expect("row index"),
        )?,
    };
    let artifact_sha256 = write_artifact(&input.output, &value, &loaded.roster)?;
    let pass = mode == "census" || value["overall"] == "PASS";
    let first = value["reasons"]
        .as_array()
        .and_then(|r| r.first())
        .cloned()
        .or_else(|| {
            value["rows"].as_array().and_then(|rows| {
                rows.iter()
                    .find_map(|r| r["reasons"].as_array().and_then(|v| v.first()).cloned())
            })
        })
        .unwrap_or(Value::Null);
    Ok((
        json!({
            "overall":if mode == "census" {"CENSUS_ONLY"} else if pass {"PASS"} else {"HOLD"},
            "authority_transfer":false, "artifact_sha256":artifact_sha256,
            "expected_moved_count":loaded.roster.expected_moved_count,
            "qualified_count":value.get("qualified_count").cloned().unwrap_or(Value::Null),
            "first_unresolved_predicate":first
        }),
        pass,
    ))
}
pub fn run(command: Command) -> i32 {
    let (value, success) = match execute(command) {
        Ok(result) => result,
        Err(reason) => (
            json!({
                "overall":"HOLD", "authority_transfer":false, "first_unresolved_predicate":reason
            }),
            false,
        ),
    };
    let mut stdout = std::io::stdout().lock();
    if writeln!(stdout, "{value}")
        .and_then(|()| stdout.flush())
        .is_err()
    {
        return 2;
    }
    if success { 0 } else { 2 }
}
