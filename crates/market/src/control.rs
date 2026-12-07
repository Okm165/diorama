//! A venue as its own control API drives it: the scenario's price controls on
//! its book, its liveness and readiness, its metrics, an account dealt, every
//! account blanked.
//!
//! Each venue runs in a pod of its own, and its process serves one control
//! API over this trait whatever the venue's protocol: the price routes hold
//! and hand back the venue's own instruments, the scenario record and the
//! references read its [`PricePlane`], and the account routes ask the venue.
//! A move across several venues is its caller's: each venue is asked on its
//! own control API (`scripts/price.sh` fans a scenario out to every venue).
//!
//! Each adapter implements it once (Hyperliquid's, Lighter's). A request the
//! venue has no such thing for (a deal on a venue whose accounts hold only
//! its gateway's deposits) is refused with its reason, never answered as a
//! success. Nothing here does IO.
use crate::hold::Hold;
use crate::plane::PricePlane;
use crate::Result;
use rust_decimal::Decimal;

/// One venue's control surface (see the module docs).
pub trait VenueControl: Send + Sync {
    /// The venue's price plane: its marks and books with the scenario's
    /// owned values on top.
    fn plane(&self) -> &PricePlane;

    /// The venue's instrument for `asset` (`None`: the venue does not list
    /// it).
    fn instrument_of(&self, asset: &str) -> Option<String>;

    /// Hold the instrument's mark and oracle at `price`, its book moved by
    /// the same ratio, with the hold's provenance (persisted by the venue).
    fn hold_at(&self, instrument: &str, price: Decimal, hold: Hold) -> Result<()>;

    /// Hand the instrument's price and the book it moved back to the live
    /// source.
    fn hand_back(&self, instrument: &str) -> Result<()>;

    /// Whether the venue's state can serve at all: the liveness probe (a
    /// poisoned engine cannot, and a restart repairs it).
    fn live(&self) -> Result<()>;

    /// Whether the venue serves its markets now: the readiness probe, with
    /// the reason when it does not.
    fn ready(&self) -> Result<()>;

    /// The venue's metrics, in the Prometheus text format.
    fn metrics(&self) -> String;

    /// Credit an account: the request in the venue's own shape, the venue's
    /// answer in its own.
    fn deal(&self, request: serde_json::Value) -> Result<serde_json::Value>;

    /// Blank every account and hand every price back, returning the new
    /// epoch; with `dry_run`, only whether it would, and the epoch now.
    fn reset(&self, dry_run: bool) -> Result<u64>;
}
