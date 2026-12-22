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
//! Both persist as their names (`"cross"`, `"unifiedAccount"`, ...); the
//! boolean `isCross` of files from before the enum is refused (audit X4
//! item 9).
use serde::{Deserialize, Serialize};

/// A position's margin mode.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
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

    /// A margin mode reads its name, never the pre-enum boolean (audit X4
    /// item 9); an account mode persists as its name.
    #[test]
    fn the_modes_persist_as_their_names() {
        assert!(serde_json::from_str::<MarginMode>("true").is_err(), "the pre-enum flag is refused");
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
