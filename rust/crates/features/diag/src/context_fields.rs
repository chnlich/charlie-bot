//! The context keys and message shared by diag client events.

/// The browser tab identifier carried by page-load and version-mismatch events.
pub(crate) const TAB_ID_FIELD: &str = "tab_id";
/// The reporting page's version carried by page-load and version-mismatch events.
pub(crate) const PAGE_VERSION_FIELD: &str = "page_version";
/// The message on every diag client event log line.
pub(crate) const CLIENT_EVENT_LOG_MESSAGE: &str = "diag_client";
