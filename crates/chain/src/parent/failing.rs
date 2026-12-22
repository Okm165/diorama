//! A diff apply that fails and is retried, said by how long it lasts.
//!
//! Decided 22 Dec 2026 (ORCH, from the 02:35:49Z ERROR on diorama-mainnet: anvil-t refused two cold
//! reads while its fork source rolled, and the next step, a second later, applied the block): a failure
//! the next steps clear is a WARN, said once, and an INFO when it clears, with how many attempts it took
//! and how long; the attempts between are DEBUG; a block that has failed for [`STUCK`] is an ERROR, said
//! once. Rejected: an ERROR at every failure (the line before; a roll of the fork source paged as a
//! fault). Wrong if a failure that clears within [`STUCK`] still loses something: then it is said at
//! once, by the step that loses it.

use std::time::{Duration, Instant};

/// How long one block may keep failing before it is said at ERROR: five of the source's 12 s blocks.
/// A fork source's roll refused reads for about 6 s (22 Dec 2026, 02:35:43-49Z); an anvil's clean
/// restart holds the engine (its `/admin/pause`), so its steps do not fail.
pub(crate) const STUCK: Duration = Duration::from_secs(60);

/// What a failed attempt says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Say {
    /// The block's first failure.
    Warn,
    /// A later attempt, before [`STUCK`] or after the ERROR was said.
    Quiet,
    /// The block has failed for [`STUCK`]: how many attempts, for how long.
    Stuck { attempts: u32, failing: Duration },
}

/// A block that cleared after failing: how many attempts failed, and for how long.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Cleared {
    pub block: u64,
    pub attempts: u32,
    pub lasted: Duration,
}

/// The block now failing, if one is.
#[derive(Debug, Default)]
pub(crate) struct Failing {
    run: Option<Run>,
}

#[derive(Clone, Copy, Debug)]
struct Run {
    block: u64,
    since: Instant,
    attempts: u32,
    said: bool,
}

impl Failing {
    /// `block`'s step failed at `now`: what to say of it.
    pub(crate) fn failed(&mut self, block: u64, now: Instant) -> Say {
        match &mut self.run {
            Some(run) if run.block == block => {
                run.attempts += 1;
                let failing = now.saturating_duration_since(run.since);
                if run.said || failing < STUCK {
                    return Say::Quiet;
                }
                run.said = true;
                Say::Stuck { attempts: run.attempts, failing }
            }
            _ => {
                self.run = Some(Run { block, since: now, attempts: 1, said: false });
                Say::Warn
            }
        }
    }

    /// A step applied at `now`: the failing block it cleared, if one was failing.
    pub(crate) fn applied(&mut self, now: Instant) -> Option<Cleared> {
        let run = self.run.take()?;
        Some(Cleared { block: run.block, attempts: run.attempts, lasted: now.saturating_duration_since(run.since) })
    }
}

#[cfg(test)]
mod tests {
    use super::{Cleared, Failing, STUCK, Say};
    use std::time::Duration;

    /// Law (ORCH, 22 Dec 2026, from the 02:35:49Z ERROR that a second's retry cleared): a failure the
    /// next attempt clears is one WARN and then one end line naming its attempts and how long it
    /// lasted, never an ERROR; a block failing for `STUCK` is one ERROR, and its attempts after it are
    /// quiet. Mutation: every failure an ERROR (the line before) is red at the first assertion.
    #[test]
    fn a_failure_that_clears_is_a_warning_and_one_that_does_not_an_error() {
        let t0 = std::time::Instant::now();
        let at = |secs: u64| t0 + Duration::from_secs(secs);
        let mut failing = Failing::default();
        assert_eq!(failing.failed(26_682_983, at(0)), Say::Warn, "the first failure");
        assert_eq!(failing.failed(26_682_983, at(1)), Say::Quiet, "a retry before STUCK");
        let cleared = Cleared { block: 26_682_983, attempts: 2, lasted: Duration::from_secs(2) };
        assert_eq!(failing.applied(at(2)), Some(cleared), "the end line");
        assert_eq!(failing.applied(at(3)), None, "said once");

        let mut failing = Failing::default();
        assert_eq!(failing.failed(7, at(0)), Say::Warn);
        assert_eq!(failing.failed(7, at(30)), Say::Quiet);
        assert_eq!(failing.failed(7, at(60)), Say::Stuck { attempts: 3, failing: STUCK }, "failing for STUCK");
        assert_eq!(failing.failed(7, at(61)), Say::Quiet, "the ERROR said once");
        assert_eq!(failing.applied(at(62)).map(|c| c.attempts), Some(4));
        assert_eq!(failing.failed(8, at(63)), Say::Warn, "a new failure is a new run");
    }
}
