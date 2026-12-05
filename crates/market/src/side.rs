//! The trading vocabulary every venue shares: the side an order takes and
//! the direction a position holds.
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// Which way an order goes: the sim's own vocabulary. The wire keeps the
/// venue's `is_buy` boolean (what the consumer sends); [`Side::of`] is the one
/// conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Buy,
    Sell,
}

impl<'de> Deserialize<'de> for Side {
    /// Reads both spellings: the wire's `is_buy` flag — the compact payloads
    /// and the pre-enum state files — and the enum's own snake_case name.
    /// A persisted state outlives a code change; the deserializer migrates it.
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Wire {
            Flag(bool),
            Named(String),
        }
        match Wire::deserialize(deserializer)? {
            Wire::Flag(true) => Ok(Side::Buy),
            Wire::Flag(false) => Ok(Side::Sell),
            Wire::Named(name) => match name.as_str() {
                "buy" => Ok(Side::Buy),
                "sell" => Ok(Side::Sell),
                other => Err(serde::de::Error::custom(format!("unknown side {other:?}"))),
            },
        }
    }
}

impl Side {
    /// The wire's `is_buy` flag, converted once at the boundary.
    pub fn of(is_buy: bool) -> Self {
        if is_buy {
            Side::Buy
        } else {
            Side::Sell
        }
    }

    /// The wire's `is_buy` flag (the venue's own shape).
    pub fn is_buy(self) -> bool {
        matches!(self, Side::Buy)
    }

    /// The opposite side (a close takes the side the position does not hold).
    pub fn flip(self) -> Self {
        match self {
            Side::Buy => Side::Sell,
            Side::Sell => Side::Buy,
        }
    }

    /// The sign a fill of this side carries on the position (+1 buy, -1 sell).
    pub fn sign(self) -> Decimal {
        match self {
            Side::Buy => Decimal::ONE,
            Side::Sell => -Decimal::ONE,
        }
    }

    /// The book side index the served depth uses: bids 0, asks 1 (the venue's
    /// own l2Book order) — a buy consumes the asks, a sell the bids.
    pub fn book_index(self) -> usize {
        match self {
            Side::Buy => 1,
            Side::Sell => 0,
        }
    }
}

/// Which way a position is on (the ADL ranking's opposite-side test, the
/// vault's same-side take).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Long,
    Short,
}

impl Direction {
    /// The side the position was entered on (a long bought; the closes flip).
    pub fn entry_side(self) -> Side {
        match self {
            Direction::Long => Side::Buy,
            Direction::Short => Side::Sell,
        }
    }
}
