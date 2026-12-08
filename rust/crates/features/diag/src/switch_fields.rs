//! The wire names of the switch body's fields: one session switch's phase, its target session, its generations, its
//! elapsed time and its error text. The browser writes the same names in `web/static/js/sidebar/session-view.js`, which
//! records each switch phase, and forwards them in `web/features/diag/templates/diag/client-events.js`, a file that no
//! Rust const can reach.

/// The switch phase the record reports, one of the phases the switch body lists.
pub(crate) const PHASE_FIELD: &str = "phase";
/// The session the switch goes to.
pub(crate) const TO_SESSION_FIELD: &str = "to_session";
/// The switch's own generation number.
pub(crate) const GENERATION_FIELD: &str = "generation";
/// The generation that won the switch, null until the switch has a winner.
pub(crate) const WINNER_GENERATION_FIELD: &str = "winner_generation";
/// The milliseconds since the switch started, in the phase the record reports.
pub(crate) const ELAPSED_MS_FIELD: &str = "elapsed_ms";
/// The error text of a failed switch, null when the switch did not fail.
pub(crate) const ERROR_FIELD: &str = "error";
