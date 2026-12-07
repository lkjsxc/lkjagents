use super::{Error, Result};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, DirBuilder, File, Metadata, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

pub(super) const MAX_NOTES: usize = 24 * 1024;
const MAX_HEADER: usize = 4 * 1024;
const MAX_TAIL: usize = 16 * 1024;

pub(super) struct Handoff {
    pub(super) body: String,
    pub(super) archive: Option<(PathBuf, u64)>,
}

fn open_file(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("expected a regular file"));
    }
    Ok(file)
}

fn unchanged(before: &Metadata, after: &Metadata) -> bool {
    (before.dev(), before.ino(), before.len()) == (after.dev(), after.ino(), after.len())
        && (before.mtime(), before.mtime_nsec()) == (after.mtime(), after.mtime_nsec())
        && (before.ctime(), before.ctime_nsec()) == (after.ctime(), after.ctime_nsec())
}

fn report_directory(parent: &Path, name: &str) -> io::Result<PathBuf> {
    let path = parent.join(name);
    match DirBuilder::new().mode(0o700).create(&path) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error),
    }
    if path.canonicalize()? != path || !path.is_dir() {
        return Err(io::Error::other("invalid report directory"));
    }
    File::open(parent)?.sync_all()?;
    Ok(path)
}

fn archive(
    source: &mut File,
    notes: &Path,
    before: &Metadata,
    directory: &Path,
    identity: &str,
) -> io::Result<(PathBuf, Vec<u8>)> {
    let mut nonce = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut nonce)?;
    let temp_path = directory.join(format!(".park-notes-{:032x}", u128::from_ne_bytes(nonce)));
    let mut temp = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp_path)?;
    let result = (|| {
        source.rewind()?;
        let bytes = io::copy(&mut source.take(before.len() + 1), &mut temp)?;
        if bytes != before.len() || !unchanged(before, &notes.symlink_metadata()?) {
            return Err(io::Error::other("notes changed during archive"));
        }
        temp.rewind()?;
        let mut digest = Sha256::new();
        io::copy(&mut temp, &mut digest)?;
        let digest = digest.finalize();
        let path = directory.join(format!(
            "handoff-notes-full-{}-{digest:x}.md",
            &identity[..24]
        ));
        temp.seek(SeekFrom::End(-(MAX_TAIL as i64)))?;
        let mut tail = Vec::with_capacity(MAX_TAIL);
        temp.read_to_end(&mut tail)?;
        temp.sync_all()?;
        // Publish without replacing an archive that a prior attempt already wrote.
        match fs::hard_link(&temp_path, &path) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let existing = open_file(&path)?;
                let mut actual = Sha256::new();
                if io::copy(&mut existing.take(bytes + 1), &mut actual)? != bytes
                    || actual.finalize() != digest
                {
                    return Err(io::Error::other("existing handoff archive differs"));
                }
            }
            Err(error) => return Err(error),
        }
        fs::remove_file(&temp_path)?;
        File::open(directory)?.sync_all()?;
        Ok((path, tail))
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp_path);
    }
    result
}

pub(super) fn read(notes: &Path, state: &Path, report: &str, identity: &str) -> Result<Handoff> {
    let read_error = |_| Error::from("park_notes_read");
    let archive_error = |_| Error::from("park_notes_archive");
    let mut source = open_file(notes).map_err(read_error)?;
    let before = source.metadata().map_err(read_error)?;
    let mut prefix = Vec::with_capacity(MAX_NOTES + 1);
    (&mut source)
        .take((MAX_NOTES + 1) as u64)
        .read_to_end(&mut prefix)
        .map_err(read_error)?;
    if !unchanged(&before, &notes.symlink_metadata().map_err(read_error)?) {
        return Err("park_notes_changed".into());
    }
    if prefix.is_empty() {
        return Err("park_notes_empty".into());
    }
    if prefix.len() <= MAX_NOTES {
        let body = String::from_utf8(prefix).map_err(|_| Error::from("park_notes_read"))?;
        return Ok(Handoff {
            body,
            archive: None,
        });
    }
    if !crate::worker_fuel::report_name(report) {
        return Err("park_notes_report".into());
    }
    let reports = report_directory(&state.canonicalize().map_err(archive_error)?, "reports")
        .map_err(archive_error)?;
    let directory = report_directory(&reports, report).map_err(archive_error)?;
    let (path, tail) =
        archive(&mut source, notes, &before, &directory, identity).map_err(archive_error)?;
    // Clip incomplete UTF-8 characters at the two byte boundaries.
    let header_end = match std::str::from_utf8(&prefix[..MAX_HEADER]) {
        Err(error) if error.error_len().is_none() => error.valid_up_to(),
        _ => MAX_HEADER,
    };
    let header = String::from_utf8_lossy(&prefix[..header_end]);
    let header_end = header
        .split_inclusive('\n')
        .take(5)
        .map(str::len)
        .sum::<usize>();
    let tail_start = tail
        .iter()
        .take(3)
        .take_while(|b| *b & 0xc0 == 0x80)
        .count();
    let tail = String::from_utf8_lossy(&tail[tail_start..]);
    let notice = format!(
        "\n\n[Park note] Core archived the full handoff at {}. The newest entries follow.\n\n",
        path.display()
    );
    let header = &header[..header.floor_char_boundary(header_end.min(MAX_HEADER))];
    let remaining = MAX_NOTES
        .checked_sub(header.len() + notice.len())
        .ok_or("park_notes_report")?
        .min(MAX_TAIL);
    let tail = &tail[tail.ceil_char_boundary(tail.len().saturating_sub(remaining))..];
    Ok(Handoff {
        body: format!("{header}{notice}{tail}"),
        archive: Some((path, before.len())),
    })
}
