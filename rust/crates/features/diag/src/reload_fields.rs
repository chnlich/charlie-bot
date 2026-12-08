//! The wire names of the reload body's fields: a page load's navigation timing, reload cause, open case and render
//! rows, and a version mismatch's cause, peer version and script path. The browser writes the same names in
//! `web/features/diag/templates/diag/client-events.js`, a file that no Rust const can reach.

/// The document's DOMContentLoaded time in ms from the navigation start, in a page-load body.
pub(crate) const DOM_CONTENT_LOADED_MS_FIELD: &str = "dom_content_loaded_ms";
/// The reason the page reloaded: the path that navigated it in a page-load body, or the mismatch that it handled in a
/// version-mismatch body.
pub(crate) const CAUSE_FIELD: &str = "cause";
/// The navigation type of the document, in a page-load body; null for a type the body does not name.
pub(crate) const NAVIGATION_TYPE_FIELD: &str = "navigation_type";
/// Whether the browser had discarded the tab before this load, in a page-load body; null when the browser does not say.
pub(crate) const WAS_DISCARDED_FIELD: &str = "was_discarded";
/// The version the peer reported for the reload, in both reload bodies; null when no peer version was known.
pub(crate) const PEER_VERSION_FIELD: &str = "peer_version";
/// The script path that the reload named, in both reload bodies; null when the reload named none.
pub(crate) const SCRIPT_PATH_FIELD: &str = "script_path";
/// The newest message's time in ms from the navigation start, in a page-load body.
pub(crate) const NEWEST_MESSAGE_MS_FIELD: &str = "newest_message_ms";
/// The catch-up's time in ms from the navigation start, in a page-load body.
pub(crate) const CURRENT_MS_FIELD: &str = "current_ms";
/// The page's return time in ms from the navigation start, in a page-load body; null when the catch-up completed while
/// the page was hidden.
pub(crate) const RETURN_MS_FIELD: &str = "return_ms";
/// The open case of the session the page opened, in a page-load body; null on a page without a session.
pub(crate) const OPEN_CASE_FIELD: &str = "open_case";
/// The source the opened content came from, in a page-load body; null on a page without a session.
pub(crate) const CONTENT_SOURCE_FIELD: &str = "content_source";
/// Whether the page ran from the offline shell, in a page-load body.
pub(crate) const OFFLINE_SHELL_FIELD: &str = "offline_shell";
/// The render-blocking rows of a page load: the files it loaded from another origin.
pub(crate) const RENDER_BLOCKING_FIELD: &str = "render_blocking";
/// The same-origin rows of a page load: the document and the same-origin files that block rendering.
pub(crate) const SAME_ORIGIN_FIELD: &str = "same_origin";
