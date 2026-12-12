//! The read-only turn rule. The session listener registers `ColleagueGate` at startup and decides each run from the run's
//! own inputs. With no gate registered, no run is read-only.

use crate::hooks::FeatureContext;

/// Whether run `run_id` of `session_id` is read-only. Without a registered gate no run is.
pub async fn run_read_only(features: &FeatureContext, session_id: &str, run_id: &str) -> bool {
  match features.hooks.colleague_gate() {
    Some(gate) => gate.run_read_only(features, session_id, run_id).await,
    None => false,
  }
}
