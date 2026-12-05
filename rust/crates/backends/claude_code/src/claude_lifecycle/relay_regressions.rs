use std::collections::HashSet;
use std::path::{Path, PathBuf};

use charliebot_agents::slot_scoring::Tier;
use charliebot_registry::backend::LaunchKind;
use charliebot_store::metadata::UtcDateTime;
use serde_json::{Value, json};
use time::Duration;

use crate::claude_relay::MAX_RELAYS_PER_TURN;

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

fn rejection_event(resets_at: UtcDateTime) -> Value {
  json!({
    "type": "rate_limit_event",
    "rate_limit_info": {
      "status": "rejected",
      "unifiedWindows": {"five_hour": {"utilization": 1.0}},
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

#[tokio::test]
async fn warning_relays_take_unused_below_line_logins_past_the_cap_and_hold_without_one() {
  for kind in [LaunchKind::Task, LaunchKind::Turn] {
    let root = tempfile::tempdir().unwrap();
    let labels = ["current", "unused-1", "unused-2", "unused-3", "unused-4"];
    let (fixture, directories) = relay_fixture(root.path(), &labels);
    let now = UtcDateTime::now();
    let reset = UtcDateTime::from(now.into_inner() + Duration::hours(3));
    observe_usage(&fixture, &labels, 0.20, now, reset);
    seed_transcript(&directories[0]);
    let lifecycle = bound(&fixture);
    let (mut ctx, mut launch) = current_launch(&lifecycle, &fixture, &directories[0], false);
    ctx.kind = kind;

    // Each warning takes one unused login below the line, past the three-relay cap, until none is left.
    for relays in 1..labels.len() {
      let mut watch = lifecycle.watch(&ctx, &launch).expect("the pooled launch has a relay watch");
      assert!(!watch.observe(&warning_event(0.98, reset)));
      assert!(watch.observe(&tool_result()), "an unused below-line login takes the warning relay");
      assert!(watch.wants_next(0, ""));
      launch = lifecycle.next_launch(&ctx, &launch, Some("synthetic-session")).await.unwrap();
      assert_eq!(ClaudeCodeLifecycle::pooled_state(&launch).unwrap().relays, relays);
    }
    assert!(MAX_RELAYS_PER_TURN < labels.len() - 1, "the walk passes the cap");

    // Every login is used: the next warning holds on the current login and relays nothing.
    let mut watch = lifecycle.watch(&ctx, &launch).expect("the pooled launch has a relay watch");
    assert!(!watch.observe(&warning_event(0.98, reset)));
    assert!(!watch.observe(&tool_result()));
    assert!(!watch.wants_next(0, ""));
    assert_eq!(ClaudeCodeLifecycle::pooled_state(&launch).unwrap().relays, labels.len() - 1);
  }
}

#[tokio::test]
async fn hard_rejection_relays_walk_every_login_then_refuse_as_quota_on_both_paths() {
  for kind in [LaunchKind::Task, LaunchKind::Turn] {
    let root = tempfile::tempdir().unwrap();
    let labels = ["current", "near-full-1", "near-full-2", "near-full-3", "near-full-4"];
    let (fixture, directories) = relay_fixture(root.path(), &labels);
    let now = UtcDateTime::now();
    let reset = UtcDateTime::from(now.into_inner() + Duration::hours(3));
    observe_usage(&fixture, &labels[1..], 0.98, now, reset);
    seed_transcript(&directories[0]);
    let lifecycle = bound(&fixture);
    let (mut ctx, mut launch) = current_launch(&lifecycle, &fixture, &directories[0], false);
    ctx.kind = kind;

    for expected_relays in 1..=MAX_RELAYS_PER_TURN {
      let mut watch = lifecycle.watch(&ctx, &launch).expect("the pooled launch has a relay watch");
      assert!(!watch.observe(&rejection_event(reset)));
      assert!(watch.wants_next(1, ""));
      launch = lifecycle.next_launch(&ctx, &launch, Some("synthetic-session")).await.unwrap();
      let selected = ClaudeCodeLifecycle::pooled_state(&launch).unwrap();
      assert_eq!(selected.relays, expected_relays);
      assert_eq!(selected.used.len(), expected_relays + 1);
      assert_ne!(selected.account.label, "current");
    }

    let mut context = SelectionContext::new(now);
    context.same_option = Some(option_of(&fixture).id.clone());
    context.excluded_slots = ClaudeCodeLifecycle::pooled_state(&launch)
      .unwrap()
      .used
      .iter()
      .map(|label| claude_pool::login_slot(&option_of(&fixture), label))
      .collect();
    let choice = fixture.pool.selector(&fixture.cfg).peek("fable", &context).unwrap().choice.unwrap();
    assert_eq!(choice.tier, Tier::NearFull, "a rejection still reaches a near-full login past the cap");

    // The rejection walk takes the last unused login too, since the cap is the login count.
    let mut watch = lifecycle.watch(&ctx, &launch).expect("the pooled launch has a relay watch");
    assert!(!watch.observe(&rejection_event(reset)));
    assert!(watch.wants_next(1, ""));
    launch = lifecycle.next_launch(&ctx, &launch, Some("synthetic-session")).await.unwrap();
    assert_eq!(ClaudeCodeLifecycle::pooled_state(&launch).unwrap().relays, labels.len() - 1);

    // Every login has now been used and rejected in its own turn, so no login is selectable and the walk ends on a
    // genuine quota end.
    let mut watch = lifecycle.watch(&ctx, &launch).expect("the pooled launch has a relay watch");
    assert!(!watch.observe(&rejection_event(reset)));
    assert!(watch.wants_next(1, ""));
    let refusal = match lifecycle.next_launch(&ctx, &launch, Some("synthetic-session")).await {
      Ok(_) => panic!("a rejection with every login rejected has nowhere to relay"),
      Err(refusal) => refusal,
    };
    assert_eq!(refusal.failure, MemberFailure::Quota);
  }
}
