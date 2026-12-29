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
use charliebot_tasks::plan_close_gate;
use serde_json::{Value, json};

use crate::cold_read_record::{self, CheckRecord};
use crate::reply_history;
use crate::reply_shared::{WebReplyError, require_session};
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
    patch.remaining.as_ref().is_some_and(Vec::is_empty) && !stored_remaining.is_empty();
  if !emptying {
    return Ok(());
  }
  let blockers = plan_close_gate::session_blockers(features, session_id)?;
  if blockers.is_empty() {
    return Ok(());
  }
  Err(WebReplyError::refused(
    StatusCode::CONFLICT,
    format!(
      "Status set refused; nothing was stored: emptying Remaining while these approved plans stay open:\n- {}",
      blockers.join("\n- ")
    ),
  ))
}

/// Record one read of the plan close that `check` names in its target. A read that gave no answer records the finding
/// that names its reason. The answer's `submissions` is the count of this target's records, this one included.
pub(crate) async fn record(
  features: &FeatureContext,
  session_id: &str,
  check: CheckRecord<'_>,
) -> Result<Value, WebReplyError> {
  require_session(features, session_id).await?;
  let target = check.target.expect("a validated plan-close check carries its target");
  cold_read_record::record(features, session_id, check).await?;
  let events = reply_history::facts_of_types(features, session_id, &[COLD_READ_CHECK]).await?;
  let submissions =
    events.iter().filter(|event| plan_close_gate::is_close_read(event, target)).count();
  Ok(json!({"submissions": submissions}))
}

#[cfg(test)]
mod tests {
  use axum::http::{Method, StatusCode};
  use serde_json::json;

  use crate::test_support::Home;

  #[tokio::test]
  async fn each_recorded_submission_counts_for_its_target() {
    let home = Home::new();
    let sid = home.manager("session", None).await;
    let mut body = json!({
      "session_id": sid,
      "name": "plan_close",
      "backend": "judge",
      "findings": ["MISSING | fit the pump | the plan promises a pump"],
      "report_sha256": "ab".repeat(32),
    });
    for (target, submissions) in
      [("plan 3 v1", 1), ("plan 4 v1", 1), ("plan 3 v1", 2), ("plan 3 v2", 1), ("plan 3 v1", 3)]
    {
      body["target"] = json!(target);
      let (status, answer) =
        home.send(Method::POST, "/api/internal/web/cold-read-check", Some(body.clone())).await;
      assert_eq!(
        (status, answer),
        (StatusCode::OK, json!({"submissions": submissions})),
        "{target}"
      );
    }

    body.as_object_mut().unwrap().remove("report_sha256");
    let (status, detail) =
      home.send(Method::POST, "/api/internal/web/cold-read-check", Some(body)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(detail["detail"][0]["loc"], json!(["body", "report_sha256"]));
  }
}
