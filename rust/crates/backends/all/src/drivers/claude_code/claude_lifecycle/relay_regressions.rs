use std::collections::HashSet;
use std::path::{Path, PathBuf};

use charliebot_registry::backend::LaunchKind;
use charliebot_store::metadata::UtcDateTime;
use serde_json::{Value, json};
use time::Duration;

use crate::drivers::claude_code::claude_relay::MAX_RELAYS_PER_TURN;

use super::*;

fn relay_fixture(root: &Path, labels: &[&str]) -> (PoolFixture, Vec<PathBuf>) {
  let directories = labels.iter().map(|label| root.join(label)).collect::<Vec<_>>();
  for directory in &directories {
    account_credentials(directory);
  }
  let accounts =
    labels.iter().zip(&directories).map(|(label, directory)| (*label, directory.as_path())).collect::<Vec<_>>();
  (owners(&root.join("home"), &accounts), directories)
}

fn seed_transcript(directory: &Path) {
  let project = directory.join("projects/work");
  std::fs::create_dir_all(&project).unwrap();
  std::fs::write(project.join("synthetic-session.jsonl"), "synthetic transcript\n").unwrap();
}

fn usage(five_hour: f64, seven_day: f64, resets_at: UtcDateTime) -> Value {
  json!({
    "unifiedWindows": {
      "five_hour": {"utilization": five_hour},
      "seven_day": {"utilization": seven_day}
    },
    "resetsAt": resets_at.into_inner().unix_timestamp() as f64
  })
}

fn warning_event(seven_day: f64, resets_at: UtcDateTime) -> Value {
  json!({
    "type": "rate_limit_event",
    "rate_limit_info": {
      "status": "allowed_warning",
      "unifiedWindows": {
        "five_hour": {"utilization": 0.20},
        "seven_day": {"utilization": seven_day}
      },
      "resetsAt": resets_at.into_inner().unix_timestamp() as f64
    }
  })
}

fn observe_usage(fixture: &PoolFixture, labels: &[&str], seven_day: f64, now: UtcDateTime, reset: UtcDateTime) {
  for label in labels {
    claude_accounts::observe_rate_limit(&fixture.state, label, &usage(0.20, seven_day, reset), Some(now));
  }
}

#[tokio::test]
async fn near_full_warning_holds_for_workers_and_manager_turns_without_failing_over() {
  for kind in [LaunchKind::Task, LaunchKind::Turn] {
    let root = tempfile::tempdir().unwrap();
    let labels = ["current", "unused-1", "unused-2", "unused-3"];
    let (fixture, directories) = relay_fixture(root.path(), &labels);
    let now = UtcDateTime::now();
    let reset = UtcDateTime::from(now.into_inner() + Duration::hours(3));
    observe_usage(&fixture, &labels, 0.98, now, reset);
    let lifecycle = bound(&fixture);
    let (mut ctx, launch) = current_launch(&lifecycle, &fixture, &directories[0], false);
    ctx.kind = kind;
    let mut watch = lifecycle.watch(&ctx, &launch).expect("the pooled launch has a relay watch");

    assert!(!watch.observe(&warning_event(0.98, reset)));
    assert!(!watch.observe(&tool_result()), "near-full logins are not warning destinations");
    assert!(!watch.wants_next(1, ""), "holding a warning does not fail the run or fail over");
    let pooled = ClaudeCodeLifecycle::pooled_state(&launch).unwrap();
    assert_eq!(pooled.relays, 0);
    assert_eq!(pooled.used, HashSet::from(["current".to_string()]));
    assert_eq!(pooled.decision.lock().unwrap().as_deref(), None);
  }
}

/// With only unmeasured logins besides the current one, a warning holds on the current login: it neither relays onto an
/// unmeasured login nor passes the relay cap on one.
#[tokio::test]
async fn a_warning_holds_when_the_only_other_logins_are_unmeasured() {
  for kind in [LaunchKind::Task, LaunchKind::Turn] {
    let root = tempfile::tempdir().unwrap();
    let labels = ["current", "fresh-1", "fresh-2"];
    let (fixture, directories) = relay_fixture(root.path(), &labels);
    let now = UtcDateTime::now();
    let reset = UtcDateTime::from(now.into_inner() + Duration::hours(3));
    seed_transcript(&directories[0]);
    let lifecycle = bound(&fixture);
    let (mut ctx, launch) = current_launch(&lifecycle, &fixture, &directories[0], false);
    ctx.kind = kind;
    let mut watch = lifecycle.watch(&ctx, &launch).expect("the pooled launch has a relay watch");

    assert!(!watch.observe(&warning_event(0.98, reset)));
    assert!(!watch.observe(&tool_result()), "no measured login is below the line, so the run holds");
    assert!(!watch.wants_next(0, ""));
    assert_eq!(ClaudeCodeLifecycle::pooled_state(&launch).unwrap().relays, 0);

    let used = HashSet::from(["current".to_string()]);
    let refusal = crate::drivers::claude_code::claude_relay::relay_cap_refusal(
      &fixture.pool,
      &fixture.cfg,
      &option_of(&fixture),
      MAX_RELAYS_PER_TURN,
      crate::drivers::claude_code::claude_relay::RELAY_WARNING,
      &used,
      now,
    )
    .unwrap();
    assert!(refusal.is_some(), "unmeasured logins do not lift the relay cap on a warning");
  }
}
