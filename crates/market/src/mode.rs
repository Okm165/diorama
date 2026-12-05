//! How a position and an account are margined.
//!
//! - [`MarginMode`]: a position on the scope's cross balance, or on its own
//!   isolated margin.
//! - [`AccountMode`]: how an account's balances fold. `Default` keeps one
//!   ledger per collateral scope beside the spot wallet; `UnifiedAccount`
//!   holds one balance per collateral token across spot and every scope
//!   (Hyperliquid's unified account); `DexAbstraction` is the default fold
//!   by its own definition; `PortfolioMargin` is a cross-asset portfolio the
//!   engine does not model (refused); `Disabled` is an account the venue
//!   serves as such.
//!
//! Both persist as the names the state files carry (`"cross"`,
//! `"unifiedAccount"`, ...); a margin mode also reads the boolean `isCross`
//! of files written before it was an enum.
use serde::{Deserialize, Serialize};

/// A position's margin mode.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MarginMode {
    Cross,
    Isolated,
}

impl MarginMode {
    /// The mode named by an `isCross` flag.
    #[must_use]
    pub fn of(is_cross: bool) -> Self {
        if is_cross {
            MarginMode::Cross
        } else {
            MarginMode::Isolated
        }
    }
}

impl<'de> Deserialize<'de> for MarginMode {
    /// Reads both spellings: the lowercase names and the boolean `isCross`
    /// (true = cross) of state files written before the enum.
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Text {
            Flag(bool),
            Named(String),
        }
        match Text::deserialize(deserializer)? {
            Text::Flag(true) => Ok(MarginMode::Cross),
            Text::Flag(false) => Ok(MarginMode::Isolated),
            Text::Named(name) => match name.as_str() {
                "cross" => Ok(MarginMode::Cross),
                "isolated" => Ok(MarginMode::Isolated),
                other => Err(serde::de::Error::custom(format!(
                    "unknown margin mode {other:?}"
                ))),
            },
        }
    }
}

/// An account's mode (see the module docs).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum AccountMode {
    #[default]
    #[serde(rename = "default")]
    Default,
    #[serde(rename = "disabled")]
    Disabled,
    #[serde(rename = "unifiedAccount")]
    UnifiedAccount,
    #[serde(rename = "portfolioMargin")]
    PortfolioMargin,
    #[serde(rename = "dexAbstraction")]
    DexAbstraction,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A margin mode reads its name and the pre-enum boolean; an account mode
    /// persists as its name.
    #[test]
    fn the_modes_persist_as_their_names() {
        assert_eq!(
            serde_json::from_str::<MarginMode>("true").unwrap(),
            MarginMode::Cross
        );
        assert_eq!(
            serde_json::from_str::<MarginMode>(r#""isolated""#).unwrap(),
            MarginMode::Isolated
        );
        assert_eq!(
            serde_json::to_string(&MarginMode::Cross).unwrap(),
            r#""cross""#
        );
        assert_eq!(
            serde_json::to_string(&AccountMode::UnifiedAccount).unwrap(),
            r#""unifiedAccount""#
        );
    }
}
