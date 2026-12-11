//! The quote lines of a task spec's `## Requester Words` section. The event kind that each quote names is
//! `charliebot_store::requester_quotes::RequesterKind`, and the matching of a quote is `quote_in_events` there.

/// Split a quote line at its last ` (session ` tag, so a quote may itself hold a 」.
pub(super) fn parse_requester_line(line: &str) -> Option<(&str, &str, &str)> {
  let body = line.strip_prefix("- 「")?;
  let (quote, tail) = body.rsplit_once("」 (session ")?;
  let (session_id, kind) = tail.strip_suffix(')')?.split_once(", ")?;
  Some((quote, session_id, kind))
}
