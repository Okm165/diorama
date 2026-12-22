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
/// The cursor's key in the engine file.
const CURSOR: &str = "chain_cursor";
/// The key the cursor was written under while the engine held it: no engine
/// file since epoch a7def46 carries it (audit X4 item 9).
const RETIRED: store::Retired = store::Retired {
    keys: &["bridge_cursor"],
    since: "the cursor moved beside the engine (epoch a7def46 wrote none)",
};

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
    let Some(mut document) = store::load_current::<serde_json::Map<String, serde_json::Value>>(path, ENGINE, RETIRED)? else {
        return Ok((SimState::default(), 0));
    };
    let cursor = document.remove(CURSOR).and_then(|value| value.as_u64()).unwrap_or_default();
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
    serial: Mutex<()>,
}

impl PlaneFile {
    /// The file at `path` (`None`: nothing persists), named `what` in faults.
    #[must_use]
    pub fn new(path: Option<PathBuf>, what: &'static str) -> Self {
        Self {
            path,
            what,
            serial: Mutex::new(()),
        }
    }

    /// The plane resuming what the file holds (an empty plane when it is
    /// absent). A file in the two-file layout (the overrides alone, without
    /// `overrides` or `journal`: every write since the one file names both)
    /// is refused by name, never read as an empty plane (audit X4 item 9).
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
        let held = match document {
            None => Held::default(),
            Some(_) if !one_file => {
                return Err(Error::RetiredLayout {
                    what: self.what,
                    path: path.clone(),
                    layout: "the two-file layout's overrides alone",
                    retired: "the plane's one file (epoch a7def46 wrote none)",
                })
            }
            Some(document) => serde_json::from_value::<Held>(document).map_err(corrupt)?,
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

    /// The cursor lands in the engine's own write and resumes with it, and the
    /// engine's state round-trips beside it (a file in the cursor's old key is
    /// refused: `a_venue_file_in_a_retired_shape_is_refused_by_name`).
    #[test]
    fn the_cursor_is_written_with_the_engine() {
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
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Law (audit X4 item 9: the two-file plane layout and the engine file's
    /// `bridge_cursor` are no longer read): a plane file holding the overrides
    /// alone is refused by name, never read as an empty plane; one written by
    /// today's writer, even empty, reads back; an engine file still carrying
    /// `bridge_cursor` is refused by name. Mutation: the deletion with no
    /// refusal reads both as empty state.
    #[test]
    fn a_venue_file_in_a_retired_shape_is_refused_by_name() {
        use diorama_market::hold::Hold;
        use diorama_market::plane::PriceOverride;
        let dir = crate::test_dir("retired-venue");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("feed.json");
        let plane = PricePlane::default();
        let price = PriceOverride { mark: 80.into(), oracle: 80.into() };
        plane.record(plane.hold_price("ETH", price, Hold::owned("test", 1), 1));
        store::save(&path, &plane.overrides(), "old overrides").unwrap();
        let file = PlaneFile::new(Some(path.clone()), "plane");
        assert!(matches!(file.load(), Err(Error::RetiredLayout { .. })), "the overrides alone are refused");
        store::save(&path, &serde_json::json!({}), "old, empty").unwrap();
        assert!(matches!(file.load(), Err(Error::RetiredLayout { .. })), "an empty old file too");
        file.persist(&PricePlane::default()).unwrap();
        assert_eq!(file.load().unwrap().journal().len(), 0, "today's empty plane reads back");
        file.persist(&plane).unwrap();
        assert_eq!(file.load().unwrap().overrides(), plane.overrides(), "and a held one");
        let engine = dir.join("engine.json");
        store::save(&engine, &serde_json::json!({"bridge_cursor": 7}), "old engine").unwrap();
        assert!(matches!(read_engine(&engine), Err(Error::Retired { key: "bridge_cursor", .. })));
        store::save(&engine, &serde_json::json!({"chain_cursor": 7}), "engine").unwrap();
        assert_eq!(read_engine(&engine).unwrap().1, 7, "today's cursor reads");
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
