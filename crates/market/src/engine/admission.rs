//! A venue's checks of a new order at its API, before its transaction
//! queues: the venue's [`Admission`] rule, evaluated here so every venue that
//! has one shares one reading of it. The adapter calls [`Sim::admit`] before
//! it queues, so a refusal spends no nonce, and answers the refusal's kind
//! ([`Refusal::BelowMinimum`], [`Refusal::FatFinger`]) in its own code. The
//! checks of the matching itself are the lane's ([`super::validate`]).
use super::order::{bbo, Order, Side, Tif};
use super::Sim;
use crate::error::Refusal;
use crate::market::Market;
use crate::money::mul;
use crate::rules::Admission;
use crate::{Error, Result};
use rust_decimal::Decimal;

/// How an order's price was given: a limit the trader chose, which the
/// fat-finger band judges, or a market order's worst price (its slippage
/// bound), which it does not ("applies to new perps limit orders").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priced {
    Limit,
    Worst,
}

impl Sim {
    /// The venue's admission of `req` (see the module docs).
    pub fn admit(&self, feed: &dyn Market, req: &Order, priced: Priced) -> Result<()> {
        admit(feed, &self.rules().admission, req, priced)
    }
}

/// `admission` applied to `req`: an order that may rest at least its
/// market's minimums, and a limit inside the fat-finger band. An order with
/// no price is the lane's to refuse.
pub fn admit(feed: &dyn Market, admission: &Admission, req: &Order, priced: Priced) -> Result<()> {
    let Some(price) = req.limit_px else {
        return Ok(());
    };
    if admission.resting_minimums && req.tif != Tif::Ioc {
        let minimums = feed
            .registry_for_coin(&req.coin)
            .and_then(|registry| registry.instrument(&req.coin).and_then(|i| i.minimums));
        if let Some(least) = minimums {
            let quote = mul(req.size, price, "order quote amount")?;
            if req.size < least.base || quote < least.quote {
                return Err(Error::refused(
                    Refusal::BelowMinimum,
                    format!("an order that may rest carries at least {} and {} USD", least.base, least.quote),
                ));
            }
        }
    }
    if let (Some(band), Priced::Limit) = (admission.fat_finger, priced) {
        if !within_band(feed, req, price, band)? {
            return Err(Error::refused(
                Refusal::FatFinger,
                "the limit price is outside the fat-finger band",
            ));
        }
    }
    Ok(())
}

/// Whether `price` is inside the band around the order's reference: the
/// mark, bounded by the book's best opposite price where there is one. A
/// market without a mark is warming.
fn within_band(feed: &dyn Market, req: &Order, price: Decimal, band: Decimal) -> Result<bool> {
    let mark = feed.mark(&req.coin).ok_or(Error::Warming)?;
    // `bbo` is the best opposite price: the best ask for a bid, the best bid
    // for an ask.
    let best = bbo(feed, &req.coin, req.side());
    Ok(match req.side() {
        Side::Buy => price <= mul(best.map_or(mark, |ask| ask.min(mark)), Decimal::ONE + band, "fat-finger band")?,
        Side::Sell => price >= mul(best.map_or(mark, |bid| bid.max(mark)), Decimal::ONE - band, "fat-finger band")?,
    })
}
