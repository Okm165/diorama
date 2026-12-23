//! The venue's candle intervals and the key of one candle stream. The
//! follower carries a `(coin, interval)` stream while its `candleSnapshot`
//! series is read (`super::series`), as [`super::relay::Stream::Candle`]
//! beside the books and contexts, spent from the upstream IP's meter like
//! every other stream's (`diorama_follow::stream`). Pure.

/// One upstream candle stream: the venue's coin and interval.
pub(crate) type Key = (String, String);

/// The length in milliseconds of a candle interval the venue lists
/// (`1m` to `1M`, its subscription and info pages, read 2026-12-13); `None`
/// for any other. A month is counted at its shortest, 28 days: the most
/// candles a window can hold is what a caller bounds with it. Pure.
pub(crate) fn interval_ms(interval: &str) -> Option<u64> {
    const MINUTE: u64 = 60_000;
    const DAY: u64 = 1_440 * MINUTE;
    Some(match interval {
        "1m" => MINUTE,
        "3m" => 3 * MINUTE,
        "5m" => 5 * MINUTE,
        "15m" => 15 * MINUTE,
        "30m" => 30 * MINUTE,
        "1h" => 60 * MINUTE,
        "2h" => 120 * MINUTE,
        "4h" => 240 * MINUTE,
        "8h" => 480 * MINUTE,
        "12h" => 720 * MINUTE,
        "1d" => DAY,
        "3d" => 3 * DAY,
        "1w" => 7 * DAY,
        "1M" => 28 * DAY,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The venue's fourteen intervals, each with its length; nothing else.
    #[test]
    fn the_listed_intervals_have_a_length_and_no_other_does() {
        let listed = ["1m", "3m", "5m", "15m", "30m", "1h", "2h", "4h", "8h", "12h", "1d", "3d", "1w", "1M"];
        let lengths: Vec<u64> = listed.iter().map(|i| interval_ms(i).unwrap()).collect();
        assert!(lengths.windows(2).all(|pair| pair[0] < pair[1]), "in the venue's order, each longer than the last");
        assert_eq!((lengths[0], lengths[5], lengths[10]), (60_000, 3_600_000, 86_400_000));
        for other in ["2m", "1s", "", "1mo", "1H"] {
            assert_eq!(interval_ms(other), None, "{other}");
        }
    }
}
