//! The log of a session as the derivation reads it. The list page, its routes and the reminder read the same log.

use anyhow::Context;
use charliebot_store::Store;
use serde_json::Value;

/// The events of `session_id`'s log, in order.
pub fn session_events(store: &Store, session_id: &str) -> anyhow::Result<Vec<Value>> {
  let history = store
    .load_all_facts_view_sync(session_id)
    .with_context(|| format!("reading the log of session {session_id}"))?;
  Ok(history.iter().map(|event| event.to_value()).collect())
}
