//! Read-only projection of the Gemini browser runner's private artifacts.
use crate::{files::now, inventory::prefix};
use chrono::{DateTime, SecondsFormat};
use crew_web::{
    dto::{Failure, SourceState},
    hub::Hub,
};
use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::LazyLock,
    time::{Duration, Instant, UNIX_EPOCH},
};

const WEB: &str = "https://gemini.google.com";
const WEB_LINK: &str = "https://gemini.google.com/app/";
const PAGE_ROWS: usize = 12;
const CURSOR_BYTES: usize = 80;
// Reserve encoded space for the shared provider metadata and task line.
const EXCERPT_BYTES: usize = 768;
const TEXT_READ_BYTES: usize = 8192;
const ARTIFACT_BYTES: usize = 32 * 1024;

pub(crate) struct Runs {
    root: PathBuf,
    scanned: Option<Instant>,
    pub head: Value,
    pub source: SourceState,
}

impl Runs {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            scanned: None,
            head: json!({"runs": [], "before": null}),
            source: SourceState::missing("gemini/"),
        }
    }

    pub fn poll(&mut self, hub: &Hub) {
        if self
            .scanned
            .is_some_and(|at| at.elapsed() < Duration::from_secs(1))
        {
            return;
        }
        self.scanned = Some(Instant::now());
        match self.read(None, PAGE_ROWS) {
            Ok(head) => {
                let at = now();
                self.source.state = "ok".into();
                self.source.read_at = Some(at.clone());
                self.source.error = None;
                if self.head != head {
                    self.source.changed_at = Some(at);
                    hub.publish("gemini", "upsert", "head", head.clone());
                    self.head = head;
                }
            }
            Err(_) => {
                self.source.state = "unavailable".into();
                self.source.error = Some("run directory could not be read".into());
            }
        }
    }

    pub fn page(&self, before: &str, limit: usize) -> Result<Value, Failure> {
        if !hex(before, CURSOR_BYTES) {
            return Err(Failure::new(400, "invalid Gemini run cursor"));
        }
        self.read(Some(before), limit.min(PAGE_ROWS))
            .map_err(|_| Failure::new(503, "Gemini run directory could not be read"))
    }

    fn read(&self, before: Option<&str>, limit: usize) -> io::Result<Value> {
        let root = match directory(&self.root) {
            Ok(root) => root,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(json!({"runs": [], "before": null}));
            }
            Err(error) => return Err(error),
        };
        let mut newest = BTreeMap::new();
        select(&root, false, before, limit, &mut newest)?;
        if let Ok(daily) = directory(&descriptor(&root).join("example_language-daily")) {
            select(&daily, true, before, limit, &mut newest)?;
        }
        let mut rows = Vec::new();
        let mut before = None;
        for (index, (id, candidate)) in newest.into_iter().rev().enumerate() {
            if index == limit {
                before = rows.last().map(|row: &Value| row["id"].clone());
                break;
            }
            rows.push(render(&id, &candidate));
        }
        Ok(json!({"runs": rows, "before": before}))
    }
}

struct Candidate {
    dir: File,
    birth_ms: Option<i64>,
    name: String,
}

fn directory(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

fn descriptor(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn select(
    root: &File,
    daily: bool,
    before: Option<&str>,
    limit: usize,
    newest: &mut BTreeMap<String, Candidate>,
) -> io::Result<()> {
    for entry in fs::read_dir(descriptor(root))? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str().filter(|name| run_name(name, daily)) else {
            continue;
        };
        let Ok(dir) = directory(&entry.path()) else {
            continue;
        };
        let birth_ms = dir
            .metadata()
            .ok()
            .and_then(|metadata| metadata.created().ok())
            .and_then(|birth| birth.duration_since(UNIX_EPOCH).ok())
            .and_then(|age| i64::try_from(age.as_millis()).ok());
        let day_prefix = if daily { "example_language-daily/" } else { "" };
        let hash = Sha256::digest(format!("{day_prefix}{name}"));
        let id = format!("{:016x}{hash:x}", birth_ms.unwrap_or_default());
        if before.is_some_and(|before| id.as_str() >= before)
            || (newest.len() > limit && newest.first_key_value().is_some_and(|(min, _)| id <= *min))
        {
            continue;
        }
        if [
            "00.run.json",
            "01.result.json",
            "02.evidence.json",
            "web-turn.json",
        ]
        .iter()
        .any(|name| artifact(&dir, name).is_ok())
        {
            newest.insert(
                id,
                Candidate {
                    dir,
                    birth_ms,
                    name: if daily {
                        "daily"
                    } else if name.starts_with("pack-summary-") {
                        "pack-summary"
                    } else if name.starts_with("brief-") {
                        "brief"
                    } else {
                        "ask"
                    }
                    .into(),
                },
            );
            if newest.len() > limit + 1 {
                newest.pop_first();
            }
        }
    }
    Ok(())
}

fn run_name(name: &str, daily: bool) -> bool {
    if daily {
        return name.len() == 10 && chrono::NaiveDate::parse_from_str(name, "%Y-%m-%d").is_ok();
    }
    ["ask-", "brief-", "pack-summary-"].iter().any(|prefix| {
        name.strip_prefix(prefix).is_some_and(|suffix| {
            !suffix.is_empty()
                && suffix
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
        })
    })
}

fn artifact(dir: &File, name: &str) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(descriptor(dir).join(name))?;
    let metadata = file.metadata()?;
    if metadata.is_file() && metadata.nlink() == 1 {
        Ok(file)
    } else {
        Err(io::ErrorKind::InvalidData.into())
    }
}

fn document(dir: &File, name: &str) -> Value {
    let Ok(file) = artifact(dir, name) else {
        return Value::Null;
    };
    let mut bytes = Vec::new();
    if file
        .take((ARTIFACT_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .is_ok()
        && bytes.len() <= ARTIFACT_BYTES
    {
        return serde_json::from_slice(&bytes).unwrap_or_default();
    }
    Value::Null
}

fn active(dir: &File) -> bool {
    let Ok(lock) = artifact(dir, "00.running.lock") else {
        return false;
    };
    let mut probe = libc::flock {
        l_type: libc::F_RDLCK as _,
        l_whence: libc::SEEK_SET as _,
        l_start: 0,
        l_len: 0,
        l_pid: 0,
    };
    // SAFETY: GETLK only queries the open file, with a valid flock output buffer.
    let queried = unsafe { libc::fcntl(lock.as_raw_fd(), libc::F_OFD_GETLK, &mut probe) };
    queried == 0 && i32::from(probe.l_type) == libc::F_WRLCK
}

fn hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn web_turn(turn: &Value) -> bool {
    turn["version"] == 1
        && turn["origin"] == WEB
        && turn["prompt_sha256"]
            .as_str()
            .is_some_and(|text| hex(text, 64))
        && turn["attempt"].as_str().is_some_and(|text| hex(text, 32))
}

fn conversation(turn: &Value) -> Option<&str> {
    let url = turn["url"].as_str()?;
    let id = url.strip_prefix(WEB_LINK)?;
    (!id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte)))
    .then_some(url)
}

fn known<'a>(value: &'a Value, permitted: &[&str]) -> Option<&'a str> {
    value.as_str().filter(|value| permitted.contains(value))
}

fn render(id: &str, candidate: &Candidate) -> Value {
    let dir = &candidate.dir;
    let run = document(dir, "00.run.json");
    let working = active(dir);
    let result = document(dir, "01.result.json");
    let evidence = document(dir, "02.evidence.json");
    let turn = document(dir, "web-turn.json");
    let has_web_turn = web_turn(&turn);
    let app = [&result["app"], &run["app"], &evidence["app"]]
        .into_iter()
        .find_map(|value| known(value, &["web", "studio"]))
        .or_else(|| (turn["origin"] == WEB).then_some("web"));
    let model = [&result["model"], &run["model"], &turn["model"]]
        .into_iter()
        .find_map(|value| known(value, &["neon", "hydrogen", "argon"]));
    let recovered = (app == Some("web") && has_web_turn && result["state"] != "readable")
        .then(|| directory(&descriptor(dir).join("readback")).ok())
        .flatten()
        .filter(|readback| {
            let evidence = document(readback, "02.evidence.json");
            evidence["origin"] == "web"
                && evidence["stage"] == "readback"
                && evidence["attempt"] == turn["attempt"]
                && document(readback, "01.result.json")["state"] == "readable"
        });
    let disposition = result["state"]
        .as_str()
        .or_else(|| evidence["disposition"].as_str());
    let (status, fallback) = match disposition {
        _ if recovered.is_some() => ("done", None),
        Some("readable") => ("done", None),
        Some("deadline") => ("deadline", Some("Response deadline expired.")),
        Some("dispatch_unconfirmed") => (
            "deadline",
            Some("The browser did not confirm a submitted turn before the deadline."),
        ),
        Some("interrupted") => ("interrupted", Some("Run interrupted.")),
        Some("runtime_error") => ("failed", Some("Browser operation failed.")),
        Some(_) => ("failed", Some("Gemini did not return an answer.")),
        None if working => ("working", None),
        None => ("interrupted", Some("No terminal result was recorded.")),
    };
    let stage = if recovered.is_some() {
        Some("readback")
    } else {
        [&result["stage"], &evidence["stage"], &run["stage"]]
            .into_iter()
            .find_map(|value| {
                known(
                    value,
                    &[
                        "opening", "prepare", "dispatch", "response", "sign_in", "consent",
                    ],
                )
            })
    };
    let excerpt = match status {
        "done" => answer(recovered.as_ref().unwrap_or(dir)),
        "working" => None,
        _ => match stage {
            Some("sign_in") => Some("Google requires sign-in.".into()),
            Some("consent") => Some("Google requires a consent decision.".into()),
            _ => {
                let owns_evidence = app.is_some_and(|app| evidence["origin"] == app)
                    && evidence["account_overlay"] != true
                    && disposition.is_some_and(|state| evidence["disposition"] == state);
                let reason = if owns_evidence
                    && matches!(
                        disposition,
                        Some("provider_refused" | "provider_error" | "refused")
                    ) {
                    evidence["excerpt"]
                        .as_str()
                        .and_then(excerpt)
                        .or_else(|| result["reason"].as_str().and_then(excerpt))
                } else {
                    None
                };
                reason.or_else(|| fallback.map(str::to_owned))
            }
        },
    };
    let at = [&run["at"], &evidence["utc_at_click"], &evidence["utc"]]
        .into_iter()
        .filter_map(Value::as_str)
        .find_map(|at| DateTime::parse_from_rfc3339(at).ok().map(|at| at.to_utc()))
        .or_else(|| candidate.birth_ms.and_then(DateTime::from_timestamp_millis))
        .filter(|at| (0..=253_402_300_799).contains(&at.timestamp()))
        .map(|at| at.to_rfc3339_opts(SecondsFormat::Millis, true));
    let last_activity = [&evidence["utc"], &run["updated_at"], &run["at"]]
        .into_iter()
        .filter_map(|v| {
            v.as_str()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        })
        .max()
        .map(|t| t.to_rfc3339());
    json!({
        "id": id,
        "name": format!("gemini:{id}"),
        "agent_name": format!("gemini:{id}"),
        "run_name": format!("{}-{}", candidate.name, &id[16..28]),
        "provider": "gemini",
        "parent": run["parent"].as_str().filter(|p| *p != "unknown" && crew_web::dto::valid_name(p)),
        "state": status,
        "started": at,
        "last_activity": last_activity,
        "task": run["prompt"].as_str().and_then(|s| s.lines().find(|l| !l.trim().is_empty())).and_then(self::excerpt).map(|s| prefix(&s, 256)),
        "app": app.map(|app| if app == "web" { "gemini.google.com" } else { "aistudio.google.com" }),
        "model": model,
        "status": status,
        "stage": stage,
        "at": at,
        "submitted": status == "done" || run["submitted"] == true || evidence["submission_confirmed"] == true,
        "prompt": run["prompt"].as_str().and_then(self::excerpt),
        "excerpt": excerpt,
        "url": (app == Some("web") && has_web_turn).then(|| conversation(&turn)).flatten(),
    })
}

fn answer(dir: &File) -> Option<String> {
    let mut bytes = Vec::new();
    artifact(dir, "01.raw.md")
        .ok()?
        .take((TEXT_READ_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    excerpt(&String::from_utf8_lossy(&bytes))
}

fn excerpt(text: &str) -> Option<String> {
    static REDACTIONS: LazyLock<Vec<(Regex, &str)>> = LazyLock::new(|| {
        [
            (r"[\x00-\x08\x0b-\x1f\x7f-\x9f\u{202a}-\u{202e}\u{2066}-\u{2069}]", ""),
            (r#"(?i)(?:https?://|www\.)[^\s<>"']+"#, "[url]"),
            (r"(?i-u:\b[\w.+-]+@[\w.-]+\.[a-z]{2,}\b)", "[email]"),
            (r#"(?i)(?-u:\b)(?:bearer|api[-_ ]?key|token|password|secret)["']?\s*[:=]?\s*(?:"[^"]*"|'[^']*'|[^\s,;]+)"#, "[credential]"),
            (r"(?i-u:[a-z0-9_-]{24,}(?:\.[a-z0-9_-]{8,})*)", "[long value]"),
            (r#"\?[^\s<>"']*=[^\s<>"']*"#, "[query]"),
        ].into_iter().map(|(pattern, replacement)| (Regex::new(pattern).expect("redaction regex"), replacement)).collect()
    });
    let text = if text.len() > TEXT_READ_BYTES {
        let end = text.floor_char_boundary(TEXT_READ_BYTES);
        &text[..text[..end].rfind(char::is_whitespace)?]
    } else {
        text
    };
    let mut safe = text.to_owned();
    for (pattern, substitute) in REDACTIONS.iter() {
        safe = pattern.replace_all(&safe, *substitute).into_owned();
    }
    let safe = safe.trim();
    (!safe.is_empty()).then(|| {
        let clipped = prefix(safe, EXCERPT_BYTES);
        if clipped.len() == safe.len() {
            clipped
        } else {
            prefix(safe, EXCERPT_BYTES - 3) + "…"
        }
    })
}

#[cfg(test)]
#[path = "gemini_tests.rs"]
mod tests;
