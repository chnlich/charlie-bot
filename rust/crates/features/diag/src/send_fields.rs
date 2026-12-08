//! The wire names of the send body's fields: one message send's click-to-response and click-to-echo waits, and its
//! retry count. The browser writes the same names in `web/features/diag/templates/diag/client-events.js`, a file that
//! no Rust const can reach.

/// The device milliseconds from the send's click to the POST's response.
pub(crate) const CLICK_TO_RESPONSE_MS_FIELD: &str = "click_to_response_ms";
/// The device milliseconds from the send's click to the socket echo; null when no echo arrived, as for a refused POST.
pub(crate) const CLICK_TO_ECHO_MS_FIELD: &str = "click_to_echo_ms";
/// The composer's retries of this request id, counted before the POST's outcome.
pub(crate) const RETRIES_FIELD: &str = "retries";
