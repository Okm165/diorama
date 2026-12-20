//! The price controls on this venue's book: hold an asset's instrument at a
//! number (`price`) or a percentage of its mark (`crash`, `rally`), hand it
//! back, stall the live plane, and read what the scenario holds and the
//! reference prices the pool keeper follows.
//!
//! A hold moves the instrument's mark, oracle and whole book (each adapter's
//! `VenueControl::hold_at`); its posture decides whether it is served
//! `controlOwned`, its scope whether the pools and the prints follow it (an
//! asset-wide hold is the reference, a perp-only one is not:
//! `diorama_market::reference`). An asset this venue does not list is
//! refused (404), so a scenario's fan-out over every venue reads which ones
//! took the move. A move (a figure or a percentage) is taken only inside an
//! open test run naming the coin (`super::runs`, 403 outside one) and is
//! recorded in the run's log; the hand-back is always served.
use super::{Control, Fault, State};
use axum::extract::Query;
use axum::Json;
use diorama_config::boot::now_ms;
use diorama_market::control::VenueControl;
use diorama_market::hold::{Hold, JournalEntry, Posture, Scope};
use diorama_market::reference::Reference;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// `crash` / `rally`: the move's size in percent; absent hands the asset
/// back.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PriceMoveRequest {
    pub coin: String,
    #[serde(default)]
    pub pct: Option<Decimal>,
}

/// `price`: own the asset at one absolute number (the figure a scenario also
/// writes to the chain feed and the pool); absent `price` hands it back.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PriceSetRequest {
    pub coin: String,
    #[serde(default)]
    pub price: Option<Decimal>,
    /// `owned` (the default: served `controlOwned`) or `market` (the
    /// controlled-test posture: served as an ordinary market, journaled as a
    /// scenario all the same).
    #[serde(default)]
    pub mode: Posture,
    /// `asset` (the default: the pool and the chain print follow the price)
    /// or `perp` (the basis move: only the venue's perp moves).
    #[serde(default)]
    pub scope: Scope,
    /// Who asked (the scenario verb's command line); kept with the hold and
    /// in the journal.
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct PriceMoveResponse {
    pub coin: String,
    /// Whether a scenario holds the asset's price after this write.
    pub owned: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mark: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oracle: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub posture: Option<Posture>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<Scope>,
    /// Whether the instrument is now served `controlOwned`.
    pub served_control_owned: bool,
}

/// Which way a percentage move goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PriceMove {
    /// Down: the crash primitive.
    Crash,
    /// Up: the squeeze (a short's adverse side, the crash's mirror).
    Rally,
}

impl PriceMove {
    fn verb(self) -> &'static str {
        match self {
            PriceMove::Crash => "crash",
            PriceMove::Rally => "rally",
        }
    }

    fn apply(self, mark: Decimal, pct: Decimal) -> Decimal {
        match self {
            PriceMove::Crash => mark * (Decimal::ONE - pct / Decimal::ONE_HUNDRED),
            PriceMove::Rally => mark * (Decimal::ONE + pct / Decimal::ONE_HUNDRED),
        }
    }
}

pub(crate) async fn crash(
    axum::extract::State(control): State,
    Json(req): Json<PriceMoveRequest>,
) -> Result<Json<PriceMoveResponse>, Fault> {
    let run = in_run(&control, &req.coin, req.pct.is_some())?;
    let out = move_price(control.venue.as_ref(), req, PriceMove::Crash)?;
    record(&control, run, out)
}

pub(crate) async fn rally(
    axum::extract::State(control): State,
    Json(req): Json<PriceMoveRequest>,
) -> Result<Json<PriceMoveResponse>, Fault> {
    let run = in_run(&control, &req.coin, req.pct.is_some())?;
    let out = move_price(control.venue.as_ref(), req, PriceMove::Rally)?;
    record(&control, run, out)
}

pub(crate) async fn price(
    axum::extract::State(control): State,
    Json(req): Json<PriceSetRequest>,
) -> Result<Json<PriceMoveResponse>, Fault> {
    let run = in_run(&control, &req.coin, req.price.is_some())?;
    let out = set_price(control.venue.as_ref(), req)?;
    record(&control, run, out)
}

/// The open run a move of `coin` is taken in (`None`: a hand-back, which
/// needs none); outside one, the refusal. A market this venue does not list
/// is refused as unlisted (404) before any run is asked, so a fan-out across
/// venues skips it rather than dying on a run no venue could open for it.
fn in_run(control: &Control, coin: &str, moves: bool) -> Result<Option<String>, Fault> {
    if !moves {
        return Ok(None);
    }
    instrument(control.venue.as_ref(), coin)?;
    Ok(Some(control.runs.allows(coin, now_ms())?))
}

/// Record the move in its run's log.
fn record(control: &Control, run: Option<String>, out: PriceMoveResponse) -> Result<Json<PriceMoveResponse>, Fault> {
    if let (Some(run), Some(mark)) = (run, out.mark) {
        control.runs.moved(&run, &out.coin, format!("mark and oracle held at {mark}"), now_ms())?;
    }
    Ok(Json(out))
}

fn move_price(venue: &dyn VenueControl, req: PriceMoveRequest, dir: PriceMove) -> Result<PriceMoveResponse, Fault> {
    let Some(pct) = req.pct else {
        return hand_back(venue, req.coin);
    };
    if pct <= Decimal::ZERO || pct >= Decimal::ONE_HUNDRED {
        return Err(Fault::BadRequest(format!("{} pct {pct} must be in (0, 100)", dir.verb())));
    }
    let instrument = instrument(venue, &req.coin)?;
    let mark = marked(venue, &instrument)?;
    let hold = Hold::owned(format!("control/{}", dir.verb()), now_ms());
    hold_at(venue, (&req.coin, &instrument), dir.apply(mark, pct), hold)
}

fn set_price(venue: &dyn VenueControl, req: PriceSetRequest) -> Result<PriceMoveResponse, Fault> {
    let Some(price) = req.price else {
        return hand_back(venue, req.coin);
    };
    if price <= Decimal::ZERO {
        return Err(Fault::BadRequest(format!("price {price} must be positive")));
    }
    let instrument = instrument(venue, &req.coin)?;
    marked(venue, &instrument)?;
    let hold = Hold {
        posture: req.mode,
        scope: req.scope,
        since_ms: now_ms(),
        reason: req.reason.unwrap_or_else(|| "control/price".to_string()),
        book: false,
    };
    hold_at(venue, (&req.coin, &instrument), price, hold)
}

/// The venue's instrument for `asset`; an asset it does not list is refused.
fn instrument(venue: &dyn VenueControl, asset: &str) -> Result<String, Fault> {
    venue.instrument_of(asset).ok_or_else(|| {
        Fault::Venue(diorama_market::Error::NotFound {
            what: format!("`{asset}` (this venue does not list it)"),
        })
    })
}

/// The instrument's mark now: a move needs a market to move.
fn marked(venue: &dyn VenueControl, instrument: &str) -> Result<Decimal, Fault> {
    venue.plane().mark(instrument).ok_or_else(|| {
        Fault::Venue(diorama_market::Error::NoMarket {
            coin: instrument.to_string(),
        })
    })
}

/// Hold the instrument at `moved`: mark, oracle and the whole book, with the
/// hold's provenance.
fn hold_at(
    venue: &dyn VenueControl,
    (coin, instrument): (&str, &str),
    moved: Decimal,
    hold: Hold,
) -> Result<PriceMoveResponse, Fault> {
    let (posture, scope) = (hold.posture, hold.scope);
    venue.hold_at(instrument, moved, hold)?;
    let served_control_owned = venue.plane().market_is_owned(instrument, now_ms());
    tracing::warn!(
        coin,
        instrument,
        mark = %moved,
        posture = posture.as_str(),
        scope = scope.as_str(),
        served_control_owned,
        "price move: mark, oracle and book held"
    );
    Ok(PriceMoveResponse {
        coin: coin.to_string(),
        owned: true,
        mark: Some(moved),
        oracle: Some(moved),
        posture: Some(posture),
        scope: Some(scope),
        served_control_owned,
    })
}

/// Hand the asset's instrument back to the live source: its price and the
/// book its move owned.
fn hand_back(venue: &dyn VenueControl, coin: String) -> Result<PriceMoveResponse, Fault> {
    let instrument = instrument(venue, &coin)?;
    venue.hand_back(&instrument)?;
    venue.plane().quiet(&instrument, 0, now_ms());
    Ok(PriceMoveResponse {
        served_control_owned: venue.plane().market_is_owned(&instrument, now_ms()),
        coin,
        owned: false,
        mark: None,
        oracle: None,
        posture: None,
        scope: None,
    })
}

/// `stall`: hold the live plane for `seconds` (0 clears), the staleness
/// drill. Live writes drop (the staleness gauges keep counting, so the
/// readiness probe and the order lane see the stall exactly as they would a
/// real one); the scripted plane is never gated.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StallRequest {
    pub seconds: u64,
}

#[derive(Debug, Serialize)]
pub(crate) struct StallResponse {
    /// The deadline (ms since the epoch; 0 = not stalled).
    pub stalled_until_ms: u64,
}

pub(crate) async fn stall(axum::extract::State(control): State, Json(req): Json<StallRequest>) -> Json<StallResponse> {
    let until = control.venue.plane().stall(req.seconds, now_ms());
    tracing::info!(seconds = req.seconds, stalled_until_ms = until, "live market plane stall set");
    Json(StallResponse { stalled_until_ms: until })
}

/// `quiet`: one coin's outage (D2b, the true outage drill): for `seconds`
/// the live source's writes of `coin` stop landing, so the venue answers
/// nothing new for it - its mark, oracle, book and mid stay as last observed,
/// served with that observation's clock - while every other market keeps
/// following the live source ([`diorama_market::plane::PricePlane::quiet`]).
/// A quiet is a price move: taken only inside an open run naming the coin
/// (403 outside one), recorded in the run's log, ended by its deadline, by
/// the run's end and by the coin's hand-back. `seconds: 0` clears it, always
/// served. A held coin is refused: a held price is served as the scenario's
/// present, never quiet (hand it back first, as `make venue-quiet` does).
/// Unlike the stall it is served without the operator controls.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct QuietRequest {
    pub coin: String,
    pub seconds: u64,
    /// Who asked (the scenario verb's command line), for the run's log.
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct QuietResponse {
    pub coin: String,
    pub instrument: String,
    /// The deadline (ms since the epoch; 0 = not quiet).
    pub quiet_until_ms: u64,
}

pub(crate) async fn quiet(axum::extract::State(control): State, Json(req): Json<QuietRequest>) -> Result<Json<QuietResponse>, Fault> {
    let run = in_run(&control, &req.coin, req.seconds > 0)?;
    let instrument = instrument(control.venue.as_ref(), &req.coin)?;
    let plane = control.venue.plane();
    let now = now_ms();
    if req.seconds > 0 && plane.holds().iter().any(|(coin, _, _)| *coin == instrument) {
        return Err(Fault::BadRequest(format!(
            "{instrument} is held by a scenario: a held price is served as its present, never quiet; hand it back first"
        )));
    }
    let until = plane.quiet(&instrument, req.seconds, now);
    if let Some(run) = run {
        let why = req.reason.map(|r| format!(" ({r})")).unwrap_or_default();
        control.runs.moved(&run, &req.coin, format!("quiet for {} s: no live write lands{why}", req.seconds), now)?;
    }
    tracing::warn!(coin = %req.coin, %instrument, seconds = req.seconds, quiet_until_ms = until, "quiet: the coin's live writes stop landing");
    Ok(Json(QuietResponse { coin: req.coin, instrument, quiet_until_ms: until }))
}

/// One held price as `GET /control/scenarios` serves it.
#[derive(Debug, Serialize)]
pub(crate) struct HeldPrice {
    pub coin: String,
    pub mark: Decimal,
    pub oracle: Decimal,
    pub posture: Posture,
    pub scope: Scope,
    /// Epoch ms of the hold's last write (0: a hold from a state file that
    /// predates the provenance record).
    pub since_ms: u64,
    pub reason: String,
    /// Whether the served market carries `controlOwned` (false for a
    /// market-posture hold: the consumer reads it as a market).
    pub served_control_owned: bool,
    /// The live venue's own figures underneath the hold.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_mark: Option<Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_oracle: Option<Decimal>,
}

/// `GET /control/scenarios`: every scenario this venue's plane holds and the
/// journal of holds and releases - what a reader of the market data alone
/// cannot see once a hold is served as a market.
#[derive(Debug, Serialize)]
pub(crate) struct ScenariosResponse {
    pub held: Vec<HeldPrice>,
    /// Books a scenario scripted (not a held price's own).
    pub scripted_books: Vec<String>,
    /// Instruments whose funding rate a scenario owns.
    pub funding: Vec<String>,
    /// The staleness drill's deadline (0 = not stalled).
    pub stalled_until_ms: u64,
    /// The quiet coins (one coin's outage) and their deadlines.
    pub quiet: Vec<QuietCoin>,
    pub journal: Vec<JournalEntry>,
}

#[derive(Debug, Serialize)]
pub(crate) struct QuietCoin {
    pub coin: String,
    pub until_ms: u64,
}

pub(crate) async fn scenarios(axum::extract::State(control): State) -> Json<ScenariosResponse> {
    Json(scenarios_of(&control, now_ms()))
}

fn scenarios_of(control: &Control, now: u64) -> ScenariosResponse {
    let plane = control.venue.plane();
    let held = plane
        .holds()
        .into_iter()
        .map(|(coin, price, hold)| HeldPrice {
            served_control_owned: plane.market_is_owned(&coin, now),
            live_mark: plane.live_mark(&coin),
            live_oracle: plane.live_oracle(&coin),
            mark: price.mark,
            oracle: price.oracle,
            posture: hold.posture,
            scope: hold.scope,
            since_ms: hold.since_ms,
            reason: hold.reason,
            coin,
        })
        .collect();
    ScenariosResponse {
        held,
        scripted_books: plane.scripted_books(),
        funding: plane.owned_funding(now),
        stalled_until_ms: plane.stalled_until(now),
        quiet: plane.quiet_coins(now).into_iter().map(|(coin, until_ms)| QuietCoin { coin, until_ms }).collect(),
        journal: plane.journal(),
    }
}

/// `GET /control/references?markets=ETH,@166`: each market's reference
/// price on this venue (`diorama_market::reference::Reference`), in the
/// order asked; a market the venue does not hear answers with no reference
/// rather than a guess.
#[derive(Debug, Deserialize)]
pub(crate) struct Markets {
    markets: String,
}

/// `GET /control/references?markets=ETH,@166`: one row per asked market, in
/// order. The plane is read at the venue's instrument for the asked name
/// (`instrument_of`), so a canonical or `dex:COIN` spelling reaches the venue
/// book it names; the row echoes the asked market so a caller keeping rows by
/// the name it asked for finds it. A market the venue does not list resolves
/// to no instrument and answers with no reference rather than a guess.
pub(crate) async fn references(
    axum::extract::State(control): State,
    Query(query): Query<Markets>,
) -> Json<Vec<Reference>> {
    let now = now_ms();
    Json(
        query
            .markets
            .split(',')
            .map(str::trim)
            .filter(|market| !market.is_empty())
            .map(|market| reference(control.venue.as_ref(), market, now))
            .collect(),
    )
}

/// One asked market's reference row: read on the venue's own instrument and
/// labelled with the market as asked. Pure.
fn reference(venue: &dyn VenueControl, market: &str, now: u64) -> Reference {
    let instrument = venue.instrument_of(market);
    let mut row = Reference::read(venue.plane(), instrument.as_deref().unwrap_or(market), now);
    row.market = market.to_string();
    row
}

#[cfg(test)]
mod tests {
    use super::super::tests::{control, Fake};
    use super::*;

    fn set(coin: &str, body: &str) -> PriceSetRequest {
        serde_json::from_str(&format!(r#"{{"coin":"{coin}"{body}}}"#)).expect("the request shape")
    }

    /// `price` holds the venue's instrument at exactly the number, and the
    /// hand-back releases it; the default posture is owned and the scope the
    /// asset's, and a posture or scope the route does not know is refused
    /// rather than defaulted.
    #[test]
    fn an_absolute_price_holds_the_instrument_and_the_hand_back_releases_it() {
        let venue = Fake::new(true);
        let req = set("HYPE", r#","price":"52.1037""#);
        assert_eq!((req.mode, req.scope), (Posture::Owned, Scope::Asset));
        let out = set_price(venue.as_ref(), req).expect("held");
        assert!(out.owned && out.served_control_owned);
        assert_eq!(venue.plane.mark("HYPE"), Some("52.1037".parse().unwrap()));
        let back = set_price(venue.as_ref(), set("HYPE", "")).expect("handed back");
        assert!(!back.owned && !venue.plane.market_is_owned("HYPE", now_ms()));
        assert!(serde_json::from_str::<PriceSetRequest>(r#"{"coin":"HYPE","price":"54","mode":"organic"}"#).is_err());
        assert!(serde_json::from_str::<PriceSetRequest>(r#"{"coin":"HYPE","price":"54","scope":"spot"}"#).is_err());
        assert!(serde_json::from_str::<PriceSetRequest>(r#"{"coin":"HYPE","price":"54","venue":"x"}"#).is_err(), "a pod is its venue");
    }

    /// A percentage move is taken from the instrument's mark (a crash of 10
    /// from 60 is 54, a rally of 10 is 66), and a size outside (0, 100) is
    /// refused.
    #[test]
    fn a_percentage_move_is_taken_from_the_mark() {
        let crash = |pct: &str| PriceMoveRequest { coin: "HYPE".into(), pct: Some(pct.parse().unwrap()) };
        let venue = Fake::new(true);
        assert_eq!(move_price(venue.as_ref(), crash("10"), PriceMove::Crash).unwrap().mark, Some(Decimal::from(54)));
        let venue = Fake::new(true);
        assert_eq!(move_price(venue.as_ref(), crash("10"), PriceMove::Rally).unwrap().mark, Some(Decimal::from(66)));
        assert!(matches!(move_price(venue.as_ref(), crash("100"), PriceMove::Crash), Err(Fault::BadRequest(_))));
    }

    /// An asset the venue does not list is refused by name (the fan-out
    /// reads which venues took a move), never held.
    #[test]
    fn an_asset_the_venue_does_not_list_is_refused() {
        let venue = Fake::new(true);
        let out = set_price(venue.as_ref(), set("GOLD", r#","price":"2000""#));
        assert!(matches!(out, Err(Fault::Venue(diorama_market::Error::NotFound { .. }))));
        assert!(venue.plane.holds().is_empty());
    }

    /// Law: the references route reads the venue's instrument for the asked
    /// name (a canonical alias resolves to the venue's own symbol) and echoes
    /// the asked market so a caller keeping rows by its request finds it; an
    /// unlisted market still answers with no reference rather than a guess.
    #[test]
    fn a_reference_resolves_an_alias_to_the_venues_instrument_and_echoes_the_asked_market() {
        let venue = Fake::with_aliases(
            true,
            [("GOLD".to_string(), "XAU".to_string())].into_iter().collect(),
        );
        let now = now_ms();
        venue.plane.put_quote(
            "XAU",
            diorama_market::plane::Quote {
                mark: Decimal::from(2500),
                oracle: Decimal::from(2501),
                funding: Decimal::ZERO,
            },
            now,
        );
        let gold = reference(venue.as_ref(), "GOLD", now);
        assert_eq!(gold.market, "GOLD", "the asked market is echoed");
        assert_eq!(gold.reference, Some(Decimal::from(2501)), "read on the venue's XAU book");
        assert_eq!(gold.oracle, Some(Decimal::from(2501)));
        assert!(gold.oracle_live);
        let unknown = reference(venue.as_ref(), "NOPE", now);
        assert_eq!((unknown.market.as_str(), unknown.reference, unknown.oracle_live), ("NOPE", None, false));
    }

    /// The scenario record names a market-posture hold with the live market
    /// underneath it, and keeps the hold and its release in the journal.
    #[test]
    fn the_scenario_record_names_the_hold_and_keeps_its_journal() {
        let venue = Fake::new(true);
        let ctl = control(venue.clone(), "http://127.0.0.1:1");
        set_price(venue.as_ref(), set("HYPE", r#","price":"54","mode":"market","reason":"make price MODE=market""#)).unwrap();
        let record = scenarios_of(&ctl, now_ms());
        let entry = &record.held[0];
        assert_eq!((entry.posture, entry.scope, entry.served_control_owned), (Posture::Market, Scope::Asset, false));
        assert_eq!(entry.live_oracle, Some(Decimal::from(60)), "the live market underneath is named");
        assert_eq!(entry.reason, "make price MODE=market");
        set_price(venue.as_ref(), set("HYPE", "")).unwrap();
        let record = scenarios_of(&ctl, now_ms());
        assert!(record.held.is_empty());
        assert_eq!(record.journal.len(), 2, "the hold and its release stay on the record");
    }
}
