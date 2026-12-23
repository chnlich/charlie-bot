//! What a web reply's cold read reads beside the reply text, gathered on the server. The answer to an unread reply
//! carries the events of the current turn, the session's recent web replies and current Now when present, the user
//! message that woke the turn when one did, the session's own Goal, and relevant unread sources. The reply CLI passes
//! them to the probe.

use charliebot_core::event_types::WEB_REPLY;
use charliebot_services::FeatureContext;
use charliebot_store::CompactValue;
use charliebot_store::metadata::SessionMetadata;
use charliebot_tasks::on_demand_context::{self, UNREAD_MATCHED_SOURCES_FIELD};
use charliebot_tasks::session_turn;
use serde_json::{Value, json};

use crate::status_record;

/// How many of the session's latest web replies the cold read sees.
const RECENT_REPLY_COUNT: usize = 3;
/// The most characters of each recent web reply that the cold read sees.
const RECENT_REPLY_MAX_CHARS: usize = 600;

/// The answer to a reply that the cold read reads: its code findings, its round, the inputs the probe reads with it, the
/// session's recent web replies and its stored Now when they exist, and the matched sources the session has not read.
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
    (session_turn::TURN_TEXT_FIELD): session_turn::turn_text(&turn),
  });
  if let Some(message) = session_turn::waking_user_message(&turn) {
    answer["user_message"] = json!(message);
  }
  if let Some(goal) = status_record::stored_goal(meta)? {
    answer["goal"] = json!(goal);
  }
  let recent = recent_replies(features, meta)?;
  if !recent.is_empty() {
    answer["recent_replies"] = json!(recent);
  }
  if let Some(now) = current_now(meta)? {
    answer["current_now"] = json!(now);
  }
  answer[UNREAD_MATCHED_SOURCES_FIELD] =
    json!(on_demand_context::unread_matched_sources(features, meta, &turn)?);
  Ok(answer)
}

/// The latest non-empty web replies the session has posted, oldest first, each cut to `RECENT_REPLY_MAX_CHARS` Unicode
/// scalar values. Empty before the session's first reply.
fn recent_replies(
  features: &FeatureContext,
  meta: &SessionMetadata,
) -> anyhow::Result<Vec<String>> {
  let events = features.store.chat_facts_of_types_sync(&meta.id, &[WEB_REPLY])?;
  let texts: Vec<&str> = events
    .iter()
    .filter_map(|event| event.get("content").and_then(CompactValue::as_str))
    .filter(|text| !text.is_empty())
    .collect();
  let latest = &texts[texts.len().saturating_sub(RECENT_REPLY_COUNT)..];
  Ok(latest.iter().map(|text| text.chars().take(RECENT_REPLY_MAX_CHARS).collect()).collect())
}

/// The session's stored Now, trimmed. `None` when the session stores none or it is blank.
fn current_now(meta: &SessionMetadata) -> anyhow::Result<Option<String>> {
  let stored = status_record::read_stored(meta)?;
  Ok(stored.and_then(|status| status.now).and_then(|now| non_blank(&now)))
}

/// The trimmed text, or `None` when it is blank.
fn non_blank(text: &str) -> Option<String> {
  let trimmed = text.trim();
  (!trimmed.is_empty()).then(|| trimmed.to_string())
}

#[cfg(test)]
mod tests {
  use charliebot_core::event_types::WEB_REPLY;
  use serde_json::json;

  use super::non_blank;
  use crate::reply::unread_reply;
  use crate::status::set_status;
  use crate::test_support::Home;

  #[tokio::test]
  async fn unread_answer_reads_turn_waking_message_and_own_goal_never_parent_goal() {
    let home = Home::new();
    let parent = home.manager("parent", None).await;
    set_status(&home.features, &parent, r#"{"goal": "Parent background goal"}"#)
      .await
      .expect("the parent Goal stores");

    let child = home.child(&parent, "child").await;
    let run_id = "reply-inputs-run";
    let user_event = json!({"type": "user", "id": "u1", "timestamp": "2026-01-01T00:00:01Z", "content": "Why is A slow?"});
    home.append(&child, user_event).await;
    home.launch_run(&child, run_id, &["u1"], "2026-01-01T00:00:02Z");

    // Without its own Goal, the child carries user_message and turn_text, and omits the parent's Goal.
    let unread =
      unread_reply(&home.features, &child, "回复全文。", Some(run_id), None).await.unwrap();
    assert!(unread["turn_text"].as_str().unwrap().contains("Why is A slow?"), "{unread}");
    assert_eq!(unread["user_message"], json!("Why is A slow?"));
    assert!(unread.get("goal").is_none(), "parent Goal must never reach the probe: {unread}");
    assert!(
      unread["unread_matched_sources"].is_array(),
      "the matched sources are always present: {unread}"
    );

    // With its own Goal set, the child carries its own Goal.
    set_status(&home.features, &child, r#"{"goal": "Own child goal"}"#)
      .await
      .expect("own Goal stores");
    let unread =
      unread_reply(&home.features, &child, "回复全文。", Some(run_id), None).await.unwrap();
    assert_eq!(unread["goal"], json!("Own child goal"));

    // After a new turn woken by a child_report instead of a user message, user_message is omitted.
    home.end_run(&child, run_id, "2026-01-01T00:00:03Z");
    home
      .append(
        &child,
        json!({"type": "master_done", "id": "d1", "timestamp": "2026-01-01T00:00:03Z"}),
      )
      .await;
    home
      .append(
        &child,
        json!({"type": "child_report", "id": "c1", "timestamp": "2026-01-01T00:00:04Z", "summary": "worker finished"}),
      )
      .await;
    let next_run = "reply-inputs-run-2";
    home.launch_run(&child, next_run, &["c1"], "2026-01-01T00:00:05Z");
    let unread =
      unread_reply(&home.features, &child, "回复全文。", Some(next_run), None).await.unwrap();
    assert!(
      unread.get("user_message").is_none(),
      "child_report turn has no waking user message: {unread}"
    );
    assert_eq!(unread["goal"], json!("Own child goal"));
  }

  /// The recent replies and the stored Now ride with the unread answer only when they exist: the latest three non-empty
  /// replies oldest first, each cut to 600 characters on a character boundary, and a Now that is set and not blank.
  #[tokio::test]
  async fn recent_replies_and_the_stored_now_ride_with_the_unread_answer_only_when_present() {
    let home = Home::new();
    let session = home.manager("replying", None).await;
    let bare = unread_reply(&home.features, &session, "The reply.", None, None).await.unwrap();
    assert!(bare.get("recent_replies").is_none() && bare.get("current_now").is_none(), "{bare}");

    for index in 1..=4 {
      home.append(&session, json!({"type": WEB_REPLY, "content": format!("reply {index}")})).await;
    }
    home.append(&session, json!({"type": WEB_REPLY, "content": ""})).await;
    let latest = unread_reply(&home.features, &session, "The reply.", None, None).await.unwrap();
    assert_eq!(latest["recent_replies"], json!(["reply 2", "reply 3", "reply 4"]), "{latest}");

    // Seven hundred three-byte characters: a byte cut would split one, so the kept text is six hundred characters.
    let long = "\u{4e2d}".repeat(700);
    home.append(&session, json!({"type": WEB_REPLY, "content": long})).await;
    let cut = unread_reply(&home.features, &session, "The reply.", None, None).await.unwrap();
    let kept = cut["recent_replies"][2].as_str().expect("the newest reply is kept");
    assert_eq!(kept.chars().count(), 600, "{cut}");
    assert!(kept.chars().all(|c| c == '\u{4e2d}'), "{cut}");

    set_status(&home.features, &session, r#"{"now": "  Waiting on the build.  "}"#)
      .await
      .expect("Now stores");
    let with_now = unread_reply(&home.features, &session, "The reply.", None, None).await.unwrap();
    assert_eq!(with_now["current_now"], json!("Waiting on the build."), "{with_now}");
  }

  #[test]
  fn a_blank_now_reads_as_none_and_a_padded_one_is_trimmed() {
    assert_eq!(non_blank("  Waiting on the build.  "), Some("Waiting on the build.".to_string()));
    assert_eq!(non_blank(" \t "), None);
    assert_eq!(non_blank(""), None);
  }
}
