//! The confirmation a destructive control route requires: the body names the
//! action it intends (a venue's `reset`, `epoch_new`, `clear_account`,
//! `clear_fixture`).
//!
//! A route-existence probe is a POST, and a POST to a handler with no body
//! extractor is the action. The measured incident (2026-10-28 03:18:40Z): a
//! read-only sweep POSTed `{}` to every `/control/*` route, and `reset` +
//! `epoch_new` blanked every simulated account and re-pinned V. A control
//! route that destroys state therefore refuses a request that did not name
//! the action; `dry_run` answers the same question without mutating anything.
use serde::Deserialize;

/// The body every destructive control route requires.
#[derive(Debug, Clone, Deserialize)]
pub struct ConfirmRequest {
    /// Must equal the route's action (`"reset"`, `"epoch_new"`, ...).
    pub confirm: String,
    /// Report what the action would do without doing it.
    #[serde(default)]
    pub dry_run: bool,
}

impl ConfirmRequest {
    /// `Ok` when the request names `action`; the refusal's reason otherwise.
    pub fn require(&self, action: &str) -> Result<(), String> {
        if self.confirm == action {
            return Ok(());
        }
        Err(format!(
            "refusing {action}: send {{\"confirm\":\"{action}\"}}; a bare POST must not mutate the scenario"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn confirming(action: &str) -> ConfirmRequest {
        ConfirmRequest {
            confirm: action.to_string(),
            dry_run: false,
        }
    }

    /// The measured incident: a route probe POSTed `{}` to every control
    /// route and `reset`/`epoch_new` executed. A request that does not name
    /// the action is refused before any state is touched.
    #[test]
    fn a_bare_probe_cannot_confirm_a_destructive_action() {
        assert!(confirming("").require("reset").is_err());
        assert!(confirming("").require("epoch_new").is_err());
        assert!(confirming("reset").require("epoch_new").is_err());
        assert!(confirming("reset").require("reset").is_ok());
    }
}
