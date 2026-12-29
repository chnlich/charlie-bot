//! The covered-plan rule that the plan close, the Remaining clear and the agent archives share.
//!
//! A plan is covered when its takeoff lands on or after [`COVERED_SINCE`], the merge day the rule took effect, and it
//! is still open. A plan that is not approved, or is closed, is never covered. Every refusal names the plan and the
//! command that settles it, so the reader knows how the hold lifts.

use charliebot_core::text_repr::value_str;
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_services::FeatureContext;
use charliebot_store::{CompactValue, StoreError, StoreResult};
use serde_json::Value;

use crate::cold_read;

/// The takeoff instant from which a plan's `completed` close compares the delivery with the approved texts: the day
/// the rule merged. An earlier plan, and every plan approved before it, closes exactly as before the rule existed.
pub const COVERED_SINCE: &str = "2026-12-24T00:00:00Z";

/// Whether `plan` is approved (it has a takeoff) and still open, whatever the date of the approval.
pub fn approved_open(plan: &Value) -> bool {
  plan.get("closed").is_none_or(Value::is_null) && plan.get("takeoff").is_some_and(Value::is_object)
}

/// Whether `plan` is an approved, still-open plan whose approval lands on or after [`COVERED_SINCE`]. A takeoff stamp
/// that is missing or does not parse cannot prove an older approval, so it reads as covered.
pub fn covered_open(plan: &Value) -> bool {
  let since = UtcDateTime::parse(COVERED_SINCE).expect("the coverage constant parses");
  let approved_at = plan.pointer("/takeoff/at").and_then(Value::as_str);
  approved_open(plan)
    && approved_at.and_then(|at| UtcDateTime::parse(at).ok()).is_none_or(|at| at >= since)
}

/// The plans of the session's registry, read through the plan-registry hook; none when it has no registry.
pub fn session_plans(features: &FeatureContext, session_id: &str) -> StoreResult<Vec<Value>> {
  let failed = |error: anyhow::Error| StoreError::new(format!("{error:#}"));
  let read_plans = features.hooks.plan_registry_reader().map_err(failed)?;
  let plans = read_plans(&features.store.session_dir(session_id)).map_err(failed)?;
  Ok(plans.unwrap_or_default())
}

/// One refusal line per covered plan still open in the session `session_id`.
pub fn session_blockers(features: &FeatureContext, session_id: &str) -> StoreResult<Vec<String>> {
  let plans = session_plans(features, session_id)?;
  Ok(plans.iter().filter(|plan| covered_open(plan)).map(settle_blocker).collect())
}

/// The plan blockers of an agent archive: [`session_blockers`] of each session the archive would close, each line
/// named by its session. The operator's archive, the TTL scanner and a cancel never call it; the TTL scanner holds for
/// every approved open plan instead (`archive_gate`).
pub fn archive_blockers(features: &FeatureContext, subtree: &[String]) -> StoreResult<Vec<String>> {
  let mut blockers = Vec::new();
  for sid in subtree {
    let lines = session_blockers(features, sid)?;
    blockers.extend(lines.into_iter().map(|line| format!("{sid}: {line}")));
  }
  Ok(blockers)
}

/// The `v` of the version that the takeoff of `plan` approved, as the registry holds it; null when the plan records
/// none. The approved version is not always the newest one.
pub fn approved_version(plan: &Value) -> &Value {
  plan.pointer("/takeoff/v").unwrap_or(&Value::Null)
}

/// The `target` a `plan_close` record carries: the plan id and the approved version, so submissions of one approved
/// version count together whatever report file each read.
pub fn close_target(plan: &Value) -> String {
  format!("plan {} v{}", value_str(&plan["id"]), value_str(approved_version(plan)))
}

/// Whether a cold-read event is a recorded read of the plan close `target`. The third one closes the plan whatever
/// it found.
pub fn is_close_read(event: &CompactValue, target: &str) -> bool {
  event.get("name").and_then(CompactValue::as_str) == Some(cold_read::PLAN_CLOSE)
    && event.get("target").and_then(CompactValue::as_str) == Some(target)
}

/// One refusal line for a covered open plan: its id and title, and the command that settles it in any of the three
/// close modes.
pub fn settle_blocker(plan: &Value) -> String {
  let id = value_str(&plan["id"]);
  let title = plan.get("title").and_then(Value::as_str).unwrap_or("");
  format!(
    "open approved plan {id} \"{title}\"; settle it with `charliebot plan close --plan {id} \
     --as completed --report <delivery file>`, `--as superseded`, or `--as abandoned`"
  )
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  #[test]
  fn a_plan_approved_since_the_constant_is_covered_while_open() {
    for (takeoff, closed, covered) in [
      (json!({"v": 1, "at": COVERED_SINCE}), Value::Null, true),
      (json!({"v": 1, "at": "2026-12-26T10:00:00+00:00"}), Value::Null, true),
      (json!({"v": 1, "at": "2026-12-23T23:59:59Z"}), Value::Null, false),
      (json!({"v": 1, "at": COVERED_SINCE}), json!({"as": "completed"}), false),
      (Value::Null, Value::Null, false),
      // A stamp that cannot prove an older approval.
      (json!({"v": 1, "at": "not a time"}), Value::Null, true),
      (json!({"v": 1}), Value::Null, true),
    ] {
      let plan = json!({"id": 3, "takeoff": takeoff, "closed": closed});
      assert_eq!(covered_open(&plan), covered, "{plan}");
    }
  }

  #[test]
  fn the_target_and_the_blocker_name_the_plan() {
    let plan = json!({"id": 3, "title": "Replace the valves", "takeoff": {"v": 2}});
    assert_eq!(close_target(&plan), "plan 3 v2");
    let blocker = settle_blocker(&plan);
    for part in [
      "plan 3",
      "Replace the valves",
      "--as completed --report",
      "--as superseded",
      "--as abandoned",
    ] {
      assert!(blocker.contains(part), "{blocker}");
    }
  }
}
