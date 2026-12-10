//! The mirror moment: a venue's live values shown as of the moment the
//! followed chains have applied, never newer.
//!
//! Why this exists
//! ---------------
//! A mirror's chains follow their sources some blocks behind (the Ethereum
//! fork about two blocks, 27-31 s measured 2026-12-10), while a venue sim
//! follows its real venue within seconds. A consumer comparing a chain's
//! oracle with a venue's mark then compared two moments about 30 s apart, a
//! gap a real deployment never shows: 2026-12-10 13:31-13:33Z the fork's Aave
//! ETH oracle stood 1 % from the Hyperliquid sim's mark 27 s longer than it
//! did on mainnet.
//!
//! What it does
//! ------------
//! Under a hold, every live write the venue's source makes waits in a queue
//! under the second it was observed, and the writes observed before the
//! mirror moment are released in their order. The moment is the oldest
//! applied source-block time across the followed chains (the venue process's
//! clock reads each chain engine's `/applied`); it never moves back, and with
//! no moment yet nothing is released.
//!
//! - Held: the real venue's live values (quotes with their funding samples,
//!   books and their confirmations, mids, evictions).
//! - Not held: a scenario's owned values and everything the sim does itself
//!   (fills, orders, accounts): those are the mirror's own.
//! - A released write is stamped with the instant of its release, when it
//!   becomes visible: its freshness (the plane's tradable window) counts from
//!   then, and the venue's documents are stamped when served. A moment that
//!   stops (a chain down) stops the release, and the live values age into
//!   staleness as a stopped source's would.
//! - Within one second, a newer quote or book of a coin replaces the queued
//!   one (no moment falls between them: moments are whole seconds), unless a
//!   write touching that coin came in between; order is kept then. A queue
//!   older than [`MAX_HELD_SECONDS`] drops its oldest seconds, counted.
//!
//! Real deployments have no hold: it exists only where a venue unit names its
//! clock (`[venue] clock`).
use crate::book::Book;
use crate::plane::Quote;
use rust_decimal::Decimal;
use std::collections::BTreeMap;

/// The oldest second a stopped moment keeps queued: an hour of the source's
/// writes. Older seconds are dropped (and counted), the values they carried
/// never shown.
pub const MAX_HELD_SECONDS: usize = 3_600;

/// One live write of the venue's source, as it waits for the moment.
#[derive(Debug, Clone)]
pub enum LiveWrite {
    /// An instrument's quote (its funding sample with it).
    Quote(String, Quote),
    /// A live book.
    Book(Book),
    /// The mids.
    Mids(BTreeMap<String, Decimal>),
    /// The source's stream is live for these coins' books.
    Confirm(Vec<String>),
    /// A coin's cached book is dropped.
    Evict(String),
}

impl LiveWrite {
    /// Whether `self` and `other` touch one coin's served values (so their
    /// order matters). Pure.
    fn touches(&self, other: &LiveWrite) -> bool {
        use LiveWrite::{Book, Confirm, Evict, Mids, Quote};
        match (self, other) {
            (Mids(_), Mids(_)) => true,
            (Quote(a, _), Quote(b, _)) => a == b,
            (Book(a), Book(b)) => a.coin == b.coin,
            (Book(a), Evict(c)) | (Evict(c), Book(a)) => &a.coin == c,
            (Book(a), Confirm(cs)) | (Confirm(cs), Book(a)) => cs.contains(&a.coin),
            (Evict(a), Evict(b)) => a == b,
            (Confirm(a), Confirm(b)) => a.iter().any(|c| b.contains(c)),
            (Evict(c), Confirm(cs)) | (Confirm(cs), Evict(c)) => cs.contains(c),
            _ => false,
        }
    }

    /// Whether `later`, in the same second, makes `self` unseen: a newer
    /// value of the same kind for the same coin (or newer mids). Pure.
    fn replaced_by(&self, later: &LiveWrite) -> bool {
        use LiveWrite::{Book, Mids, Quote};
        match (self, later) {
            (Quote(a, _), Quote(b, _)) => a == b,
            (Book(a), Book(b)) => a.coin == b.coin,
            (Mids(_), Mids(_)) => true,
            _ => false,
        }
    }
}

/// The held writes and the moment they are released against.
#[derive(Debug, Default)]
pub struct LiveHold {
    moment_ms: Option<u64>,
    /// The writes by the second they were observed, in order within it.
    seconds: BTreeMap<u64, Vec<LiveWrite>>,
    queued: usize,
    dropped: u64,
    /// The newest observation queued (a write that carries no instant of its
    /// own, an eviction, waits behind it).
    last_observed_ms: u64,
}

impl LiveHold {
    /// Queue a write observed at `observed_ms`. Pure.
    pub fn push(&mut self, observed_ms: u64, write: LiveWrite) {
        self.last_observed_ms = self.last_observed_ms.max(observed_ms);
        let bucket = self.seconds.entry(observed_ms / 1000).or_default();
        match bucket.iter().rposition(|queued| queued.touches(&write)) {
            Some(at) if bucket[at].replaced_by(&write) => bucket[at] = write,
            _ => {
                bucket.push(write);
                self.queued += 1;
            }
        }
        while self.seconds.len() > MAX_HELD_SECONDS {
            if let Some((_, oldest)) = self.seconds.pop_first() {
                self.queued -= oldest.len();
                self.dropped += oldest.len() as u64;
            }
        }
    }

    /// Move the moment to `moment_ms` (never back) and take, in their order,
    /// the writes of every second wholly before it: a write of the moment's
    /// own second may be newer than the moment, so it waits. Pure.
    pub fn release(&mut self, moment_ms: u64) -> Vec<LiveWrite> {
        let moment = self.moment_ms.map_or(moment_ms, |was| was.max(moment_ms));
        self.moment_ms = Some(moment);
        let later = self.seconds.split_off(&(moment / 1000));
        let due = std::mem::replace(&mut self.seconds, later);
        let writes: Vec<LiveWrite> = due.into_values().flatten().collect();
        self.queued -= writes.len();
        writes
    }

    /// The moment in force (`None`: none yet, nothing released).
    #[must_use]
    pub fn moment_ms(&self) -> Option<u64> {
        self.moment_ms
    }

    /// The newest observation queued (0: none yet).
    #[must_use]
    pub fn last_observed_ms(&self) -> u64 {
        self.last_observed_ms
    }

    /// Writes waiting, and writes dropped since the hold began.
    #[must_use]
    pub fn backlog(&self) -> (usize, u64) {
        (self.queued, self.dropped)
    }
}

#[cfg(test)]
#[path = "moment_tests.rs"]
mod tests;
