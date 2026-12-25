//! Whether the session's log records a compaction after the last request, for the idle-compaction decision.

use anyhow::Context as _;
use charliebot_core::event_types;
use charliebot_store::Store;
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::UtcDateTime;

/// Whether the live log's newest timestamped `context_compacted` event is later than `since`. The walk reads back from
/// the log's end and stops at that event; archived events do not count. Call it off the async workers.
pub(super) fn compacted_after(
  store: &Store,
  session_id: &str,
  since: UtcDateTime,
) -> anyhow::Result<bool> {
  let (events, _) = store
    .live_events_from_end_sync(session_id, &[event_types::CONTEXT_COMPACTED], |event| {
      event.get("timestamp").and_then(CompactValue::as_str).is_some()
    })
    .context("reading the newest compaction event")?;
  let newest = events
    .iter()
    .find_map(|event| event.get("timestamp").and_then(CompactValue::as_str))
    .map(UtcDateTime::parse)
    .transpose()?;
  Ok(newest.is_some_and(|timestamp| timestamp > since))
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::sync::Arc;

  use charliebot_services::RuntimeHooks;
  use serde_json::{Value, json};

  use super::super::test_support::register_synthetic;
  use super::*;

  /// The decision a read of every live event gives.
  fn from_full_read(store: &Store, session_id: &str, since: UtcDateTime) -> bool {
    let events = store.load_chat_events_shared_sync(session_id).unwrap();
    events
      .iter()
      .rev()
      .filter(|event| {
        event.get("type").and_then(CompactValue::as_str) == Some(event_types::CONTEXT_COMPACTED)
      })
      .find_map(|event| event.get("timestamp").and_then(CompactValue::as_str))
      .is_some_and(|timestamp| UtcDateTime::parse(timestamp).unwrap() > since)
  }

  /// A false "not compacted" compacts a session twice and a false "compacted" skips a compaction, so the backward read
  /// must decide as the full read does.
  #[test]
  fn the_backward_read_decides_as_the_full_read() {
    let home = tempfile::tempdir().unwrap();
    let mut registry = RuntimeHooks::new();
    registry.install_package("backends.claude_code", register_synthetic).unwrap();
    let registry = Arc::new(registry);
    let config = registry.load_config(home.path()).unwrap();
    let store = Store::new(config, registry.metadata_slots(), registry.store_hooks()).unwrap();
    let since = UtcDateTime::parse("2026-12-03T00:10:00Z").unwrap();
    let compacted = |minute: u32| {
      json!({"type": event_types::CONTEXT_COMPACTED,
        "timestamp": format!("2026-12-03T00:{minute:02}:00Z")})
    };
    let undated = json!({"type": event_types::CONTEXT_COMPACTED});
    let other = json!({"type": "assistant", "timestamp": "2026-12-03T00:40:00Z"});
    let lines =
      |events: &[Value]| events.iter().map(|event| format!("{event}\n")).collect::<String>();

    // (case, archived events, live events or no live log, expected decision)
    type Case = (&'static str, Vec<Value>, Option<Vec<Value>>, bool);
    let cases: [Case; 7] = [
      ("no log", vec![], None, false),
      ("no compaction", vec![], Some(vec![other.clone()]), false),
      ("after the request", vec![], Some(vec![compacted(20), other.clone()]), true),
      ("before the request", vec![], Some(vec![compacted(20), compacted(5)]), false),
      ("undated newest", vec![], Some(vec![compacted(20), undated]), true),
      ("only in an archive", vec![compacted(20)], Some(vec![other]), false),
      ("cleared chat", vec![compacted(20)], Some(vec![]), false),
    ];
    for (index, (case, archived, live, expected)) in cases.into_iter().enumerate() {
      let session_id = format!("compacted-{index}");
      let live_path = store.chat_events_path(&session_id);
      let archives = live_path.parent().unwrap().join("archives");
      fs::create_dir_all(&archives).unwrap();
      if !archived.is_empty() {
        fs::write(archives.join("chat_events.2026-W49.jsonl"), lines(&archived)).unwrap();
      }
      if let Some(live) = live {
        fs::write(&live_path, lines(&live)).unwrap();
      }
      assert_eq!(compacted_after(&store, &session_id, since).unwrap(), expected, "{case}");
      assert_eq!(from_full_read(&store, &session_id, since), expected, "{case}");
    }
  }
}
