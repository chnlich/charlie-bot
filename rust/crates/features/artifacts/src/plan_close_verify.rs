//! The server half of the plan-close gate: what `close` checks before the closed mark of a covered plan lands.

use std::fs;
use std::io::ErrorKind;

use charliebot_core::{event_types, posix_path, text_repr};
use charliebot_store::Store;
use charliebot_store::compact::CompactValue;
use charliebot_tasks::cold_read;
use charliebot_tasks::plan_close_gate;
use serde_json::{Map, Value};

use crate::plan_paths;
use crate::plan_verbs::{VerbError, close_plan, escaped, require_plan};
use crate::plans::{self, PlanCloseMode};

/// The change of `close`: a `report` belongs to a `completed` close alone, and a covered plan closed as `completed`
/// passes the plan-close gate before the closed mark lands.
pub(crate) fn close_plan_gated(
  store: &Store,
  session_id: &str,
  plans: &mut [Value],
  plan_id: &Value,
  close_as: PlanCloseMode,
  report: Option<&str>,
) -> Result<Map<String, Value>, VerbError> {
  if report.is_some() && close_as != PlanCloseMode::Completed {
    return Err(VerbError::Refused(format!(
      "--report belongs to a completed close; plan {} closes as {} without it",
      text_repr::value_str(plan_id),
      close_as.as_str()
    )));
  }
  let index = require_plan(plans, plan_id)?;
  let gated = close_as == PlanCloseMode::Completed && plan_close_gate::covered_open(&plans[index]);
  if gated {
    verify_plan_close(store, session_id, &plans[index], report)?;
  }
  close_plan(plans, plan_id, close_as)
}

/// The server half of the plan-close gate. The report file's digest must match a recorded `plan_close` check of the
/// same plan and approved version that has no findings, or that sits at the third submission or later; anything else
/// refuses the close, so a direct call that skipped the read cannot close a covered plan.
fn verify_plan_close(
  store: &Store,
  session_id: &str,
  plan: &Value,
  report: Option<&str>,
) -> Result<(), VerbError> {
  let plan_id = plan.get("id").cloned().unwrap_or(Value::Null);
  let Some(report) = report else {
    return Err(VerbError::Refused(format!(
      "closing plan {} as completed needs --report <file>: the delivery page or a text file with the delivery text",
      text_repr::value_str(&plan_id)
    )));
  };
  let session_dir = store.session_dir(session_id);
  let (candidate, relative) =
    plan_paths::resolve_plan_file(&session_dir, &posix_path::normpath(report));
  if relative.is_none() {
    return Err(VerbError::Refused(format!(
      "report {} resolves outside the session directory",
      text_repr::str_repr(report)
    )));
  }
  let bytes = match fs::read(&candidate) {
    Ok(bytes) => bytes,
    Err(error) if error.kind() == ErrorKind::NotFound => {
      return Err(VerbError::Refused(format!(
        "report {} not found inside the session directory",
        text_repr::str_repr(report)
      )));
    }
    Err(error) => return Err(escaped(plans::os_escape(&error, &candidate))),
  };
  if bytes.is_empty() {
    return Err(VerbError::Refused(format!("report {} is empty", text_repr::str_repr(report))));
  }
  let digest = text_repr::sha256_bytes_hex(&bytes);
  let target = plan_close_gate::close_target(plan);
  let events = store
    .chat_facts_of_types_sync(session_id, &[event_types::COLD_READ_CHECK])
    .map_err(|error| VerbError::Failed { kind: "RuntimeError", detail: error.to_string() })?;
  let mut position = 0usize;
  let mut allowed = false;
  for event in &events {
    if event.get("name").and_then(CompactValue::as_str) != Some(cold_read::PLAN_CLOSE)
      || event.get("target").and_then(CompactValue::as_str) != Some(target.as_str())
    {
      continue;
    }
    position += 1;
    if event.get(cold_read::REPORT_SHA256_FIELD).and_then(CompactValue::as_str)
      != Some(digest.as_str())
    {
      continue;
    }
    let no_findings = event
      .get("findings")
      .and_then(CompactValue::as_array)
      .is_none_or(|findings| findings.is_empty());
    if no_findings || position >= 3 {
      allowed = true;
    }
  }
  if allowed {
    return Ok(());
  }
  Err(VerbError::Refused(format!(
    "closing plan {} as completed needs a plan_close record of report {} for the approved plan and version; \
     run `charliebot plan close --plan {} --as completed --report {}` so the delivery is compared first",
    text_repr::value_str(&plan_id),
    text_repr::str_repr(report),
    text_repr::value_str(&plan_id),
    text_repr::str_repr(report)
  )))
}

#[cfg(test)]
mod tests {
  use std::fs;

  use charliebot_core::{event_types, text_repr};
  use charliebot_services::FeatureContext;
  use charliebot_tasks::cold_read;
  use serde_json::json;

  use crate::plan_verbs::{SessionLocks, VerbError, close};
  use crate::plans::PlanCloseMode;
  use crate::test_support::{APPROVED_REGISTRY, session_with_registry};

  /// Plan 1 approved after the coverage constant and still open.
  const COVERED_APPROVED_REGISTRY: &str = r#"{"plans": [{"id": 1, "title": "P1", "versions": [{"v": 1, "file": "artifacts/plan_01.html"}],
    "takeoff": {"v": 1, "at": "2026-12-26T00:00:00Z"}, "closed": null}]}"#;

  /// Write `name` into the session directory and answer its bytes' digest.
  fn write_report(features: &FeatureContext, session_id: &str, name: &str, text: &str) -> String {
    let path = features.store.session_dir(session_id).join(name);
    fs::write(&path, text).expect("the report writes");
    text_repr::sha256_bytes_hex(text.as_bytes())
  }

  /// Record one `plan_close` check of `target` whose `report_sha256` is `digest`, with `findings`.
  async fn record_plan_close(
    features: &FeatureContext,
    session_id: &str,
    target: &str,
    digest: &str,
    findings: &[&str],
  ) {
    let findings: Vec<String> = findings.iter().map(|finding| finding.to_string()).collect();
    features
      .store
      .persist_and_broadcast(
        session_id,
        json!({
          "type": event_types::COLD_READ_CHECK,
          "name": cold_read::PLAN_CLOSE,
          "target": target,
          cold_read::REPORT_SHA256_FIELD: digest,
          "findings": findings,
        }),
      )
      .await
      .expect("the check records");
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_covered_completed_close_needs_a_matching_clean_or_third_record() {
    let (_home, features) = session_with_registry("sess", COVERED_APPROVED_REGISTRY);
    let locks = SessionLocks::default();
    let digest = write_report(&features, "sess", "delivery.txt", "the delivery text");

    // No report at all refuses before the file checks.
    let error =
      close(&features, &locks, "sess", json!(1), PlanCloseMode::Completed, None).await.unwrap_err();
    assert!(
      matches!(&error, VerbError::Refused(detail) if detail.contains("needs --report")),
      "{error:?}"
    );

    // A report with no recorded read refuses: a direct call cannot skip the comparison.
    let error = close(
      &features,
      &locks,
      "sess",
      json!(1),
      PlanCloseMode::Completed,
      Some("delivery.txt".to_string()),
    )
    .await
    .unwrap_err();
    assert!(
      matches!(&error, VerbError::Refused(detail) if detail.contains("needs a plan_close record")),
      "{error:?}"
    );

    // The first two submissions of this digest carry findings and hold the close.
    record_plan_close(&features, "sess", "plan 1 v1", &digest, &["a dropped step"]).await;
    record_plan_close(&features, "sess", "plan 1 v1", &digest, &["a dropped step"]).await;
    let error = close(
      &features,
      &locks,
      "sess",
      json!(1),
      PlanCloseMode::Completed,
      Some("delivery.txt".to_string()),
    )
    .await
    .unwrap_err();
    assert!(
      matches!(&error, VerbError::Refused(detail) if detail.contains("needs a plan_close record")),
      "{error:?}"
    );

    // The third submission of the same plan and version closes whatever its read gave.
    record_plan_close(&features, "sess", "plan 1 v1", &digest, &["a dropped step"]).await;
    let result = close(
      &features,
      &locks,
      "sess",
      json!(1),
      PlanCloseMode::Completed,
      Some("delivery.txt".to_string()),
    )
    .await
    .expect("the third submission closes");
    assert_eq!(result, json!({"plan": 1, "state": "completed"}));
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_record_of_another_reports_digest_does_not_match() {
    let (_home, features) = session_with_registry("sess-digest", COVERED_APPROVED_REGISTRY);
    let locks = SessionLocks::default();
    write_report(&features, "sess-digest", "delivery.txt", "the delivery text");
    record_plan_close(&features, "sess-digest", "plan 1 v1", &"0".repeat(64), &[]).await;
    let error = close(
      &features,
      &locks,
      "sess-digest",
      json!(1),
      PlanCloseMode::Completed,
      Some("delivery.txt".to_string()),
    )
    .await
    .unwrap_err();
    assert!(
      matches!(&error, VerbError::Refused(detail) if detail.contains("needs a plan_close record")),
      "{error:?}"
    );
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_covered_completed_close_passes_on_a_clean_first_read() {
    let (_home, features) = session_with_registry("sess-clean", COVERED_APPROVED_REGISTRY);
    let locks = SessionLocks::default();
    let digest = write_report(&features, "sess-clean", "delivery.txt", "the delivery text");
    record_plan_close(&features, "sess-clean", "plan 1 v1", &digest, &[]).await;
    let result = close(
      &features,
      &locks,
      "sess-clean",
      json!(1),
      PlanCloseMode::Completed,
      Some("delivery.txt".to_string()),
    )
    .await
    .expect("the clean read closes");
    assert_eq!(result, json!({"plan": 1, "state": "completed"}));
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn an_uncovered_completed_close_and_a_report_on_other_modes_behave_as_before() {
    // APPROVED_REGISTRY's takeoff predates the coverage constant.
    let (_home, features) = session_with_registry("sess-old", APPROVED_REGISTRY);
    let locks = SessionLocks::default();
    let result = close(&features, &locks, "sess-old", json!(1), PlanCloseMode::Completed, None)
      .await
      .expect("an uncovered plan closes without a report");
    assert_eq!(result, json!({"plan": 1, "state": "completed"}));

    let (_home, features) = session_with_registry("sess-mode", COVERED_APPROVED_REGISTRY);
    let error = close(
      &features,
      &locks,
      "sess-mode",
      json!(1),
      PlanCloseMode::Superseded,
      Some("delivery.txt".to_string()),
    )
    .await
    .unwrap_err();
    assert!(
      matches!(&error, VerbError::Refused(detail) if detail.contains("--report belongs to a completed close")),
      "{error:?}"
    );
    let result = close(&features, &locks, "sess-mode", json!(1), PlanCloseMode::Superseded, None)
      .await
      .expect("superseded closes without the gate");
    assert_eq!(result, json!({"plan": 1, "state": "superseded"}));
  }
}
