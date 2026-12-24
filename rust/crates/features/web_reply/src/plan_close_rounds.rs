//! The web reply side of the plan close: the Remaining refusal, and the submissions of one approved
//! plan version: each `plan_close` record counts toward the holds, over the whole session and whatever
//! report file the read judged.
//!
//! A recorded check is a `cold_read_check` named `plan_close`, with the plan id and approved version as its `target`
//! and the report file's digest as its `report_sha256`. The answer carries the count of the target's records after
//! this one, so the command knows whether this submission is the third that closes whatever its read gave.

use axum::http::StatusCode;
use charliebot_core::event_types::COLD_READ_CHECK;
use charliebot_services::FeatureContext;
use charliebot_store::{CompactValue, SESSION_NOT_FOUND_DETAIL};
use charliebot_tasks::cold_read;
use charliebot_tasks::plan_close_gate;
use serde_json::{Value, json};

use crate::cold_read_record::{self, CheckRecord, cold_read_record_name};
use crate::reply_history;
use crate::reply_shared::WebReplyError;
use crate::status_patch::StatusPatch;

/// Refuse a set that turns a non-empty stored Remaining list into an empty one while the session holds a covered
/// approved plan that is still open: the plan's `completed` close is where the delivery is compared with the approved
/// texts, so the list cannot empty before it. The check stores nothing.
pub(crate) fn refuse_emptying(
  features: &FeatureContext,
  session_id: &str,
  patch: &StatusPatch,
  stored_remaining: &[String],
) -> Result<(), WebReplyError> {
  let emptying =
    patch.remaining.as_ref().is_some_and(|next| next.is_empty()) && !stored_remaining.is_empty();
  if !emptying {
    return Ok(());
  }
  let blockers = plan_close_gate::session_blockers(features, session_id)?;
  if blockers.is_empty() {
    return Ok(());
  }
  let lines: Vec<String> = blockers.iter().map(|blocker| format!("- {blocker}")).collect();
  Err(WebReplyError::refused(
    StatusCode::CONFLICT,
    format!(
      "Status set refused; nothing was stored: emptying Remaining while these approved plans stay open:\n{}",
      lines.join("\n")
    ),
  ))
}

/// Record one read of the plan close `target`: its backend, the answer that gave the findings when there is one, the
/// findings, and the digest of the report file's bytes. A read that gave no answer records the finding that names its
/// reason. The answer's `submissions` is the count of this target's records, this one included.
pub(crate) async fn record(
  features: &FeatureContext,
  session_id: &str,
  target: &str,
  backend: &str,
  answer: Option<&str>,
  findings: &[String],
  report_sha256: &str,
) -> Result<Value, WebReplyError> {
  require_session(features, session_id).await?;
  cold_read_record::record(
    features,
    session_id,
    CheckRecord {
      name: cold_read::PLAN_CLOSE,
      backend,
      answer,
      digest_field: cold_read::REPORT_SHA256_FIELD,
      digest: report_sha256,
      findings: Some(findings),
      passed: None,
      run: None,
      link: None,
      target: Some(target),
    },
  )
  .await?;
  let events = reply_history::facts_of_types(features, session_id, &[COLD_READ_CHECK]).await?;
  let submissions = events.iter().filter(|event| is_plan_close_of(event, target)).count();
  Ok(json!({"submissions": submissions}))
}

/// Whether a cold-read event is a recorded read of the plan close `target`.
fn is_plan_close_of(event: &CompactValue, target: &str) -> bool {
  cold_read_record_name(event) == Some(cold_read::PLAN_CLOSE)
    && event.get("target").and_then(CompactValue::as_str) == Some(target)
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
  use serde_json::json;

  use crate::test_support::Home;

  const TARGET: &str = "plan 3 v1";

  fn check(findings: &[&str]) -> serde_json::Value {
    json!({
      "session_id": "SESSION",
      "name": "plan_close",
      "target": TARGET,
      "backend": "judge",
      "findings": findings,
      "report_sha256": "ab".repeat(32),
      "answer": "MISSING | fit the pump | the plan promises a pump",
    })
  }

  #[tokio::test]
  async fn each_recorded_submission_counts_for_its_target() {
    let home = Home::new();
    let sid = home.manager("session", None).await;
    let mut body = check(&["MISSING | fit the pump | the plan promises a pump"]);
    body["session_id"] = json!(sid);

    for expected in [1usize, 2, 3] {
      let (status, answer) =
        home.send(Method::POST, "/api/internal/web/cold-read-check", Some(body.clone())).await;
      assert_eq!(status, StatusCode::OK);
      assert_eq!(answer["submissions"], json!(expected));
    }
  }

  #[tokio::test]
  async fn a_record_of_another_target_is_not_counted() {
    let home = Home::new();
    let sid = home.manager("session", None).await;
    let mut other = check(&[]);
    other["session_id"] = json!(sid);
    other["target"] = json!("plan 4 v1");
    home.send(Method::POST, "/api/internal/web/cold-read-check", Some(other)).await;

    let mut body = check(&[]);
    body["session_id"] = json!(sid);
    let (status, answer) =
      home.send(Method::POST, "/api/internal/web/cold-read-check", Some(body)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(answer["submissions"], json!(1));
  }

  #[tokio::test]
  async fn a_plan_close_check_needs_its_target_findings_and_report_digest() {
    let home = Home::new();
    let sid = home.manager("session", None).await;
    let mut body = check(&[]);
    body["session_id"] = json!(sid);
    body.as_object_mut().unwrap().remove("report_sha256");
    let (status, detail) =
      home.send(Method::POST, "/api/internal/web/cold-read-check", Some(body)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(detail["detail"][0]["loc"], json!(["body", "report_sha256"]));
  }
}
