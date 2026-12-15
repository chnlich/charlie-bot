//! What a web reply's cold read reads beside the reply text, gathered on the server. The answer to an unread reply
//! carries the events of the current turn, read the way the status path reads them, the user message that woke the turn
//! when one did, and the session's own Goal. The reply CLI passes them to the probe.

use charliebot_services::FeatureContext;
use charliebot_store::metadata::SessionMetadata;
use charliebot_tasks::on_demand_context::{self, UNREAD_MATCHED_SOURCES_FIELD};
use charliebot_tasks::session_turn;
use serde_json::{Value, json};

use crate::status_record;

/// The answer to a reply that the cold read reads: its code findings, its round, the inputs the probe reads with it, and
/// the matched sources the session has not read.
pub(crate) fn unread_answer(
  features: &FeatureContext,
  meta: &SessionMetadata,
  code_findings: Vec<String>,
  round: usize,
) -> anyhow::Result<Value> {
  let turn = session_turn::current_turn(features, &meta.id)?;
  let mut answer = json!({
    "unread": true,
    "code_findings": code_findings,
    "round": round,
    "turn_text": session_turn::turn_text(&turn),
  });
  if let Some(message) = session_turn::waking_user_message(&turn) {
    answer["user_message"] = json!(message);
  }
  if let Some(goal) = status_record::stored_goal(meta)? {
    answer["goal"] = json!(goal);
  }
  answer[UNREAD_MATCHED_SOURCES_FIELD] = json!(on_demand_context::unread_matched_sources(features, meta, &turn)?);
  Ok(answer)
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use crate::reply::unread_reply;
  use crate::status::set_status;
  use crate::test_support::Home;

  #[tokio::test]
  async fn unread_answer_reads_turn_waking_message_and_own_goal_never_parent_goal() {
    let home = Home::new();
    let parent = home.manager("parent", None).await;
    set_status(&home.features, &parent, r#"{"goal": "Parent background goal"}"#).await.expect("the parent Goal stores");

    let child = home.child(&parent, "child").await;
    let run_id = "reply-inputs-run";
    let user_event =
      json!({"type": "user", "id": "u1", "timestamp": "2026-01-01T00:00:01Z", "content": "Why is A slow?"});
    home.append(&child, user_event).await;
    home.launch_run(&child, run_id, &["u1"], "2026-01-01T00:00:02Z");

    // Without its own Goal, the child carries user_message and turn_text, and omits the parent's Goal.
    let unread = unread_reply(&home.features, &child, "回复全文。", Some(run_id), None).await.unwrap();
    assert!(unread["turn_text"].as_str().unwrap().contains("Why is A slow?"), "{unread}");
    assert_eq!(unread["user_message"], json!("Why is A slow?"));
    assert!(unread.get("goal").is_none(), "parent Goal must never reach the probe: {unread}");
    assert!(unread["unread_matched_sources"].is_array(), "the matched sources are always present: {unread}");

    // With its own Goal set, the child carries its own Goal.
    set_status(&home.features, &child, r#"{"goal": "Own child goal"}"#).await.expect("own Goal stores");
    let unread = unread_reply(&home.features, &child, "回复全文。", Some(run_id), None).await.unwrap();
    assert_eq!(unread["goal"], json!("Own child goal"));

    // After a new turn woken by a child_report instead of a user message, user_message is omitted.
    home.end_run(&child, run_id, "2026-01-01T00:00:03Z");
    home.append(&child, json!({"type": "master_done", "id": "d1", "timestamp": "2026-01-01T00:00:03Z"})).await;
    home
      .append(
        &child,
        json!({"type": "child_report", "id": "c1", "timestamp": "2026-01-01T00:00:04Z", "summary": "worker finished"}),
      )
      .await;
    let next_run = "reply-inputs-run-2";
    home.launch_run(&child, next_run, &["c1"], "2026-01-01T00:00:05Z");
    let unread = unread_reply(&home.features, &child, "回复全文。", Some(next_run), None).await.unwrap();
    assert!(unread.get("user_message").is_none(), "child_report turn has no waking user message: {unread}");
    assert_eq!(unread["goal"], json!("Own child goal"));
  }
}
