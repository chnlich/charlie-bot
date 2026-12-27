//! The dispatch rounds of a script-run task spec: the holds of one spec file, counted within the calling run.
//!
//! A held read is recorded as a `cold_read_check` named `task_conditions`, with the spec file's absolute path as its
//! `target` and the calling run's id. The rounds are `reply_rounds::round_of`: a spec file is held at most twice, and
//! its third submission dispatches with the findings of its held reads.

use std::sync::Arc;

use axum::http::StatusCode;
use charliebot_core::event_types::{
  AGENT_MESSAGE, COLD_READ_CHECK, MASTER_DONE, RUN_FINISHED, RUN_ID,
};
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_services::FeatureContext;
use charliebot_store::{ChatEvent, CompactValue, SESSION_NOT_FOUND_DETAIL, StoreError};
use charliebot_tasks::cold_read;
use serde_json::{Value, json};
use time::Duration;

use crate::cold_read_record::cold_read_record_name;
use crate::reply_history;
use crate::reply_rounds::{self, CheckRecord, Round};
use crate::reply_shared::WebReplyError;

/// The event types the walk back reads: the holds, and the frequent facts whose age ends the walk.
const WALK_TYPES: [&str; 4] = [COLD_READ_CHECK, RUN_FINISHED, MASTER_DONE, AGENT_MESSAGE];

/// How far an event's stamp may trail the log's order: a writer stamps its event before it appends it.
const STAMP_SLACK: Duration = Duration::seconds(60);

/// Whether the submission of the spec file `target` reads, or posts with its recorded findings: `{"read": bool,
/// "findings": [..]}`. Only the held reads of this spec file in the calling run count. An unknown session is refused
/// with 404.
pub(crate) async fn round(
  features: &FeatureContext,
  session_id: &str,
  target: &str,
  run_id: Option<&str>,
) -> Result<Value, WebReplyError> {
  require_session(features, session_id).await?;
  let events = held_read_events(features, session_id, run_id).await?;
  let records: Vec<CheckRecord> = events
    .iter()
    .filter(|event| is_held_read_of(event, target, run_id))
    .map(reply_rounds::check_record_of)
    .collect();
  Ok(match reply_rounds::round_of(&records) {
    Round::Read { .. } => json!({"read": true, "findings": []}),
    Round::Post { findings } => json!({"read": false, "findings": findings}),
  })
}

/// The session's cold-read events that can hold a read of the run `run_id`, in log order. A run records its holds after
/// it starts, so the walk back from the log's end stops at the first older event: a long-lived session's whole history is
/// hundreds of megabytes. Without a started run the whole history answers.
async fn held_read_events(
  features: &FeatureContext,
  session_id: &str,
  run_id: Option<&str>,
) -> Result<Vec<ChatEvent>, WebReplyError> {
  let started_at = match run_id {
    Some(run_id) => {
      features.store.read_run_sync(session_id, run_id)?.and_then(|run| run.started_at)
    }
    None => None,
  };
  let Some(started_at) = started_at else {
    return Ok(reply_history::facts_of_types(features, session_id, &[COLD_READ_CHECK]).await?);
  };
  let floor = started_at.into_inner() - STAMP_SLACK;
  let store = Arc::clone(&features.store);
  let session_id = session_id.to_string();
  let events = tokio::task::spawn_blocking(move || {
    let mut events = Vec::new();
    store.newest_chat_fact_sync(&session_id, &WALK_TYPES, |event| {
      let older = event
        .get("timestamp")
        .and_then(CompactValue::as_str)
        .and_then(|stamp| UtcDateTime::parse(stamp).ok())
        .is_some_and(|stamp| stamp.into_inner() < floor);
      if older {
        return Some(());
      }
      if event.get("type").and_then(CompactValue::as_str) == Some(COLD_READ_CHECK) {
        events.push(event);
      }
      None
    })?;
    events.reverse();
    Ok::<_, StoreError>(events)
  })
  .await
  .map_err(|error| anyhow::anyhow!("the held-read walk stopped: {error}"))??;
  Ok(events)
}

/// Record one read of the spec file `target`: its backend, the answer that gave the findings when there is one, and the
/// findings. A read that gave no answer records the finding that names its reason.
pub(crate) async fn record(
  features: &FeatureContext,
  session_id: &str,
  target: &str,
  run_id: Option<&str>,
  backend: &str,
  answer: Option<&str>,
  findings: &[String],
) -> Result<Value, WebReplyError> {
  require_session(features, session_id).await?;
  let mut event = json!({
    "type": COLD_READ_CHECK,
    "content": "Cold read of a task spec",
    "name": cold_read::TASK_CONDITIONS,
    "target": target,
    "backend": backend,
    "findings": findings,
  });
  if let Some(answer) = answer {
    event["answer"] = json!(answer);
  }
  if let Some(run_id) = run_id {
    event[RUN_ID] = json!(run_id);
  }
  features
    .store
    .persist_and_broadcast(session_id, event)
    .await
    .map_err(|error| WebReplyError::Failed(error.into()))?;
  Ok(json!({}))
}

/// Whether a cold-read event is a recorded read of the spec file `target` in the run `run_id`.
fn is_held_read_of(event: &CompactValue, target: &str, run_id: Option<&str>) -> bool {
  cold_read_record_name(event) == Some(cold_read::TASK_CONDITIONS)
    && event.get("target").and_then(CompactValue::as_str) == Some(target)
    && event.get(RUN_ID).and_then(CompactValue::as_str) == run_id
}

async fn require_session(features: &FeatureContext, session_id: &str) -> Result<(), WebReplyError> {
  features
    .store
    .get_session(session_id)
    .await?
    .map(|_| ())
    .ok_or_else(|| WebReplyError::refused(StatusCode::NOT_FOUND, SESSION_NOT_FOUND_DETAIL))
}

#[cfg(test)]
mod tests {
  use axum::http::{Method, StatusCode};
  use charliebot_core::utc_datetime::UtcDateTime;
  use serde_json::{Value, json};

  use crate::test_support::Home;

  const SPEC: &str = "/synthetic/specs/page-load-check.md";

  fn read_of(body: &Value) -> bool {
    body["read"].as_bool().expect("the round answers a boolean read")
  }

  #[tokio::test]
  async fn a_spec_file_is_held_twice_and_its_third_submission_posts_with_the_findings() {
    let home = Home::new();
    let sid = home.manager("session", None).await;
    let round = json!({"session_id": sid, "target": SPEC});
    let held = json!({
      "session_id": sid,
      "name": "task_conditions",
      "target": SPEC,
      "backend": "probe",
      "findings": ["the page timeout is 60 seconds"],
      "answer": "(1) the page timeout is 60 seconds",
    });

    let (status, body) =
      home.send(Method::POST, "/api/internal/task-conditions/round", Some(round.clone())).await;
    assert_eq!(status, StatusCode::OK);
    assert!(read_of(&body), "a first submission is read");

    let (status, _) =
      home.send(Method::POST, "/api/internal/web/cold-read-check", Some(held.clone())).await;
    assert_eq!(status, StatusCode::OK);
    let (_, body) =
      home.send(Method::POST, "/api/internal/task-conditions/round", Some(round.clone())).await;
    assert!(read_of(&body), "one held read leads to a second read");

    home.send(Method::POST, "/api/internal/web/cold-read-check", Some(held)).await;
    let (_, body) =
      home.send(Method::POST, "/api/internal/task-conditions/round", Some(round)).await;
    assert!(!read_of(&body), "the third submission posts");
    assert_eq!(body["findings"], json!(["the page timeout is 60 seconds"]));
  }

  #[tokio::test]
  async fn a_run_counts_its_own_holds_and_not_an_earlier_runs() {
    let home = Home::new();
    let sid = home.manager("session", None).await;
    let features = &home.features;
    let findings = ["the page timeout is 60 seconds".to_string()];
    let hold =
      |run: &'static str| super::record(features, &sid, SPEC, Some(run), "probe", None, &findings);
    hold("earlier").await.unwrap();
    hold("earlier").await.unwrap();
    home.launch_run(&sid, "current", &[], &UtcDateTime::now().to_str());
    let read =
      async || read_of(&super::round(features, &sid, SPEC, Some("current")).await.unwrap());
    assert!(read().await, "an earlier run's holds do not count");
    hold("current").await.unwrap();
    hold("current").await.unwrap();
    assert!(!read().await, "the run's third submission posts");
  }

  #[tokio::test]
  async fn a_held_read_of_another_spec_file_is_not_counted() {
    let home = Home::new();
    let sid = home.manager("session", None).await;
    let other = json!({
      "session_id": sid,
      "name": "task_conditions",
      "target": "/synthetic/specs/other.md",
      "backend": "probe",
      "findings": ["pages without a title are left out"],
    });
    home.send(Method::POST, "/api/internal/web/cold-read-check", Some(other)).await;
    let (status, body) = home
      .send(
        Method::POST,
        "/api/internal/task-conditions/round",
        Some(json!({"session_id": sid, "target": SPEC})),
      )
      .await;
    assert_eq!(status, StatusCode::OK);
    assert!(read_of(&body), "only holds of this spec file count");
  }

  #[tokio::test]
  async fn an_unknown_session_is_refused() {
    let home = Home::new();
    let (status, _) = home
      .send(
        Method::POST,
        "/api/internal/task-conditions/round",
        Some(json!({"session_id": "missing", "target": SPEC})),
      )
      .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
  }
}
