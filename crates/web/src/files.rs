use crate::dto::{Config, Failure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    ffi::{CString, OsStr},
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read},
    os::{
        fd::{AsRawFd, FromRawFd, RawFd},
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
    },
    path::{Path, PathBuf},
};

pub(crate) const MAX_PATH: usize = 512;
const MAX_DEPTH: usize = 32;
const MAX_TEXT: u64 = 512 * 1024;
const MAX_IMAGE: u64 = 10 * 1024 * 1024;
const IMAGE_HEADER: u64 = 12;
const MAX_PAGE: usize = 64;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq, Ord, PartialOrd)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Root {
    Reports,
    Tmp,
}

impl Root {
    fn name(self) -> &'static str {
        match self {
            Self::Reports => "reports",
            Self::Tmp => "tmp",
        }
    }
}

fn unavailable() -> Failure {
    Failure::new(404, "file not available")
}

fn location(input: &str) -> Result<(Root, &str), Failure> {
    let (root, path) = input.split_once('/').ok_or_else(unavailable)?;
    let root = match root {
        "reports" => Root::Reports,
        "tmp" => Root::Tmp,
        _ => return Err(unavailable()),
    };
    file_path(path)?;
    Ok((root, path))
}

fn component_allowed(part: &str) -> bool {
    if part.is_empty()
        || part.starts_with('.')
        || part.contains('\\')
        || part.chars().any(char::is_control)
    {
        return false;
    }
    let lower = part.to_ascii_lowercase();
    lower != "browser"
        && !lower.ends_with(".pem")
        && !["secret", "token", "passwd", "password", "key", "credential"]
            .iter()
            .any(|needle| lower.contains(needle))
}

fn relative_allowed(path: &str) -> bool {
    path.len() <= MAX_PATH
        && path.split('/').count() <= MAX_DEPTH
        && path.split('/').all(component_allowed)
}

#[derive(Clone, Copy)]
enum FileKind {
    Text,
    Image(ImageFormat),
}

impl FileKind {
    fn name(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Image(_) => "image",
        }
    }

    fn limit(self) -> u64 {
        match self {
            Self::Text => MAX_TEXT,
            Self::Image(_) => MAX_IMAGE,
        }
    }

    fn too_large(self) -> Failure {
        Failure::new(
            413,
            match self {
                Self::Text => "file exceeds 512 KiB",
                Self::Image(_) => "image exceeds 10 MiB",
            },
        )
    }
}

#[derive(Clone, Copy)]
enum ImageFormat {
    Png,
    Jpeg,
    Webp,
    Gif,
}

impl ImageFormat {
    fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
            Self::Gif => "image/gif",
        }
    }

    fn matches_header(self, data: &[u8]) -> bool {
        match self {
            Self::Png => data.starts_with(b"\x89PNG\r\n\x1a\n"),
            Self::Jpeg => data.starts_with(b"\xff\xd8\xff"),
            Self::Webp => data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP"),
            Self::Gif => data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a"),
        }
    }
}

fn file_path(path: &str) -> Result<FileKind, Failure> {
    if !relative_allowed(path) {
        return Err(unavailable());
    }
    let extension = Path::new(path)
        .extension()
        .and_then(OsStr::to_str)
        .ok_or_else(unavailable)?;
    Ok(match extension.to_ascii_lowercase().as_str() {
        "txt" | "text" | "md" | "markdown" | "json" | "jsonl" | "ndjson" | "log" => FileKind::Text,
        "png" => FileKind::Image(ImageFormat::Png),
        "jpg" | "jpeg" => FileKind::Image(ImageFormat::Jpeg),
        "webp" => FileKind::Image(ImageFormat::Webp),
        "gif" => FileKind::Image(ImageFormat::Gif),
        _ => return Err(unavailable()),
    })
}

// Linux openat2 keeps the kernel lookup beneath the already opened directory even
// when another process changes the filesystem between canonicalization and open.
fn open_path(dir: RawFd, path: &Path, flags: i32, confined: bool) -> io::Result<File> {
    const RESOLVE_NO_XDEV: u64 = 0x01;
    const RESOLVE_NO_SYMLINKS: u64 = 0x04;
    const RESOLVE_BENEATH: u64 = 0x08;

    #[repr(C)]
    struct OpenHow {
        flags: u64,
        mode: u64,
        resolve: u64,
    }
    let path = CString::new(path.as_os_str().as_bytes())?;
    let how = OpenHow {
        flags: (flags | libc::O_CLOEXEC) as u64,
        mode: 0,
        resolve: RESOLVE_NO_SYMLINKS
            | if confined {
                RESOLVE_NO_XDEV | RESOLVE_BENEATH
            } else {
                0
            },
    };
    // SAFETY: path is NUL-terminated and how has the kernel's three-u64 layout.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            dir,
            path.as_ptr(),
            &how,
            size_of::<OpenHow>(),
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful openat2 returns a new descriptor owned by this caller.
    Ok(unsafe { File::from_raw_fd(fd as RawFd) })
}

fn descriptor(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

struct Directory {
    path: PathBuf,
    file: File,
}

impl Directory {
    fn open(configured: &Path) -> Result<Self, Failure> {
        let path = fs::canonicalize(configured).map_err(|_| unavailable())?;
        if path != configured || path == Path::new("/") {
            return Err(unavailable());
        }
        let file = open_path(
            libc::AT_FDCWD,
            &path,
            libc::O_RDONLY | libc::O_DIRECTORY,
            false,
        )
        .map_err(|_| unavailable())?;
        Ok(Self { path, file })
    }

    fn entry(&self, path: &str, flags: i32) -> Result<File, Failure> {
        let joined = self.path.join(path);
        let canonical = fs::canonicalize(&joined).map_err(|_| unavailable())?;
        if !canonical.starts_with(&self.path) || canonical != joined {
            return Err(unavailable());
        }
        open_path(self.file.as_raw_fd(), Path::new(path), flags, true).map_err(|_| unavailable())
    }

    fn open_file(&self, path: &str) -> Result<OpenedFile, Failure> {
        let kind = file_path(path)?;
        // O_PATH lets us reject a FIFO, device or multiple-link file before opening it for I/O.
        let handle = self.entry(path, libc::O_PATH)?;
        let before = handle.metadata().map_err(|_| unavailable())?;
        if !before.is_file() || before.nlink() != 1 {
            return Err(unavailable());
        }
        Ok(OpenedFile {
            kind,
            handle,
            before,
        })
    }

    fn file_meta(&self, root: Root, path: &str) -> Result<FileMeta, Failure> {
        let file = self.open_file(path)?;
        let after = match file.kind {
            FileKind::Text => file.read_text()?.1,
            FileKind::Image(format) => file.read_image(format, Some(IMAGE_HEADER))?.1,
        };
        Ok(FileMeta::new(root, path, file.kind, &after))
    }
}

struct OpenedFile {
    kind: FileKind,
    handle: File,
    before: Metadata,
}

impl OpenedFile {
    fn read_bytes(&self, prefix: Option<u64>) -> Result<(Vec<u8>, Metadata), Failure> {
        let limit = self.kind.limit();
        if self.before.len() > limit {
            return Err(self.kind.too_large());
        }
        let read_limit = prefix.unwrap_or(limit + 1);
        let mut data = Vec::with_capacity(self.before.len().min(read_limit) as usize);
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(descriptor(&self.handle))
            .map_err(|_| unavailable())?;
        (&file)
            .take(read_limit)
            .read_to_end(&mut data)
            .map_err(|_| unavailable())?;
        if data.len() as u64 > limit {
            return Err(self.kind.too_large());
        }
        let after = file.metadata().map_err(|_| unavailable())?;
        if stamp(&self.before) != stamp(&after) || data.len() as u64 != after.len().min(read_limit)
        {
            return Err(Failure::new(409, "file changed during read"));
        }
        Ok((data, after))
    }

    fn read_text(&self) -> Result<(String, Metadata), Failure> {
        let (data, after) = self.read_bytes(None)?;
        let text =
            String::from_utf8(data).map_err(|_| Failure::new(415, "file is not UTF-8 text"))?;
        if text
            .chars()
            .any(|ch| ch.is_control() && !matches!(ch, '\t' | '\n' | '\r'))
        {
            return Err(Failure::new(415, "file is not UTF-8 text"));
        }
        Ok((text, after))
    }

    fn read_image(
        &self,
        format: ImageFormat,
        prefix: Option<u64>,
    ) -> Result<(Vec<u8>, Metadata), Failure> {
        let (data, after) = self.read_bytes(prefix)?;
        if !format.matches_header(&data) {
            return Err(Failure::new(
                415,
                "image header does not match file extension",
            ));
        }
        Ok((data, after))
    }
}

fn stamp(meta: &Metadata) -> (u64, u64, i64, i64, i64, i64) {
    (
        meta.len(),
        meta.nlink(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec(),
    )
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FileMeta {
    root: Root,
    path: String,
    kind: &'static str,
    size_bytes: u64,
    modified_at_ms: i64,
}

impl FileMeta {
    fn new(root: Root, path: &str, kind: FileKind, meta: &Metadata) -> Self {
        Self {
            root,
            path: path.to_owned(),
            kind: kind.name(),
            size_bytes: meta.len(),
            modified_at_ms: meta
                .mtime()
                .saturating_mul(1000)
                .saturating_add(meta.mtime_nsec() / 1_000_000),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FileRead {
    #[serde(flatten)]
    file: FileMeta,
    text: String,
    tmp_root: String,
}

#[derive(Deserialize)]
pub(crate) struct ReadQuery {
    pub root: Root,
    pub path: String,
}

#[derive(Deserialize)]
pub(crate) struct ListQuery {
    root: Option<Root>,
    after: Option<String>,
    limit: Option<usize>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FilePage {
    files: Vec<FileMeta>,
    next_cursor: Option<String>,
}

pub(crate) struct Files {
    reports: PathBuf,
    tmp: PathBuf,
}

impl Files {
    pub fn exposes_attachments(config: &Config) -> bool {
        let attachments = config.state_dir.join("attachments");
        let directories = Self::new(config);
        [&directories.reports, &directories.tmp]
            .into_iter()
            .any(|root| attachments.starts_with(root) || root.starts_with(&attachments))
    }

    pub fn new(config: &Config) -> Self {
        Self {
            reports: config
                .reports_dir
                .clone()
                .unwrap_or_else(|| config.state_dir.join("reports")),
            tmp: config.state_dir.join("tmp"),
        }
    }

    fn directory(&self, root: Root) -> Result<Directory, Failure> {
        Directory::open(match root {
            Root::Reports => &self.reports,
            Root::Tmp => &self.tmp,
        })
    }

    pub fn read(&self, root: Root, path: &str) -> Result<FileRead, Failure> {
        let file = self.directory(root)?.open_file(path)?;
        if !matches!(file.kind, FileKind::Text) {
            return Err(Failure::new(415, "Not a text file"));
        }
        let (text, after) = file.read_text()?;
        Ok(FileRead {
            file: FileMeta::new(root, path, file.kind, &after),
            text,
            tmp_root: self.tmp.to_string_lossy().into_owned(),
        })
    }

    pub fn read_image(&self, root: Root, path: &str) -> Result<(&'static str, Vec<u8>), Failure> {
        let file = self.directory(root)?.open_file(path)?;
        let FileKind::Image(format) = file.kind else {
            return Err(Failure::new(415, "Not an image file"));
        };
        let (bytes, _) = file.read_image(format, None)?;
        Ok((format.mime(), bytes))
    }

    pub fn validate_target(&self, target: &str) -> Result<(), Failure> {
        let (root, path) = location(target)?;
        self.directory(root)?.file_meta(root, path).map(|_| ())
    }

    pub fn validate_location(target: &str) -> Result<(), Failure> {
        location(target).map(|_| ())
    }

    pub fn list(&self, query: ListQuery) -> Result<FilePage, Failure> {
        let limit = query.limit.unwrap_or(MAX_PAGE);
        if !(1..=MAX_PAGE).contains(&limit) {
            return Err(Failure::new(400, "limit must be between 1 and 64"));
        }
        let cursor = query
            .after
            .as_deref()
            .map(location)
            .transpose()
            .map_err(|_| Failure::new(400, "invalid file cursor"))?;
        if let (Some(filter), Some((after_root, _))) = (query.root, cursor)
            && filter != after_root
        {
            return Err(Failure::new(400, "invalid file cursor"));
        }
        let mut walk = Walk {
            cursor,
            limit: limit + 1,
            rows: BTreeMap::new(),
        };
        for root in [Root::Reports, Root::Tmp] {
            if query.root.is_some_and(|filter| filter != root)
                || cursor.is_some_and(|(after_root, _)| root < after_root)
                || walk.rows.len() == walk.limit
            {
                continue;
            }
            if let Ok(dir) = self.directory(root) {
                walk.search(&dir, &dir.file, root, "");
            }
        }
        let more = walk.rows.len() > limit;
        let files: Vec<_> = walk.rows.into_values().take(limit).collect();
        let next_cursor = more.then(|| {
            let last = &files[limit - 1];
            format!("{}/{}", last.root.name(), last.path)
        });
        Ok(FilePage { files, next_cursor })
    }
}

struct Walk<'a> {
    cursor: Option<(Root, &'a str)>,
    limit: usize,
    rows: BTreeMap<(Root, Vec<String>), FileMeta>,
}

impl Walk<'_> {
    fn search(&mut self, base: &Directory, dir: &File, root: Root, prefix: &str) {
        let Ok(entries) = fs::read_dir(descriptor(dir)) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str().filter(|name| component_allowed(name)) else {
                continue;
            };
            let path = if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix}/{name}")
            };
            if !relative_allowed(&path) {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                if let Ok(child) = base.entry(&path, libc::O_RDONLY | libc::O_DIRECTORY) {
                    self.search(base, &child, root, &path);
                }
            } else if kind.is_file() {
                let key = (root, path.split('/').map(str::to_owned).collect::<Vec<_>>());
                if self.cursor.is_some_and(|(r, p)| {
                    !root
                        .cmp(&r)
                        .then_with(|| path.split('/').cmp(p.split('/')))
                        .is_gt()
                }) || (self.rows.len() == self.limit
                    && key >= *self.rows.last_key_value().unwrap().0)
                {
                    continue;
                }
                if let Ok(meta) = base.file_meta(root, &path) {
                    self.rows.insert(key, meta);
                    if self.rows.len() > self.limit {
                        self.rows.pop_last();
                    }
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use rand::Rng;
    use std::os::unix::fs::{DirBuilderExt, symlink};

    pub(crate) struct Tree(pub PathBuf);

    impl Tree {
        pub(crate) fn new() -> Self {
            let root = std::env::temp_dir()
                .join(format!("crew-files-{:016x}", rand::rng().random::<u64>()));
            fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
            Self(root)
        }

        pub(crate) fn files(&self) -> Files {
            let reports = self.0.join("reports");
            let tmp = self.0.join("tmp");
            for dir in [&reports, &tmp] {
                fs::create_dir_all(dir).unwrap();
            }
            Files { reports, tmp }
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn refused(files: &Files, path: &str, status: u16) {
        match files.read(Root::Reports, path) {
            Ok(_) => panic!("unexpected file acceptance for {path}"),
            Err(error) => assert_eq!(error.status, status, "{path}"),
        }
        assert!(files.validate_target(&format!("reports/{path}")).is_err());
    }

    #[test]
    fn only_bounded_regular_text_under_the_configured_roots_is_readable() {
        let tree = Tree::new();
        let files = tree.files();
        fs::write(tree.0.join("outside.md"), b"generated outside").unwrap();
        fs::write(files.reports.join("visible.md"), "Some text\r\n次").unwrap();
        symlink("../outside.md", files.reports.join("escape.md")).unwrap();
        symlink("visible.md", files.reports.join("alias.md")).unwrap();
        symlink("..", files.reports.join("escape-dir")).unwrap();
        fs::hard_link(
            tree.0.join("outside.md"),
            files.reports.join("hard-link.md"),
        )
        .unwrap();
        let fifo = CString::new(files.reports.join("pipe.log").as_os_str().as_bytes()).unwrap();
        // SAFETY: fifo holds a NUL-terminated path in this disposable fixture.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        fs::create_dir(files.reports.join("dir.log")).unwrap();
        for dir in ["browser", "Secret-Archive", ".git"] {
            fs::create_dir(files.reports.join(dir)).unwrap();
            fs::write(files.reports.join(dir).join("visible.md"), b"generated").unwrap();
        }
        for filename in [
            ".env",
            ".notes.md",
            "myToken.json",
            "passwd.txt",
            "credential-cache.md",
            "secret.md",
            "apiKey.log",
            "sample.pem",
            "notes.svg",
        ] {
            fs::write(files.reports.join(filename), b"generated").unwrap();
            refused(&files, filename, 404);
        }
        for path in [
            "../outside.md",
            "/outside.md",
            "./visible.md",
            "escape.md",
            "alias.md",
            "escape-dir/outside.md",
            "hard-link.md",
            "pipe.log",
            "dir.log",
            "browser/visible.md",
            "Browser/visible.md",
            "Secret-Archive/visible.md",
            ".git/visible.md",
            "a//visible.md",
            "browser\\visible.md",
            "line\nbreak.md",
        ] {
            refused(&files, path, 404);
        }
        fs::write(files.reports.join("binary.txt"), [0xff, 0xfe]).unwrap();
        fs::write(files.reports.join("nul.txt"), [0, b'a']).unwrap();
        refused(&files, "binary.txt", 415);
        refused(&files, "nul.txt", 415);
        fs::write(
            files.reports.join("max.txt"),
            vec![b'\\'; MAX_TEXT as usize],
        )
        .unwrap();
        fs::write(
            files.reports.join("too-big.txt"),
            vec![b'a'; MAX_TEXT as usize + 1],
        )
        .unwrap();
        refused(&files, "too-big.txt", 413);
        let max = files.read(Root::Reports, "max.txt").unwrap();
        assert_eq!(max.text.len(), MAX_TEXT as usize);
        assert!(serde_json::to_vec(&max).unwrap().len() <= 1_049_728);

        let page = files
            .list(ListQuery {
                root: Some(Root::Reports),
                after: None,
                limit: None,
            })
            .unwrap();
        let names: Vec<_> = page.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(names, ["max.txt", "visible.md"]);
        assert_eq!(
            files.read(Root::Reports, "visible.md").unwrap().text,
            "Some text\r\n次"
        );
    }

    #[test]
    fn image_targets_match_their_signatures_and_use_a_separate_read_path() {
        let tree = Tree::new();
        let files = tree.files();
        for (path, data, mime) in [
            ("chart.PNG", &b"\x89PNG\r\n\x1a\n"[..], "image/png"),
            ("photo.jpg", &b"\xff\xd8\xff\xe0"[..], "image/jpeg"),
            ("photo.jpeg", &b"\xff\xd8\xff\xe1"[..], "image/jpeg"),
            ("sample.webp", &b"RIFF\0\0\0\0WEBP"[..], "image/webp"),
            ("old.gif", &b"GIF87a"[..], "image/gif"),
            ("new.gif", &b"GIF89a"[..], "image/gif"),
        ] {
            fs::write(files.tmp.join(path), data).unwrap();
            let target = format!("tmp/{path}");
            Files::validate_location(&target).unwrap();
            files.validate_target(&target).unwrap();
            assert_eq!(
                files.read_image(Root::Tmp, path).unwrap(),
                (mime, data.to_vec())
            );
            let failure = files.read(Root::Tmp, path).err().unwrap();
            assert_eq!(
                (failure.status, failure.message.as_str()),
                (415, "Not a text file")
            );
        }
        for (path, data) in [
            ("html.png", &b"<!doctype html>"[..]),
            ("wave.webp", &b"RIFF\0\0\0\0WAVE"[..]),
            ("renamed.gif", &b"\x89PNG\r\n\x1a\n"[..]),
            ("short.jpg", &b"\xff\xd8"[..]),
        ] {
            fs::write(files.tmp.join(path), data).unwrap();
            assert_eq!(files.read_image(Root::Tmp, path).unwrap_err().status, 415);
            assert_eq!(
                files
                    .validate_target(&format!("tmp/{path}"))
                    .unwrap_err()
                    .status,
                415
            );
        }
        for path in [
            "chart.svg",
            "chart.html",
            "Secret/chart.png",
            "../chart.png",
        ] {
            assert_eq!(
                Files::validate_location(&format!("tmp/{path}"))
                    .unwrap_err()
                    .status,
                404
            );
        }
    }

    #[test]
    fn image_reads_enforce_size_and_keep_the_opened_files_stamp() {
        let tree = Tree::new();
        let files = tree.files();
        let path = "chart.png";
        let full_path = files.reports.join(path);
        let mut writer = File::create(&full_path).unwrap();
        use std::io::Write;
        writer.write_all(b"\x89PNG\r\n\x1a\n").unwrap();
        writer.set_len(MAX_IMAGE).unwrap();
        let (_, bytes) = files.read_image(Root::Reports, path).unwrap();
        assert_eq!(bytes.len() as u64, MAX_IMAGE);

        let dir = files.directory(Root::Reports).unwrap();
        let opened = dir.open_file(path).unwrap();
        writer.set_len(MAX_IMAGE - 1).unwrap();
        assert_eq!(opened.read_bytes(None).unwrap_err().status, 409);

        writer.set_len(MAX_IMAGE + 1).unwrap();
        assert_eq!(
            files.read_image(Root::Reports, path).unwrap_err().status,
            413
        );
        assert_eq!(
            files
                .validate_target("reports/chart.png")
                .unwrap_err()
                .status,
            413
        );

        fs::hard_link(full_path, files.reports.join("alias.png")).unwrap();
        assert_eq!(
            files.read_image(Root::Reports, path).unwrap_err().status,
            404
        );
    }

    #[test]
    fn page_walk_reaches_both_roots_with_component_order() {
        let tree = Tree::new();
        let files = tree.files();
        fs::create_dir(files.reports.join("a")).unwrap();
        for path in ["a/a.md", "a!.json", "z.log"] {
            fs::write(files.reports.join(path), b"generated").unwrap();
        }
        fs::write(files.tmp.join("a.md"), b"generated tmp").unwrap();
        let mut after = None;
        for (i, expected) in [
            "reports/a/a.md",
            "reports/a!.json",
            "reports/z.log",
            "tmp/a.md",
        ]
        .into_iter()
        .enumerate()
        {
            let page = files
                .list(ListQuery {
                    root: None,
                    after,
                    limit: Some(1),
                })
                .unwrap();
            assert_eq!(page.files.len(), 1);
            let file = &page.files[0];
            assert_eq!(format!("{}/{}", file.root.name(), file.path), expected);
            if i < 3 {
                assert_eq!(page.next_cursor.as_deref(), Some(expected));
            } else {
                assert!(page.next_cursor.is_none());
            }
            after = page.next_cursor;
        }
        assert!(
            files
                .list(ListQuery {
                    root: Some(Root::Tmp),
                    after: Some("reports/a/a.md".into()),
                    limit: None
                })
                .is_err()
        );
    }
}
