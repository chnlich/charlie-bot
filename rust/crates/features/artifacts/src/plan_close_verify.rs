//! The server half of the plan-close gate: what `close` checks before the closed mark of a covered plan lands.

use charliebot_core::event_types;
use charliebot_core::text_repr::{sha256_bytes_hex, str_repr, value_str};
use charliebot_store::Store;
use charliebot_store::compact::CompactValue;
use charliebot_tasks::cold_read;
use charliebot_tasks::plan_close_gate;
use serde_json::Value;

use crate::plan_paths;
use crate::plans::{PlanCloseMode, VerbError};

/// The refusal of a covered plan's `completed` close that names no report.
pub(crate) fn missing_report(plan: &Value) -> String {
  format!(
    "closing plan {} as completed needs --report <file>: the delivery page or a text file with the delivery text",
    value_str(&plan["id"])
  )
}

/// What `close` checks before it marks `plan`: a `report` belongs to a `completed` close alone. For a covered plan
/// closed as `completed`, the report file's digest must match a recorded `plan_close` check of the same plan and
/// approved version that has no findings, or that sits at the third submission or later. Anything else refuses the
/// close, so a direct call that skipped the read cannot close a covered plan.
pub(crate) fn check_close(
  store: &Store,
  session_id: &str,
  plan: &Value,
  close_as: PlanCloseMode,
  report: Option<&str>,
) -> Result<(), VerbError> {
  let id = value_str(&plan["id"]);
  if close_as != PlanCloseMode::Completed && report.is_some() {
    return Err(VerbError::Refused(format!(
      "--report belongs to a completed close; plan {id} closes as {} without it",
      close_as.as_str()
    )));
  }
  if close_as != PlanCloseMode::Completed || !plan_close_gate::covered_open(plan) {
    return Ok(());
  }
  let report = report.ok_or_else(|| VerbError::Refused(missing_report(plan)))?;
  let quoted = str_repr(report);
  let (_, bytes) = plan_paths::read_session_file(
    &store.session_dir(session_id),
    report,
    &format!("report {quoted}"),
  )
  .map_err(VerbError::Refused)?;
  let digest = sha256_bytes_hex(&bytes);
  let target = plan_close_gate::close_target(plan);
  let events = store
    .chat_facts_of_types_sync(session_id, &[event_types::COLD_READ_CHECK])
    .map_err(|error| VerbError::Failed { kind: "RuntimeError", detail: error.to_string() })?;
  let reads = events.iter().filter(|event| plan_close_gate::is_close_read(event, &target));
  let allowed = reads.enumerate().any(|(earlier, read)| {
    let findings = read.get("findings").and_then(CompactValue::as_array);
    read.get(cold_read::REPORT_SHA256_FIELD).and_then(CompactValue::as_str) == Some(&digest)
      && (earlier >= 2 || findings.is_none_or(|findings| findings.is_empty()))
  });
  if allowed {
    return Ok(());
  }
  Err(VerbError::Refused(format!(
    "closing plan {id} as completed needs a plan_close record of report {quoted} for the approved plan and version; \
     run `charliebot plan close --plan {id} --as completed --report {quoted}` so the delivery is compared first"
  )))
}

#[cfg(test)]
mod tests {
  use std::fs;

  use charliebot_core::{event_types, text_repr};
  use charliebot_services::FeatureContext;
  use charliebot_tasks::cold_read;
  use serde_json::{Value, json};

  use crate::plan_verbs::{SessionLocks, close};
  use crate::plans::PlanCloseMode::{self, Completed, Superseded};
  use crate::plans::VerbError;
  use crate::test_support::{APPROVED_REGISTRY, session_with_registry};

  /// Plan 1 approved after the coverage constant and still open.
  const COVERED_APPROVED_REGISTRY: &str = r#"{"plans": [{"id": 1, "title": "P1", "versions": [{"v": 1, "file": "artifacts/plan_01.html"}],
    "takeoff": {"v": 1, "at": "2026-12-26T00:00:00Z"}, "closed": null}]}"#;

  /// Closes plan 1 of the session `sess`. The error is the refusal's text.
  async fn try_close(
    features: &FeatureContext,
    close_as: PlanCloseMode,
    report: Option<&str>,
  ) -> Result<Value, String> {
    let report = report.map(str::to_string);
    match close(features, &SessionLocks::default(), "sess", json!(1), close_as, report).await {
      Ok(closed) => Ok(closed),
      Err(VerbError::Refused(detail)) => Err(detail),
      Err(error) => panic!("{error:?}"),
    }
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_covered_completed_close_needs_a_clean_or_third_read_of_the_same_report() {
    const REPORT: &str = "the delivery text";
    const OTHER: &str = "another text";
    // Each recorded read: its target, the report it read, and whether it found something.
    let held = ("plan 1 v1", REPORT, true);
    let held_other = ("plan 1 v1", OTHER, true);
    for (reads, closes) in [
      (vec![], false),
      (vec![("plan 1 v1", REPORT, false)], true),
      (vec![("plan 1 v1", OTHER, false)], false),
      (vec![("plan 1 v2", REPORT, false)], false),
      (vec![held, held], false),
      (vec![held, held, held], true),
      (vec![held_other, held_other, held], true),
      (vec![held, held, held_other], false),
    ] {
      let (_home, features) = session_with_registry("sess", COVERED_APPROVED_REGISTRY);
      fs::write(features.store.session_dir("sess").join("delivery.txt"), REPORT).unwrap();
      for (target, report, found) in &reads {
        let read = json!({
          "type": event_types::COLD_READ_CHECK,
          "name": cold_read::PLAN_CLOSE,
          "target": target,
          cold_read::REPORT_SHA256_FIELD: text_repr::sha256_bytes_hex(report.as_bytes()),
          "findings": if *found { vec!["a dropped step"] } else { vec![] },
        });
        features.store.persist_and_broadcast("sess", read).await.unwrap();
      }
      let outcome = try_close(&features, Completed, Some("delivery.txt")).await;
      if closes {
        assert_eq!(outcome, Ok(json!({"plan": 1, "state": "completed"})), "{reads:?}");
      } else {
        assert!(outcome.unwrap_err().contains("needs a plan_close record"), "{reads:?}");
      }
    }
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn only_a_covered_completed_close_takes_a_report() {
    // The takeoff of APPROVED_REGISTRY predates the coverage constant.
    let (_home, features) = session_with_registry("sess", APPROVED_REGISTRY);
    let closed = try_close(&features, Completed, None).await;
    assert_eq!(closed, Ok(json!({"plan": 1, "state": "completed"})));

    let (_home, features) = session_with_registry("sess", COVERED_APPROVED_REGISTRY);
    let session_dir = features.store.session_dir("sess");
    fs::write(session_dir.join("empty.txt"), "").unwrap();
    fs::write(session_dir.with_file_name("outside.txt"), "the delivery text").unwrap();
    for (close_as, report, reason) in [
      (Completed, None, "needs --report"),
      (Completed, Some("absent.txt"), "not found"),
      (Completed, Some("empty.txt"), "is empty"),
      (Completed, Some("../outside.txt"), "resolves outside"),
      (Superseded, Some("delivery.txt"), "--report belongs to a completed close"),
    ] {
      let refusal = try_close(&features, close_as, report).await.unwrap_err();
      assert!(refusal.contains(reason), "{refusal}");
    }
    let closed = try_close(&features, Superseded, None).await;
    assert_eq!(closed, Ok(json!({"plan": 1, "state": "superseded"})));
  }
}
