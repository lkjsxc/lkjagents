use crate::checkpoints::Checkpoints;
use crew_records::{ParseCursor, Parser, RecordLine, RecordState, Vendor};
use crew_web::dto::{Failure, SourceState};
use serde_json::Value;
use std::{
    collections::VecDeque,
    fs::{self, File, Metadata, OpenOptions},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom},
    mem::size_of,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
pub const ITEM_LIMIT: usize = 8 * 1024 * 1024;
const LIVE_PREVIEW: usize = 512 * 1024;
const APPEND_BYTES: usize = 1024 * 1024;
const APPEND_ROWS: usize = 256;
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub size: u64,
    pub mtime: i64,
    pub nanos: i64,
    pub inode: u64,
    pub device: u64,
}
impl From<Metadata> for Stamp {
    fn from(m: Metadata) -> Self {
        Self {
            size: m.len(),
            mtime: m.mtime(),
            nanos: m.mtime_nsec(),
            inode: m.ino(),
            device: m.dev(),
        }
    }
}
pub fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
pub fn open(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}
pub fn read_bounded(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    open(path)?
        .take((limit + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "source exceeds read limit",
        ));
    }
    Ok(bytes)
}
pub fn bounded_line(
    reader: &mut impl BufRead,
    bytes: &mut Vec<u8>,
    limit: usize,
) -> io::Result<(usize, bool)> {
    bytes.clear();
    let mut length = 0;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok((length, false));
        }
        let end = available.iter().position(|b| *b == b'\n').map(|n| n + 1);
        let count = end.unwrap_or(available.len());
        extend_bounded(bytes, &available[..count], limit);
        length += count;
        reader.consume(count);
        if end.is_some() {
            return Ok((length, true));
        }
    }
}
fn extend_bounded(bytes: &mut Vec<u8>, incoming: &[u8], limit: usize) {
    let count = incoming.len().min(limit.saturating_sub(bytes.len()));
    let required = bytes.len() + count;
    if required > bytes.capacity() {
        let capacity = required.max(bytes.capacity().saturating_mul(2)).min(limit);
        bytes.reserve_exact(capacity - bytes.len());
    }
    bytes.extend_from_slice(&incoming[..count]);
}

#[derive(Clone, Copy)]
pub enum DocumentKind {
    Json,
    Rows { tail: usize },
    Exists,
}
pub struct Document {
    pub path: PathBuf,
    pub label: String,
    pub kind: DocumentKind,
    pub value: Value,
    pub state: SourceState,
    stamp: Option<Stamp>,
    pending: Option<(Stamp, u8)>,
    next: Instant,
    pub total: u64,
    pub unread: u64,
}
pub struct Change {
    pub data: bool,
    pub status: bool,
    pub replaced: bool,
}
impl Document {
    pub fn new(path: PathBuf, label: String, kind: DocumentKind) -> Self {
        Self {
            path,
            label: label.clone(),
            kind,
            value: Value::Null,
            state: SourceState::missing(label),
            stamp: None,
            pending: None,
            next: Instant::now(),
            total: 0,
            unread: 0,
        }
    }
    pub fn poll(&mut self, cadence: Duration) -> Change {
        if Instant::now() < self.next {
            return Change {
                data: false,
                status: false,
                replaced: false,
            };
        }
        self.next = Instant::now() + cadence;
        let previous = self.state.clone();
        let exists = matches!(self.kind, DocumentKind::Exists);
        let meta = fs::symlink_metadata(&self.path);
        if exists {
            let value = Value::Bool(meta.is_ok());
            let changed = value != self.value;
            self.value = value;
            self.state.state = "ok".into();
            self.state.error = None;
            self.state.read_at = Some(now());
            if changed {
                self.state.changed_at = Some(now());
            }
            return Change {
                data: changed,
                status: previous.state != self.state.state || previous.error != self.state.error,
                replaced: false,
            };
        }
        let stamp = match meta {
            Ok(m) if m.file_type().is_file() => Stamp::from(m),
            Ok(_) => {
                self.failure("unavailable", "source is not a regular file");
                return Change {
                    data: false,
                    status: true,
                    replaced: false,
                };
            }
            Err(e) => {
                self.failure(
                    if e.kind() == io::ErrorKind::NotFound {
                        "missing"
                    } else {
                        "unavailable"
                    },
                    &e.to_string(),
                );
                return Change {
                    data: false,
                    status: previous.state != self.state.state
                        || previous.error != self.state.error,
                    replaced: false,
                };
            }
        };
        if self.pending.is_none() && self.stamp.as_ref() == Some(&stamp) {
            if self.state.state == "ok" {
                self.state.read_at = Some(now());
            }
            return Change {
                data: false,
                status: false,
                replaced: false,
            };
        }
        let replaced = self
            .stamp
            .as_ref()
            .is_some_and(|s| s.inode != stamp.inode || stamp.size < s.size);
        let parsed = self.read();
        match parsed {
            Ok((value, total, unread)) => {
                let changed = if self.label == "migration/task-ledger.json" {
                    // Full Ledger items expose object field order; Value equality ignores it.
                    let next_json = value.to_string();
                    let current_json = self.value.to_string();
                    next_json != current_json
                } else {
                    value != self.value
                };
                self.value = value;
                self.total = total;
                self.unread = unread;
                self.stamp = Some(stamp);
                self.pending = None;
                self.state.state = "ok".into();
                self.state.error = None;
                self.state.read_at = Some(now());
                if changed {
                    self.state.changed_at = Some(now());
                }
                Change {
                    data: changed,
                    status: previous.state != self.state.state
                        || previous.error != self.state.error,
                    replaced,
                }
            }
            Err(error) => {
                let retries = self
                    .pending
                    .as_ref()
                    .filter(|(s, _)| s == &stamp)
                    .map_or(0, |(_, n)| *n);
                if retries < 3 {
                    self.pending = Some((stamp, retries + 1));
                    self.next = Instant::now() + Duration::from_millis(200);
                } else {
                    self.stamp = Some(stamp);
                    self.pending = None;
                    self.failure("malformed", &error);
                }
                Change {
                    data: false,
                    status: previous.state != self.state.state
                        || previous.error != self.state.error,
                    replaced: false,
                }
            }
        }
    }
    fn failure(&mut self, state: &str, error: &str) {
        self.state.state = state.into();
        self.state.error = Some(error.into());
    }
    fn read(&self) -> Result<(Value, u64, u64), String> {
        match self.kind {
            DocumentKind::Json => {
                let bytes =
                    read_bounded(&self.path, 16 * 1024 * 1024).map_err(|e| e.to_string())?;
                let value: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
                if (self.label == "timers.json" && !value.is_array())
                    || (self.label != "timers.json" && !value.is_object())
                {
                    return Err("unexpected document root".into());
                }
                if self.label == "migration/task-ledger.json" && !value["tasks"].is_array() {
                    return Err("ledger tasks is not an array".into());
                }
                let count = value
                    .as_array()
                    .map(|v| v.len())
                    .or_else(|| value.as_object().map(|v| v.len()))
                    .unwrap_or(1);
                Ok((value, count as u64, 0))
            }
            DocumentKind::Rows { tail } => {
                let mut reader = BufReader::new(open(&self.path).map_err(|e| e.to_string())?);
                let mut kept = VecDeque::new();
                let mut number = 0;
                let mut unread = 0;
                let mut line = Vec::new();
                loop {
                    line.clear();
                    let (size, complete) = bounded_line(&mut reader, &mut line, ITEM_LIMIT + 1)
                        .map_err(|e| e.to_string())?;
                    if size == 0 || !complete {
                        break;
                    }
                    number += 1;
                    if size > ITEM_LIMIT {
                        return Err(format!("line {number} exceeds 8 MB"));
                    }
                    let mut row: Value =
                        serde_json::from_slice(&line).map_err(|e| format!("line {number}: {e}"))?;
                    if !row.is_object() {
                        return Err(format!("line {number}: row is not an object"));
                    }
                    if row["read"] != true {
                        unread += 1;
                    }
                    row["line"] = Value::from(number);
                    kept.push_back(row);
                    if tail > 0 && kept.len() > tail {
                        kept.pop_front();
                    }
                }
                Ok((Value::Array(kept.into()), number, unread))
            }
            DocumentKind::Exists => unreachable!(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct RecordHead {
    pub vendor: Vendor,
    pub model: Option<String>,
    pub state: RecordState,
}

pub struct Tail {
    pub path: PathBuf,
    pub source: SourceState,
    pub parser: Option<Parser>,
    pub total: u64,
    pub rows: VecDeque<Value>,
    pub stamp: Option<Stamp>,
    pub last_complete_at: Option<String>,
    pub offset: u64,
    vendor: Option<Vendor>,
    pending: Vec<u8>,
    pending_len: u64,
    pending_start: u64,
    checkpoints: Checkpoints,
    last_cursor: Option<ParseCursor>,
    working_stamp: Option<Stamp>,
    pending_gap: bool,
    preview_limit: usize,
    row_bytes: usize,
    pub initialized: bool,
}
impl Tail {
    pub fn new(path: PathBuf, label: String, vendor: Option<Vendor>) -> Self {
        Self::with_index(path, label, vendor, Checkpoints::memory(), 2 * 1024 * 1024)
    }

    pub fn journal(path: PathBuf, label: String, vendor: Vendor) -> io::Result<Self> {
        Ok(Self::with_index(
            path,
            label,
            Some(vendor),
            Checkpoints::disk()?,
            LIVE_PREVIEW,
        ))
    }

    fn with_index(
        path: PathBuf,
        label: String,
        vendor: Option<Vendor>,
        checkpoints: Checkpoints,
        preview_limit: usize,
    ) -> Self {
        Self {
            parser: vendor.map(|v| Parser::new(v, None)),
            path,
            source: SourceState::missing(label),
            total: 0,
            rows: VecDeque::new(),
            stamp: None,
            last_complete_at: None,
            offset: 0,
            vendor,
            pending: Vec::new(),
            pending_len: 0,
            pending_start: 0,
            checkpoints,
            last_cursor: None,
            working_stamp: None,
            pending_gap: false,
            preview_limit,
            row_bytes: 0,
            initialized: false,
        }
    }
    pub fn head(&self) -> Option<RecordHead> {
        let parser = self.parser.as_ref()?;
        let mut state = parser.state.clone();
        state.last_line_at = state.last_line_at.or_else(|| self.last_complete_at.clone());
        state.file = if state.file.is_empty() || parser.vendor.is_external() {
            self.source.label.clone()
        } else {
            state.file
        };
        Some(RecordHead {
            vendor: parser.vendor,
            model: parser.model.clone(),
            state,
        })
    }

    pub fn changed(&mut self) -> bool {
        let current = fs::symlink_metadata(&self.path)
            .ok()
            .filter(Metadata::is_file)
            .map(Stamp::from);
        if current.as_ref() != self.stamp.as_ref() || current.is_none() {
            return true;
        }
        self.source.read_at = Some(now());
        false
    }

    pub fn latest(&self) -> Result<Vec<Value>, Failure> {
        if self.rows.len() as u64 >= self.total.min(200) {
            let start = self.rows.len().saturating_sub(200);
            return Ok(self.rows.iter().skip(start).cloned().collect());
        }
        self.page(self.total + 1, 200)
    }

    pub fn screen(&self) -> Result<String, Failure> {
        let mut output = String::new();
        // The screen is built from bounded live-output previews and has its
        // own cap independent of the number of retained journal rows.
        for row in self.latest()? {
            if row["subtype"] != "live_output" {
                continue;
            }
            for block in row["blocks"].as_array().into_iter().flatten() {
                if let Some(text) = block["text"].as_str() {
                    output.push_str(text);
                }
            }
            if output.len() > 32768 {
                let mut start = output.len() - 32768;
                while !output.is_char_boundary(start) {
                    start += 1;
                }
                output.drain(..start);
            }
        }
        Ok(output)
    }

    pub fn retained_bytes(&self) -> usize {
        size_of::<Self>() + self.path.capacity() + self.pending.capacity()
            + self.source.label.capacity() + self.source.error.as_ref().map_or(0, String::capacity)
            + self.rows.capacity() * size_of::<Value>() + self.row_bytes
            + self.parser.as_ref().map_or(0, Parser::retained_bytes)
            // Read, change and last-line timestamps each come from the host clock.
            + 3 * 32
    }

    pub fn park(&mut self) -> io::Result<()> {
        self.rows = VecDeque::new();
        self.row_bytes = 0;
        self.checkpoints.save(&self.parser, &self.pending)?;
        self.parser = None;
        self.pending = Vec::new();
        Ok(())
    }

    pub fn unpark(&mut self) -> io::Result<()> {
        (self.parser, self.pending) = self.checkpoints.load()?;
        Ok(())
    }

    pub fn poll(&mut self) -> Result<(bool, Vec<Value>), String> {
        self.poll_slice(u64::MAX, true)
    }

    pub fn poll_slice(&mut self, bytes: u64, publish: bool) -> Result<(bool, Vec<Value>), String> {
        let offset = self.offset;
        match self.read_slice(bytes, publish) {
            Ok((reset, rows)) => Ok((reset || std::mem::take(&mut self.pending_gap), rows)),
            Err(error) => {
                self.pending_gap |= self.offset != offset;
                if self.source.error.as_ref() != Some(&error) {
                    self.source.state = "unavailable".into();
                    self.source.error = Some(error.clone());
                }
                Err(error)
            }
        }
    }

    fn read_slice(&mut self, bytes: u64, publish: bool) -> Result<(bool, Vec<Value>), String> {
        let stamp = match fs::symlink_metadata(&self.path) {
            Ok(m) if m.is_file() => Stamp::from(m),
            Ok(_) => return self.err("unavailable", "source is not a regular file".into()),
            Err(e) => {
                return self.err(
                    if e.kind() == io::ErrorKind::NotFound {
                        "missing"
                    } else {
                        "unavailable"
                    },
                    e.to_string(),
                );
            }
        };
        if self.stamp.as_ref() == Some(&stamp) {
            self.source.read_at = Some(now());
            self.source.state = "ok".into();
            self.source.error = None;
            return Ok((false, Vec::new()));
        }
        let replaced = self.working_stamp.as_ref().is_some_and(|s| {
            (s.device, s.inode) != (stamp.device, stamp.inode)
                || stamp.size < self.offset
                || (s.size == stamp.size && s != &stamp)
        });
        if replaced {
            self.offset = 0;
            self.total = 0;
            self.pending = Vec::new();
            self.pending_len = 0;
            self.pending_start = 0;
            self.rows.clear();
            self.row_bytes = 0;
            self.last_complete_at = None;
            self.checkpoints.truncate().map_err(|e| e.to_string())?;
            self.last_cursor = None;
            self.stamp = None;
            self.initialized = false;
        }
        if self.working_stamp.is_none() || replaced {
            self.parser = self.vendor.map(|v| new_parser(&self.path, v));
        }
        self.working_stamp = Some(stamp.clone());
        let previous_total = self.total;
        let emit = publish && self.initialized;
        let mut file = open(&self.path).map_err(|e| e.to_string())?;
        let opened = Stamp::from(file.metadata().map_err(|e| e.to_string())?);
        if (opened.device, opened.inode) != (stamp.device, stamp.inode) || opened.size < stamp.size
        {
            return Err("journal changed during open".into());
        }
        file.seek(SeekFrom::Start(self.offset))
            .map_err(|e| e.to_string())?;
        let mut file = file.take(stamp.size.saturating_sub(self.offset).min(bytes));
        let mut buffer = [0u8; 64 * 1024];
        let mut appended = Vec::new();
        let mut append_bytes = 0;
        let mut append_gap = false;
        loop {
            let n = file.read(&mut buffer).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            for segment in buffer[..n].split_inclusive(|b| *b == b'\n') {
                let complete = segment.last() == Some(&b'\n');
                let content = if complete {
                    &segment[..segment.len() - 1]
                } else {
                    segment
                };
                self.pending_len += content.len() as u64;
                extend_bounded(&mut self.pending, content, ITEM_LIMIT);
                self.offset += segment.len() as u64;
                if complete {
                    self.total += 1;
                    let cursor = self.parser.as_ref().map(Parser::cursor);
                    // Keep the historical version gate across format changes
                    // without parsing skipped rows on each page or item read.
                    if (self.total - 1).is_multiple_of(128) || self.last_cursor != cursor {
                        self.checkpoints
                            .push((self.total, self.pending_start, cursor))
                            .map_err(|e| e.to_string())?;
                        self.last_cursor = cursor;
                    }
                    let mut pending = std::mem::take(&mut self.pending);
                    let full =
                        self.make_row(&pending, self.total, self.pending_start, self.pending_len);
                    let row = bounded(&full);
                    let row_bytes = json_heap_bytes(&row);
                    if emit && !append_gap {
                        append_bytes += row_bytes + size_of::<Value>();
                        if self.preview_limit == LIVE_PREVIEW
                            && (append_bytes > APPEND_BYTES || appended.len() == APPEND_ROWS)
                        {
                            append_gap = true;
                            appended.clear();
                        } else {
                            appended.push(row.clone());
                        }
                    }
                    self.row_bytes += row_bytes;
                    self.rows.push_back(row);
                    while self.rows.len() > 2000 || self.row_bytes > self.preview_limit {
                        if let Some(old) = self.rows.pop_front() {
                            self.row_bytes -= json_heap_bytes(&old);
                        }
                    }
                    if pending.capacity() <= 64 * 1024 {
                        pending.clear();
                        self.pending = pending;
                    }
                    self.pending_len = 0;
                    self.pending_start = self.offset;
                }
            }
        }
        if self.total > previous_total && self.vendor.is_some_and(Vendor::is_external) {
            // A timestamp-less journal supplies a file-level activity estimate.
            self.last_complete_at =
                chrono::DateTime::from_timestamp(stamp.mtime, stamp.nanos as u32)
                    .map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
        }
        let at = now();
        if self.offset == stamp.size {
            self.stamp = Some(stamp);
            self.source.state = "ok".into();
            self.initialized = true;
        } else if !self.initialized {
            self.source.state = "hydrating".into();
        }
        self.source.error = None;
        self.source.read_at = Some(at.clone());
        self.source.changed_at = Some(at);
        if let Some(parser) = &mut self.parser {
            parser.state.lines = self.total;
        }
        Ok((replaced || append_gap, appended))
    }
    fn err<T>(&mut self, state: &str, error: String) -> Result<T, String> {
        self.source.state = state.into();
        self.source.error = Some(error.clone());
        Err(error)
    }
    fn make_row(&mut self, bytes: &[u8], line: u64, offset: u64, full_len: u64) -> Value {
        if let Some(p) = &mut self.parser {
            let mut row = p.parse(bytes, line, offset);
            if self.preview_limit == LIVE_PREVIEW {
                p.limit_retained_state();
            }
            row.bytes = full_len;
            if full_len > ITEM_LIMIT as u64 {
                row.kind = "unparsed".into();
                row.truncated = true;
            }
            serde_json::to_value(row).unwrap()
        } else {
            serde_json::json!({"line":line,"offset":offset,"text":String::from_utf8_lossy(bytes),"bytes":full_len,"truncated":full_len>ITEM_LIMIT as u64})
        }
    }
    pub fn page(&self, before: u64, limit: usize) -> Result<Vec<Value>, Failure> {
        let end = before.min(self.total + 1);
        let start = end.saturating_sub(limit as u64).max(1);
        if end <= start {
            return Ok(Vec::new());
        }
        self.range(start, end, false)
    }
    pub fn item(&self, line: u64) -> Result<Value, Failure> {
        if line == 0 || line > self.total {
            return Err(Failure::new(404, "not found"));
        }
        self.range(line, line + 1, true)?
            .into_iter()
            .next()
            .ok_or_else(|| Failure::new(404, "not found"))
    }
    fn range(&self, start: u64, end: u64, full: bool) -> Result<Vec<Value>, Failure> {
        let (mut number, offset, cursor) = self
            .checkpoints
            .before(start)
            .map_err(|e| Failure::new(503, e.to_string()))?;
        let file = open(&self.path).map_err(|e| Failure::new(503, e.to_string()))?;
        let opened = Stamp::from(
            file.metadata()
                .map_err(|e| Failure::new(503, e.to_string()))?,
        );
        if self.working_stamp.as_ref().is_some_and(|expected| {
            (expected.device, expected.inode) != (opened.device, opened.inode)
                || opened.size < self.offset
                || (expected.size == opened.size && expected != &opened)
        }) {
            return Err(Failure::new(503, "journal changed"));
        }
        let mut reader = BufReader::new(file);
        reader
            .seek(SeekFrom::Start(offset))
            .map_err(|e| Failure::new(503, e.to_string()))?;
        let mut position = offset;
        let mut rows = VecDeque::new();
        let mut row_bytes = 0;
        let mut parser = cursor.map(ParseCursor::parser);
        let mut bytes = Vec::new();
        while number < end {
            bytes.clear();
            let (n, complete) = bounded_line(&mut reader, &mut bytes, ITEM_LIMIT + 1)
                .map_err(|e| Failure::new(503, e.to_string()))?;
            if n == 0 || !complete {
                break;
            }
            if number >= start {
                if full && n.saturating_sub(1) > ITEM_LIMIT {
                    return Err(Failure::new(
                        413,
                        format!("item is {} MB", n.div_ceil(1024 * 1024)),
                    ));
                }
                let content = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
                let content = &content[..content.len().min(ITEM_LIMIT)];
                let mut row = if let Some(p) = &mut parser {
                    serde_json::to_value(p.parse(content, number, position)).unwrap()
                } else {
                    serde_json::json!({"line":number,"offset":position,"text":String::from_utf8_lossy(content),"bytes":content.len(),"truncated":false})
                };
                row["bytes"] = n.saturating_sub(1).into();
                if n.saturating_sub(1) > ITEM_LIMIT {
                    if parser.is_some() {
                        row["kind"] = "unparsed".into();
                    }
                    row["truncated"] = true.into();
                }
                if full {
                    row["truncated"] = Value::Bool(false);
                } else {
                    row = bounded(&row);
                    row_bytes += row.to_string().len() + 1;
                }
                rows.push_back(row);
                while row_bytes > 256 * 1024 && rows.len() > 1 {
                    row_bytes -= rows.pop_front().unwrap().to_string().len() + 1;
                }
            }
            position += n as u64;
            number += 1;
        }
        Ok(rows.into())
    }
}

/// Heap held by JSON values. Include map value slots, key strings and hash
/// buckets as well as descendants. Array slots are charged by capacity.
pub(crate) fn json_heap_bytes(value: &Value) -> usize {
    match value {
        Value::String(value) => value.capacity(),
        Value::Number(value) => value.as_str().len(),
        Value::Array(values) => {
            values.capacity() * size_of::<Value>()
                + values.iter().map(json_heap_bytes).sum::<usize>()
        }
        Value::Object(values) => values
            .iter()
            .map(|(key, value)| {
                2 * size_of::<(String, Value)>() + key.capacity() + json_heap_bytes(value)
            })
            .sum(),
        _ => 0,
    }
}
/// A verbatim UTF-8 prefix with a cap on its complete encoded Text value.
pub fn bounded_text(text: &str, limit: usize) -> Value {
    let mut value = serde_json::json!({"text":text,"bytes":text.len(),"truncated":false});
    if value.to_string().len() <= limit {
        return value;
    }
    value["truncated"] = true.into();
    fit_text(&mut value, text, limit);
    value
}
fn fit_text(value: &mut Value, text: &str, limit: usize) {
    let mut low = 0;
    let mut high = text.len().min(limit);
    while low < high {
        let mid = (low + high).div_ceil(2);
        value["text"] = crew_records::clipped(text, mid).into();
        if value.to_string().len() <= limit {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    value["text"] = crew_records::clipped(text, low).into();
}
pub fn bounded(value: &Value) -> Value {
    let encoded = value.to_string();
    if encoded.len() <= 64 * 1024 {
        return value.clone();
    }
    let mut value = value.clone();
    value["truncated"] = Value::Bool(true);
    if value.get("bytes").is_none() {
        value["bytes"] = encoded.len().into();
    }
    if let Ok(line) = serde_json::from_value::<RecordLine>(value.clone()) {
        return serde_json::to_value(crew_records::truncate(&line, 64 * 1024)).unwrap();
    }
    // Store feed metadata duplicates the event already present in text. Keep it
    // on full items, but do not let it bypass the bounded display preview.
    value.as_object_mut().unwrap().remove("metadata");
    if let Some(text) = value.get("text").and_then(Value::as_str).map(str::to_owned) {
        fit_text(&mut value, &text, 64 * 1024);
    }
    value
}
fn new_parser(path: &Path, vendor: Vendor) -> Parser {
    // The seat journal establishes each provider's version in stream order.
    let version = (!vendor.is_external())
        .then(|| detect_version(path, vendor))
        .flatten();
    Parser::new(vendor, version)
}

fn detect_version(path: &Path, vendor: Vendor) -> Option<String> {
    let bytes = read_bounded(path, 64 * 1024)
        .or_else(|_| {
            let mut b = Vec::new();
            open(path)?.take(64 * 1024).read_to_end(&mut b)?;
            Ok::<_, io::Error>(b)
        })
        .ok()?;
    bytes
        .split(|b| *b == b'\n')
        .filter_map(|b| serde_json::from_slice::<Value>(b).ok())
        .find_map(|v| Parser::detect(vendor, &v))
}

#[cfg(test)]
mod tests {
    #[test]
    fn text_is_longest_utf8_prefix_with_complete_wire_budget() {
        for text in ["q".repeat(41 * 1024), "日本語\u{0}\n\"".repeat(10_000)] {
            let value = super::bounded_text(&text, 16 * 1024);
            assert_eq!(value["bytes"], text.len());
            assert_eq!(value["truncated"], true);
            assert!(value.to_string().len() <= 16 * 1024);
            let prefix = value["text"].as_str().unwrap();
            assert!(text.starts_with(prefix));
            let next = text[prefix.len()..].chars().next().unwrap();
            let mut larger = value.clone();
            larger["text"] = format!("{prefix}{next}").into();
            assert!(larger.to_string().len() > 16 * 1024);
        }
    }
    #[test]
    fn duplicated_feed_metadata_cannot_bypass_item_budget() {
        let text = "\u{0}".repeat(100_000);
        let value = serde_json::json!({"line":1,"text":text,"metadata":{"text":text}});
        let bounded = super::bounded(&value);
        assert!(bounded.to_string().len() <= 64 * 1024);
        assert_eq!(bounded["bytes"], value.to_string().len());
        assert_eq!(bounded["truncated"], true);
        assert_eq!(bounded["line"], 1);
    }
    #[test]
    fn escaped_text_stays_inside_wire_budget() {
        let value = serde_json::json!({"line":1,"offset":0,"text":"\u{0}".repeat(100_000)});
        let bounded = super::bounded(&value);
        assert!(bounded.to_string().len() <= 64 * 1024);
        assert_eq!(bounded["truncated"], true);
        assert_eq!(bounded["line"], 1);
    }
}
