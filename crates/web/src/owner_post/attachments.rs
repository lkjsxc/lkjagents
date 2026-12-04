//! The upload lock covers the quota scan, publication, and command admission across Web processes.
use super::{Gate, Submission, Upload, conflict, invalid, too_large, unavailable};
use crate::dto::Failure;
use axum::body::BodyDataStream;
use crew_store::owner_posts::{self, Attachment, AttachmentFile, MAX_ATTACHMENT_BYTES, MAX_FILES};
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use std::{
    ffi::CString,
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        },
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::io::AsyncWriteExt;

pub(super) const BODY_LIMIT: usize = MAX_ATTACHMENT_BYTES + 1024 * 1024;
const META_LIMIT: usize = super::JSON_LIMIT + 8192;
// Leave room for a full Post plus filesystem accounting and previously retained files.
const BUDGET: u64 = 2 * 1024 * 1024 * 1024;
const HEADER_LIMIT: usize = 64 * 1024;
const CHUNK_LIMIT: usize = 64 * 1024;
const MIN_ENTRY_BYTES: u64 = 4096;

pub(super) struct Received {
    stage: Option<Stage>,
    _lock: File,
    target: PathBuf,
    files: Vec<AttachmentFile>,
}

impl Received {
    pub(super) fn admit(
        self,
        gate: &Gate,
        input: &Submission,
    ) -> Result<serde_json::Value, Failure> {
        if let Some(stage) = &self.stage {
            sync_dir(&stage.0)?;
            publish(&stage.0, &self.target)?;
            sync_dir(stage.0.parent().unwrap())?;
        } else {
            verify_files(&self.target, &self.files)?;
            sync_dir(&self.target)?;
        }
        sync_dir(self.target.parent().unwrap())?;
        sync_dir(&gate.state)?;
        gate.admit(input, &self.files)
    }
}

struct Stage(PathBuf);

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn private_dir(path: &Path) -> Result<(), Failure> {
    let info = fs::symlink_metadata(path).map_err(|_| unavailable())?;
    if !info.is_dir() || info.mode() & 0o7777 != 0o700 {
        return Err(unavailable());
    }
    Ok(())
}

fn create_dir(path: &Path) -> Result<(), Failure> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => sync_dir(path.parent().unwrap())?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err(unavailable()),
    }
    private_dir(path)
}

fn sync_dir(path: &Path) -> Result<(), Failure> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .and_then(|dir| dir.sync_all())
        .map_err(|_| unavailable())
}

fn private_file(info: &fs::Metadata) -> Result<(), Failure> {
    if !info.is_file() || info.mode() & 0o7777 != 0o600 || info.nlink() != 1 {
        return Err(unavailable());
    }
    Ok(())
}

fn charged_bytes(size: u64) -> u64 {
    // Even an empty file or directory consumes storage metadata.
    size.max(1).div_ceil(MIN_ENTRY_BYTES) * MIN_ENTRY_BYTES
}

fn usage(root: &Path, levels: usize) -> Result<u64, Failure> {
    let mut bytes = MIN_ENTRY_BYTES;
    for entry in fs::read_dir(root).map_err(|_| unavailable())? {
        let entry = entry.map_err(|_| unavailable())?;
        let info = entry.metadata().map_err(|_| unavailable())?;
        if info.is_dir() && levels > 0 {
            private_dir(&entry.path())?;
            bytes = bytes.saturating_add(usage(&entry.path(), levels - 1)?);
        } else {
            private_file(&info)?;
            bytes = bytes.saturating_add(charged_bytes(info.len()).max(info.blocks() * 512));
        }
    }
    Ok(bytes)
}

async fn lock(root: &Path) -> Result<File, Failure> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join(".lock"))
        .map_err(|_| unavailable())?;
    private_file(&file.metadata().map_err(|_| unavailable())?)?;
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(file);
        }
        if io::Error::last_os_error().kind() != io::ErrorKind::WouldBlock {
            return Err(unavailable());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn publish(source: &Path, dest: &Path) -> Result<(), Failure> {
    let source = CString::new(source.as_os_str().as_bytes()).map_err(|_| unavailable())?;
    let dest = CString::new(dest.as_os_str().as_bytes()).map_err(|_| unavailable())?;
    // Keep the completed directory invisible until all files have been verified and synced.
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            dest.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(unavailable())
    }
}

fn verify_files(target: &Path, files: &[AttachmentFile]) -> Result<(), Failure> {
    if fs::read_dir(target).map_err(|_| unavailable())?.count() != files.len() {
        return Err(conflict());
    }
    for file in files {
        let mut opened = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&file.path)
            .map_err(|error| {
                if error.kind() == io::ErrorKind::NotFound {
                    conflict()
                } else {
                    unavailable()
                }
            })?;
        let info = opened.metadata().map_err(|_| unavailable())?;
        private_file(&info)?;
        if info.len() != file.manifest.size as u64 {
            return Err(unavailable());
        }
        let mut hash = Sha256::new();
        io::copy(
            &mut Read::by_ref(&mut opened).take(info.len() + 1),
            &mut hash,
        )
        .map_err(|_| unavailable())?;
        if format!("{:x}", hash.finalize()) != file.manifest.sha256 {
            return Err(unavailable());
        }
    }
    Ok(())
}

fn body_error(error: &axum::Error) -> Failure {
    if std::error::Error::source(error)
        .is_some_and(|cause| cause.is::<http_body_util::LengthLimitError>())
    {
        too_large()
    } else {
        invalid()
    }
}

fn multipart_error(error: multer::Error) -> Failure {
    match error {
        multer::Error::StreamSizeExceeded { .. } | multer::Error::FieldSizeExceeded { .. } => {
            too_large()
        }
        multer::Error::StreamReadFailed(cause) => {
            cause.downcast_ref().map_or_else(invalid, body_error)
        }
        _ => invalid(),
    }
}

pub(super) async fn receive(
    gate: &Gate,
    mut stream: BodyDataStream,
    boundary: String,
) -> Result<(Submission, Received), Failure> {
    // Multer drains all immediately-ready stream chunks into its buffer before parsing.
    // Yield between bounded chunks and limit framing reads separately from file data:
    // an unterminated header/preamble must never grow to the 1 GiB HTTP limit.
    let framing = Arc::new(AtomicUsize::new(HEADER_LIMIT));
    let feed = futures_util::stream::unfold(
        (&mut stream, axum::body::Bytes::new(), framing.clone()),
        |(stream, mut pending, framing)| async move {
            tokio::task::yield_now().await;
            while pending.is_empty() {
                match stream.next().await? {
                    Ok(chunk) => pending = chunk,
                    Err(error) => return Some((Err(error), (stream, pending, framing))),
                }
            }
            let left = framing.load(Ordering::Relaxed);
            let take = pending.len().min(CHUNK_LIMIT).min(left);
            if take == 0 {
                return Some((
                    Err(axum::Error::new(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Multipart framing exceeds limit",
                    ))),
                    (stream, pending, framing),
                ));
            }
            let bytes = pending.split_to(take);
            let result = match framing.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                if left == usize::MAX {
                    Some(left)
                } else {
                    left.checked_sub(bytes.len())
                }
            }) {
                Ok(_) => Ok(bytes),
                Err(_) => Err(axum::Error::new(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Multipart framing exceeds limit",
                ))),
            };
            Some((result, (stream, pending, framing)))
        },
    );
    let mut form = multer::Multipart::new(feed, boundary);
    let mut field = form
        .next_field()
        .await
        .map_err(multipart_error)?
        .ok_or_else(invalid)?;
    if field.name() != Some("meta") {
        return Err(invalid());
    }
    framing.store(usize::MAX, Ordering::Relaxed);
    let mut meta = Vec::new();
    while let Some(chunk) = field.chunk().await.map_err(multipart_error)? {
        if meta.len() + chunk.len() > META_LIMIT {
            return Err(too_large());
        }
        meta.extend_from_slice(&chunk);
    }
    drop(field);
    let upload: Upload = serde_json::from_slice(&meta).map_err(|_| invalid())?;
    let declared = &upload.attachments;
    if declared.len() > MAX_FILES {
        return Err(Failure::new(413, "Attach up to 4 files."));
    }
    if !owner_posts::attachments_fit(declared.iter().map(|file| file.size)) {
        return Err(too_large());
    }
    if declared.is_empty() || declared.iter().any(|file| !file.valid()) {
        return Err(invalid());
    }
    let id = owner_posts::identity(&gate.config.owner, &upload.key, &upload.text, true)
        .map_err(|_| invalid())?;
    let target = owner_posts::directory(&gate.state, &id);
    let root = target.parent().unwrap();
    create_dir(root)?;
    let lock = lock(root).await?;
    let stage = match fs::symlink_metadata(&target) {
        Ok(_) => {
            private_dir(&target)?;
            None
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let staging = root.join(".staging");
            create_dir(&staging)?;
            let reserved = MIN_ENTRY_BYTES
                + declared
                    .iter()
                    .map(|file| charged_bytes(file.size as u64))
                    .sum::<u64>();
            if usage(root, 2)?.saturating_add(reserved) > BUDGET {
                return Err(Failure::new(503, "Post attachment storage is full"));
            }
            let path = staging.join(format!("{:032x}", rand::random::<u128>()));
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .map_err(|_| unavailable())?;
            Some(Stage(path))
        }
        Err(_) => return Err(unavailable()),
    };
    let mut files = Vec::with_capacity(declared.len());
    let mut received = 0;
    for (index, manifest) in upload.attachments.into_iter().enumerate() {
        framing.store(HEADER_LIMIT, Ordering::Relaxed);
        let field = form
            .next_field()
            .await
            .map_err(multipart_error)?
            .ok_or_else(invalid)?;
        if field.name() != Some("file") {
            return Err(invalid());
        }
        framing.store(usize::MAX, Ordering::Relaxed);
        let temporary = stage.as_ref().map(|stage| stage.0.join(index.to_string()));
        let extension = receive_file(field, &manifest, temporary.as_deref(), &mut received).await?;
        let name = owner_posts::attachment_name(index, &manifest.sha256, extension);
        if let (Some(stage), Some(temporary)) = (&stage, temporary) {
            fs::rename(temporary, stage.0.join(&name)).map_err(|_| unavailable())?;
        }
        files.push(AttachmentFile {
            manifest,
            path: target.join(name),
        });
    }
    framing.store(HEADER_LIMIT, Ordering::Relaxed);
    if form.next_field().await.map_err(multipart_error)?.is_some() {
        return Err(if files.len() == MAX_FILES {
            Failure::new(413, "Attach up to 4 files.")
        } else {
            invalid()
        });
    }
    // The parser stops at the closing delimiter. The HTTP limit also counts any epilogue.
    drop(form);
    while let Some(chunk) = stream.next().await {
        chunk.map_err(|error| body_error(&error))?;
    }
    Ok((
        Submission {
            key: upload.key,
            text: upload.text,
        },
        Received {
            _lock: lock,
            stage,
            target,
            files,
        },
    ))
}

async fn receive_file(
    mut field: multer::Field<'_>,
    manifest: &Attachment,
    temporary: Option<&Path>,
    received: &mut usize,
) -> Result<&'static str, Failure> {
    let mut output = match temporary {
        Some(path) => Some(
            tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(path)
                .await
                .map_err(|_| unavailable())?,
        ),
        None => None,
    };
    let mut digest = Sha256::new();
    let mut head = Vec::new();
    let mut size = 0;
    while let Some(chunk) = field.chunk().await.map_err(multipart_error)? {
        size += chunk.len();
        *received += chunk.len();
        if *received > MAX_ATTACHMENT_BYTES {
            return Err(too_large());
        }
        // Refuse a false declaration before spending unreserved disk.
        if size > manifest.size {
            return Err(invalid());
        }
        digest.update(&chunk);
        if head.len() < 12 {
            head.extend_from_slice(&chunk[..chunk.len().min(12 - head.len())]);
        }
        if let Some(output) = &mut output {
            output.write_all(&chunk).await.map_err(|_| unavailable())?;
        }
    }
    if size != manifest.size || format!("{:x}", digest.finalize()) != manifest.sha256 {
        return Err(invalid());
    }
    if let Some(output) = &mut output {
        output.flush().await.map_err(|_| unavailable())?;
        output.sync_all().await.map_err(|_| unavailable())?;
    }
    Ok(extension(&head, &manifest.mime))
}

fn extension(head: &[u8], mime: &str) -> &'static str {
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        "png"
    } else if head.starts_with(b"\xff\xd8\xff") {
        "jpg"
    } else if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        "gif"
    } else if head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WEBP") {
        "webp"
    } else if head.starts_with(b"%PDF-") {
        "pdf"
    } else if mime == "text/plain" {
        "txt"
    } else {
        "bin"
    }
}
