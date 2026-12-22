//! The secure withdrawal's delay is the real venue's: Lighter's
//! `GET /api/v1/withdrawalDelay` (`{"seconds": n}`), read from the venue's
//! own REST source once a minute and kept as the delay in force
//! ([`Venue::read_withdrawal_delay`]). A withdrawal waits the value in force
//! when it is requested, and the mirror serves that value, so an exit timed
//! on the mirror takes what it takes on the venue (it has read 1537 s, 1607 s,
//! 1796 s and 5929 s). A read that fails keeps the last value read, persisted
//! across restarts; before any read the deployment's recorded value is in
//! force, never a shorter one of the simulator's own.
use crate::error::{Error, Result};
use crate::venue::Venue;
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;

/// How often the venue's value is read: it moves over minutes and hours, and
/// one read a minute costs the venue nothing.
pub const READ_EVERY: Duration = Duration::from_secs(60);

/// `RespWithdrawalDelay`, as the venue answers it.
#[derive(Debug, Deserialize)]
struct Delay {
    seconds: u64,
}

/// The seconds of one `withdrawalDelay` answer.
pub fn parse(body: &[u8]) -> Result<u64> {
    serde_json::from_slice::<Delay>(body)
        .map(|delay| delay.seconds)
        .map_err(|source| Error::Decode { what: "lighter withdrawalDelay", source })
}

/// Where the venue's value is read: its REST source.
pub struct DelaySource {
    http: reqwest::Client,
    base: String,
    /// The upstream IP's meter, spent as the follower.
    meter: Arc<diorama_market::meter::Meter>,
}

impl DelaySource {
    pub fn new(base: &str, timeout: Duration, meter: Arc<diorama_market::meter::Meter>) -> Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder().timeout(timeout).build()?,
            base: base.trim_end_matches('/').to_string(),
            meter,
        })
    }

    /// The venue's current delay, in seconds. IO: one request, metered.
    pub async fn read(&self) -> Result<u64> {
        if !self.meter.try_rest(1, diorama_market::meter::Class::Follow, crate::now_ms()) {
            return Err(Error::Metered { what: "lighter withdrawalDelay read" });
        }
        let url = format!("{}/api/v1/withdrawalDelay", self.base);
        let body = self.http.get(url).send().await?.error_for_status()?.bytes().await?;
        parse(&body)
    }
}

/// Read the venue's delay once and keep it as the one in force.
pub async fn refresh(venue: &Venue, source: &DelaySource) -> Result<u64> {
    let seconds = source.read().await?;
    venue.read_withdrawal_delay(seconds, crate::now_ms())?;
    Ok(seconds)
}

/// [`refresh`] every [`READ_EVERY`], for ever; a failed read is a warn and
/// the value in force stays.
pub async fn follow(venue: Arc<Venue>, source: DelaySource) {
    loop {
        if let Err(e) = refresh(&venue, &source).await {
            tracing::warn!(
                seconds = venue.withdrawal_delay_ms() / 1000,
                source = %venue.withdrawal_delay_source(),
                error = %e,
                "lighter: the venue's withdrawal delay could not be read; the value in force stays"
            );
        }
        tokio::time::sleep(READ_EVERY).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The real venue's answer, recorded 2026-12-09T10:09:47Z from
    /// `https://mainnet.zklighter.elliot.ai/api/v1/withdrawalDelay`.
    pub(crate) const RECORDED: &[u8] = br#"{"seconds":1537}"#;

    /// Law: the recorded payload reads as its seconds.
    #[test]
    fn the_recorded_answer_reads_as_its_seconds() {
        assert_eq!(parse(RECORDED).unwrap(), 1537);
        assert!(parse(br#"{"code":200}"#).is_err(), "no seconds, no value");
    }

    /// Law: a read that fails keeps the last value read in force; it never
    /// falls back to the deployment's value, let alone a shorter one.
    #[tokio::test]
    async fn a_failed_read_keeps_the_last_value() {
        let venue = crate::venue::tests::venue();
        venue.read_withdrawal_delay(parse(RECORDED).unwrap(), 1).unwrap();
        let meter = Arc::new(diorama_market::meter::Meter::new(crate::follow::unit_limits(), 50));
        let unreachable = DelaySource::new("http://127.0.0.1:1", Duration::from_millis(200), meter).unwrap();
        assert!(refresh(&venue, &unreachable).await.is_err());
        assert_eq!(venue.withdrawal_delay_ms(), 1_537_000);
    }
}
