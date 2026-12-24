//! The links to a session's pages.

/// The chat page link that opens `session_id`: the page's root with the session's id as its `session` query.
pub fn session_page_path(session_id: &str) -> String {
  format!("/?session={session_id}")
}

/// The route of the session's events page.
pub const EVENTS_PAGE_ROUTE: &str = "/sessions/{session_id}/events";

/// The session id of a path on the [`EVENTS_PAGE_ROUTE`] route, with the query already split off. `None` for any
/// other path.
pub fn events_page_session(path: &str) -> Option<&str> {
  let (prefix, suffix) = EVENTS_PAGE_ROUTE.split_once("{session_id}")?;
  let id = path.strip_prefix(prefix)?.strip_suffix(suffix)?;
  (!id.is_empty() && !id.contains('/')).then_some(id)
}
