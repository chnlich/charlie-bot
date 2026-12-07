//! The idle marker: a parent message that keeps its child waiting for the next message.
//!
//! A parent sends such a message with `charliebot session send --idle`. The route admits it as an `agent_message` with
//! the key `idle: true` (`event_types::IDLE`), and only the target's task parent may send it. The pending-wake check
//! passes a turn whose inputs all come from the parent and whose newest input carries the key. The check reads the
//! session's events when it runs, so the marker keeps no state.

use anyhow::Context;
use charliebot_core::event_types::{
  AGENT_MESSAGE, FROM_SESSION, IDLE, INPUT_EVENT_TYPES, MASTER_DONE, USER, is_real_user_message,
};
use charliebot_registry::FeatureContext;
use charliebot_store::CompactValue;
use serde_json::Value;

/// Whether the session's current turn passes the idle rule.
///
/// The turn is the events after the previous `master_done`, read now, so a parent message queued during the turn counts.
/// That boundary is the one `charliebot_tasks::session_turn::split_turn` reads; this crate does not depend on that crate.
/// The rule needs at least one input, every input an `agent_message` from the session's task parent, and the newest
/// input marked idle. A session with no task parent passes no turn. The inputs are picked by `is_turn_input`.
pub fn turn_waits_for_parent(features: &FeatureContext, session_id: &str) -> anyhow::Result<bool> {
  let meta = features
    .store
    .read_metadata_fresh(session_id)
    .map_err(|error| anyhow::anyhow!("read the metadata of session {session_id}: {error:?}"))?
    .with_context(|| format!("session {session_id} has no metadata"))?;
  let Some(parent_id) = meta.task_parent_id else {
    return Ok(false);
  };
  let loaded = features.store.load_chat_events_shared_sync(session_id)?;
  let events = loaded.as_slice();
  let start = events
    .iter()
    .rposition(|event| event.get("type").and_then(CompactValue::as_str) == Some(MASTER_DONE))
    .map_or(0, |index| index + 1);
  let turn: Vec<Value> = events[start..].iter().map(|event| event.as_ref().to_value()).collect();
  let inputs: Vec<&Value> = turn.iter().filter(|event| is_turn_input(event)).collect();
  let Some(newest) = inputs.last() else {
    return Ok(false);
  };
  let all_from_parent =
    inputs.iter().all(|event| event["type"] == AGENT_MESSAGE && event[FROM_SESSION] == parent_id.as_str());
  let passes = all_from_parent && newest[IDLE] == true;
  if passes {
    tracing::info!(
      target: "charliebot_web_reply",
      session = %session_id,
      parent = %parent_id,
      inputs = inputs.len(),
      "pending_wake_idle_pass"
    );
  }
  Ok(passes)
}

/// Whether a turn event is an input the input path wrote, not a stream event. The Claude stream writes its tool results
/// as `user` events, so a `user` event counts only as a real user message: the input path writes one with a top-level
/// `content`, and a stream event carries its text under `message`. The other input types never come from the stream.
fn is_turn_input(event: &Value) -> bool {
  match event["type"].as_str() {
    Some(USER) => is_real_user_message(event),
    Some(event_type) => INPUT_EVENT_TYPES.contains(&event_type),
    None => false,
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use charliebot_core::event_types::{CHILD_REPORT, USER};
  use charliebot_registry::turn::{CheckResult, TurnInput};
  use charliebot_triggers::triggers::TriggerManager;
  use serde_json::json;

  use super::*;
  use crate::pending_wake::check_pending_wake;
  use crate::test_support::Home;

  /// An `agent_message` from `from`, marked idle when `idle` is set: the shape the route admits.
  fn agent_message(from: &str, idle: bool) -> Value {
    let mut event = json!({"type": AGENT_MESSAGE, "content": "status please", FROM_SESSION: from});
    if idle {
      event[IDLE] = json!(true);
    }
    event
  }

  /// A turn-end input over the session's stored events, as the checkpoint reads them.
  fn turn_input(home: &Home, session_id: &str) -> TurnInput {
    TurnInput {
      session_id: session_id.to_string(),
      colleague_read_only: false,
      parent_approved: false,
      exit_code: 0,
      continuation_failed: false,
      status: json!({"goal": "a goal", "waiting": []}),
      status_checked_at: None,
      last_input_provenance: None,
      turn: home.events(session_id),
    }
  }

  /// A home whose startup state holds the trigger manager, as the server's does, for the whole check.
  fn new_home() -> Home {
    let home = Home::new();
    home
      .features
      .startup
      .insert(Arc::new(TriggerManager::new(Arc::clone(&home.features))))
      .expect("the trigger manager registers");
    home
  }

  /// A parent with a child manager under it.
  async fn parent_and_child() -> (Home, String, String) {
    let home = new_home();
    let parent = home.manager("parent", None).await;
    let child = home.child(&parent, "child").await;
    (home, parent, child)
  }

  #[tokio::test]
  async fn a_turn_whose_only_input_is_an_idle_message_from_the_parent_passes() {
    let (home, parent, child) = parent_and_child().await;
    home.append(&child, agent_message(&parent, true)).await;
    assert!(turn_waits_for_parent(&home.features, &child).unwrap());
    assert_eq!(check_pending_wake(&home.features, &turn_input(&home, &child)).await.unwrap(), CheckResult::Pass);
  }

  #[tokio::test]
  async fn a_parent_message_without_the_mark_blocks_the_turn_as_before() {
    let (home, parent, child) = parent_and_child().await;
    home.append(&child, agent_message(&parent, false)).await;
    let answer = check_pending_wake(&home.features, &turn_input(&home, &child)).await.unwrap();
    assert!(matches!(answer, CheckResult::Block(_)), "an unmarked message leaves the check's block: {answer:?}");
  }

  #[tokio::test]
  async fn a_turn_whose_newest_input_lacks_the_idle_mark_is_not_passed() {
    let (home, parent, child) = parent_and_child().await;
    home.append(&child, agent_message(&parent, true)).await;
    home.append(&child, agent_message(&parent, false)).await;
    assert!(!turn_waits_for_parent(&home.features, &child).unwrap());
  }

  #[tokio::test]
  async fn an_unmarked_parent_message_before_a_marked_one_passes_and_non_input_events_do_not_count() {
    let (home, parent, child) = parent_and_child().await;
    home.append(&child, agent_message(&parent, false)).await;
    home.append(&child, agent_message(&parent, true)).await;
    home.append(&child, json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "ok"}]}})).await;
    assert!(turn_waits_for_parent(&home.features, &child).unwrap());
  }

  /// The events of the reproduced turn: a real Claude run's chat events from the parent's idle message up to the turn's
  /// first `turn_hooks`, as the store wrote them, with long text trimmed. The reproduction's parent is another session,
  /// so each parent message here names `parent`, and `idle` decides whether it keeps the mark.
  fn real_turn(parent: &str, idle: bool) -> Vec<Value> {
    include_str!("../tests/fixtures/parent_idle_turn.jsonl")
      .lines()
      .map(|line| {
        let mut event: Value = serde_json::from_str(line).expect("the fixture line parses");
        if event["type"] == AGENT_MESSAGE {
          event[FROM_SESSION] = json!(parent);
          if !idle {
            event.as_object_mut().expect("a chat event is an object").remove(IDLE);
          }
        }
        event
      })
      .collect()
  }

  #[tokio::test]
  async fn a_real_claude_turn_after_the_idle_message_passes_though_its_tool_results_are_user_events() {
    let (home, parent, child) = parent_and_child().await;
    for event in real_turn(&parent, true) {
      home.append(&child, event).await;
    }
    assert_eq!(check_pending_wake(&home.features, &turn_input(&home, &child)).await.unwrap(), CheckResult::Pass);
  }

  #[tokio::test]
  async fn the_same_real_claude_turn_without_the_mark_blocks() {
    let (home, parent, child) = parent_and_child().await;
    for event in real_turn(&parent, false) {
      home.append(&child, event).await;
    }
    let answer = check_pending_wake(&home.features, &turn_input(&home, &child)).await.unwrap();
    assert!(matches!(answer, CheckResult::Block(_)), "an unmarked parent message blocks the turn: {answer:?}");
  }

  #[tokio::test]
  async fn an_operator_message_in_the_turn_blocks_the_pass() {
    let (home, parent, child) = parent_and_child().await;
    home.append(&child, agent_message(&parent, true)).await;
    home.append(&child, json!({"type": USER, "content": "a web message"})).await;
    assert!(!turn_waits_for_parent(&home.features, &child).unwrap());
  }

  #[tokio::test]
  async fn a_worker_report_in_the_turn_blocks_the_pass() {
    let (home, parent, child) = parent_and_child().await;
    home.append(&child, agent_message(&parent, true)).await;
    home.append(&child, json!({"type": CHILD_REPORT, "content": "done"})).await;
    assert!(!turn_waits_for_parent(&home.features, &child).unwrap());
  }

  #[tokio::test]
  async fn an_idle_message_from_a_sibling_does_not_pass_the_turn() {
    let (home, parent, child) = parent_and_child().await;
    let sibling = home.child(&parent, "sibling").await;
    home.append(&child, agent_message(&sibling, true)).await;
    assert!(!turn_waits_for_parent(&home.features, &child).unwrap());
  }

  #[tokio::test]
  async fn a_message_queued_during_the_turn_counts_and_an_earlier_turn_does_not() {
    let (home, parent, child) = parent_and_child().await;
    home.append(&child, json!({"type": USER, "content": "an earlier web message"})).await;
    home.append(&child, json!({"type": "master_done"})).await;
    assert!(!turn_waits_for_parent(&home.features, &child).unwrap(), "the earlier turn is not this turn");
    home.append(&child, agent_message(&parent, true)).await;
    assert!(turn_waits_for_parent(&home.features, &child).unwrap());
  }

  #[tokio::test]
  async fn a_turn_with_no_input_does_not_pass() {
    let (home, _parent, child) = parent_and_child().await;
    assert!(!turn_waits_for_parent(&home.features, &child).unwrap());
  }

  #[tokio::test]
  async fn a_root_session_passes_no_turn() {
    let home = new_home();
    let root = home.manager("root", None).await;
    let other = home.manager("other", None).await;
    home.append(&root, agent_message(&other, true)).await;
    assert!(!turn_waits_for_parent(&home.features, &root).unwrap());
  }
}
