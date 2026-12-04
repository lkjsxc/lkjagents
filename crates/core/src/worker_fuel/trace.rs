use super::{Fuel, timestamp};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Seek, SeekFrom},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

const MAX_RECORD: usize = 16 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Trace {
    cursor: Option<Cursor>,
    usage: Usage,
    valid: bool,
}

struct Cursor {
    path: PathBuf,
    dev: u64,
    ino: u64,
    offset: u64,
}

#[derive(Copy, Clone, Default)]
struct Tokens {
    cache_read: Option<u64>,
    input: Option<u64>,
    output: Option<u64>,
}

impl Tokens {
    fn claude(usage: &Value) -> Self {
        Self {
            cache_read: usage["cache_read_input_tokens"].as_u64(),
            input: usage["input_tokens"]
                .as_u64()
                .and_then(|n| n.checked_add(usage["cache_creation_input_tokens"].as_u64()?)),
            output: usage["output_tokens"].as_u64(),
        }
    }

    fn codex(usage: &Value) -> Self {
        let cache_read = usage["cached_input_tokens"].as_u64();
        Self {
            cache_read,
            input: usage["input_tokens"]
                .as_u64()
                .and_then(|n| n.checked_sub(cache_read?)),
            output: usage["output_tokens"].as_u64(),
        }
    }

    fn zip(self, other: Self, f: impl Fn(u64, u64) -> Option<u64>) -> Self {
        let combine = |a: Option<u64>, b: Option<u64>| f(a?, b?);
        Self {
            cache_read: combine(self.cache_read, other.cache_read),
            input: combine(self.input, other.input),
            output: combine(self.output, other.output),
        }
    }

    const ZERO: Self = Self {
        cache_read: Some(0),
        input: Some(0),
        output: Some(0),
    };
}

#[derive(Default)]
struct Usage {
    owned: bool,
    fresh: bool,
    context: Option<u64>,
    totals: Option<Tokens>,
    // Claude serializes the same generated message once per content block.
    claude_messages: BTreeSet<String>,
    claude_charges: Vec<(i64, Option<u64>)>,
    codex_previous: Option<Tokens>,
    turns: u64,
    turn: Option<(String, i64)>,
    active_ms: u64,
    times_known: bool,
}

impl Usage {
    fn add(&mut self, tokens: Tokens) {
        self.totals = Some(
            self.totals
                .unwrap_or(Tokens::ZERO)
                .zip(tokens, u64::checked_add),
        );
    }

    fn start(&mut self, id: &str, at: i64) {
        if self.turn.as_ref().is_some_and(|(old, _)| old == id) {
            return;
        }
        if self.turn.is_some() {
            self.times_known = false;
        }
        self.turn = Some((id.into(), at));
        self.turns += 1;
    }

    fn finish(&mut self, at: i64) {
        if let Some((_, start)) = self.turn.take() {
            if let Ok(elapsed) = u64::try_from(at - start) {
                self.active_ms += elapsed;
            } else {
                self.times_known = false;
            }
        }
    }

    fn claude(&mut self, row: &Value, native: &str, spawned: i64) {
        if row["sessionId"] != native || row["isSidechain"] != false {
            return;
        }
        if !self.owned {
            self.owned = true;
            self.times_known = true;
        }
        let message = &row["message"];
        let at = timestamp(&row["timestamp"]);
        match row["type"].as_str() {
            Some("user")
                if row["isMeta"] != true
                    && message["role"] == "user"
                    && row["toolUseResult"].is_null()
                    && (message["content"].is_string()
                        || message["content"].as_array().is_some_and(|blocks| {
                            !blocks.is_empty() && blocks.iter().all(|b| b["type"] != "tool_result")
                        })) =>
            {
                if let (Some(at), Some(id)) = (at, row["uuid"].as_str())
                    && at >= spawned
                {
                    self.start(id, at);
                }
            }
            Some("assistant") => {
                let usage = &message["usage"];
                let tokens = Tokens::claude(usage);
                // Synthetic/error assistant messages carry no provider usage.
                if row["requestId"].is_string()
                    && let Some(id) = message["id"].as_str()
                {
                    let context = tokens.input.and_then(|n| n.checked_add(tokens.cache_read?));
                    if let Some(at) = at {
                        if at >= spawned {
                            self.context = context;
                        }
                        if self.claude_messages.insert(id.into()) && at >= spawned {
                            self.claude_charges.push((at, tokens.cache_read));
                            self.add(tokens);
                        }
                    } else {
                        self.add(Tokens::default());
                    }
                }
                if matches!(
                    message["stop_reason"].as_str(),
                    Some("end_turn" | "stop_sequence" | "max_tokens")
                ) && let Some(at) = at
                {
                    self.finish(at);
                }
            }
            _ => {}
        }
    }

    fn codex(&mut self, row: &Value, native: &str, spawned: i64) {
        let p = &row["payload"];
        let at = timestamp(&row["timestamp"]);
        if row["type"] == "session_meta" {
            if !self.owned && p["id"] == native {
                self.owned = true;
                self.times_known = true;
                self.fresh = at.is_some_and(|at| at >= spawned) && p["forked_from_id"].is_null();
            }
            return;
        }
        if !self.owned || row["type"] != "event_msg" {
            return;
        }
        match p["type"].as_str() {
            Some("token_count") if p["info"].is_object() => {
                let total = Tokens::codex(&p["info"]["total_token_usage"]);
                if at.is_some_and(|at| at >= spawned) {
                    let last = &p["info"]["last_token_usage"];
                    self.context = last["total_tokens"].as_u64();
                    let previous = self.codex_previous.unwrap_or(if self.fresh {
                        Tokens::ZERO
                    } else {
                        Tokens::default()
                    });
                    // A reset without a witnessed baseline leaves that counter unknown.
                    self.add(total.zip(previous, u64::checked_sub));
                } else if at.is_none() {
                    self.add(Tokens::default());
                }
                self.codex_previous = Some(total);
            }
            Some("task_started") => {
                if let (Some(at), Some(id)) = (at, p["turn_id"].as_str())
                    && at >= spawned
                {
                    self.start(id, at);
                }
            }
            Some("task_complete" | "turn_aborted") => {
                if let (Some(at), Some((id, _))) = (at, &self.turn)
                    && p["turn_id"] == *id
                {
                    self.finish(at);
                }
            }
            _ => {}
        }
    }

    fn fuel(&self, now: i64) -> Fuel {
        let tokens = self.totals.unwrap_or_default();
        let active_ms = self
            .times_known
            .then_some(self.active_ms)
            .and_then(|prior| {
                let current = self.turn.as_ref().map_or(Some(0), |(_, start)| {
                    u64::try_from(now.checked_sub(*start)?).ok()
                })?;
                prior.checked_add(current)
            });
        Fuel {
            context: self.context,
            cache_read: tokens.cache_read,
            input: tokens.input,
            output: tokens.output,
            turns: self.owned.then_some(self.turns),
            active_ms,
            active_turn: self.turn.is_some(),
            ..Fuel::default()
        }
    }
}

fn locate(root: &Path, provider: &str, native: &str) -> Option<PathBuf> {
    if !root.is_absolute()
        || fs::canonicalize(root).ok()?.as_path() != root
        || !native
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return None;
    }
    let tail = format!("{native}.jsonl");
    let claude = provider == "claude";
    let mut candidate = None;
    let mut stack = vec![(root.to_owned(), 0)];
    while let Some((directory, depth)) = stack.pop() {
        for entry in fs::read_dir(directory).ok()? {
            let entry = entry.ok()?;
            let kind = entry.file_type().ok()?;
            if kind.is_dir() && depth < if claude { 1 } else { 3 } {
                stack.push((entry.path(), depth + 1));
            } else if kind.is_file() {
                let name = entry.file_name();
                let name = name.to_str()?;
                let matches = if claude {
                    name == tail
                } else {
                    name.starts_with("rollout-")
                        && name.strip_suffix(&tail).is_some_and(|s| s.ends_with('-'))
                };
                if matches && candidate.replace(entry.path()).is_some() {
                    return None;
                }
            }
        }
    }
    candidate
}

impl Trace {
    fn open(&mut self, provider: &str, native: &str, root: &Path) -> Option<File> {
        let path = match &self.cursor {
            Some(cursor) => cursor.path.clone(),
            None => locate(root, provider, native)?,
        };
        if fs::canonicalize(&path).ok()?.as_path() != path {
            return None;
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() {
            return None;
        }
        if !self.cursor.as_ref().is_some_and(|cursor| {
            cursor.dev == metadata.dev()
                && cursor.ino == metadata.ino()
                && cursor.offset <= metadata.len()
        }) {
            // Keep a replacement trace independent of the old file's counters.
            self.usage = Usage::default();
            self.cursor = Some(Cursor {
                path,
                dev: metadata.dev(),
                ino: metadata.ino(),
                offset: 0,
            });
        }
        Some(file)
    }

    pub(super) fn sample(
        &mut self,
        provider: &str,
        native: &str,
        root: &Path,
        spawned: i64,
        now: i64,
    ) -> Fuel {
        self.valid = self.read(provider, native, root, spawned).is_some();
        if self.valid {
            self.usage.fuel(now)
        } else {
            Fuel::default()
        }
    }

    pub(super) fn observed_cache_read_since(&self, since: i64, now: i64) -> u64 {
        if !self.valid {
            return 0;
        }
        // Missing lane values leave the row total unknown. Known positive
        // charges still establish a lower bound for the breaker.
        self.usage
            .claude_charges
            .iter()
            .filter(|(at, _)| (since..=now).contains(at))
            .filter_map(|(_, n)| *n)
            .fold(0, u64::saturating_add)
    }

    fn read(&mut self, provider: &str, native: &str, root: &Path, spawned: i64) -> Option<()> {
        if !matches!(provider, "claude" | "codex") {
            return None;
        }
        let file = self.open(provider, native, root)?;
        let cursor = self.cursor.as_mut()?;
        let mut reader = BufReader::new(file);
        reader.seek(SeekFrom::Start(cursor.offset)).ok()?;
        let mut raw = Vec::new();
        loop {
            raw.clear();
            let n = std::io::Read::take(&mut reader, MAX_RECORD as u64 + 1)
                .read_until(b'\n', &mut raw)
                .ok()?;
            if n > MAX_RECORD {
                return None;
            }
            // A writer may be between writes. Retry from the same offset next time.
            if raw.last() != Some(&b'\n') {
                break;
            }
            let row: Value = serde_json::from_slice(&raw).ok()?;
            if provider == "claude" {
                self.usage.claude(&row, native, spawned);
            } else {
                self.usage.codex(&row, native, spawned);
            }
            cursor.offset += n as u64;
        }
        Some(())
    }
}
