//! Decimal text as the engine persists and serves it: at most nine
//! fractional digits (nano granularity), trailing zeros trimmed, a whole
//! number with its `.0` (`"64891.0"`, `"0.0"`). The engine's arithmetic keeps
//! wide scales (`45.9053659690`); a formatting artifact must not read as a
//! malformed value to a consumer that refuses more than nine fraction digits.
//! Hyperliquid's wire is this text (measured on every info answer and
//! websocket channel).
use rust_decimal::Decimal;
use serde::Serializer;

/// The venue's decimal text, for payloads built as JSON values: trailing
/// zeros trimmed and a whole number always carrying `.0` (measured on every
/// real info answer and websocket channel, compressed ones included: a
/// price is `"64891.0"`, a zero `"0.0"`, and never a bare `"64891"`).
pub fn text(value: &Decimal) -> String {
    whole_with_point(served(*value).normalize().to_string())
}

/// The number the wire carries for `value`: nine fractional digits. A
/// figure the venue derives from served terms is summed from these, so it
/// closes over what a reader is given.
pub fn served(value: Decimal) -> Decimal {
    value.round_dp(9)
}

/// A whole number's `.0`: the venue prints every decimal with a point.
pub fn whole_with_point(text: String) -> String {
    if text.contains('.') {
        text
    } else {
        format!("{text}.0")
    }
}

pub fn serialize<S: Serializer>(value: &Decimal, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&text(value))
}

/// An optional decimal (`null` when absent; pair with `skip_serializing_if`
/// where the key is omitted instead).
pub fn serialize_opt<S: Serializer>(
    value: &Option<Decimal>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match value {
        Some(v) => serialize(v, serializer),
        None => serializer.serialize_none(),
    }
}

/// A pair of decimals (`maxTradeSzs`, `availableToTrade`).
pub fn serialize_pair<S: Serializer>(
    value: &[Decimal; 2],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeSeq;
    let mut seq = serializer.serialize_seq(Some(2))?;
    for v in value {
        seq.serialize_element(&text(v))?;
    }
    seq.end()
}

/// An optional pair (`impactPxs`).
pub fn serialize_opt_pair<S: Serializer>(
    value: &Option<[Decimal; 2]>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match value {
        Some(v) => serialize_pair(v, serializer),
        None => serializer.serialize_none(),
    }
}
