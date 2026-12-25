//! The delivered input ids that a resumed Run restores before it takes live input again.

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::Context as _;
use charliebot_core::event_types;
use charliebot_store::Store;

use crate::midturn_delivery::delivered_input_ids;

/// `delivered_input_ids` of the Run as the session chat holds it, for a resumed Run. The read goes back from the log's
/// end only to the Run's start (`Store::run_turn_facts_sync`), on a blocking thread.
pub(crate) async fn recorded_input_ids(
  store: &Arc<Store>,
  session_id: &str,
  run_id: &str,
) -> anyhow::Result<HashSet<String>> {
  let (store, session_id, run_id) = (Arc::clone(store), session_id.to_string(), run_id.to_string());
  tokio::task::spawn_blocking(move || {
    let facts = store.run_turn_facts_sync(&session_id, &run_id, &[event_types::INPUT_DELIVERED])?;
    Ok(delivered_input_ids(&facts, &run_id))
  })
  .await
  .context("joining the delivered-input read")?
}

#[cfg(test)]
mod tests {
  use charliebot_core::utc_datetime::UtcDateTime;
  use charliebot_store::run_records::RunKind;
  use serde_json::{Value, json};

  use super::*;
  use crate::test_fixtures;

  /// A resumed Run restores the delivered ids from a read that stops at its start. Dropping one would deliver that input
  /// twice, so the set must equal the full history's: across an archive, past another run's finish record written during
  /// the Run, and after the finish claim moved the claim time.
  #[tokio::test]
  async fn a_resumed_run_reads_the_delivered_ids_the_full_history_holds() {
    let home = tempfile::tempdir().unwrap();
    let checkout = home.path().join("home");
    let config = test_fixtures::claude_config(None);
    let features = test_fixtures::features_with(&checkout, &checkout, &config, |hooks| {
      charliebot_backends::drivers::claude_code::register(hooks).map(|_| ())
    });
    let session = test_fixtures::manager_session(
      &features,
      "recorded-ids",
      "fable",
      None,
      "claude-recorded-ids",
    )
    .await;
    let store = &features.store;
    let append = async |event: Value| store.append_chat_event(&session.id, event).await.unwrap();
    let delivery = |input_id: &str, run_id: &str, minute: u32| {
      json!({"type": event_types::INPUT_DELIVERED, "input_event_id": input_id, "run_id": run_id,
        "timestamp": format!("2026-12-03T00:{minute:02}:00Z")})
    };
    let finish = |run_id: &str, minute: u32| {
      json!({"type": event_types::RUN_FINISHED, "run_id": run_id,
        "timestamp": format!("2026-12-03T00:{minute:02}:00Z")})
    };
    append(delivery("earlier", "run-earlier", 1)).await;
    append(finish("run-earlier", 2)).await;
    let mut run = test_fixtures::run_record(&session.id, "run-now", RunKind::Work);
    run.started_at = Some(UtcDateTime::parse("2026-12-03T00:10:00Z").unwrap());
    // The finish claim's time, later than every delivery below.
    run.claimed_at = Some(UtcDateTime::parse("2026-12-03T00:50:00Z").unwrap());
    let guard = store.control_lock().await;
    store.register_run_locked(&guard, &session.id, run, None).await.unwrap();
    guard.release().await.unwrap();
    append(delivery("archived", "run-now", 11)).await;
    append(finish("run-stopped-while-queued", 12)).await;
    let cutoff = UtcDateTime::parse("2100-01-01T00:00:00Z").unwrap();
    store.archive_events_before(&session.id, cutoff).await.unwrap().expect("an archive is written");
    append(delivery("live", "run-now", 30)).await;

    let full = delivered_input_ids(&store.load_all_facts(&session.id).unwrap(), "run-now");
    assert_eq!(full, HashSet::from(["archived".to_string(), "live".to_string()]));
    assert_eq!(recorded_input_ids(store, &session.id, "run-now").await.unwrap(), full);
  }
}
