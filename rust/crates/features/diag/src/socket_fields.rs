//! The wire names of the socket body's fields: a disconnect episode's close, reconnect and return times, and a
//! subscription record's number, catch-up and bytes. The browser writes the same names in
//! `web/features/diag/templates/diag/client-events.js`, a file that no Rust const can reach.

/// The device time the socket closed, in a disconnect episode; null in a subscription record.
pub(crate) const DISCONNECT_AT_FIELD: &str = "disconnect_at";
/// The close frame's code, in a disconnect episode; null in a subscription record.
pub(crate) const CLOSE_CODE_FIELD: &str = "close_code";
/// The device time the socket reconnected, in a disconnect episode.
pub(crate) const RECONNECT_AT_FIELD: &str = "reconnect_at";
/// The reconnect attempts that the episode took.
pub(crate) const RECONNECT_COUNT_FIELD: &str = "reconnect_count";
/// The subscription number, in a subscription record; null in a disconnect episode.
pub(crate) const SUBSCRIPTION_FIELD: &str = "subscription";
/// The device time the replay finished: the episode's catch-up or a subscription record's replay.
pub(crate) const CATCHUP_AT_FIELD: &str = "catchup_at";
/// The bytes the replay carried: the episode's catch-up or a subscription record's replay.
pub(crate) const CATCHUP_BYTES_FIELD: &str = "catchup_bytes";
/// The device time the page came back, in a disconnect episode; null when the replay ended while the page was hidden.
pub(crate) const RETURN_AT_FIELD: &str = "return_at";
