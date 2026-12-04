//! Journal residency is independent of the Store's metadata cut.
use crate::files::{RecordHead, Tail};
use crew_records::Vendor;
use crew_web::dto::{Failure, SourceState};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::PathBuf};

const LIVE_BYTES: usize = 24 * 1024 * 1024;
const HISTORY_BYTES: usize = 16 * 1024 * 1024;
const HISTORY_ENTRIES: usize = 32;
pub const LIVE_SLICE: u64 = 512 * 1024;

#[derive(PartialEq, Eq, Clone)]
pub(crate) struct Journal {
    pub id: String,
    pub path: PathBuf,
    pub vendor: Vendor,
    pub live: bool,
}

impl Journal {
    pub fn source(&self) -> SourceState {
        let label = if self.vendor.is_external() {
            self.id.clone()
        } else {
            format!("session:{}/view", self.id)
        };
        let mut source = SourceState::missing(label);
        source.state = if self.live { "hydrating" } else { "deferred" }.into();
        source
    }

    fn open(&self) -> Result<Tail, Failure> {
        Tail::journal(self.path.clone(), self.source().label, self.vendor)
            .map_err(|e| Failure::new(503, format!("journal index: {e}")))
    }
}

// The closed roster can grow without growing Model or each request's heap.
// This disposable index is built from one read transaction and swapped with
// the live catalog; its pages can spill to the service's private tmp.
pub(crate) struct ArchiveCatalog {
    index: Connection,
    count: usize,
}

impl ArchiveCatalog {
    pub fn open() -> Result<Self, Failure> {
        let index = Connection::open("").map_err(crate::store_view::failure)?;
        index
            .execute_batch(
                "PRAGMA cache_size=-128;
             PRAGMA journal_mode=OFF;
             PRAGMA synchronous=OFF;
             CREATE TABLE sources(name TEXT PRIMARY KEY, id TEXT NOT NULL,
                path TEXT NOT NULL, vendor INTEGER NOT NULL) WITHOUT ROWID;",
            )
            .map_err(crate::store_view::failure)?;
        Ok(Self { index, count: 0 })
    }

    pub fn insert(&mut self, name: &str, journal: &Journal) -> Result<(), Failure> {
        let vendor = match journal.vendor {
            Vendor::Codex => 0,
            Vendor::Claude => 1,
            Vendor::ClaudeApi => 2,
            _ => unreachable!("external journals are live"),
        };
        self.index
            .prepare_cached("INSERT INTO sources VALUES(?,?,?,?)")
            .and_then(|mut insert| {
                insert.execute(params![name, journal.id, journal.path.to_str(), vendor])
            })
            .map_err(crate::store_view::failure)?;
        self.count += 1;
        Ok(())
    }

    fn find(&self, name: &str) -> Result<Option<Journal>, Failure> {
        self.index
            .prepare_cached("SELECT id,path,vendor FROM sources WHERE name=?")
            .and_then(|mut select| {
                select
                    .query_row([name], |row| {
                        Ok(Journal {
                            id: row.get(0)?,
                            path: PathBuf::from(row.get::<_, String>(1)?),
                            vendor: match row.get::<_, i64>(2)? {
                                0 => Vendor::Codex,
                                1 => Vendor::Claude,
                                2 => Vendor::ClaudeApi,
                                _ => unreachable!("known vendor in disposable catalog"),
                            },
                            live: false,
                        })
                    })
                    .optional()
            })
            .map_err(crate::store_view::failure)
    }
}

struct Entry {
    tail: Tail,
    accessed: u64,
}

#[derive(Default)]
pub(crate) struct Journals {
    pub catalog: BTreeMap<String, Journal>,
    archive: Option<ArchiveCatalog>,
    live: BTreeMap<String, Entry>,
    parked: BTreeMap<String, Tail>,
    history: BTreeMap<String, Entry>,
    clock: u64,
    evictions: u64,
    parks: u64,
}

pub(crate) struct Beat {
    pub source: SourceState,
    pub head: Option<RecordHead>,
    pub rows: Vec<Value>,
    pub reset: bool,
    pub screen: Option<String>,
}

impl Journals {
    pub fn descriptor(&self, name: &str) -> Result<Option<Journal>, Failure> {
        if let Some(live) = self.catalog.get(name) {
            return Ok(Some(live.clone()));
        }
        self.archive
            .as_ref()
            .map_or(Ok(None), |archive| archive.find(name))
    }

    pub fn install(
        &mut self,
        catalog: BTreeMap<String, Journal>,
        archive: ArchiveCatalog,
        subscribed: impl IntoIterator<Item = String>,
    ) -> Result<Vec<String>, Failure> {
        let mut names: std::collections::BTreeSet<_> = self
            .catalog
            .keys()
            .chain(catalog.keys())
            .chain(self.history.keys())
            .cloned()
            .collect();
        names.extend(subscribed);
        let mut changed = Vec::new();
        for name in names {
            let old = self.descriptor(&name)?;
            let new = match catalog.get(&name) {
                Some(journal) => Some(journal.clone()),
                None => archive.find(&name)?,
            };
            if old.is_some() && old != new {
                changed.push(name);
            }
        }
        for name in &changed {
            self.live.remove(name);
            self.parked.remove(name);
            self.history.remove(name);
        }
        self.catalog = catalog;
        self.archive = Some(archive);
        Ok(changed)
    }

    fn bytes(entries: &BTreeMap<String, Entry>) -> usize {
        entries
            .iter()
            .map(|(name, entry)| name.capacity() + entry.tail.retained_bytes() + 128)
            .sum()
    }

    fn oldest(entries: &BTreeMap<String, Entry>, keep: Option<&str>) -> Option<String> {
        entries
            .iter()
            .filter(|(name, _)| keep != Some(name.as_str()))
            .min_by_key(|(_, entry)| entry.accessed)
            .map(|(name, _)| name.clone())
    }

    pub fn pulse(&mut self, name: &str, limit: u64, screen: bool) -> Result<Beat, Failure> {
        let descriptor = &self.catalog[name];
        if let Some(parked) = self.parked.get_mut(name)
            && !parked.changed()
        {
            return Ok(Beat {
                source: parked.source.clone(),
                head: None,
                rows: Vec::new(),
                reset: false,
                screen: None,
            });
        }
        self.clock += 1;
        let mut entry = if let Some(entry) = self.live.remove(name) {
            entry
        } else {
            let tail = if let Some(mut parked) = self.parked.remove(name) {
                parked
                    .unpark()
                    .map_err(|e| Failure::new(503, e.to_string()))?;
                parked
            } else {
                descriptor.open()?
            };
            Entry {
                tail,
                accessed: self.clock,
            }
        };
        entry.accessed = self.clock;
        let tail = &mut entry.tail;
        let first = !tail.initialized;
        let (mut reset, mut rows) = tail.poll_slice(limit, true).unwrap_or_default();
        if first && tail.initialized {
            if tail.total > tail.rows.len() as u64 {
                reset = true;
            } else {
                rows.extend(tail.rows.iter().cloned());
            }
        }
        let output = if screen && !descriptor.vendor.is_external() && tail.initialized {
            tail.screen().ok()
        } else {
            None
        };
        let beat = Beat {
            source: tail.source.clone(),
            head: tail.head(),
            rows,
            reset,
            screen: output,
        };
        self.live.insert(name.into(), entry);
        self.park_excess(name, LIVE_BYTES)?;
        Ok(beat)
    }

    fn park_excess(&mut self, keep: &str, budget: usize) -> Result<(), Failure> {
        while Self::bytes(&self.live) > budget {
            let oldest = Self::oldest(&self.live, Some(keep)).unwrap_or_else(|| keep.to_owned());
            let mut entry = self.live.remove(&oldest).unwrap();
            if let Err(error) = entry.tail.park() {
                self.live.insert(oldest, entry);
                return Err(Failure::new(503, error.to_string()));
            }
            self.parked.insert(oldest, entry.tail);
            self.parks += 1;
        }
        Ok(())
    }

    // Live readers see the last committed poll, including its SSE floor.
    // Archived readers validate the physical file revision before each access.
    pub fn read<T>(
        &mut self,
        name: &str,
        descriptor: Option<&Journal>,
        read: impl FnOnce(Option<&Tail>) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        let Some(descriptor) = descriptor else {
            return read(None);
        };
        if descriptor.live {
            return read(
                self.live
                    .get(name)
                    .map(|entry| &entry.tail)
                    .or_else(|| self.parked.get(name)),
            );
        }

        self.clock += 1;
        let mut entry = match self.history.remove(name) {
            Some(entry) => entry,
            None => Entry {
                tail: descriptor.open()?,
                accessed: self.clock,
            },
        };
        entry.accessed = self.clock;
        // A failed read retains the observed missing/unavailable status in a snapshot.
        let _ = entry.tail.poll_slice(u64::MAX, false);
        let result = read(Some(&entry.tail));
        self.history.insert(name.into(), entry);
        while self.history.len() > HISTORY_ENTRIES || Self::bytes(&self.history) > HISTORY_BYTES {
            let oldest = Self::oldest(&self.history, None).unwrap();
            self.history.remove(&oldest);
            self.evictions += 1;
        }
        result
    }

    pub fn archive_counts(&self) -> BTreeMap<String, u64> {
        let mut counts = BTreeMap::new();
        let archived = self.archive.as_ref().map_or(0, |archive| archive.count);
        counts.insert(
            "deferred".into(),
            archived.saturating_sub(self.history.len()) as u64,
        );
        for entry in self.history.values() {
            *counts.entry(entry.tail.source.state.clone()).or_default() += 1;
        }
        counts
    }

    pub fn stats(&self) -> Value {
        json!({
            "live_bytes": Self::bytes(&self.live),
            "live_entries": self.live.len(),
            "live_parked": self.parked.len(),
            "live_parks": self.parks,
            "history_bytes": Self::bytes(&self.history),
            "history_entries": self.history.len(),
            "history_evictions": self.evictions
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io::Write};

    #[test]
    fn parking_keeps_checkpoints_parser_and_incomplete_line() {
        let path = std::env::temp_dir().join(format!(
            "crew-observe-park-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        fs::create_dir(&path).unwrap();
        let fixture = Fixture(path);
        let mut journals = Journals::default();
        for name in ["alpha", "beta"] {
            let path = fixture.0.join(name);
            let first = json!({"type":"session_meta","payload":{"cli_version":"0.171.0"}});
            let partial = json!({"type":"response_item","payload":{"type":"message",
                "role":"assistant","content":[{"type":"output_text","text":"resumed"}]}});
            fs::write(&path, format!("{first}\n{partial}")).unwrap();
            journals.catalog.insert(
                name.into(),
                Journal {
                    id: name.into(),
                    path,
                    vendor: Vendor::Codex,
                    live: true,
                },
            );
            assert_eq!(journals.pulse(name, u64::MAX, false).unwrap().rows.len(), 1);
        }
        let budget = Journals::bytes(&journals.live) - journals.live["alpha"].tail.retained_bytes();
        journals.park_excess("beta", budget).unwrap();
        assert!(journals.live.contains_key("beta"));
        let tail = &journals.parked["alpha"];
        assert!(tail.rows.is_empty() && tail.parser.is_none());
        assert_eq!(tail.item(1).unwrap()["line"], 1);
        let mut journal = fs::OpenOptions::new()
            .append(true)
            .open(&tail.path)
            .unwrap();
        writeln!(journal).unwrap();
        let resumed = journals.pulse("alpha", u64::MAX, false).unwrap();
        assert!(!resumed.reset);
        assert_eq!(resumed.rows.len(), 1);
        assert_eq!(resumed.rows[0]["line"], 2);
        assert_eq!(resumed.rows[0]["blocks"][0]["text"], "resumed");
        assert!(resumed.head.unwrap().state.pinned);
    }
}
