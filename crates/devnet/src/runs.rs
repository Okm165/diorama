//! Recorded test runs: the one door a price override passes through.
//!
//! The owner's decision (13 Dec 2026): the mirror follows the real markets,
//! and a price moves away from them only inside a named test run. Each plane
//! a move reaches (a venue's markets, an engine's feeds, the keeper's pools)
//! keeps its own [`RunBook`]: the scenario verb opens the run on every plane
//! the asset names, each plane allows an override only of a name an open run
//! of its own lists, and each plane ends the run by itself at its deadline,
//! handing its names back to their sources, so no plane depends on the verb
//! staying alive. Every start, move, refusal and end is an [`Entry`] of the
//! audit log the plane's control API serves.
//!
//! The book is a JSON-lines file in the plane's state directory, replayed at
//! start: a run open when the process stopped is open again (and ended at
//! once if its deadline passed meanwhile); a run whose restore did not
//! finish has no `ended` entry, so the plane restores it again.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};

/// The longest a run may last: four hours, then the plane ends it.
pub const MAX_DEADLINE_SECS: u64 = 4 * 3_600;

/// What opens a run on one plane (`POST …/run/start`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RunStart {
    /// The run's id: 1 to 64 of `[A-Za-z0-9._-]`.
    pub id: String,
    /// The asset's row in `config/scenario.toml`.
    pub asset: String,
    /// This plane's names the run may move: a venue's markets, an engine's
    /// feeds, the keeper's pools.
    pub names: Vec<String>,
    /// The move as stated (the verb's arguments).
    pub moves: String,
    /// The move's stated number of steps.
    pub steps: u32,
    /// Who started it.
    pub by: String,
    /// Seconds from the start until the plane ends the run by itself
    /// (1 to [`MAX_DEADLINE_SECS`]).
    pub deadline_secs: u64,
}

/// An open run: its start and when it began and must end (epoch ms).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Run {
    #[serde(flatten)]
    pub start: RunStart,
    pub started_ms: u64,
    pub deadline_ms: u64,
}

/// Why a run ended.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EndWhy {
    /// `POST …/run/end`.
    Ended,
    /// Its deadline passed.
    Deadline,
}

/// One audit-log event.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Started { run: Run },
    Moved { run: String, name: String, detail: String },
    Refused { name: String, detail: String },
    Ended { run: String, why: EndWhy, restored: Vec<String> },
}

/// One audit-log line: when, and what.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Entry {
    pub at_ms: u64,
    #[serde(flatten)]
    pub event: Event,
}

/// Why the book refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("`{name}` may move only inside an open test run that names it (the owner's decision, 2026-12-13); none does")]
    NoRun { name: String },
    #[error("`{name}` is already in open run `{run}`")]
    Busy { name: String, run: String },
    #[error("run `{id}` was already started on this plane")]
    Duplicate { id: String },
    #[error("no open run `{id}` on this plane")]
    Unknown { id: String },
    #[error("run start: {0}")]
    Malformed(String),
}

impl Refusal {
    /// The HTTP status every plane answers it with: 403 outside a run, 409
    /// for a conflict, 404 for an unknown run, 400 for a malformed start.
    #[must_use]
    pub fn status(&self) -> u16 {
        match self {
            Refusal::NoRun { .. } => 403,
            Refusal::Busy { .. } | Refusal::Duplicate { .. } => 409,
            Refusal::Unknown { .. } => 404,
            Refusal::Malformed(_) => 400,
        }
    }
}

/// The plane's runs and its audit log.
pub struct RunBook {
    path: Option<PathBuf>,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    open: BTreeMap<String, Run>,
    /// Every id ever started here: an id is used once.
    seen: std::collections::BTreeSet<String>,
    log: Vec<Entry>,
}

impl Inner {
    fn apply(&mut self, entry: &Entry) {
        match &entry.event {
            Event::Started { run } => {
                self.seen.insert(run.start.id.clone());
                self.open.insert(run.start.id.clone(), run.clone());
            }
            Event::Ended { run, .. } => {
                self.open.remove(run);
            }
            Event::Moved { .. } | Event::Refused { .. } => {}
        }
        self.log.push(entry.clone());
    }
}

impl RunBook {
    /// The book at `path` (a JSON-lines file, replayed; created on the first
    /// entry), or in memory alone (`None`: a plane with no state directory,
    /// whose overrides do not outlive it either).
    ///
    /// # Errors
    /// A file that exists and cannot be read, or a line that is not an entry.
    pub fn open(path: Option<PathBuf>) -> crate::Result<Self> {
        let mut inner = Inner::default();
        if let Some(path) = path.as_ref().filter(|path| path.exists()) {
            let text = std::fs::read_to_string(path).map_err(|source| crate::Error::Io {
                what: "the run book",
                path: path.clone(),
                source,
            })?;
            for line in text.lines().filter(|line| !line.trim().is_empty()) {
                let entry: Entry = serde_json::from_str(line).map_err(|source| crate::Error::Corrupt {
                    what: "a run book line",
                    path: path.clone(),
                    source,
                })?;
                inner.apply(&entry);
            }
        }
        Ok(Self { path, inner: Mutex::new(inner) })
    }

    /// A book in memory alone ([`Self::open`] with no path).
    #[must_use]
    pub fn in_memory() -> Self {
        Self { path: None, inner: Mutex::new(Inner::default()) }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Record an entry: appended to the file first (a write that fails is a
    /// refusal of the act it records), then to the log.
    fn record(&self, inner: &mut Inner, event: Event, now_ms: u64) -> crate::Result<()> {
        let entry = Entry { at_ms: now_ms, event };
        if let Some(path) = &self.path {
            let line = serde_json::to_string(&entry)
                .map_err(|source| crate::Error::Encode { what: "a run book entry", source })?;
            let io = |source| crate::Error::Io { what: "the run book", path: path.clone(), source };
            let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path).map_err(io)?;
            writeln!(file, "{line}").map_err(io)?;
        }
        inner.apply(&entry);
        Ok(())
    }

    /// Open a run: a well-formed start whose id is new here and none of
    /// whose names an open run already lists.
    ///
    /// # Errors
    /// The [`Refusal`]; a book that cannot be written.
    pub fn start(&self, start: RunStart, now_ms: u64) -> crate::Result<Run> {
        check_start(&start)?;
        let mut inner = self.lock();
        if inner.seen.contains(&start.id) {
            return Err(Refusal::Duplicate { id: start.id }.into());
        }
        for name in &start.names {
            if let Some(run) = inner.open.values().find(|run| run.start.names.contains(name)) {
                return Err(Refusal::Busy { name: name.clone(), run: run.start.id.clone() }.into());
            }
        }
        let run = Run {
            deadline_ms: now_ms + start.deadline_secs * 1_000,
            started_ms: now_ms,
            start,
        };
        self.record(&mut inner, Event::Started { run: run.clone() }, now_ms)?;
        Ok(run)
    }

    /// The open run that may move `name` now; outside one, the refusal is
    /// recorded and returned. A run past its deadline moves nothing (the
    /// plane is about to end it).
    ///
    /// # Errors
    /// [`Refusal::NoRun`]; a book that cannot be written.
    pub fn allows(&self, name: &str, now_ms: u64) -> crate::Result<String> {
        let mut inner = self.lock();
        let open = inner
            .open
            .values()
            .find(|run| now_ms < run.deadline_ms && run.start.names.iter().any(|n| n == name))
            .map(|run| run.start.id.clone());
        if let Some(id) = open {
            return Ok(id);
        }
        let refusal = Refusal::NoRun { name: name.to_string() };
        self.record(&mut inner, Event::Refused { name: name.to_string(), detail: refusal.to_string() }, now_ms)?;
        Err(refusal.into())
    }

    /// Record a move the run made.
    ///
    /// # Errors
    /// A book that cannot be written.
    pub fn moved(&self, run: &str, name: &str, detail: String, now_ms: u64) -> crate::Result<()> {
        let mut inner = self.lock();
        self.record(&mut inner, Event::Moved { run: run.to_string(), name: name.to_string(), detail }, now_ms)
    }

    /// The open run `id`, to end: the plane hands its names back, then
    /// records [`Self::ended`]. It stays open until then, so a restore that
    /// fails is tried again.
    ///
    /// # Errors
    /// [`Refusal::Unknown`].
    pub fn to_end(&self, id: &str) -> crate::Result<Run> {
        self.lock().open.get(id).cloned().ok_or_else(|| Refusal::Unknown { id: id.to_string() }.into())
    }

    /// Record that run `id` ended and its names were handed back.
    ///
    /// # Errors
    /// A book that cannot be written.
    pub fn ended(&self, id: &str, why: EndWhy, restored: Vec<String>, now_ms: u64) -> crate::Result<()> {
        let mut inner = self.lock();
        if !inner.open.contains_key(id) {
            return Ok(());
        }
        self.record(&mut inner, Event::Ended { run: id.to_string(), why, restored }, now_ms)
    }

    /// The open runs whose deadline has passed.
    #[must_use]
    pub fn due(&self, now_ms: u64) -> Vec<Run> {
        self.lock().open.values().filter(|run| now_ms >= run.deadline_ms).cloned().collect()
    }

    /// The open runs.
    #[must_use]
    pub fn open_runs(&self) -> Vec<Run> {
        self.lock().open.values().cloned().collect()
    }

    /// The audit log, oldest first.
    #[must_use]
    pub fn log(&self) -> Vec<Entry> {
        self.lock().log.clone()
    }
}

/// A start's own shape: its id, names, steps, who, and a deadline in range.
fn check_start(start: &RunStart) -> Result<(), Refusal> {
    let bad = |what: &str| Err(Refusal::Malformed(what.to_string()));
    let id_ok = (1..=64).contains(&start.id.len())
        && start.id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !id_ok {
        return bad("the id is 1 to 64 of [A-Za-z0-9._-]");
    }
    if start.asset.trim().is_empty() || start.names.is_empty() || start.names.iter().any(|n| n.trim().is_empty()) {
        return bad("a run names its asset and at least one name on this plane");
    }
    if start.by.trim().is_empty() || start.moves.trim().is_empty() || start.steps == 0 {
        return bad("a run states who started it, its move and at least one step");
    }
    if start.deadline_secs == 0 || start.deadline_secs > MAX_DEADLINE_SECS {
        return bad("the deadline is 1 to 14,400 seconds");
    }
    Ok(())
}

/// The response of `GET …/runs`: the open runs and the audit log.
#[derive(Debug, Serialize)]
pub struct RunsView {
    pub open: Vec<Run>,
    pub log: Vec<Entry>,
}

impl RunBook {
    /// What `GET …/runs` serves.
    #[must_use]
    pub fn view(&self) -> RunsView {
        let inner = self.lock();
        RunsView { open: inner.open.values().cloned().collect(), log: inner.log.clone() }
    }
}

/// `POST …/run/end`'s body.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunEnd {
    pub id: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn weth(id: &str) -> RunStart {
        RunStart {
            id: id.into(),
            asset: "WETH".into(),
            names: vec!["ETH".into()],
            moves: "PCT=-18 STEPS=2 STEP_SECS=30".into(),
            steps: 2,
            by: "master".into(),
            deadline_secs: 600,
        }
    }

    /// Law: outside a run a name is refused (and the refusal is on the
    /// log); inside one it is allowed until the run ends or its deadline
    /// passes; the end is on the log with what was handed back.
    #[test]
    fn a_name_moves_only_inside_an_open_run_before_its_deadline() {
        let book = RunBook::open(None).unwrap();
        let refused = book.allows("ETH", 1_000).unwrap_err();
        assert!(matches!(refused, crate::Error::Run(Refusal::NoRun { .. })));
        book.start(weth("r1"), 1_000).unwrap();
        assert_eq!(book.allows("ETH", 2_000).unwrap(), "r1");
        assert!(book.allows("BTC", 2_000).is_err(), "a name the run does not list");
        assert!(book.allows("ETH", 601_000).is_err(), "past its deadline");
        assert_eq!(book.due(601_000).len(), 1);
        let run = book.to_end("r1").unwrap();
        book.ended(&run.start.id, EndWhy::Deadline, vec!["ETH".into()], 601_500).unwrap();
        assert!(book.open_runs().is_empty() && book.due(700_000).is_empty());
        assert!(book.allows("ETH", 700_000).is_err());
        let events: Vec<&str> = book
            .log()
            .iter()
            .map(|entry| match entry.event {
                Event::Started { .. } => "started",
                Event::Moved { .. } => "moved",
                Event::Refused { .. } => "refused",
                Event::Ended { .. } => "ended",
            })
            .collect();
        assert_eq!(events, ["refused", "started", "refused", "refused", "ended", "refused"]);
    }

    /// An id is used once; a name in an open run is not opened again; a
    /// start without who, steps or a deadline in range is refused.
    #[test]
    fn a_start_is_new_unshared_and_whole() {
        let book = RunBook::open(None).unwrap();
        book.start(weth("r1"), 0).unwrap();
        assert!(matches!(book.start(weth("r2"), 0), Err(crate::Error::Run(Refusal::Busy { .. }))));
        let run = book.to_end("r1").unwrap();
        book.ended(&run.start.id, EndWhy::Ended, vec![], 1).unwrap();
        assert!(matches!(book.start(weth("r1"), 2), Err(crate::Error::Run(Refusal::Duplicate { .. }))));
        for broken in [
            RunStart { by: String::new(), ..weth("a") },
            RunStart { steps: 0, ..weth("b") },
            RunStart { deadline_secs: MAX_DEADLINE_SECS + 1, ..weth("c") },
            RunStart { id: "no spaces".into(), ..weth("d") },
            RunStart { names: vec![], ..weth("e") },
        ] {
            assert!(matches!(book.start(broken, 3), Err(crate::Error::Run(Refusal::Malformed(_)))));
        }
        assert!(book.start(weth("r3"), 4).is_ok());
    }

    /// The book outlives the process: a run open at a stop is open again
    /// after, with its deadline; a run whose end was recorded is not.
    #[test]
    fn a_replayed_book_keeps_its_open_runs_and_its_log() {
        let dir = std::env::temp_dir().join(format!("diorama-runs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("runs.jsonl");
        let _ = std::fs::remove_file(&path);
        {
            let book = RunBook::open(Some(path.clone())).unwrap();
            book.start(weth("r1"), 1_000).unwrap();
            book.moved("r1", "ETH", "step 1/2 to 1,600".into(), 2_000).unwrap();
            book.start(RunStart { names: vec!["BTC".into()], ..weth("r2") }, 1_000).unwrap();
            book.ended("r2", EndWhy::Ended, vec!["BTC".into()], 3_000).unwrap();
        }
        let book = RunBook::open(Some(path.clone())).unwrap();
        let open = book.open_runs();
        assert_eq!(open.len(), 1);
        assert_eq!((open[0].start.id.as_str(), open[0].deadline_ms), ("r1", 601_000));
        assert_eq!(book.log().len(), 4);
        assert!(matches!(book.start(weth("r2"), 4_000), Err(crate::Error::Run(Refusal::Duplicate { .. }))));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
