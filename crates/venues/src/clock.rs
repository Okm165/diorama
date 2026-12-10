//! The mirror moment's clock: the oldest source-block time the followed
//! chains have applied, read from each chain engine and handed to the
//! venue's plane (`diorama_market::moment`), so the venue shows its real
//! venue as of that moment and never newer.
//!
//! The chains are the unit's `[venue] clock` rows; each row's `admin` is the
//! chain engine, whose `GET /applied` serves the source block its devnet has
//! applied and that block's own timestamp. The moment is derived from those
//! facts on every pass, never a constant lag: a chain that follows further
//! behind holds the venue further back, and a chain that has applied nothing
//! (or does not answer) holds the moment where it is, so nothing newer is
//! shown. Real deployments have no such clock.
use diorama_market::control::VenueControl;
use std::sync::Arc;
use std::time::Duration;

/// The moment, seconds: the oldest applied time across the chains, `None`
/// while any chain has none (a venue shows nothing newer than a chain that
/// has applied nothing) or none is named. Pure.
pub(crate) fn moment(applied: &[Option<u64>]) -> Option<u64> {
    if applied.is_empty() {
        return None;
    }
    applied.iter().copied().collect::<Option<Vec<u64>>>()?.into_iter().min()
}

/// One chain engine's applied time (`None`: it has applied nothing). IO: one
/// HTTP GET of `<admin>/applied`.
async fn applied(http: &reqwest::Client, admin: &str) -> Result<Option<u64>, reqwest::Error> {
    let fact: diorama_devnet::handlers::Applied =
        http.get(format!("{admin}/applied")).send().await?.error_for_status()?.json().await?;
    Ok(fact.source_time)
}

/// Read every chain's applied time and move the plane's moment, once per
/// `every`, for the process's life. IO: the chain engines' `/applied`, the
/// wall clock (the instant released values land at). A chain that does not
/// answer is logged on the change of state and holds the moment.
pub(crate) async fn run(
    control: Arc<dyn VenueControl>,
    chains: Vec<(String, String)>,
    http: reqwest::Client,
    every: Duration,
) {
    let mut unanswered: Vec<String> = Vec::new();
    let mut first = true;
    loop {
        let mut times = Vec::with_capacity(chains.len());
        let mut silent = Vec::new();
        for (name, admin) in &chains {
            match applied(&http, admin).await {
                Ok(time) => times.push(time),
                Err(error) => {
                    tracing::debug!(chain = %name, %error, "mirror moment: the chain engine did not answer");
                    silent.push(name.clone());
                    times.push(None);
                }
            }
        }
        if silent != unanswered {
            if silent.is_empty() {
                tracing::info!("mirror moment: every chain engine answers again");
            } else {
                tracing::warn!(chains = ?silent, "mirror moment held: a chain engine does not answer");
            }
            unanswered = silent;
        }
        if let Some(moment) = moment(&times) {
            let landed = control.plane().advance_moment(moment * 1000, diorama_config::boot::now_ms());
            if first {
                tracing::info!(moment, landed, chains = ?chains.iter().map(|(n, _)| n).collect::<Vec<_>>(), "mirror moment: the venue shows its real venue as of the chains' applied time");
                first = false;
            }
            if let Some((_, queued, dropped)) = control.plane().moment() {
                tracing::debug!(moment, landed, queued, dropped, "mirror moment advanced");
            }
        }
        tokio::time::sleep(every).await;
    }
}

#[cfg(test)]
mod tests {
    use super::moment;

    /// Law: the moment is the oldest chain's applied time; a chain that has
    /// applied nothing (or a clock that names none) gives no moment, so
    /// nothing newer is shown.
    #[test]
    fn the_moment_is_the_oldest_applied_time_and_none_while_a_chain_has_none() {
        assert_eq!(moment(&[Some(1_796_909_507), Some(1_796_909_534)]), Some(1_796_909_507));
        assert_eq!(moment(&[Some(1_796_909_534), Some(1_796_909_507)]), Some(1_796_909_507));
        assert_eq!(moment(&[Some(1_796_909_507), None]), None);
        assert_eq!(moment(&[]), None);
    }
}
