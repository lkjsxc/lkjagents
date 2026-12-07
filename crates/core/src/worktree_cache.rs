//! Best-effort cache reclamation after a native unit has demonstrably stopped.
//! Worktree identity is verified independently of the descriptive checkout.
use crate::{Result, checkouts, jobs};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io,
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStringExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
    },
    path::{Path, PathBuf},
};

const CACHES: [&str; 3] = ["target", "witness/target", "node_modules/.cache"];

pub(super) fn contains_consumer(root: &Path, path: &Path) -> bool {
    path.starts_with(root)
        || path.is_absolute() && fs::canonicalize(path).is_ok_and(|p| p.starts_with(root))
}

fn refers_to(row: &Value, cwd: &Path) -> bool {
    ["cwd", "checkout", "worktree"]
        .iter()
        .filter_map(|key| row[*key].as_str())
        .any(|path| contains_consumer(cwd, Path::new(path)))
}

fn shared(db: &Connection, agents: &Value, name: &str, cwd: &Path) -> Result<bool> {
    let rows = agents.as_object().ok_or("agent_snapshot")?;
    // A done native seat can still receive another wake until explicitly closed.
    if rows
        .iter()
        .any(|(other, row)| other != name && row["status"] != "closed" && refers_to(row, cwd))
    {
        return Ok(true);
    }
    let mut query =
        db.prepare("SELECT spec FROM sessions WHERE recipient<>? AND state='running'")?;
    for spec in query.query_map([name], |r| r.get::<_, String>(0))? {
        if refers_to(
            &crew_store::strict::parse(spec?.as_bytes()).map_err(crate::Error::from)?,
            cwd,
        ) {
            return Ok(true);
        }
    }
    let mut query = db.prepare("SELECT row FROM streams")?;
    for row in query.query_map([], |r| r.get::<_, String>(0))? {
        let row = crew_store::strict::parse(row?.as_bytes()).map_err(crate::Error::from)?;
        if !matches!(
            row["state"].as_str(),
            Some("closed" | "retired" | "stopped")
        ) && refers_to(&row, cwd)
        {
            return Ok(true);
        }
    }
    jobs::uses_worktree(db, cwd)
}

fn git_path(cwd: &Path, flag: &str) -> Option<PathBuf> {
    let output = checkouts::git(cwd)
        .args(["rev-parse", "--path-format=absolute", flag])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = output.stdout.strip_suffix(b"\n")?;
    fs::canonicalize(PathBuf::from(OsString::from_vec(raw.to_vec()))).ok()
}

fn linked_worktree(cwd: &Path, workspace: &Path) -> Option<()> {
    if !cwd.is_absolute()
        || cwd == workspace
        || !cwd.starts_with(workspace)
        || fs::canonicalize(cwd).ok()?.as_path() != cwd
        || !fs::symlink_metadata(cwd.join(".git"))
            .ok()?
            .file_type()
            .is_file()
        || checkouts::resolve(cwd).ok()?.as_path() != cwd
    {
        return None;
    }
    let git_dir = git_path(cwd, "--git-dir")?;
    let common = git_path(cwd, "--git-common-dir")?;
    // A .git file alone also occurs in submodules and separate-git-dir clones.
    if git_dir == common || git_dir.parent()? != common.join("worktrees") {
        return None;
    }
    let backlink = fs::read(git_dir.join("gitdir")).ok()?;
    let raw = backlink.strip_suffix(b"\n").unwrap_or(&backlink);
    let path = PathBuf::from(OsString::from_vec(raw.to_vec()));
    if fs::canonicalize(git_dir.join(path)).ok()? != cwd.join(".git") {
        return None;
    }
    Some(())
}

fn untracked_cache(cwd: &Path, relative: &str) -> bool {
    checkouts::git(cwd)
        .args(["--literal-pathspecs", "ls-files", "-z", "--", relative])
        .output()
        .is_ok_and(|o| o.status.success() && o.stdout.is_empty())
}

fn open_directory(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

// mountinfo encodes whitespace and backslashes as octal escapes. Reject even
// same-device bind mounts: removing their contents could touch another tree.
fn mountpoints() -> Option<Vec<PathBuf>> {
    fs::read("/proc/self/mountinfo")
        .ok()?
        .split(|&c| c == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| {
            let raw = line.split(|&c| c == b' ').nth(4)?;
            let mut out = Vec::with_capacity(raw.len());
            let mut i = 0;
            while i < raw.len() {
                if raw[i] == b'\\' {
                    let digits = raw.get(i + 1..i + 4)?;
                    if !digits.iter().all(|d| matches!(d, b'0'..=b'7')) {
                        return None;
                    }
                    let value = u16::from(digits[0] - b'0') * 64
                        + u16::from(digits[1] - b'0') * 8
                        + u16::from(digits[2] - b'0');
                    out.push(u8::try_from(value).ok()?);
                    i += 4;
                } else {
                    out.push(raw[i]);
                    i += 1;
                }
            }
            Some(PathBuf::from(OsString::from_vec(out)))
        })
        .collect()
}

fn mounted_inside(cwd: &Path, target: &Path) -> bool {
    mountpoints().is_none_or(|mounts| {
        mounts.iter().any(|p| {
            p.starts_with(target) || p != cwd && p.starts_with(cwd) && target.starts_with(p)
        })
    })
}

// Estimate allocated bytes, not a disk-free-space delta (open descriptors,
// hardlinks, reflinks, snapshots and concurrent writers affect the latter).
// Symlinks are never followed, and nested repositories are not cache output.
fn allocated_bytes(path: &Path, device: u64) -> io::Result<u64> {
    let mut paths = vec![path.to_owned()];
    let mut bytes = 0u64;
    while let Some(path) = paths.pop() {
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.dev() != device || path.file_name().is_some_and(|n| n == ".git") {
            return Err(io::Error::other("mount or nested repository"));
        }
        if !metadata.is_file() || metadata.nlink() == 1 {
            bytes = bytes.saturating_add(metadata.blocks().saturating_mul(512));
        }
        if metadata.is_dir() {
            for entry in fs::read_dir(&path)? {
                paths.push(entry?.path());
            }
        }
    }
    Ok(bytes)
}

pub(super) fn reclaim(
    db: &Connection,
    agents: &Value,
    name: &str,
    workspace: &Path,
) -> Result<Option<Value>> {
    let row = &agents[name];
    if row["status"] == "closed" || !matches!(row["kind"].as_str(), Some("codex" | "claude")) {
        return Ok(None);
    }
    let Some(cwd) = row["cwd"].as_str().map(Path::new) else {
        return Ok(None);
    };
    if linked_worktree(cwd, workspace).is_none() || shared(db, agents, name, cwd)? {
        return Ok(None);
    }
    let root = match open_directory(cwd) {
        Ok(root) if fs::read_link(fd_path(&root)).is_ok_and(|p| p == cwd) => root,
        _ => return Ok(None),
    };
    let mut removed = Vec::new();
    let mut skipped = Vec::new();
    let mut errors = Vec::new();
    let mut freed_bytes = 0u64;
    for relative in CACHES {
        let target = cwd.join(relative);
        let relative_path = Path::new(relative);
        let parent = relative_path.parent().unwrap();
        // Anchor traversal to the verified root and refuse symlink ancestors.
        // Each allowlisted path has at most one intermediate component.
        let parent_dir = if parent.as_os_str().is_empty() {
            root.try_clone()
        } else {
            open_directory(&fd_path(&root).join(parent))
        };
        let parent_dir = match parent_dir {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => {
                skipped.push(relative);
                continue;
            }
        };
        let anchor = fd_path(&parent_dir);
        if !fs::read_link(&anchor).is_ok_and(|p| p == cwd.join(parent)) {
            skipped.push(relative);
            continue;
        }
        let path = anchor.join(relative_path.file_name().unwrap());
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => {
                skipped.push(relative);
                continue;
            }
        };
        if !metadata.is_dir() || !untracked_cache(cwd, relative) || mounted_inside(cwd, &target) {
            skipped.push(relative);
            continue;
        }
        let bytes = match allocated_bytes(&path, metadata.dev()) {
            Ok(bytes) => bytes,
            Err(_) => {
                skipped.push(relative);
                continue;
            }
        };
        // Recheck the target before the symlink-safe recursive removal. All
        // Core seat/job transitions are serialized with this close operation.
        if !fs::read_link(&anchor).is_ok_and(|p| p == cwd.join(parent))
            || !fs::symlink_metadata(&path)
                .is_ok_and(|m| m.is_dir() && m.dev() == metadata.dev() && m.ino() == metadata.ino())
            || mounted_inside(cwd, &target)
        {
            skipped.push(relative);
            continue;
        }
        match fs::remove_dir_all(&path) {
            Ok(()) => {
                freed_bytes = freed_bytes.saturating_add(bytes);
                removed.push(relative);
            }
            Err(e) => errors.push(json!({"path":relative,"error":e.to_string()})),
        }
    }
    if removed.is_empty() && skipped.is_empty() && errors.is_empty() {
        return Ok(None);
    }
    Ok(Some(
        json!({"name":name,"cwd":cwd,"freed_bytes":freed_bytes,
        "measurement":"estimated_allocated_bytes","removed":removed,"skipped":skipped,"errors":errors}),
    ))
}
