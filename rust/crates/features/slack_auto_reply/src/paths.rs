//! The paths of the list page and its operator routes, in one place: the router mounts them, the page links to them, and
//! the reminder row links to the page.

pub const PAGE_PATH: &str = "/slack-auto-reply";
pub const SEEN_PATH: &str = "/api/slack-auto-reply/sessions/{session_id}/seen";
pub const RULES_PATH: &str = "/api/slack-auto-reply/sessions/{session_id}/rules";
pub const RULE_REMOVE_PATH: &str = "/api/slack-auto-reply/rules/remove";

/// The paths the router claims, for the registry's trailing-slash redirect.
pub const ROUTE_PATTERNS: &[&str] = &[PAGE_PATH, SEEN_PATH, RULES_PATH, RULE_REMOVE_PATH];

/// The list page of one session: the session is the `session` query value, as the other pages name theirs.
pub fn page_link(session_id: &str) -> String {
  format!("{PAGE_PATH}?session={session_id}")
}

/// The route `pattern` of one session.
pub fn session_link(pattern: &str, session_id: &str) -> String {
  pattern.replace("{session_id}", session_id)
}
