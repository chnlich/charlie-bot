use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use charliebot_core::config::{
  BackendOption, CallTarget, CharlieBotConfig, ConfigSchema, load_config,
};
use charliebot_core::event_types::{
  self, QUOTA_REASON_NEAR_EXHAUSTION, QUOTA_REASON_QUOTA_ERROR, QUOTA_REASON_SUBSCRIPTION_RESET,
};
use charliebot_core::slot::QuotaBucketKey;
use charliebot_services::account_usage::{
  AccountProvider, AccountUsageReading, ProviderAccount, QuotaWindowReading, option_bucket,
};
use charliebot_services::backend::Env;
use charliebot_services::{HookError, RuntimeHooks};
use charliebot_store::metadata::{
  SessionMetadata, TaskApprover, TaskProfile, TaskSpec, UtcDateTime,
};
use futures_util::future::BoxFuture;
use serde_json::json;
use tempfile::TempDir;

use super::*;
use crate::backend_pool::BackendPool;
use crate::quota_ledger::{CooldownReason, QuotaLedger, REASON_TOKEN_SHORT};
use crate::slot_reservation::{ReservationHandle, ReservationTable};
use crate::slot_selector::{REASON_NO_MEMBER_KIND, REASON_UNREADABLE};

const NOW: &str = "2026-12-04T03:00:00Z";

/// Three `life` options with one login each, and four pools. `round` lists `short-a` first, whose login lives less than a
/// keyed round's floor, then `long-b`, whose login lives longer. `short-only` holds two logins that both fall short.
/// `mixed` lists `kindless`, whose type has no improve member kind, before `long-b`; `bare` holds `kindless` alone.
const LIFE_CONFIG: &str = "\
backends:
  options:
    - {id: short-a, label: A, type: cc-claude, model: m-a, billing: subscription}
    - {id: long-b, label: B, type: cc-claude, model: m-b, billing: subscription}
    - {id: short-c, label: C, type: cc-claude, model: m-c, billing: subscription}
    - {id: kindless, label: K, type: synthetic, model: m-k, billing: subscription}
  pools:
    - {id: round, label: Round, members: [short-a, long-b]}
    - {id: short-only, label: Short, members: [short-a, short-c]}
    - {id: mixed, label: Mixed, members: [kindless, long-b]}
    - {id: bare, label: Bare, members: [kindless]}
";

/// The option type whose one login carries the access-token life `TOKEN_LIFE` names for its option. It is a type with
/// an improve member kind, so a keyed round's selection keeps its members.
const LIFE_TYPE: &str = charliebot_core::backend_types::CC_CLAUDE;

/// The access-token life, in seconds, of each `life` option's login.
const TOKEN_LIFE: &[(&str, i64)] = &[("short-a", 3_600), ("long-b", 86_400), ("short-c", 7_200)];

/// Two subscriptions and one pay-as-you-go option, in one pool, and in a pool that lists
/// the pay-as-you-go option first.
const CONFIG: &str = "\
backends:
  options:
    - {id: sub-a, label: A, type: synthetic, model: m-a, billing: subscription}
    - {id: sub-b, label: B, type: synthetic, model: m-b, billing: subscription}
    - {id: payg, label: P, type: synthetic, model: m-p, billing: payg}
  pools:
    - {id: auto, label: Auto, members: [sub-a, sub-b, payg]}
    - {id: cheap, label: Cheap, members: [payg, sub-a]}
";

/// Each `life` option holds one login, named after the option, whose access token lives `TOKEN_LIFE` seconds.
struct TokenLife;

impl AccountProvider for TokenLife {
  fn provider_id(&self) -> &'static str {
    LIFE_TYPE
  }

  fn accounts_for_option(
    &self,
    _cfg: &CharlieBotConfig,
    option: &BackendOption,
  ) -> anyhow::Result<Vec<ProviderAccount>> {
    Ok(vec![ProviderAccount { label: format!("{}-login", option.id), config_dir: None }])
  }

  fn quota_buckets(
    &self,
    _cfg: &CharlieBotConfig,
    option: &BackendOption,
    label: Option<&str>,
  ) -> anyhow::Result<Vec<QuotaBucketKey>> {
    Ok(match label {
      Some(label) => vec![QuotaBucketKey::Account {
        provider: LIFE_TYPE.to_string(),
        account: label.to_string(),
        scope: "*".to_string(),
      }],
      None => option_bucket(option),
    })
  }

  fn read_usage(
    &self,
    _cfg: &CharlieBotConfig,
    option: &BackendOption,
    _label: &str,
    now: UtcDateTime,
  ) -> anyhow::Result<Option<AccountUsageReading>> {
    let (_, ttl) = TOKEN_LIFE
      .iter()
      .find(|(id, _)| *id == option.id)
      .ok_or_else(|| anyhow::anyhow!("option {} has no token life in the test table", option.id))?;
    Ok(Some(AccountUsageReading {
      sampled_at: Some(now),
      windows: vec![QuotaWindowReading {
        utilization: 0.10,
        resets_at: None,
        window_minutes: Some(300),
        scope: "*".to_string(),
      }],
      last_event_at: None,
      credentials_present: true,
      token_ttl_seconds: Some(*ttl),
    }))
  }

  fn account_env(&self, _cfg: &CharlieBotConfig, label: &str) -> anyhow::Result<Env> {
    Ok(Env::from([("LIFE_ACCOUNT".to_string(), label.to_string())]))
  }
}

fn register_token_life(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.account_provider(LIFE_TYPE, Arc::new(TokenLife))
}

/// The option type whose one login per option reports the five-hour utilization `set_usage` names and reserves
/// five-hour headroom, so a test's holds on a login's bucket count toward its headroom.
const USAGE_TYPE: &str = "fake-usage";

/// Two subscription options on `USAGE_TYPE` logins in a pool.
const USAGE_CONFIG: &str = "\
backends:
  options:
    - {id: crowded, label: Crowded, type: fake-usage, model: m-crowded, billing: subscription}
    - {id: spare, label: Spare, type: fake-usage, model: m-spare, billing: subscription}
  pools:
    - {id: stay, label: Stay, members: [crowded, spare]}
";

thread_local! {
  /// The five-hour utilization each usage option's login reports, by option id.
  static USAGE: RefCell<HashMap<String, f64>> = RefCell::new(HashMap::new());
  /// How old each usage option's stored reading is, in seconds. Absent is a reading taken at the read.
  static AGE: RefCell<HashMap<String, i64>> = RefCell::new(HashMap::new());
  /// What an on-demand read of a usage option's login finds, and the reads made so far.
  static ON_DEMAND: RefCell<HashMap<String, OnDemand>> = RefCell::new(HashMap::new());
  /// The usage options whose login list cannot be read, by option id.
  static UNREADABLE: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
  static READS: Cell<u32> = const { Cell::new(0) };
}

#[derive(Clone, Copy)]
enum OnDemand {
  Finds(f64),
  Fails,
  Hangs,
}

/// The five-hour utilization `option`'s login reports from now on.
fn set_usage(option: &str, utilization: f64) {
  USAGE.with(|usage| {
    usage.borrow_mut().insert(option.to_string(), utilization);
  });
}

/// A provider whose every option runs under one login, `{option}-login`, that reports the utilization `set_usage`
/// names on a five-hour window resetting two hours after the read, and reserves five-hour headroom.
struct UsageLogins;

impl AccountProvider for UsageLogins {
  fn provider_id(&self) -> &'static str {
    USAGE_TYPE
  }

  fn accounts_for_option(
    &self,
    _cfg: &CharlieBotConfig,
    option: &BackendOption,
  ) -> anyhow::Result<Vec<ProviderAccount>> {
    if UNREADABLE.with(|unreadable| unreadable.borrow().contains(&option.id)) {
      anyhow::bail!("the login list of {} cannot be read", option.id);
    }
    Ok(vec![ProviderAccount { label: format!("{}-login", option.id), config_dir: None }])
  }

  fn quota_buckets(
    &self,
    _cfg: &CharlieBotConfig,
    option: &BackendOption,
    label: Option<&str>,
  ) -> anyhow::Result<Vec<QuotaBucketKey>> {
    Ok(match label {
      Some(label) => vec![QuotaBucketKey::Account {
        provider: USAGE_TYPE.to_string(),
        account: label.to_string(),
        scope: "*".to_string(),
      }],
      None => option_bucket(option),
    })
  }

  fn read_usage(
    &self,
    _cfg: &CharlieBotConfig,
    option: &BackendOption,
    _label: &str,
    now: UtcDateTime,
  ) -> anyhow::Result<Option<AccountUsageReading>> {
    Ok(USAGE.with(|usage| {
      usage.borrow().get(&option.id).map(|utilization| AccountUsageReading {
        sampled_at: Some(UtcDateTime::from(
          now.into_inner()
            - Duration::seconds(AGE.with(|age| age.borrow().get(&option.id).copied().unwrap_or(0))),
        )),
        windows: vec![QuotaWindowReading {
          utilization: *utilization,
          resets_at: Some(UtcDateTime::from(now.into_inner() + Duration::hours(2))),
          window_minutes: Some(300),
          scope: "*".to_string(),
        }],
        last_event_at: None,
        credentials_present: true,
        token_ttl_seconds: None,
      })
    }))
  }

  fn reserves_five_hour_headroom(&self) -> bool {
    true
  }

  fn refresh_usage(
    &self,
    _cfg: &CharlieBotConfig,
    label: &str,
  ) -> Option<BoxFuture<'static, anyhow::Result<()>>> {
    let option = label.strip_suffix("-login").expect("a usage login label").to_string();
    let found = ON_DEMAND.with(|reads| reads.borrow().get(&option).copied())?;
    Some(Box::pin(async move {
      READS.with(|reads| reads.set(reads.get() + 1));
      tokio::task::yield_now().await;
      match found {
        OnDemand::Finds(utilization) => {
          set_usage(&option, utilization);
          AGE.with(|age| age.borrow_mut().remove(&option));
          Ok(())
        }
        OnDemand::Fails => Err(anyhow::anyhow!("the usage request failed")),
        OnDemand::Hangs => std::future::pending().await,
      }
    }))
  }

  fn account_env(&self, _cfg: &CharlieBotConfig, label: &str) -> anyhow::Result<Env> {
    Ok(Env::from([("USAGE_ACCOUNT".to_string(), label.to_string())]))
  }
}

fn register_usage(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.account_provider(USAGE_TYPE, Arc::new(UsageLogins))
}

struct Fixture {
  _home: TempDir,
  cfg: CharlieBotConfig,
  registry: Arc<RuntimeHooks>,
  ledger: Arc<QuotaLedger>,
  reservations: Arc<ReservationTable>,
}

impl Fixture {
  fn new() -> Self {
    Self::build(CONFIG, RuntimeHooks::new())
  }

  /// The fixture whose `life` options hold logins with the token life `TOKEN_LIFE` names.
  fn with_token_life() -> Self {
    let mut registry = RuntimeHooks::new();
    registry.install_package("test.model_pool", register_token_life).unwrap();
    Self::build(LIFE_CONFIG, registry)
  }

  /// The fixture whose `stay` pool options hold logins that report the utilization `set_usage` names.
  fn with_usage() -> Self {
    let mut registry = RuntimeHooks::new();
    registry.install_package("test.model_pool_usage", register_usage).unwrap();
    Self::build(USAGE_CONFIG, registry)
  }

  fn build(config: &str, registry: RuntimeHooks) -> Self {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("config.yaml"), config).unwrap();
    let schema = ConfigSchema {
      sections: Vec::new(),
      backend_types: vec!["synthetic", LIFE_TYPE, USAGE_TYPE],
    };
    let cfg = load_config(home.path(), &schema).unwrap();
    Self {
      ledger: Arc::new(QuotaLedger::open(home.path())),
      _home: home,
      cfg,
      registry: Arc::new(registry),
      reservations: Arc::new(ReservationTable::new(true)),
    }
  }

  fn selector(&self) -> SlotSelector<'_> {
    SlotSelector::new(
      &self.cfg,
      Arc::clone(&self.registry),
      Arc::clone(&self.ledger),
      Arc::clone(&self.reservations),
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

  /// Hold the option `id` out on its overage until `until`: the hold draws pay-as-you-go.
  fn hold_overage(&self, id: &str, until: &str) {
    self
      .ledger
      .record_overage(
        QuotaBucketKey::Option { option_id: id.to_string() },
        "rate limit",
        Some(at(until)),
        at(NOW),
      )
      .unwrap();
  }

  /// Hold `runs` live runs on `option`'s login, each reserving its share of the five-hour window. The returned
  /// handles keep the holds alive until they drop.
  fn reserve_logins(&self, option: &str, runs: usize) -> Vec<Arc<ReservationHandle>> {
    let bucket = QuotaBucketKey::Account {
      provider: USAGE_TYPE.to_string(),
      account: format!("{option}-login"),
      scope: "*".to_string(),
    };
    (0..runs)
      .map(|index| {
        self.reservations.reserve_promoting(&bucket, &format!("run-{index}"), false, None, at(NOW))
      })
      .collect()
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

/// A scheduled improve round on `backend`: its task names an improve host, so its member choice keeps the round's token
/// life floor.
fn round_session(backend: &str, member: Option<&str>) -> SessionMetadata {
  let mut meta = session(backend, member);
  meta.task = Some(TaskSpec {
    goal: String::new(),
    repo_path: None,
    base_branch: None,
    task_type: None,
    keep_worktree: false,
    cold_read: None,
    approver: TaskApprover::User,
    improve_host: Some("improve-host".to_string()),
    needs_images: false,
    force_push_branch: None,
  });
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
  let (member, change) =
    moved(turn(&selector, &fixture.cfg, &session("auto", None), true).unwrap());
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
  let (member, change) =
    moved(turn(&selector, &fixture.cfg, &session("auto", Some("sub-b")), true).unwrap());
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
  let (member, change) =
    moved(turn(&selector, &fixture.cfg, &session("auto", Some("payg")), true).unwrap());
  assert_eq!(member, "sub-a");
  let change = change.expect("the payg member gives way to a subscription");
  assert_eq!(change.reason, QUOTA_REASON_SUBSCRIPTION_RESET);
  assert_eq!(change.recovers_at, None);
}

/// A pool of one model on a first and a second key, behind a pay-as-you-go option of another model.
const KEYS_CONFIG: &str = "\
backends:
  options:
    - {id: other, label: O, type: synthetic, model: m-o, billing: payg}
    - {id: key-1, label: K1, type: synthetic, model: m-p, billing: payg, credential: first}
    - {id: key-2, label: K2, type: synthetic, model: m-p, billing: payg, credential: second}
  pools:
    - {id: keys, label: Keys, members: [other, key-1, key-2]}
";

#[test]
fn a_second_key_member_returns_to_the_first_key_once_its_cooldown_passed() {
  let fixture = Fixture::build(KEYS_CONFIG, RuntimeHooks::new());
  fixture.hold_out("key-1", "2026-12-04T05:00:00Z");
  let selector = fixture.selector();
  let meta = session("keys", Some("key-2"));
  let decide = |now: &str| decide_turn(&selector, &fixture.cfg, &meta, at(now), true).unwrap();
  let held = decide(NOW);
  assert!(matches!(held, TurnDecision::Keep(ref member) if member == "key-2"), "{held:?}");

  let (member, change) = moved(decide("2026-12-04T05:00:00Z"));
  assert_eq!(member, "key-1", "the member of another model listed first is passed over");
  let change = change.expect("the return is a member change");
  assert_eq!(change.reason, event_types::QUOTA_REASON_EARLIER_MEMBER_AVAILABLE);
}

#[test]
fn a_member_keeps_its_place_behind_an_earlier_member_of_another_model() {
  let fixture = Fixture::build(KEYS_CONFIG, RuntimeHooks::new());
  let selector = fixture.selector();
  let decision = turn(&selector, &fixture.cfg, &session("keys", Some("key-1")), true).unwrap();
  assert!(matches!(decision, TurnDecision::Keep(ref member) if member == "key-1"), "{decision:?}");
}

#[test]
fn a_member_on_its_overage_gives_way_to_a_subscription_as_a_subscription_reset() {
  let fixture = Fixture::new();
  fixture.hold_overage("sub-a", "2026-12-04T05:00:00Z");
  let selector = fixture.selector();
  let (member, change) =
    moved(turn(&selector, &fixture.cfg, &session("auto", Some("sub-a")), true).unwrap());
  assert_eq!(member, "sub-b");
  let change = change.expect("a member drawing pay-as-you-go gives way to a subscription");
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
  assert_eq!(
    member, "payg",
    "pay-as-you-go is chosen only when no subscription member is selectable"
  );
}

#[test]
fn a_turn_with_no_selectable_member_ends_with_one_line_per_member() {
  let fixture = Fixture::new();
  fixture.hold_out("sub-a", "2026-12-04T05:00:00Z");
  fixture.hold_out("sub-b", "2026-12-04T06:00:00Z");
  fixture.hold_out("payg", "2026-12-04T07:00:00Z");
  let selector = fixture.selector();
  let decision = turn(&selector, &fixture.cfg, &session("auto", Some("sub-a")), true).unwrap();
  let TurnDecision::Exhausted(message) = decision else {
    panic!("expected exhaustion, got {decision:?}")
  };
  assert_eq!(
    message,
    "pool 'auto' has no selectable member:\n- sub-a (subscription): quota_error, recovers at 2026-12-04T05:00+00:00 \
     (rate limit)\n- sub-b (subscription): quota_error, recovers at 2026-12-04T06:00+00:00 (rate limit)\n- payg \
     (pay-as-you-go): quota_error, recovers at 2026-12-04T07:00+00:00 (rate limit)"
  );
}

#[test]
fn a_model_session_resolves_to_itself_and_refuses_when_held_out() {
  let fixture = Fixture::new();
  let selector = fixture.selector();
  let (member, change) =
    moved(turn(&selector, &fixture.cfg, &session("sub-b", None), true).unwrap());
  assert_eq!((member.as_str(), change), ("sub-b", None));

  fixture.hold_out("sub-b", "2026-12-04T05:00:00Z");
  let decision = turn(&selector, &fixture.cfg, &session("sub-b", None), true).unwrap();
  let TurnDecision::Exhausted(message) = decision else {
    panic!("a held-out model refuses the turn")
  };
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

#[test]
fn a_round_starts_on_the_member_whose_login_clears_the_token_life_floor() {
  let fixture = Fixture::with_token_life();
  let selector = fixture.selector();
  // A session that is no round takes the first member, whose login is short: the floor applies to rounds only.
  let (member, _) = moved(turn(&selector, &fixture.cfg, &session("round", None), true).unwrap());
  assert_eq!(member, "short-a");

  let decision = turn(&selector, &fixture.cfg, &round_session("round", None), true).unwrap();
  let TurnDecision::Move { member, change, switch } = decision else {
    panic!("expected a move, got {decision:?}")
  };
  assert_eq!(member, "long-b", "the round starts on the member whose login clears the floor");
  assert_eq!(change, None, "a first assignment logs no change");
  assert_eq!(switch.from, None);
  assert_eq!(switch.to.option_id, "long-b");
  let [skip] = switch.skipped.as_slice() else {
    panic!("one skip expected, got {:?}", switch.skipped)
  };
  assert_eq!(skip.slot.option_id, "short-a");
  assert_eq!(skip.code, REASON_TOKEN_SHORT);
  assert_eq!(skip.reason, "token life 3600s is under 14400s");
}

#[test]
fn a_round_with_no_member_whose_login_clears_the_floor_is_refused_at_selection() {
  let fixture = Fixture::with_token_life();
  let selector = fixture.selector();
  let decision = turn(&selector, &fixture.cfg, &round_session("short-only", None), true).unwrap();
  let TurnDecision::Exhausted(message) = decision else {
    panic!("expected exhaustion, got {decision:?}")
  };
  assert_eq!(
    message,
    "pool 'short-only' has no selectable member:\n\
     - short-a (subscription): token life 3600s is under 14400s\n\
     - short-c (subscription): token life 7200s is under 14400s"
  );
}

#[test]
fn a_round_whose_member_login_falls_short_moves_to_a_member_that_clears_the_floor() {
  let fixture = Fixture::with_token_life();
  let selector = fixture.selector();
  let (member, change) =
    moved(turn(&selector, &fixture.cfg, &round_session("round", Some("short-a")), true).unwrap());
  assert_eq!(member, "long-b");
  let change = change.expect("a round whose member is short changes member");
  assert_eq!(change.from, "short-a");
  assert_eq!(change.to, "long-b");
  assert_eq!(change.reason, REASON_TOKEN_SHORT);
}

#[test]
fn a_round_leaves_out_a_member_whose_type_has_no_member_kind() {
  let fixture = Fixture::with_token_life();
  let selector = fixture.selector();
  // The same pool serves an unkeyed session, which keeps the kindless member the round's selection leaves out.
  let (member, _) = moved(turn(&selector, &fixture.cfg, &session("mixed", None), true).unwrap());
  assert_eq!(member, "kindless");

  let decision = turn(&selector, &fixture.cfg, &round_session("mixed", None), true).unwrap();
  let TurnDecision::Move { member, switch, .. } = decision else {
    panic!("expected a move, got {decision:?}")
  };
  assert_eq!(member, "long-b", "the round takes the member whose type the launcher accepts");
  let skip = switch
    .skipped
    .iter()
    .find(|skip| skip.slot.option_id == "kindless")
    .expect("the kindless member is skipped");
  assert_eq!(skip.code, REASON_NO_MEMBER_KIND);
}

#[test]
fn a_round_on_a_pool_with_no_member_kind_is_refused_at_selection() {
  let fixture = Fixture::with_token_life();
  let selector = fixture.selector();
  let decision = turn(&selector, &fixture.cfg, &round_session("bare", None), true).unwrap();
  let TurnDecision::Exhausted(message) = decision else {
    panic!("expected exhaustion, got {decision:?}")
  };
  assert!(message.contains("kindless"), "{message}");
  assert!(message.contains("no member kind"), "{message}");
}

#[test]
fn a_member_keeps_its_login_while_only_other_runs_reserve_its_quota() {
  let fixture = Fixture::with_usage();
  set_usage("crowded", 0.65);
  set_usage("spare", 0.75);
  let _holds = fixture.reserve_logins("crowded", 6);
  let selector = fixture.selector();
  let decision = turn(&selector, &fixture.cfg, &session("stay", Some("crowded")), true).unwrap();
  assert!(
    matches!(decision, TurnDecision::Keep(ref member) if member == "crowded"),
    "six runs' reservations are not the login's own use: {decision:?}"
  );
}

#[test]
fn a_member_at_the_warning_line_moves_to_the_healthy_subscription() {
  let fixture = Fixture::with_usage();
  set_usage("crowded", 0.92);
  set_usage("spare", 0.75);
  let selector = fixture.selector();
  let (member, change) =
    moved(turn(&selector, &fixture.cfg, &session("stay", Some("crowded")), true).unwrap());
  assert_eq!(member, "spare");
  let change = change.expect("a member at the warning line is a change");
  assert_eq!(change.reason, QUOTA_REASON_NEAR_EXHAUSTION);
  assert_eq!(change.recovers_at.as_deref(), Some("2026-12-04T05:00+00:00"));
}

#[test]
fn a_member_whose_login_list_cannot_be_read_moves_the_turn_to_the_next_member() {
  let fixture = Fixture::with_usage();
  UNREADABLE.with(|unreadable| {
    unreadable.borrow_mut().insert("crowded".to_string());
  });
  let selector = fixture.selector();
  let (member, change) =
    moved(turn(&selector, &fixture.cfg, &session("stay", Some("crowded")), true).unwrap());
  assert_eq!(member, "spare");
  let change = change.expect("the unreadable member is a change");
  assert_eq!(change.from, "crowded");
  assert_eq!(change.reason, REASON_UNREADABLE);
}

#[test]
fn a_new_session_avoids_the_login_other_runs_reserved() {
  let fixture = Fixture::with_usage();
  set_usage("crowded", 0.65);
  set_usage("spare", 0.75);
  let selector = fixture.selector();
  let (member, _) = moved(turn(&selector, &fixture.cfg, &session("stay", None), true).unwrap());
  assert_eq!(member, "crowded", "the less-used login wins while nothing is reserved");

  let _holds = fixture.reserve_logins("crowded", 6);
  let mut fresh = session("stay", None);
  fresh.id = "session-2".to_string();
  let (member, _) = moved(turn(&selector, &fixture.cfg, &fresh, true).unwrap());
  assert_eq!(member, "spare", "the holds other runs placed count against the login");
}

/// The turn of a session on `crowded`, whose stored reading is `utilization` and `age` seconds old, after the read the
/// turn start makes first. Returns the member the turn runs on and the on-demand reads made.
async fn turn_after_read(utilization: f64, age: i64, found: OnDemand) -> (String, u32) {
  let fixture = Fixture::with_usage();
  set_usage("crowded", utilization);
  set_usage("spare", 0.10);
  AGE.with(|ages| ages.borrow_mut().insert("crowded".to_string(), age));
  ON_DEMAND.with(|reads| reads.borrow_mut().insert("crowded".to_string(), found));
  READS.with(|reads| reads.set(0));
  let pool = BackendPool::new(
    Arc::clone(&fixture.registry),
    Arc::clone(&fixture.ledger),
    Arc::clone(&fixture.reservations),
  );
  let meta = session("stay", Some("crowded"));
  tokio::join!(
    async { refresh_before_move(&pool, &fixture.cfg, &meta, at(NOW)).await.unwrap() },
    async { refresh_before_move(&pool, &fixture.cfg, &meta, at(NOW)).await.unwrap() },
  );
  let member = match turn(&fixture.selector(), &fixture.cfg, &meta, true).unwrap() {
    TurnDecision::Keep(member) | TurnDecision::Move { member, .. } => member,
    TurnDecision::Exhausted(message) => panic!("{message}"),
  };
  (member, READS.with(Cell::get))
}

#[tokio::test(start_paused = true)]
async fn a_move_off_an_old_reading_is_decided_on_one_fresh_read_of_the_login() {
  for (stored, age, found, member, reads) in [
    (0.92, 480, OnDemand::Finds(0.0), "crowded", 1),
    (0.92, 480, OnDemand::Finds(0.93), "spare", 1),
    (0.92, 480, OnDemand::Fails, "spare", 1),
    (0.92, 480, OnDemand::Hangs, "spare", 1),
    (1.0, 480, OnDemand::Finds(0.0), "crowded", 1),
    (0.92, 30, OnDemand::Finds(0.0), "spare", 0),
    (0.50, 480, OnDemand::Finds(0.0), "crowded", 0),
  ] {
    assert_eq!(
      turn_after_read(stored, age, found).await,
      (member.to_string(), reads),
      "stored {stored} read {age}s ago"
    );
  }
}

/// A manager-only first key and a second key of the same model, in one pool, and the first key alone in another.
const MANAGER_KEY_CONFIG: &str = "\
backends:
  options:
    - {id: own-key, label: O, type: synthetic, model: m-p, billing: payg, credential: first, manager_turns_only: true}
    - {id: team-key, label: T, type: synthetic, model: m-p, billing: payg, credential: second}
  pools:
    - {id: keys, label: Keys, members: [own-key, team-key]}
    - {id: solo, label: Solo, members: [own-key]}
";

fn worker_session(backend: &str, member: Option<&str>) -> SessionMetadata {
  let mut meta = session(backend, member);
  meta.profile = TaskProfile::Worker;
  meta
}

#[test]
fn a_manager_turn_takes_a_manager_only_member_moves_off_it_and_returns() {
  let fixture = Fixture::build(MANAGER_KEY_CONFIG, RuntimeHooks::new());
  let selector = fixture.selector();
  let (member, _) = moved(turn(&selector, &fixture.cfg, &session("keys", None), true).unwrap());
  assert_eq!(member, "own-key");
  let (member, _) = moved(turn(&selector, &fixture.cfg, &session("solo", None), true).unwrap());
  assert_eq!(member, "own-key");

  fixture.hold_out("own-key", "2026-12-04T05:00:00Z");
  let decide = |meta: &SessionMetadata, now: &str| {
    moved(decide_turn(&selector, &fixture.cfg, meta, at(now), true).unwrap()).0
  };
  assert_eq!(decide(&session("keys", Some("own-key")), NOW), "team-key");
  assert_eq!(decide(&session("keys", Some("team-key")), "2026-12-04T05:00:00Z"), "own-key");
}

#[test]
fn a_worker_run_skips_a_manager_only_option_by_pool_and_by_id() {
  let fixture = Fixture::build(MANAGER_KEY_CONFIG, RuntimeHooks::new());
  let selector = fixture.selector();
  let (member, _) =
    moved(turn(&selector, &fixture.cfg, &worker_session("keys", None), true).unwrap());
  assert_eq!(member, "team-key");

  for (backend, line) in [
    (
      "solo",
      "- own-key (pay-as-you-go): only manager turns may use it; 'team-key' runs the same model",
    ),
    ("own-key", "- own-key: only manager turns may use it; 'team-key' runs the same model"),
  ] {
    let decision = turn(&selector, &fixture.cfg, &worker_session(backend, None), true).unwrap();
    let TurnDecision::Exhausted(message) = decision else {
      panic!("{backend}: expected a refusal, got {decision:?}")
    };
    assert!(message.contains(line), "{message}");
  }

  // The second key is spent: the worker does not move to the first.
  fixture.hold_out("team-key", "2026-12-04T05:00:00Z");
  let decision =
    turn(&selector, &fixture.cfg, &worker_session("keys", Some("team-key")), true).unwrap();
  assert!(matches!(decision, TurnDecision::Exhausted(_)), "{decision:?}");
}

#[test]
fn a_one_shot_call_skips_a_manager_only_option() {
  let fixture = Fixture::build(MANAGER_KEY_CONFIG, RuntimeHooks::new());
  let pool = Arc::new(BackendPool::new(
    Arc::clone(&fixture.registry),
    Arc::clone(&fixture.ledger),
    Arc::clone(&fixture.reservations),
  ));
  let members = |id: &str| {
    let target = CallTarget::Backend(id.to_string());
    crate::backend_pool::one_shot_members(&fixture.cfg, Arc::clone(&pool), "triage", Some(&target))
      .map(|choice| choice.map(|choice| choice.option.id).map_err(|error| error.to_string()))
      .collect::<Vec<_>>()
  };
  assert_eq!(members("keys"), vec![Ok("team-key".to_string())]);
  let solo = members("solo");
  assert!(
    matches!(solo.as_slice(), [Err(message)] if message.contains("only manager turns may use it")),
    "{solo:?}"
  );
}

#[test]
fn an_option_without_the_field_takes_every_run() {
  let config = MANAGER_KEY_CONFIG.replace(", manager_turns_only: true", "");
  let fixture = Fixture::build(&config, RuntimeHooks::new());
  let selector = fixture.selector();
  for backend in ["keys", "solo", "own-key"] {
    let (member, _) =
      moved(turn(&selector, &fixture.cfg, &worker_session(backend, None), true).unwrap());
    assert_eq!(member, "own-key", "{backend}");
  }
}
