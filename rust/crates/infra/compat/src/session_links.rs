//! The links to a session's chat page.

/// The chat page link that opens `session_id`: the page's root with the session's id as its `session` query.
pub fn session_page_path(session_id: &str) -> String {
  format!("/?session={session_id}")
}
