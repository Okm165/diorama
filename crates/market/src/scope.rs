//! A collateral scope: one clearinghouse of an account — its own ledger, its
//! own positions, its own margin; cross margin never crosses scopes. The
//! engine keys an instrument `scope:name` and the default scope's
//! instruments by their bare name, so an instrument's scope is the prefix
//! before `:` ([`scope_of`]). Hyperliquid's builder dexes are spelled this
//! way already (`xyz:TSLA` is the `xyz` dex's TSLA); a venue with one scope
//! (Lighter) names its markets bare.
use serde::{Deserialize, Serialize};
use std::borrow::Borrow;
use std::fmt;

/// One collateral scope (`""` is the default scope).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Scope(String);

impl Scope {
    /// The default scope.
    pub const DEFAULT: Scope = Scope(String::new());

    /// The scope named `name`.
    pub fn new(name: impl Into<String>) -> Self {
        Scope(name.into())
    }

    /// The scope of the instrument keyed `coin`.
    #[must_use]
    pub fn of(coin: &str) -> Self {
        Scope(scope_of(coin).to_string())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn is_default(&self) -> bool {
        self.0.is_empty()
    }
}

/// The scope of the instrument keyed `coin`: the prefix before `:`, `""` (the
/// default scope) for a bare name.
#[must_use]
pub fn scope_of(coin: &str) -> &str {
    coin.split_once(':').map_or("", |(scope, _)| scope)
}

impl Borrow<str> for Scope {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl From<&str> for Scope {
    fn from(name: &str) -> Self {
        Scope(name.to_string())
    }
}

impl fmt::Display for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An instrument's scope is its key's prefix; a bare name is the default
    /// scope's. A scope persists as its bare name.
    #[test]
    fn an_instruments_scope_is_its_prefix() {
        assert_eq!(scope_of("xyz:TSLA"), "xyz");
        assert_eq!(scope_of("ETH"), "");
        assert!(Scope::of("ETH").is_default());
        assert_eq!(
            serde_json::to_string(&Scope::of("xyz:TSLA")).unwrap(),
            r#""xyz""#
        );
    }
}
