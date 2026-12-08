//! The wire names of the traffic body's fields: one tab's received bytes over one window, grouped by endpoint. The
//! browser writes the same names in `web/features/diag/templates/diag/client-events.js`, a file that no Rust const can
//! reach.

/// The seconds that the window covered, in the traffic body. A hidden tab's window covers the minutes it stayed hidden.
pub(crate) const WINDOW_S_FIELD: &str = "window_s";
/// The endpoint rows of the window, in the traffic body; the browser sends the heaviest row first.
pub(crate) const ENDPOINTS_FIELD: &str = "endpoints";
/// One row's endpoint path, with each UUID segment folded to `{id}`, in a row of the traffic body.
pub(crate) const ENDPOINT_FIELD: &str = "endpoint";
/// The resource entries that one row counted over the window, in a row of the traffic body.
pub(crate) const COUNT_FIELD: &str = "count";
/// The tab's visibility when the window was flushed, in the traffic body.
pub(crate) const VISIBILITY_STATE_FIELD: &str = "visibility_state";
