//! The covered-plan rule that the plan close, the Remaining clear and the agent archives share.
//!
//! A plan is covered when its takeoff lands on or after [`COVERED_SINCE`], the merge day the rule took effect, and it
//! is still open. A plan that is not approved, or is closed, is never covered. Every refusal names the plan and the
//! command that settles it, so the reader knows how the hold lifts.

use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_services::FeatureContext;
use charliebot_store::{StoreError, StoreResult};
use serde_json::Value;

/// The takeoff instant from which a plan's `completed` close compares the delivery with the approved texts: the day
/// the rule merged. An earlier plan, and every plan approved before it, closes exactly as before the rule existed.
pub const COVERED_SINCE: &str = "2026-12-24T00:00:00Z";

/// Whether `plan` is an approved, still-open plan whose approval lands on or after [`COVERED_SINCE`]. A takeoff stamp
/// that is missing or does not parse cannot prove an older approval, so it reads as covered.
pub fn covered_open(plan: &Value) -> bool {
  if plan.get("closed").is_some_and(|closed| !closed.is_null()) {
    return false;
  }
  let Some(takeoff) = plan.get("takeoff").filter(|takeoff| takeoff.is_object()) else {
    return false;
  };
  let Some(at) = takeoff.get("at").and_then(Value::as_str) else {
    return true;
  };
  match UtcDateTime::parse(at) {
    Ok(at) => at >= covered_since(),
    Err(_) => true,
  }
}

/// The covered open plans of a registry's `plans` list, in registry order.
pub fn covered_open_plans(plans: &[Value]) -> Vec<&Value> {
  plans.iter().filter(|plan| covered_open(plan)).collect()
}

/// One refusal line per covered plan still open in the session `session_id`, read through the plan-registry hook.
pub fn session_blockers(features: &FeatureContext, session_id: &str) -> StoreResult<Vec<String>> {
  let failed = |error: anyhow::Error| StoreError::new(format!("{error:#}"));
  let read_plans = features.hooks.plan_registry_reader().map_err(failed)?;
  let plans = read_plans(&features.store.session_dir(session_id)).map_err(failed)?;
  Ok(
    covered_open_plans(plans.as_deref().unwrap_or_default())
      .into_iter()
      .map(settle_blocker)
      .collect(),
  )
}

/// The plan blockers of an agent archive: [`session_blockers`] of each session the archive would close, each line
/// named by its session. The operator's archive, the TTL scanner and a cancel never call it.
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
  let id = scalar_text(plan.get("id").unwrap_or(&Value::Null));
  let v = scalar_text(approved_version(plan));
  format!("plan {id} v{v}")
}

/// One refusal line for a covered open plan: its id and title, and the command that settles it in any of the three
/// close modes.
pub fn settle_blocker(plan: &Value) -> String {
  let id = scalar_text(plan.get("id").unwrap_or(&Value::Null));
  let title = plan.get("title").and_then(Value::as_str).unwrap_or("");
  format!(
    "open approved plan {id} \"{title}\"; settle it with `charliebot plan close --plan {id} \
     --as completed --report <delivery file>`, `--as superseded`, or `--as abandoned`"
  )
}

fn covered_since() -> UtcDateTime {
  UtcDateTime::parse(COVERED_SINCE).expect("the coverage constant parses")
}

/// The display text of a registry scalar: a string as itself, anything else as its JSON form.
fn scalar_text(value: &Value) -> String {
  value.as_str().map(str::to_owned).unwrap_or_else(|| value.to_string())
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  fn plan(takeoff_at: Option<&str>, closed: bool) -> Value {
    json!({
      "id": 3,
      "title": "Replace the valves",
      "versions": [{"v": 1, "file": "artifacts/plan_01.html"}],
      "takeoff": takeoff_at.map(|at| json!({"v": 1, "at": at})),
      "closed": closed.then(|| json!({"as": "completed", "at": "2026-12-26T00:00:00Z"})),
    })
  }

  #[test]
  fn a_plan_approved_on_the_constant_is_covered() {
    assert!(covered_open(&plan(Some("2026-12-24T00:00:00Z"), false)));
    assert!(covered_open(&plan(Some("2026-12-26T10:00:00+00:00"), false)));
  }

  #[test]
  fn a_plan_approved_before_the_constant_is_not_covered() {
    assert!(!covered_open(&plan(Some("2026-12-23T23:59:59Z"), false)));
    assert!(!covered_open(&plan(Some("2026-07-20T01:00:00+00:00"), false)));
  }

  #[test]
  fn an_unapproved_or_closed_plan_is_never_covered() {
    assert!(!covered_open(&plan(None, false)));
    assert!(!covered_open(&plan(Some("2026-12-26T00:00:00Z"), true)));
  }

  #[test]
  fn a_takeoff_stamp_that_cannot_prove_an_older_approval_reads_as_covered() {
    assert!(covered_open(&plan(Some("not a time"), false)));
    let mut bare = plan(Some("2026-07-20T01:00:00Z"), false);
    bare["takeoff"] = json!({"v": 1});
    assert!(covered_open(&bare));
  }

  #[test]
  fn the_target_names_the_plan_and_its_approved_version() {
    assert_eq!(close_target(&plan(Some("2026-12-26T00:00:00Z"), false)), "plan 3 v1");
  }

  #[test]
  fn the_blocker_names_the_plan_and_every_settling_mode() {
    let blocker = settle_blocker(&plan(Some("2026-12-26T00:00:00Z"), false));
    assert!(blocker.contains("plan 3"), "{blocker}");
    assert!(blocker.contains("Replace the valves"), "{blocker}");
    assert!(blocker.contains("--as completed --report"), "{blocker}");
    assert!(blocker.contains("--as superseded"), "{blocker}");
    assert!(blocker.contains("--as abandoned"), "{blocker}");
  }
}
