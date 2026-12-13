//! The venue's candles held by the mirror, for `candleSnapshot` (QA F8).
//!
//! Every `candleSnapshot` window was one relayed read of the venue, keyed
//! on its exact body. A chart asks a new window on every load, so the reads
//! never shared an answer, and a burst of about 24 spent the relays' share of
//! the IP's minute: the 25th and the market reads behind it
//! (`spotMetaAndAssetCtxs`) answered 429 for a minute.
//!
//! Here each `(coin, interval)` a client reads is one series: the venue's own
//! candle objects by open time, as text. It is filled by one relayed read
//! when a window reaches past it, and kept current by the venue's candle
//! stream, which the follower carries while the series is read
//! ([`CandleSeries::wanted`]; a stream costs no REST weight). Every window
//! inside a held series is answered from it, at no cost to the venue.
//!
//! A window is answered exactly as the venue answers it (recorded
//! 2026-12-13, BTC at `1m`, `fixtures/candles_btc_1m_*.json`): the candles
//! whose close `T` is at or after the window's start and whose open `t` is
//! at or before its end, oldest first, each the venue's own object, joined as
//! the venue joins them; a window starting mid-candle includes that candle.
//! The venue serves only its most recent 5,000 candles, so a series keeps at
//! most those. Pure: no IO and no clock.
use super::candles::Key;
use serde_json::value::RawValue;
use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

/// The most candles the venue serves of one coin and interval ("only the
/// most recent 5000 candles are available", its info page).
pub(crate) const MAX_CANDLES: usize = 5_000;

/// How long a series stays wanted after its last read: the follower carries
/// its stream that long, so a chart that reloads finds it current.
pub(crate) const KEEP_MS: u64 = 10 * 60_000;

/// One candle as the venue writes it: its open and close times, and its text.
#[derive(serde::Deserialize)]
struct Times {
    t: u64,
    #[serde(rename = "T")]
    close: u64,
}

#[derive(Default)]
struct Series {
    /// Open time -> (close time, the venue's object text).
    bars: BTreeMap<u64, (u64, String)>,
    /// The start of the earliest window the series answers whole.
    from: u64,
    /// When the venue last told it something: its fill, or a stream frame.
    refreshed_ms: u64,
    /// When a client last read it.
    read_ms: u64,
}

/// The series clients read, one per `(coin, interval)`.
#[derive(Default)]
pub(crate) struct CandleSeries {
    series: Mutex<BTreeMap<Key, Series>>,
}

/// A window's answer from a series: the body, and when the venue last told
/// the series something (the answer's age).
pub(crate) struct Window {
    pub body: String,
    pub refreshed_ms: u64,
}

impl CandleSeries {
    fn lock(&self) -> MutexGuard<'_, BTreeMap<Key, Series>> {
        self.series.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The window `[start, end]` of `key` as the venue answers it, when the
    /// series holds it whole (`from <= start`) and the venue told it
    /// something within `fresh_ms` of `now_ms`; records the read either way.
    pub(crate) fn window(&self, key: &Key, (start, end): (u64, u64), now_ms: u64, fresh_ms: u64) -> Option<Window> {
        let mut all = self.lock();
        let series = all.entry(key.clone()).or_default();
        series.read_ms = now_ms;
        let held = !series.bars.is_empty() || series.refreshed_ms > 0;
        if !held || series.from > start || now_ms.saturating_sub(series.refreshed_ms) >= fresh_ms {
            return None;
        }
        Some(Window { body: slice(&series.bars, start, end), refreshed_ms: series.refreshed_ms })
    }

    /// Fold the venue's answer to the window `[from, to]` (a JSON array of
    /// candle objects) read at `now_ms`: its candles replace the series'
    /// in that window, and the series answers whole from `min(from, its
    /// earlier from)` when the two meet. Returns whether the answer was a
    /// candle array.
    pub(crate) fn fill(&self, key: &Key, (from, to): (u64, u64), answer: &[u8], now_ms: u64) -> bool {
        let Ok(bars) = serde_json::from_slice::<Vec<Box<RawValue>>>(answer) else {
            return false;
        };
        let mut parsed = Vec::with_capacity(bars.len());
        for bar in bars {
            let Ok(times) = serde_json::from_str::<Times>(bar.get()) else {
                return false;
            };
            parsed.push((times, bar.get().to_string()));
        }
        let mut all = self.lock();
        let series = all.entry(key.clone()).or_default();
        // A fill that leaves a gap before the held candles cannot vouch for
        // the gap: the series restarts from the fill.
        let meets = !series.bars.is_empty() && series.from <= to;
        if !meets {
            series.bars.clear();
        }
        series.bars.retain(|t, (close, _)| *close < from || *t > to);
        for (times, text) in parsed {
            series.bars.insert(times.t, (times.close, text));
        }
        series.from = if meets { series.from.min(from) } else { from };
        trim(series);
        series.refreshed_ms = now_ms;
        true
    }

    /// Fold one frame of the venue's candle stream (its whole message,
    /// `{"channel":"candle","data":{...}}`) for a series a client reads: the
    /// candle it carries replaces the one of its open time.
    pub(crate) fn stream(&self, key: &Key, frame: &str, now_ms: u64) {
        #[derive(serde::Deserialize)]
        struct Message<'a> {
            #[serde(borrow)]
            data: &'a RawValue,
        }
        let Ok(message) = serde_json::from_str::<Message<'_>>(frame) else {
            return;
        };
        let Ok(times) = serde_json::from_str::<Times>(message.data.get()) else {
            return;
        };
        let mut all = self.lock();
        let Some(series) = all.get_mut(key).filter(|series| !series.bars.is_empty()) else {
            return;
        };
        series.bars.insert(times.t, (times.close, message.data.get().to_string()));
        trim(series);
        series.refreshed_ms = now_ms;
    }

    /// The series a client read within [`KEEP_MS`]: the streams the follower
    /// carries for them. The others are dropped here.
    pub(crate) fn wanted(&self, now_ms: u64) -> Vec<Key> {
        let mut all = self.lock();
        all.retain(|_, series| now_ms.saturating_sub(series.read_ms) < KEEP_MS);
        all.keys().cloned().collect()
    }
}

/// The candles of `[start, end]` (close at or after the start, open at or
/// before the end), oldest first, as the venue's array. Pure.
fn slice(bars: &BTreeMap<u64, (u64, String)>, start: u64, end: u64) -> String {
    let texts: Vec<&str> = bars
        .range(..=end)
        .filter(|(_, (close, _))| *close >= start)
        .map(|(_, (_, text))| text.as_str())
        .collect();
    format!("[{}]", texts.join(","))
}

/// Keep the newest [`MAX_CANDLES`]; the series then answers whole from the
/// oldest it keeps.
fn trim(series: &mut Series) {
    while series.bars.len() > MAX_CANDLES {
        series.bars.pop_first();
        if let Some((t, _)) = series.bars.first_key_value() {
            series.from = series.from.max(*t);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// BTC at `1m`, 2026-12-13 12:00-12:19Z: the venue's answer for the
    /// whole window, for 12:05-12:09 and for 12:05:30-12:09:30 (a window
    /// starting and ending mid-candle).
    const WINDOW: &str = include_str!("../../fixtures/candles_btc_1m_window.json");
    const SUB: &str = include_str!("../../fixtures/candles_btc_1m_sub.json");
    const MID: &str = include_str!("../../fixtures/candles_btc_1m_mid.json");
    const T0: u64 = 1_797_170_400_000;
    const MIN: u64 = 60_000;

    fn key() -> Key {
        ("BTC".to_string(), "1m".to_string())
    }

    /// Law: a series filled with the venue's answer for a window answers
    /// every window inside it byte for byte as the venue does (the recorded
    /// sub-windows, the mid-candle one included), and nothing it does not
    /// hold whole or has not heard of within its freshness.
    #[test]
    fn a_held_window_is_the_venues_answer_byte_for_byte() {
        let series = CandleSeries::default();
        let now = T0 + 20 * MIN;
        assert!(series.window(&key(), (T0, T0 + 19 * MIN), now, MIN).is_none(), "nothing held yet");
        assert!(series.fill(&key(), (T0, T0 + 19 * MIN), WINDOW.as_bytes(), now));
        let at = |start, end| series.window(&key(), (start, end), now, MIN).map(|w| w.body);
        assert_eq!(at(T0, T0 + 19 * MIN).as_deref(), Some(WINDOW.trim()));
        assert_eq!(at(T0 + 5 * MIN, T0 + 9 * MIN).as_deref(), Some(SUB.trim()));
        assert_eq!(at(T0 + 5 * MIN + 30_000, T0 + 9 * MIN + 30_000).as_deref(), Some(MID.trim()));
        assert!(at(T0 - MIN, T0 + 5 * MIN).is_none(), "a window older than the series is a new read");
        assert!(series.window(&key(), (T0, T0 + MIN), now + MIN, MIN).is_none(), "nothing heard within its freshness");
    }

    /// The venue's stream keeps a held series current: a frame replaces the
    /// candle of its open time (or adds the next) and refreshes the series;
    /// a frame for a series nobody holds is dropped.
    #[test]
    fn a_stream_frame_keeps_the_series_current() {
        let series = CandleSeries::default();
        let now = T0 + 20 * MIN;
        series.fill(&key(), (T0, T0 + 19 * MIN), WINDOW.as_bytes(), now);
        let next = r#"{"t":1797171600000,"T":1797171659999,"s":"BTC","i":"1m","o":"1.0","c":"2.0","h":"2.0","l":"1.0","v":"0.1","n":1}"#;
        series.stream(&key(), &format!(r#"{{"channel":"candle","data":{next}}}"#), now + 2 * MIN);
        let window = series.window(&key(), (T0 + 20 * MIN, T0 + 21 * MIN), now + 2 * MIN + 1_000, MIN).unwrap();
        assert_eq!(window.body, format!("[{next}]"));
        assert_eq!(window.refreshed_ms, now + 2 * MIN);
        let other = ("ETH".to_string(), "1m".to_string());
        series.stream(&other, &format!(r#"{{"channel":"candle","data":{next}}}"#), now);
        assert!(series.window(&other, (T0, T0 + MIN), now, MIN).is_none());
    }

    /// A series is wanted upstream while read within KEEP_MS; then dropped.
    #[test]
    fn a_series_is_carried_while_read() {
        let series = CandleSeries::default();
        series.window(&key(), (T0, T0 + MIN), T0, MIN);
        assert_eq!(series.wanted(T0 + KEEP_MS - 1), [key()]);
        assert!(series.wanted(T0 + KEEP_MS).is_empty());
    }

    /// At most the venue's 5,000 newest candles; the series then answers
    /// whole only from the oldest it keeps.
    #[test]
    fn a_series_keeps_the_venues_newest_five_thousand() {
        let bars: Vec<String> = (0..5_010u64)
            .map(|i| format!(r#"{{"t":{},"T":{},"s":"BTC","i":"1m"}}"#, i * MIN, i * MIN + MIN - 1))
            .collect();
        let series = CandleSeries::default();
        let now = 5_010 * MIN;
        series.fill(&key(), (0, now), format!("[{}]", bars.join(",")).as_bytes(), now);
        assert!(series.window(&key(), (0, now), now, MIN).is_none(), "the oldest ten are not held");
        let held = series.window(&key(), (10 * MIN, now), now, MIN).unwrap();
        assert_eq!(serde_json::from_str::<Vec<serde_json::Value>>(&held.body).unwrap().len(), 5_000);
    }
}
