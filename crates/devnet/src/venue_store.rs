//! A simulated venue's files, one shape for every venue: its engine's state
//! with its chain boundary's scan cursor, and its price plane's held values.
//!
//! **The engine file.** The engine (`diorama_market::engine::Sim`) saves
//! through the adapter's `Saver`; this is that saver, and the loader that
//! resumes it, for every venue. Beside the engine's state it writes the
//! venue's [`ChainCursor`] (the HyperEVM bridge's, the Ethereum gateway's):
//! the last block whose effects the engine holds. The cursor is the
//! boundary's, not the engine's, yet it must land in the same write as the
//! effects it applied, or a crash between two writes re-applies a block (a
//! duplicate credit) or loses one. So the boundary owns the value and this
//! file carries it, under `chain_cursor` (a file that still names it
//! `bridge_cursor`, the engine's old field, reads the same).
//!
//! **The plane file.** A venue's scenario-held prices and its journal
//! (`diorama_market::plane`): [`PlaneFile`] loads and writes them, one write
//! at a time.
//!
//! **The stop.** Every venue stops the same way ([`stop_then_save`]): every
//! task it started (its follower, its boundary, its tick, its API) is aborted
//! and awaited, then the engine is saved once, so the final save is the last
//! write and no boundary pass is half way through a block when it is taken.
use crate::store;
use crate::{Error, Result};
use diorama_market::engine::{Saver, Sim, SimState};
use diorama_market::hold::JournalEntry;
use diorama_market::plane::{Overrides, PricePlane};
use diorama_market::rules::Rules;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// How long a venue's stop waits for its tasks to end before it saves
/// anyway: an aborted task ends at its next await, so only one inside a
/// blocking call (a save's fsync) takes longer.
pub const STOP_TASKS_WITHIN: Duration = Duration::from_secs(5);

/// How long a venue's stop waits for its websocket sessions to close with
/// 1001 before it stops its tasks (`diorama_follow::serve::Sessions::close`):
/// a session sends its Close and waits a second for the client's, so 5 s
/// covers a slow reader's last frame, inside every venue pod's grace.
pub const CLOSE_SOCKETS: Duration = Duration::from_secs(5);

/// Abort every task in `tasks` and wait for them (at most
/// [`STOP_TASKS_WITHIN`]), then `save` once. Logged with how long each half
/// took, so a slow exit names its cause. IO: what `save` writes.
///
/// # Errors
/// The save's.
pub async fn stop_then_save<E>(mut tasks: tokio::task::JoinSet<()>, venue: &str, save: impl FnOnce() -> std::result::Result<(), E>) -> std::result::Result<(), E> {
    let started = Instant::now();
    tasks.abort_all();
    let stopped = tokio::time::timeout(STOP_TASKS_WITHIN, async { while tasks.join_next().await.is_some() {} }).await.is_ok();
    let tasks_ms = started.elapsed().as_millis();
    let saving = Instant::now();
    let saved = save();
    tracing::info!(venue, tasks_stopped = stopped, tasks_ms, save_ms = saving.elapsed().as_millis(), saved = saved.is_ok(), "venue stopped, then saved");
    saved
}

/// The engine file's name in faults.
const ENGINE: &str = "venue engine state";
/// The cursor's key in the engine file, and the key it was written under
/// while the engine held it.
const CURSOR: &str = "chain_cursor";
const LEGACY_CURSOR: &str = "bridge_cursor";

/// A chain boundary's scan cursor: the last block whose effects the engine
/// holds (0: not anchored yet). Shared by the boundary that moves it and the
/// engine file that saves it.
#[derive(Debug, Default)]
pub struct ChainCursor(AtomicU64);

impl ChainCursor {
    /// The last block applied (0: not anchored).
    #[must_use]
    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    /// Move the cursor; it is saved with the engine's next write (the
    /// boundary marks the engine dirty, then saves once per block).
    pub fn set(&self, block: u64) {
        self.0.store(block, Ordering::Relaxed);
    }
}

/// A venue's engine and its boundary's cursor, as the engine file resumed
/// them.
pub struct Engine {
    pub sim: Sim,
    pub cursor: Arc<ChainCursor>,
}

/// The engine resumed from `path` (absent: first boot, empty; `None`: kept
/// in memory only), under `rules`, its terminal-order history bounded at
/// `terminal_orders`, reading `clock`. `prepare` sees the loaded state
/// before the engine does (a venue's own fold of what it persisted).
pub fn open_engine(
    path: Option<PathBuf>,
    (terminal_orders, rules): (usize, Rules),
    clock: fn() -> u64,
    prepare: impl FnOnce(&mut SimState),
) -> Result<Engine> {
    let (mut state, cursor) = match &path {
        Some(path) => read_engine(path)?,
        None => (SimState::default(), 0),
    };
    prepare(&mut state);
    let cursor = Arc::new(ChainCursor(AtomicU64::new(cursor)));
    let saver = path.map(|path| engine_saver(path, cursor.clone()));
    Ok(Engine {
        sim: Sim::new(state, saver, (terminal_orders, rules), clock),
        cursor,
    })
}

/// The engine's state and the cursor written beside it.
fn read_engine(path: &Path) -> Result<(SimState, u64)> {
    let Some(mut document) = store::load::<serde_json::Map<String, serde_json::Value>>(path, ENGINE)? else {
        return Ok((SimState::default(), 0));
    };
    let cursor = [CURSOR, LEGACY_CURSOR]
        .iter()
        .filter_map(|key| document.remove(*key))
        .find_map(|value| value.as_u64())
        .unwrap_or_default();
    let state = serde_json::from_value(serde_json::Value::Object(document)).map_err(|e| Error::Corrupt {
        what: ENGINE,
        path: path.to_path_buf(),
        source: e,
    })?;
    Ok((state, cursor))
}

/// The engine's saver: its snapshot and the cursor, in one write.
fn engine_saver(path: PathBuf, cursor: Arc<ChainCursor>) -> Saver {
    Box::new(move |snapshot: &SimState| {
        write_engine(&path, snapshot, cursor.get()).map_err(|e| diorama_market::Error::Venue { reason: e.to_string() })
    })
}

fn write_engine(path: &Path, snapshot: &SimState, cursor: u64) -> Result<()> {
    let mut document = match serde_json::to_value(snapshot).map_err(|e| Error::Encode { what: ENGINE, source: e })? {
        serde_json::Value::Object(map) => map,
        _ => serde_json::Map::new(),
    };
    document.insert(CURSOR.to_string(), cursor.into());
    store::save(path, &document, ENGINE)
}

/// A venue's held prices and their journal, as one file.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Held {
    #[serde(default)]
    overrides: Overrides,
    #[serde(default)]
    journal: VecDeque<JournalEntry>,
}

/// Where a venue's price plane keeps what a scenario holds: one file of the
/// overrides and the journal, written one at a time (the live values are
/// never written: a stale file would read as fresh data).
pub struct PlaneFile {
    path: Option<PathBuf>,
    what: &'static str,
    /// Where a file written before the plane had one file kept its journal
    /// (the overrides then stood alone at `path`).
    legacy_journal: Option<PathBuf>,
    serial: Mutex<()>,
}

impl PlaneFile {
    /// The file at `path` (`None`: nothing persists), named `what` in faults.
    #[must_use]
    pub fn new(path: Option<PathBuf>, what: &'static str) -> Self {
        Self {
            path,
            what,
            legacy_journal: None,
            serial: Mutex::new(()),
        }
    }

    /// Read a file written in the older two-file layout: the overrides alone
    /// at `path`, the journal at `journal`. The next write is the one file.
    #[must_use]
    pub fn reading_legacy_journal(mut self, journal: PathBuf) -> Self {
        self.legacy_journal = Some(journal);
        self
    }

    /// The plane resuming what the file holds (an empty plane when it is
    /// absent).
    pub fn load(&self) -> Result<PricePlane> {
        let Some(path) = &self.path else {
            return Ok(PricePlane::default());
        };
        let document = store::load::<serde_json::Value>(path, self.what)?;
        let one_file = document
            .as_ref()
            .and_then(serde_json::Value::as_object)
            .is_some_and(|map| map.contains_key("overrides") || map.contains_key("journal"));
        let corrupt = |source| Error::Corrupt {
            what: self.what,
            path: path.clone(),
            source,
        };
        let held = match (document, &self.legacy_journal) {
            (Some(document), _) if one_file => serde_json::from_value::<Held>(document).map_err(corrupt)?,
            (document, Some(journal)) => Held {
                overrides: document.map(serde_json::from_value).transpose().map_err(corrupt)?.unwrap_or_default(),
                journal: store::load(journal, self.what)?.unwrap_or_default(),
            },
            (document, None) => document.map(serde_json::from_value).transpose().map_err(corrupt)?.unwrap_or_default(),
        };
        Ok(PricePlane::new(held.overrides, held.journal))
    }

    /// Write the plane's overrides and journal. The snapshot and the write
    /// are one critical section: two writers racing must not let an older
    /// snapshot land last.
    pub fn persist(&self, plane: &PricePlane) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let _serial = self.serial.lock().unwrap_or_else(PoisonError::into_inner);
        let held = Held {
            overrides: plane.overrides(),
            journal: plane.journal().into(),
        };
        store::save(path, &held, self.what)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The plainest rules: the store does not read them.
    fn rules() -> Rules {
        use diorama_market::rules::{
            Admission, DeployerScale, FeeSchedule, FundingRule, Ladder, MarginSchedule, OrderRules,
            Rates, TransferRule,
        };
        let zero = Rates {
            taker: 0.into(),
            maker: 0.into(),
        };
        Rules {
            margin: MarginSchedule::Fractions,
            transfer: TransferRule::Initial,
            ladder: Ladder {
                rungs: Vec::new(),
                retry_after_ms: 0,
            },
            fees: FeeSchedule {
                perp: zero,
                spot: zero,
                deployer: DeployerScale::Flat,
                builder_cap: 0,
            },
            orders: OrderRules {
                minimum: None,
                oracle_band: None,
                max_value: None,
            },
            pre_liquidation: false,
            funding: FundingRule::hourly(),
            admission: Admission::NONE,
            nonces: diorama_market::signer::NonceRule::Sequential,
            cash: diorama_market::rules::Cash::Exact,
        }
    }

    /// The cursor lands in the engine's own write and resumes with it; a
    /// file written while the engine held it (`bridge_cursor`) reads the
    /// same, and the engine's state round-trips beside it.
    #[test]
    fn the_cursor_is_written_with_the_engine_and_an_old_file_reads() {
        let dir = std::env::temp_dir().join(format!("diorama-venue-store-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sim.json");
        let engine = open_engine(Some(path.clone()), (16, rules()), || 1, |_| {}).unwrap();
        engine.sim.with_account(diorama_market::id::AccountId::Index(7), |a| a.credit_perp("", 5.into(), "t")).unwrap();
        engine.cursor.set(4242);
        engine.sim.mark_dirty().unwrap();
        let resumed = open_engine(Some(path.clone()), (16, rules()), || 1, |_| {}).unwrap();
        assert_eq!(resumed.cursor.get(), 4242);
        assert!(resumed.sim.account(diorama_market::id::AccountId::Index(7)).unwrap().is_some());
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, text.replace("\"chain_cursor\"", "\"bridge_cursor\"")).unwrap();
        let old = open_engine(Some(path), (16, rules()), || 1, |_| {}).unwrap();
        assert_eq!(old.cursor.get(), 4242, "the engine's old key");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A plane written in the two-file layout (the overrides alone, the
    /// journal beside them) reads whole, and the next write is the one file,
    /// which reads back without the old journal file.
    #[test]
    fn a_two_file_plane_reads_and_is_rewritten_as_one() {
        use diorama_market::hold::Hold;
        use diorama_market::plane::PriceOverride;
        let dir = std::env::temp_dir().join(format!("diorama-plane-file-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (path, journal) = (dir.join("feed.json"), dir.join("scenario-journal.json"));
        let plane = PricePlane::default();
        let price = PriceOverride { mark: 80.into(), oracle: 80.into() };
        let entry = plane.hold_price("ETH", price, Hold::owned("test", 1), 1);
        let entries = plane.record(entry);
        store::save(&path, &plane.overrides(), "old overrides").unwrap();
        store::save(&journal, &entries, "old journal").unwrap();
        let file = PlaneFile::new(Some(path.clone()), "plane").reading_legacy_journal(journal.clone());
        let read = file.load().unwrap();
        assert_eq!((read.overrides(), read.journal().len()), (plane.overrides(), 1));
        file.persist(&read).unwrap();
        std::fs::remove_file(&journal).unwrap();
        let again = PlaneFile::new(Some(path), "plane").load().unwrap();
        assert_eq!((again.overrides(), again.journal().len()), (plane.overrides(), 1));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Law: a venue's stop ends every task it started before it saves, and
    /// saves once: nothing the tasks do lands after the save.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stop_ends_every_task_before_its_one_save() {
        use std::sync::atomic::AtomicUsize;
        let ticks = Arc::new(AtomicUsize::new(0));
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..3 {
            let ticks = ticks.clone();
            tasks.spawn(async move {
                loop {
                    ticks.fetch_add(1, Ordering::Relaxed);
                    tokio::task::yield_now().await;
                }
            });
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        let saves = AtomicUsize::new(0);
        let mut at_save = 0;
        stop_then_save(tasks, "test", || {
            saves.fetch_add(1, Ordering::Relaxed);
            at_save = ticks.load(Ordering::Relaxed);
            Ok::<(), ()>(())
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(saves.load(Ordering::Relaxed), 1);
        assert!(at_save > 0);
        assert_eq!(ticks.load(Ordering::Relaxed), at_save, "no task ran after the save");
    }
}
