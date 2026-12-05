use std::sync::Arc;

use charliebot_core::config::{CharlieBotConfig, ConfigSchema, load_config};
use charliebot_core::event_types::{self, QUOTA_REASON_QUOTA_ERROR, QUOTA_REASON_SUBSCRIPTION_RESET};
use charliebot_core::slot::QuotaBucketKey;
use charliebot_registry::Registry;
use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
use serde_json::json;

use super::*;
use crate::quota_ledger::{CooldownReason, QuotaLedger};
use crate::slot_reservation::ReservationTable;
use crate::slot_selector::RotationPositions;

const NOW: &str = "2026-12-04T03:00:00Z";

/// Two subscriptions and one pay-as-you-go option, in a priority pool, a rotate pool, and a priority pool that lists
/// the pay-as-you-go option first.
const CONFIG: &str = "\
backends:
  options:
    - {id: sub-a, label: A, type: synthetic, model: m-a, billing: subscription}
    - {id: sub-b, label: B, type: synthetic, model: m-b, billing: subscription}
    - {id: payg, label: P, type: synthetic, model: m-p, billing: payg}
  pools:
    - {id: auto, label: Auto, rule: priority, members: [sub-a, sub-b, payg]}
    - {id: rot, label: Rot, rule: rotate, members: [sub-a, sub-b]}
    - {id: cheap, label: Cheap, rule: priority, members: [payg, sub-a]}
";

struct Fixture {
  _home: tempfile::TempDir,
  cfg: CharlieBotConfig,
  ledger: Arc<QuotaLedger>,
  positions: Arc<RotationPositions>,
  reservations: Arc<ReservationTable>,
}

impl Fixture {
  fn new() -> Self {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("config.yaml"), CONFIG).unwrap();
    let schema = ConfigSchema { sections: Vec::new(), legacy_keys: Vec::new(), backend_types: vec!["synthetic"] };
    let cfg = load_config(home.path(), &schema).unwrap();
    Self {
      ledger: Arc::new(QuotaLedger::open(home.path())),
      _home: home,
      cfg,
      positions: Arc::new(RotationPositions::default()),
      reservations: Arc::new(ReservationTable::new(true)),
    }
  }

  fn selector(&self) -> SlotSelector<'_> {
    SlotSelector::new(
      &self.cfg,
      Arc::new(Registry::new()),
      Arc::clone(&self.ledger),
      Arc::clone(&self.reservations),
      Arc::clone(&self.positions),
    )
  }

  /// Hold the option `id` out as a quota error that resets at `until`.
  fn hold_out(&self, id: &str, until: &str) {
    self
      .ledger
      .record(
        QuotaBucketKey::Option { option_id: id.to_string() },
        CooldownReason::QuotaError,
        "rate limit",
        Some(at(until)),
        at(NOW),
      )
      .unwrap();
  }
}

fn at(text: &str) -> UtcDateTime {
  UtcDateTime::parse(text).unwrap()
}

/// A session on `backend`, recording `member` as its current pool member when one is given.
fn session(backend: &str, member: Option<&str>) -> SessionMetadata {
  let mut meta = SessionMetadata::new("session-1", "session", TaskProfile::Manager);
  meta.backend = backend.to_string();
  if let Some(member) = member {
    meta.set_extra(POOL_MEMBER_FIELD, json!(member));
  }
  meta
}

/// The turn decision for `meta` at the test clock `NOW`, so the holds the fixture records stay in force.
fn turn(
  selector: &SlotSelector<'_>,
  cfg: &CharlieBotConfig,
  meta: &SessionMetadata,
  advance: bool,
) -> anyhow::Result<TurnDecision> {
  decide_turn(selector, cfg, meta, at(NOW), advance)
}

fn moved(decision: TurnDecision) -> (String, Option<MemberChange>) {
  match decision {
    TurnDecision::Move { member, change, .. } => (member, change),
    TurnDecision::Keep(member) => panic!("expected a move, the session kept {member}"),
    TurnDecision::Exhausted(message) => panic!("expected a move, the turn is exhausted: {message}"),
  }
}

#[test]
fn a_first_assignment_takes_the_declared_subscription_and_logs_no_change() {
  let fixture = Fixture::new();
  let selector = fixture.selector();
  let (member, change) = moved(turn(&selector, &fixture.cfg, &session("auto", None), true).unwrap());
  assert_eq!(member, "sub-a");
  assert_eq!(change, None);
}

#[test]
fn a_selectable_member_is_kept_while_the_pool_would_pick_another_subscription() {
  let fixture = Fixture::new();
  let selector = fixture.selector();
  let decision = turn(&selector, &fixture.cfg, &session("auto", Some("sub-b")), true).unwrap();
  assert!(matches!(decision, TurnDecision::Keep(ref member) if member == "sub-b"), "{decision:?}");
}

#[test]
fn a_member_held_out_moves_with_its_ledger_reason_and_recovery() {
  let fixture = Fixture::new();
  fixture.hold_out("sub-b", "2026-12-04T05:00:00Z");
  let selector = fixture.selector();
  let (member, change) = moved(turn(&selector, &fixture.cfg, &session("auto", Some("sub-b")), true).unwrap());
  assert_eq!(member, "sub-a");
  let change = change.expect("a held-out member is a change");
  assert_eq!(change.from, "sub-b");
  assert_eq!(change.to, "sub-a");
  assert_eq!(change.reason, QUOTA_REASON_QUOTA_ERROR);
  assert_eq!(change.recovers_at.as_deref(), Some("2026-12-04T05:00+00:00"));
  assert_eq!(change.pool, "auto");
}

#[test]
fn a_pay_as_you_go_member_moves_to_a_subscription_as_a_subscription_reset() {
  let fixture = Fixture::new();
  let selector = fixture.selector();
  let (member, change) = moved(turn(&selector, &fixture.cfg, &session("auto", Some("payg")), true).unwrap());
  assert_eq!(member, "sub-a");
  let change = change.expect("the payg member gives way to a subscription");
  assert_eq!(change.reason, QUOTA_REASON_SUBSCRIPTION_RESET);
  assert_eq!(change.recovers_at, None);
}

#[test]
fn a_priority_pool_takes_a_subscription_before_a_listed_pay_as_you_go_member() {
  let fixture = Fixture::new();
  let selector = fixture.selector();
  // `cheap` lists payg first, yet the subscription member is chosen while it is selectable.
  let (member, _) = moved(turn(&selector, &fixture.cfg, &session("cheap", None), true).unwrap());
  assert_eq!(member, "sub-a");

  fixture.hold_out("sub-a", "2026-12-04T05:00:00Z");
  let (member, _) = moved(turn(&selector, &fixture.cfg, &session("cheap", None), true).unwrap());
  assert_eq!(member, "payg", "pay-as-you-go is chosen only when no subscription member is selectable");
}

#[test]
fn a_turn_with_no_selectable_member_ends_with_one_line_per_member() {
  let fixture = Fixture::new();
  fixture.hold_out("sub-a", "2026-12-04T05:00:00Z");
  fixture.hold_out("sub-b", "2026-12-04T06:00:00Z");
  fixture.hold_out("payg", "2026-12-04T07:00:00Z");
  let selector = fixture.selector();
  let decision = turn(&selector, &fixture.cfg, &session("auto", Some("sub-a")), true).unwrap();
  let TurnDecision::Exhausted(message) = decision else { panic!("expected exhaustion, got {decision:?}") };
  assert_eq!(
    message,
    "pool 'auto' has no selectable member:\n- sub-a (subscription): quota_error, recovers at 2026-12-04T05:00+00:00 \
     (rate limit)\n- sub-b (subscription): quota_error, recovers at 2026-12-04T06:00+00:00 (rate limit)\n- payg \
     (pay-as-you-go): quota_error, recovers at 2026-12-04T07:00+00:00 (rate limit)"
  );
}

#[test]
fn a_rotate_session_keeps_its_member_while_it_is_selectable() {
  let fixture = Fixture::new();
  let selector = fixture.selector();
  let decision = turn(&selector, &fixture.cfg, &session("rot", Some("sub-b")), true).unwrap();
  assert!(matches!(decision, TurnDecision::Keep(ref member) if member == "sub-b"), "{decision:?}");
  assert_eq!(fixture.positions.position("rot"), 0, "a kept member moves no rotation position");
}

#[test]
fn a_rotate_session_moves_to_the_next_selectable_member_when_its_member_is_held_out() {
  let fixture = Fixture::new();
  fixture.hold_out("sub-a", "2026-12-04T05:00:00Z");
  let selector = fixture.selector();
  let (member, change) = moved(turn(&selector, &fixture.cfg, &session("rot", Some("sub-a")), true).unwrap());
  assert_eq!(member, "sub-b");
  assert_eq!(change.expect("the held-out member changes").from, "sub-a");
}

#[test]
fn a_fresh_rotate_turn_advances_the_rotation_only_when_it_starts() {
  let fixture = Fixture::new();
  let selector = fixture.selector();
  let _ = turn(&selector, &fixture.cfg, &session("rot", None), false).unwrap();
  assert_eq!(fixture.positions.position("rot"), 0, "a read of the turn moves no rotation position");

  let (member, _) = moved(turn(&selector, &fixture.cfg, &session("rot", None), true).unwrap());
  assert_eq!(member, "sub-a");
  assert_eq!(fixture.positions.position("rot"), 1, "a started turn moves the walk past the member it takes");
}

#[test]
fn a_model_session_resolves_to_itself_and_refuses_when_held_out() {
  let fixture = Fixture::new();
  let selector = fixture.selector();
  let (member, change) = moved(turn(&selector, &fixture.cfg, &session("sub-b", None), true).unwrap());
  assert_eq!((member.as_str(), change), ("sub-b", None));

  fixture.hold_out("sub-b", "2026-12-04T05:00:00Z");
  let decision = turn(&selector, &fixture.cfg, &session("sub-b", None), true).unwrap();
  let TurnDecision::Exhausted(message) = decision else { panic!("a held-out model refuses the turn") };
  assert!(message.starts_with("pool 'sub-b' has no selectable member:\n- sub-b"), "{message}");
}

#[test]
fn a_corrupt_ledger_fails_the_turn_start_instead_of_reading_as_empty() {
  let fixture = Fixture::new();
  let state = fixture._home.path().join("state");
  std::fs::create_dir_all(&state).unwrap();
  std::fs::write(state.join("quota_ledger.json"), "{ not json").unwrap();
  let selector = fixture.selector();
  let error = turn(&selector, &fixture.cfg, &session("auto", None), true).unwrap_err();
  assert!(format!("{error:#}").contains("quota_ledger.json"), "{error:#}");
}

#[test]
fn the_quota_failover_event_names_the_pool_the_member_and_the_reason() {
  let change = MemberChange::at_turn_start(
    "auto",
    "sub-b".to_string(),
    "sub-a".to_string(),
    QUOTA_REASON_QUOTA_ERROR.to_string(),
    Some("2026-12-04T05:00+00:00".to_string()),
  );
  let event = change.event();
  assert_eq!(event["type"], json!(event_types::QUOTA_FAILOVER));
  assert_eq!(event["from"], json!("sub-b"));
  assert_eq!(event["to"], json!("sub-a"));
  assert_eq!(event[event_types::QUOTA_FAILOVER_SET], json!("auto"));
}
