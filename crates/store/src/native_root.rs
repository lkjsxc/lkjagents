//! Read-only native-root inspection. No mail, Core connection, lock acquisition or mutation.
//! Only file metadata, digests, ownership counts and fixed reason codes leave this module.
use crate::native::{
    MAX_NATIVE_FILE_BYTES, MAX_NATIVE_FILES, MAX_NATIVE_RECORD_BYTES, MAX_NATIVE_TOTAL_BYTES,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{CString, OsStr},
    fs::{self, File, Metadata, OpenOptions},
    io::Read,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
    },
    path::{Path, PathBuf},
};

// These guard the metadata report and descriptor recursion, not the native JSONL allowance.
// Exceeding either is an explicit incomplete census, never a truncated successful inventory.
const TREE_ENTRY_LIMIT: usize = MAX_NATIVE_FILES * 8;
const TREE_DEPTH_LIMIT: usize = 128;

pub fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub device: u64,
    pub inode: u64,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
    pub links: u64,
    pub bytes: u64,
    pub mtime_seconds: i64,
    pub mtime_nanos: i64,
    pub ctime_seconds: i64,
    pub ctime_nanos: i64,
}
impl Identity {
    fn of(meta: &Metadata) -> Self {
        Self {
            device: meta.dev(),
            inode: meta.ino(),
            uid: meta.uid(),
            gid: meta.gid(),
            mode: meta.mode(),
            links: meta.nlink(),
            bytes: meta.len(),
            mtime_seconds: meta.mtime(),
            mtime_nanos: meta.mtime_nsec(),
            ctime_seconds: meta.ctime(),
            ctime_nanos: meta.ctime_nsec(),
        }
    }
    pub fn physical(&self) -> (u64, u64) {
        (self.device, self.inode)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    /// Hash of the exact UTF-8 relative pathname; no native IDs or names are emitted.
    pub locator_sha256: String,
    pub kind: String,
    pub holder_object: Option<String>,
    pub identity: Identity,
    pub sha256: Option<String>,
    pub native_jsonl: bool,
    pub owner_sha256: Option<String>,
    pub owner_role: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Inspection {
    pub root_path_sha256: String,
    pub root: Option<Identity>,
    pub inventory_sha256: String,
    pub entries: Vec<Entry>,
    pub filesystem_complete: bool,
    pub stable: bool,
    pub native_file_count: usize,
    pub total_native_bytes: u64,
    pub max_native_file_bytes: u64,
    pub max_record_bytes: u64,
    pub primary_parent_count: usize,
    pub other_owner_file_count: usize,
    pub unknown_owner_file_count: usize,
    pub unknown_version_file_count: usize,
    pub symlink_count: usize,
    pub partial_file_count: usize,
    pub unreadable_count: usize,
    pub foreign_entry_count: usize,
    pub hardlink_count: usize,
    pub reasons: BTreeSet<String>,
}
impl Inspection {
    fn new(root: &Path) -> Self {
        Self {
            root_path_sha256: digest(root.as_os_str().as_bytes()),
            root: None,
            inventory_sha256: String::new(),
            entries: Vec::new(),
            filesystem_complete: true,
            stable: false,
            native_file_count: 0,
            total_native_bytes: 0,
            max_native_file_bytes: 0,
            max_record_bytes: 0,
            primary_parent_count: 0,
            other_owner_file_count: 0,
            unknown_owner_file_count: 0,
            unknown_version_file_count: 0,
            symlink_count: 0,
            partial_file_count: 0,
            unreadable_count: 0,
            foreign_entry_count: 0,
            hardlink_count: 0,
            reasons: BTreeSet::new(),
        }
    }
    fn problem(&mut self, reason: &str) {
        self.reasons.insert(reason.into());
    }
    fn incomplete(&mut self, reason: &str) {
        self.filesystem_complete = false;
        self.problem(reason);
    }
    pub fn qualified(&self) -> bool {
        self.filesystem_complete
            && self.stable
            && self.reasons.is_empty()
            && self.primary_parent_count == 1
            && self.native_file_count > 0
    }
    fn finish(&mut self) {
        self.entries
            .sort_by(|a, b| a.locator_sha256.cmp(&b.locator_sha256));
        self.inventory_sha256 =
            digest(&serde_json::to_vec(&self.entries).expect("metadata serializes"));
    }
}

#[derive(Clone)]
struct Owner {
    id: String,
    parent: Option<String>,
    role: &'static str,
}
struct Walker<'a> {
    vendor: &'a str,
    expected: &'a str,
    uid: u32,
    result: Inspection,
    owners: BTreeMap<PathBuf, Owner>,
    visited: usize,
    directories: BTreeSet<(u64, u64)>,
    other_bytes: u64,
}

fn native_label(id: &str) -> bool {
    !id.is_empty()
        && id.len() < 120
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
}

fn codex_header(header: &Value, expected: &str) -> Result<(), &'static str> {
    let id = header["id"]
        .as_str()
        .filter(|id| native_label(id))
        .ok_or("owner_schema_unknown")?;
    // Primary source discriminants retained from the pinned synthetic native runs.
    // An unseen source kind needs its own format witness, even at the same CLI version.
    let primary = matches!(header["source"].as_str(), Some("exec" | "vscode"));
    let parent = header["source"]["subagent"]["thread_spawn"]["parent_thread_id"]
        .as_str()
        .filter(|id| native_label(id));
    if !primary && parent.is_none() {
        return Err("owner_schema_unknown");
    }
    let present = |key: &str| header.get(key).filter(|v| !v.is_null());
    if let Some(session) = present("session_id")
        && session.as_str() != Some(if primary { id } else { expected })
    {
        return Err("owner_session_binding");
    }
    if let Some(top_parent) = present("parent_thread_id")
        && (primary || top_parent.as_str() != parent)
    {
        return Err("owner_parent_binding");
    }
    if let Some(fork) = present("forked_from_id")
        && (primary || fork.as_str() != parent)
    {
        return Err("origin_fork_unexplained");
    }
    Ok(())
}

fn kind(meta: &Metadata) -> &'static str {
    use std::os::unix::fs::FileTypeExt;
    let t = meta.file_type();
    if t.is_symlink() {
        "symlink"
    } else if t.is_dir() {
        "directory"
    } else if t.is_file() {
        "file"
    } else if t.is_fifo() {
        "fifo"
    } else {
        "other"
    }
}

fn holder_object(relative: &Path) -> Option<String> {
    match relative.to_str() {
        Some("launch-spec.json") => Some("spec".into()),
        Some("input.lock") => Some("lock".into()),
        Some("input.fifo") => Some("fifo".into()),
        _ => None,
    }
}

fn open_child(parent: &File, name: &OsStr, directory: bool) -> Result<File, &'static str> {
    let name = CString::new(name.as_bytes()).map_err(|_| "entry_name")?;
    let flags = libc::O_RDONLY
        | libc::O_NOFOLLOW
        | libc::O_CLOEXEC
        | libc::O_NONBLOCK
        | if directory { libc::O_DIRECTORY } else { 0 };
    // The open is relative to the already-open directory, never a caller-controlled path prefix.
    let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return Err("entry_unreadable");
    }
    // openat transferred ownership of a fresh descriptor to this File.
    Ok(unsafe { File::from_raw_fd(fd) })
}

impl Walker<'_> {
    fn visit(&mut self, directory: &File, relative: &Path, depth: usize) {
        if depth > TREE_DEPTH_LIMIT {
            self.result.incomplete("tree_depth_limit");
            return;
        }
        let before = match directory.metadata() {
            Ok(m) => Identity::of(&m),
            Err(_) => {
                self.result.unreadable_count += 1;
                self.result.incomplete("directory_unreadable");
                return;
            }
        };
        if !self.directories.insert(before.physical()) {
            self.result.incomplete("inventory_directory_alias");
            return;
        }
        // /proc/self/fd refers to our held directory descriptor. Child opens below still use openat.
        let descriptor = PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()));
        let entries = match fs::read_dir(&descriptor) {
            Ok(e) => e,
            Err(_) => {
                self.result.unreadable_count += 1;
                self.result.incomplete("directory_unreadable");
                return;
            }
        };
        let mut names = Vec::new();
        for entry in entries {
            self.visited += 1;
            if self.visited > TREE_ENTRY_LIMIT {
                self.result.incomplete("tree_entry_limit");
                break;
            }
            match entry {
                Ok(e) => names.push(e.file_name()),
                Err(_) => {
                    self.result.unreadable_count += 1;
                    self.result.incomplete("entry_unreadable");
                }
            }
        }
        names.sort();
        for name in names {
            let path = relative.join(&name);
            let meta = match fs::symlink_metadata(descriptor.join(&name)) {
                Ok(m) => m,
                Err(_) => {
                    self.result.unreadable_count += 1;
                    self.result.incomplete("entry_unreadable");
                    continue;
                }
            };
            let identity = Identity::of(&meta);
            let entry_kind = kind(&meta);
            let mut entry = Entry {
                locator_sha256: digest(path.as_os_str().as_bytes()),
                kind: entry_kind.into(),
                holder_object: holder_object(&path),
                identity: identity.clone(),
                sha256: None,
                native_jsonl: path.extension().is_some_and(|x| x == "jsonl"),
                owner_sha256: None,
                owner_role: None,
            };
            if path.to_str().is_none() {
                self.result.incomplete("entry_name");
                self.result.entries.push(entry);
                continue;
            }
            if meta.uid() != self.uid {
                self.result.foreign_entry_count += 1;
                self.result.problem("entry_owner");
            }
            if entry.holder_object.is_some() && meta.mode() & 0o777 != 0o600 {
                self.result.problem("holder_object_mode");
            }
            if entry_kind == "symlink" {
                self.result.symlink_count += 1;
                self.result.incomplete("inventory_symlink");
            } else if entry_kind == "directory" {
                if entry.native_jsonl || entry.holder_object.is_some() {
                    self.result.problem("entry_type");
                }
                match open_child(directory, &name, true) {
                    Ok(child) => {
                        if child.metadata().ok().map(|m| Identity::of(&m)) != Some(identity) {
                            self.result.incomplete("inventory_changed");
                        } else {
                            self.visit(&child, &path, depth + 1);
                        }
                    }
                    Err(reason) => {
                        self.result.unreadable_count += 1;
                        self.result.incomplete(reason);
                    }
                }
            } else if entry_kind == "file" {
                if !entry.native_jsonl && entry.holder_object.is_none() {
                    self.result.problem("non_native_entry_unknown");
                }
                if meta.nlink() != 1 {
                    self.result.hardlink_count += 1;
                    self.result.problem("inventory_hardlink");
                }
                if entry.holder_object.as_deref() == Some("fifo") {
                    self.result.problem("holder_object_type");
                }
                self.read_file(directory, &name, &path, &mut entry);
            } else if entry_kind == "fifo" && entry.holder_object.as_deref() == Some("fifo") {
                // Never read or open a FIFO. Its lease is a separate, post-start witness.
                if meta.nlink() != 1 {
                    self.result.hardlink_count += 1;
                    self.result.problem("inventory_hardlink");
                }
            } else {
                self.result.incomplete("entry_type");
            }
            self.result.entries.push(entry);
        }
        if directory.metadata().ok().map(|m| Identity::of(&m)) != Some(before) {
            self.result.incomplete("inventory_changed");
        }
    }

    fn read_file(&mut self, directory: &File, name: &OsStr, path: &Path, entry: &mut Entry) {
        let size = entry.identity.bytes;
        if entry.native_jsonl {
            self.result.native_file_count += 1;
            self.result.total_native_bytes = self.result.total_native_bytes.saturating_add(size);
            self.result.max_native_file_bytes = self.result.max_native_file_bytes.max(size);
            if self.result.native_file_count > MAX_NATIVE_FILES
                || self.result.total_native_bytes > MAX_NATIVE_TOTAL_BYTES as u64
            {
                self.result.incomplete("inventory_limit");
                return;
            }
        } else {
            self.other_bytes = self.other_bytes.saturating_add(size);
            if self.other_bytes > MAX_NATIVE_TOTAL_BYTES as u64 {
                self.result.incomplete("metadata_file_limit");
                return;
            }
        }
        if size > MAX_NATIVE_FILE_BYTES as u64 {
            self.result.incomplete(if entry.native_jsonl {
                "inventory_limit"
            } else {
                "metadata_file_limit"
            });
            return;
        }
        let mut file = match open_child(directory, name, false) {
            Ok(f) => f,
            Err(reason) => {
                self.result.unreadable_count += 1;
                self.result.incomplete(reason);
                return;
            }
        };
        let before = file.metadata().ok();
        if before
            .as_ref()
            .is_none_or(|m| !m.is_file() || Identity::of(m) != entry.identity)
        {
            self.result.incomplete("inventory_changed");
            return;
        }
        let mut bytes = Vec::new();
        if (&mut file)
            .take(MAX_NATIVE_FILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .is_err()
        {
            self.result.unreadable_count += 1;
            self.result.incomplete("entry_unreadable");
            return;
        }
        if bytes.len() as u64 != size
            || file.metadata().ok().map(|m| Identity::of(&m)) != Some(entry.identity.clone())
        {
            self.result.incomplete("inventory_changed");
            return;
        }
        entry.sha256 = Some(digest(&bytes));
        if entry.native_jsonl
            && let Some(owner) = self.owner(path, &bytes)
        {
            entry.owner_sha256 = Some(digest(owner.id.as_bytes()));
            entry.owner_role = Some(owner.role.into());
            self.owners.insert(path.to_owned(), owner);
        }
    }

    fn owner(&mut self, path: &Path, bytes: &[u8]) -> Option<Owner> {
        if bytes.is_empty() || !bytes.ends_with(b"\n") {
            self.result.partial_file_count += 1;
            self.result.problem("inventory_partial");
            self.result.unknown_owner_file_count += 1;
            return None;
        }
        let runtime = match self.vendor {
            "codex" => "0.171.0",
            "claude" => "2.1.330",
            _ => {
                self.result.problem("provider_unknown");
                return None;
            }
        };
        let mut header: Option<Value> = None;
        let mut header_count = 0;
        let mut version_seen = false;
        let mut version_bad = false;
        let mut ids = BTreeSet::new();
        let mut sides = BTreeSet::new();
        let mut agents = BTreeSet::new();
        let mut malformed = false;
        for raw in bytes.split_inclusive(|b| *b == b'\n') {
            self.result.max_record_bytes = self.result.max_record_bytes.max(raw.len() as u64);
            if raw.len() > MAX_NATIVE_RECORD_BYTES {
                self.result.problem("inventory_record_limit");
                malformed = true;
                continue;
            }
            let row = match crate::strict::parse(raw) {
                Ok(row) if row.is_object() => row,
                _ => {
                    self.result.problem("inventory_json");
                    malformed = true;
                    continue;
                }
            };
            if self.vendor == "codex" {
                if !matches!(
                    row["type"].as_str(),
                    Some(
                        "session_meta"
                            | "response_item"
                            | "event_msg"
                            | "turn_context"
                            | "compacted"
                            | "token_usage_record"
                            | "world_state"
                            | "inter_agent_communication_metadata"
                    )
                ) {
                    self.result.problem("owner_schema_unknown");
                    malformed = true;
                }
                if row["type"] == "session_meta" {
                    header_count += 1;
                    if let Err(reason) = codex_header(&row["payload"], self.expected) {
                        malformed = true;
                        self.result.problem(reason);
                    }
                    version_seen = true;
                    version_bad |= row["payload"]["cli_version"] != runtime;
                    header = Some(row["payload"].clone());
                }
            } else {
                if !matches!(
                    row["type"].as_str(),
                    Some(
                        "user"
                            | "assistant"
                            | "system"
                            | "progress"
                            | "summary"
                            | "file-history-snapshot"
                            | "queue-operation"
                            | "last-prompt"
                            | "custom-title"
                            | "agent-name"
                            | "api-request"
                            | "api-request-blob"
                            | "api-request-shape"
                            | "atis-latch"
                            | "attachment"
                            | "cost-state"
                            | "mode"
                            | "tools-used"
                    )
                ) {
                    self.result.problem("owner_schema_unknown");
                    malformed = true;
                }
                if let Some(version) = row.get("version") {
                    version_seen = true;
                    version_bad |= version != runtime;
                }
                if let Some(id) = row.get("sessionId") {
                    if let Some(id) = id.as_str().filter(|id| native_label(id)) {
                        ids.insert(id.to_owned());
                    } else {
                        malformed = true;
                    }
                }
                if let Some(side) = row.get("isSidechain") {
                    if let Some(side) = side.as_bool() {
                        sides.insert(side);
                    } else {
                        malformed = true;
                    }
                }
                if let Some(agent) = row.get("agentId") {
                    if let Some(agent) = agent.as_str().filter(|a| native_label(a)) {
                        agents.insert(agent.to_owned());
                    } else {
                        malformed = true;
                    }
                }
            }
        }
        if !version_seen || version_bad {
            self.result.unknown_version_file_count += 1;
            self.result.problem("version_unknown");
        }
        let owner = if self.vendor == "codex" {
            if header_count != 1 {
                self.result.problem("native_header_cardinality");
                None
            } else {
                let h = header.as_ref().expect("one header");
                h["id"].as_str().filter(|s| native_label(s)).and_then(|id| {
                    if matches!(h["source"].as_str(), Some("exec" | "vscode")) {
                        Some(Owner {
                            id: id.into(),
                            parent: None,
                            role: "primary",
                        })
                    } else {
                        h["source"]["subagent"]["thread_spawn"]["parent_thread_id"]
                            .as_str()
                            .filter(|p| native_label(p))
                            .map(|parent| Owner {
                                id: id.into(),
                                parent: Some(parent.into()),
                                role: "sidechain",
                            })
                    }
                })
            }
        } else if ids.len() == 1 && sides.len() == 1 {
            let id = ids.into_iter().next().expect("one ID");
            if sides.contains(&false) {
                Some(Owner {
                    id,
                    parent: None,
                    role: "primary",
                })
            } else {
                // No retained actual Claude child positive has qualified this shape yet.
                // Retain its metadata classification, but do not admit guessed lineage.
                self.result.problem("claude_sidechain_unqualified");
                // The proposed Claude sidechain has the primary ID plus a named agent under
                // <primary-id>/subagents/agent-<agent-id>.jsonl. Unknown layouts remain HOLD.
                let parent = path.parent();
                let scope = parent.and_then(Path::parent).and_then(Path::file_name);
                let agent_matches = agents.len() == 1
                    && agents.iter().next().is_some_and(|agent| {
                        path.file_name().and_then(OsStr::to_str)
                            == Some(format!("agent-{agent}.jsonl").as_str())
                    });
                if parent.and_then(Path::file_name) == Some(OsStr::new("subagents"))
                    && scope == Some(OsStr::new(&id))
                    && agent_matches
                {
                    Some(Owner {
                        id,
                        parent: Some(self.expected.into()),
                        role: "sidechain",
                    })
                } else {
                    None
                }
            }
        } else {
            None
        };
        if malformed || owner.is_none() {
            self.result.unknown_owner_file_count += 1;
            self.result.problem("owner_schema_unknown");
            None
        } else {
            owner
        }
    }

    fn qualify_owners(&mut self) {
        self.result.primary_parent_count =
            self.owners.values().filter(|o| o.role == "primary").count();
        if self.result.primary_parent_count != 1 {
            self.result.problem("primary_parent_cardinality");
        }
        let mut by_id = BTreeMap::<String, Vec<&Owner>>::new();
        for owner in self.owners.values() {
            by_id.entry(owner.id.clone()).or_default().push(owner);
        }
        for owner in self.owners.values() {
            let related = if owner.role == "primary" {
                owner.id == self.expected
            } else if self.vendor == "claude" {
                owner.id == self.expected && owner.parent.as_deref() == Some(self.expected)
            } else {
                let mut cursor = owner;
                let mut seen = BTreeSet::new();
                loop {
                    if !seen.insert(cursor.id.clone()) {
                        break false;
                    }
                    if cursor.role == "primary" {
                        break cursor.id == self.expected;
                    }
                    let Some(parent) = cursor.parent.as_ref().and_then(|id| by_id.get(id)) else {
                        break false;
                    };
                    if parent.len() != 1 {
                        break false;
                    }
                    cursor = parent[0];
                }
            };
            if !related {
                self.result.other_owner_file_count += 1;
            }
        }
        if self.vendor == "codex" && by_id.values().any(|owners| owners.len() != 1) {
            self.result.problem("native_owner_duplicate");
        }
        if self.result.other_owner_file_count > 0 {
            self.result.problem("foreign_native_owner");
        }
        if self.owners.len() != self.result.native_file_count {
            self.result.problem("owner_inventory_incomplete");
        }
    }
}

fn inspect_once(root: &Path, vendor: &str, native_id: &str, uid: u32) -> Inspection {
    let mut walker = Walker {
        vendor,
        expected: native_id,
        uid,
        result: Inspection::new(root),
        owners: BTreeMap::new(),
        visited: 0,
        directories: BTreeSet::new(),
        other_bytes: 0,
    };
    if !matches!(vendor, "codex" | "claude") || !native_label(native_id) {
        walker.result.incomplete("native_identity");
        // Still inventory the supplied root so a rejected identity cannot conceal physical overlap.
    }
    if !root.is_absolute() || fs::canonicalize(root).ok().as_deref() != Some(root) {
        walker.result.incomplete("root_not_canonical");
        // Retain physical metadata even for rejected rows so overlap checks cannot disappear.
        walker.result.root = fs::metadata(root).ok().map(|m| Identity::of(&m));
        return walker.result;
    }
    let meta = match fs::symlink_metadata(root) {
        Ok(m) if m.is_dir() => m,
        _ => {
            walker.result.unreadable_count += 1;
            walker.result.incomplete("root_unreadable");
            return walker.result;
        }
    };
    let before = Identity::of(&meta);
    walker.result.root = Some(before.clone());
    if meta.uid() != uid || meta.mode() & 0o077 != 0 {
        walker.result.problem("root_owner_or_mode");
    }
    let directory = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(root)
    {
        Ok(f) => f,
        Err(_) => {
            walker.result.unreadable_count += 1;
            walker.result.incomplete("root_unreadable");
            return walker.result;
        }
    };
    if directory.metadata().ok().map(|m| Identity::of(&m)) != Some(before.clone()) {
        walker.result.incomplete("inventory_changed");
        return walker.result;
    }
    walker.visit(&directory, Path::new(""), 0);
    walker.qualify_owners();
    if fs::canonicalize(root).ok().as_deref() != Some(root)
        || fs::symlink_metadata(root).ok().map(|m| Identity::of(&m)) != Some(before)
    {
        walker.result.incomplete("inventory_changed");
    }
    walker.result.finish();
    walker.result
}

/// Two complete, descriptor-relative, no-follow scans. This does not certify original provenance.
pub fn inspect(root: &Path, vendor: &str, native_id: &str, uid: u32) -> Inspection {
    let first = inspect_once(root, vendor, native_id, uid);
    let mut second = inspect_once(root, vendor, native_id, uid);
    if first == second {
        second.stable = first.filesystem_complete;
    } else {
        second.incomplete("inventory_changed");
    }
    second
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Overlap {
    pub complete: bool,
    pub duplicate_paths: usize,
    pub duplicate_root_inodes: usize,
    pub ancestor_pairs: usize,
    pub shared_jsonl_inodes: usize,
    pub shared_entry_inodes: usize,
    pub shared_directory_inodes: usize,
}
impl Overlap {
    pub fn qualified(&self) -> bool {
        self.complete
            && self.duplicate_paths == 0
            && self.duplicate_root_inodes == 0
            && self.ancestor_pairs == 0
            && self.shared_jsonl_inodes == 0
            && self.shared_entry_inodes == 0
            && self.shared_directory_inodes == 0
    }
}

/// Cross-roster comparisons run even when either row's local ownership qualification failed.
pub fn overlaps(paths: &[PathBuf], scans: &[Inspection]) -> Overlap {
    let mut out = Overlap {
        complete: !paths.is_empty()
            && paths.len() == scans.len()
            && scans
                .iter()
                .all(|s| s.filesystem_complete && s.root.is_some()),
        ..Overlap::default()
    };
    let canonical: Vec<_> = paths.iter().map(|p| fs::canonicalize(p).ok()).collect();
    if canonical.iter().any(Option::is_none) {
        out.complete = false;
    }
    for i in 0..scans.len() {
        for j in i + 1..scans.len() {
            if let (Some(a), Some(b)) = (
                canonical.get(i).and_then(Option::as_ref),
                canonical.get(j).and_then(Option::as_ref),
            ) {
                if a == b {
                    out.duplicate_paths += 1;
                } else if a.starts_with(b) || b.starts_with(a) {
                    out.ancestor_pairs += 1;
                }
            }
            if let (Some(a), Some(b)) = (&scans[i].root, &scans[j].root)
                && a.physical() == b.physical()
            {
                out.duplicate_root_inodes += 1;
            }
        }
    }
    let mut native_inodes = BTreeMap::<(u64, u64), BTreeSet<usize>>::new();
    let mut all_inodes = BTreeMap::<(u64, u64), BTreeSet<usize>>::new();
    let mut directories = BTreeMap::<(u64, u64), BTreeSet<usize>>::new();
    for (index, scan) in scans.iter().enumerate() {
        if let Some(root) = &scan.root {
            directories
                .entry(root.physical())
                .or_default()
                .insert(index);
        }
        for entry in &scan.entries {
            if entry.kind == "directory" {
                directories
                    .entry(entry.identity.physical())
                    .or_default()
                    .insert(index);
            }
            if entry.native_jsonl && entry.kind == "file" {
                native_inodes
                    .entry(entry.identity.physical())
                    .or_default()
                    .insert(index);
            }
            if entry.kind != "directory" {
                all_inodes
                    .entry(entry.identity.physical())
                    .or_default()
                    .insert(index);
            }
        }
    }
    out.shared_directory_inodes = pair_count(&directories);
    out.shared_jsonl_inodes = native_inodes
        .values()
        .map(|owners| {
            let n = owners.len();
            n.saturating_mul(n.saturating_sub(1)) / 2
        })
        .sum();
    out.shared_entry_inodes = all_inodes
        .values()
        .map(|owners| {
            let n = owners.len();
            n.saturating_mul(n.saturating_sub(1)) / 2
        })
        .sum();
    out
}

fn pair_count(inodes: &BTreeMap<(u64, u64), BTreeSet<usize>>) -> usize {
    inodes
        .values()
        .map(|owners| {
            let n = owners.len();
            n.saturating_mul(n.saturating_sub(1)) / 2
        })
        .sum()
}

#[derive(Default)]
struct Locations {
    roots: Vec<Identity>,
    directories: BTreeMap<(u64, u64), BTreeSet<usize>>,
    entries: BTreeMap<(u64, u64), BTreeSet<usize>>,
    jsonl: BTreeMap<(u64, u64), BTreeSet<usize>>,
}

/// Fresh no-follow metadata only; never reads any regular-file payload or opens a FIFO.
fn locations(paths: &[PathBuf]) -> Result<Locations, &'static str> {
    fn visit(
        directory: &File,
        index: usize,
        depth: usize,
        count: &mut usize,
        seen: &mut BTreeSet<(u64, u64)>,
        out: &mut Locations,
    ) -> Result<(), &'static str> {
        let before = Identity::of(
            &directory
                .metadata()
                .map_err(|_| "physical_inventory_unmeasured")?,
        );
        out.directories
            .entry(before.physical())
            .or_default()
            .insert(index);
        if depth > TREE_DEPTH_LIMIT {
            return Err("physical_inventory_unmeasured");
        }
        if !seen.insert(before.physical()) {
            // A bind of an already-visited directory can have a different nested
            // mount view. Skipping it would leave reachable history unmeasured.
            return Err("physical_inventory_unmeasured");
        }
        let descriptor = PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()));
        for entry in fs::read_dir(&descriptor).map_err(|_| "physical_inventory_unmeasured")? {
            *count += 1;
            if *count > TREE_ENTRY_LIMIT {
                return Err("physical_inventory_unmeasured");
            }
            let name = entry
                .map_err(|_| "physical_inventory_unmeasured")?
                .file_name();
            let meta = fs::symlink_metadata(descriptor.join(&name))
                .map_err(|_| "physical_inventory_unmeasured")?;
            // No-follow protects this walk, but the link still gives a native a
            // route into another tree. Never certify separation from its inode.
            if meta.file_type().is_symlink() {
                return Err("physical_inventory_unmeasured");
            }
            if meta.is_dir() {
                let child = open_child(directory, &name, true)
                    .map_err(|_| "physical_inventory_unmeasured")?;
                if child.metadata().ok().map(|m| Identity::of(&m)) != Some(Identity::of(&meta)) {
                    return Err("physical_inventory_unmeasured");
                }
                visit(&child, index, depth + 1, count, seen, out)?;
            } else {
                let physical = (meta.dev(), meta.ino());
                out.entries.entry(physical).or_default().insert(index);
                if meta.is_file()
                    && Path::new(&name)
                        .extension()
                        .is_some_and(|ext| ext == "jsonl")
                {
                    out.jsonl.entry(physical).or_default().insert(index);
                }
            }
        }
        if directory.metadata().ok().map(|m| Identity::of(&m)) != Some(before) {
            return Err("physical_inventory_unmeasured");
        }
        Ok(())
    }
    let mut out = Locations::default();
    for (index, root) in paths.iter().enumerate() {
        if !root.is_absolute() || fs::canonicalize(root).ok().as_deref() != Some(root) {
            return Err("physical_inventory_unmeasured");
        }
        let before = fs::symlink_metadata(root).map_err(|_| "physical_inventory_unmeasured")?;
        if !before.is_dir() {
            return Err("physical_inventory_unmeasured");
        }
        let before = Identity::of(&before);
        out.roots.push(before.clone());
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(root)
            .map_err(|_| "physical_inventory_unmeasured")?;
        if directory.metadata().ok().map(|m| Identity::of(&m)) != Some(before.clone()) {
            return Err("physical_inventory_unmeasured");
        }
        visit(&directory, index, 0, &mut 0, &mut BTreeSet::new(), &mut out)?;
        if fs::canonicalize(root).ok().as_deref() != Some(root)
            || fs::symlink_metadata(root).ok().map(|m| Identity::of(&m)) != Some(before)
        {
            return Err("physical_inventory_unmeasured");
        }
    }
    Ok(out)
}

/// Bind mounts do not increment nlink. Recheck every root's physical metadata even
/// after earlier rows have started and may legitimately append to their native files.
pub fn physical_overlap(paths: &[PathBuf]) -> Result<Overlap, &'static str> {
    let scan = locations(paths)?;
    let mut out = Overlap {
        complete: !paths.is_empty(),
        shared_jsonl_inodes: pair_count(&scan.jsonl),
        shared_entry_inodes: pair_count(&scan.entries),
        shared_directory_inodes: pair_count(&scan.directories),
        ..Overlap::default()
    };
    for i in 0..paths.len() {
        for j in i + 1..paths.len() {
            if paths[i] == paths[j] {
                out.duplicate_paths += 1;
            } else if paths[i].starts_with(&paths[j]) || paths[j].starts_with(&paths[i]) {
                out.ancestor_pairs += 1;
            }
            if scan.roots[i].physical() == scan.roots[j].physical() {
                out.duplicate_root_inodes += 1;
            }
        }
    }
    Ok(out)
}

/// Include started siblings in the report boundary; a canonical report path may
/// be a bind alias into a different root's newly created directory.
pub fn report_outside_roots(paths: &[PathBuf], report: (u64, u64)) -> Result<(), &'static str> {
    let scan = locations(paths).map_err(|_| "output_boundary_unproven")?;
    if scan.directories.contains_key(&report) {
        Err("output_inside_native_root")
    } else {
        Ok(())
    }
}
