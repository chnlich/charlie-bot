//! The wire names of the Resource Timing values that the diag events carry: the switch's bootstrap request, the
//! page-load body with its document, render-blocking and same-origin rows, and the traffic rows. The browser writes the
//! same names in `web/features/diag/templates/diag/client-events.js`, a file that no Rust const can reach.

/// The bootstrap request's `requestStart` in ms from the navigation start, in the switch body.
pub(crate) const REQUEST_START_FIELD: &str = "request_start";
/// The bootstrap request's `responseStart` in ms from the navigation start, in the switch body.
pub(crate) const RESPONSE_START_FIELD: &str = "response_start";
/// The bootstrap request's `responseEnd` in ms from the navigation start, in the switch body.
pub(crate) const RESPONSE_END_FIELD: &str = "response_end";
/// A timing entry's `transferSize` in bytes: the bootstrap request in the switch body, the document in the page-load
/// body, a render-blocking file in its row, and one endpoint's sum over a window in a traffic row.
pub(crate) const TRANSFER_SIZE_FIELD: &str = "transfer_size";
/// A same-origin timing entry's `requestStart` in ms from the navigation start, in a same-origin row of the page load:
/// the document's row or a same-origin file's row.
pub(crate) const REQUEST_START_MS_FIELD: &str = "request_start_ms";
/// A same-origin timing entry's `responseStart` in ms from the navigation start, in a same-origin row of the page load:
/// the document's row or a same-origin file's row.
pub(crate) const RESPONSE_START_MS_FIELD: &str = "response_start_ms";
/// A timing entry's `responseEnd` in ms from the navigation start: the document in the page-load body, a
/// render-blocking file in its row, or a same-origin file in its same-origin row.
pub(crate) const RESPONSE_END_MS_FIELD: &str = "response_end_ms";
/// The URL of a timing entry: a render-blocking file's row and a same-origin row of the page load.
pub(crate) const URL_FIELD: &str = "url";
/// A render-blocking file's `startTime` in ms from the navigation start, in its row of the page load.
pub(crate) const START_MS_FIELD: &str = "start_ms";
/// A timing entry's `encodedBodySize` in bytes: a render-blocking file's row and a same-origin row of the page load.
pub(crate) const ENCODED_BODY_SIZE_FIELD: &str = "encoded_body_size";
