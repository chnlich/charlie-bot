use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use charliebot_core::config::{BackendOption, CallTarget, CharlieBotConfig};
use charliebot_core::slot::{QuotaBucketKey, Slot};
use charliebot_core::test_support::LogCapture;
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_services::account_usage::{
  AccountProvider, AccountUsageReading, ProviderAccount, QuotaWindowReading, option_bucket,
};
use charliebot_services::backend::{
  AgentBackend, BackendFactory, BackendTraits, BackendTypeRegistration, CLAUDE_ACCOUNT_FIELD, Env,
  LaunchArgs, ResumeStyle,
};
use charliebot_services::{HookError, RuntimeHooks};
use charliebot_store::metadata::{SessionMetadata, TaskProfile};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::*;
use crate::quota_ledger::{CooldownReason, DEFAULT_COOLDOWN, QuotaLedger};
use crate::slot_reservation::ReservationTable;

/// The option type whose logins the fake provider lists. Its options bill as subscriptions.
const SUB_TYPE: &str = "fake-sub";

/// The option type with no provider. Its options draw on no login.
const PAYG_TYPE: &str = "fake-payg";

/// The option type whose one login names the login's bucket and then the option's own, as a devin subscription option
/// does before a status read names its model free.
const PAIRED_TYPE: &str = "fake-paired";

/// The option type whose one login names only the option's own bucket, as antigravity and devin do before a reading.
const SINGLE_TYPE: &str = "fake-single";

const NOW: &str = "2026-12-04T03:00:00Z";

fn at(text: &str) -> UtcDateTime {
  UtcDateTime::parse(text).unwrap()
}

/// One login's reading from `(utilization, window_minutes, resets_at)` windows.
fn reading(
  windows: &[(f64, Option<u32>, Option<&str>)],
  token_ttl: Option<i64>,
) -> AccountUsageReading {
  AccountUsageReading {
    sampled_at: Some(at(NOW)),
    windows: windows
      .iter()
      .map(|(utilization, minutes, resets_at)| QuotaWindowReading {
        utilization: *utilization,
        resets_at: resets_at.map(at),
        window_minutes: *minutes,
        scope: "*".to_string(),
      })
      .collect(),
    last_event_at: None,
    credentials_present: true,
    token_ttl_seconds: token_ttl,
  }
}

/// The failure an account-state read raises: a provider's own words, or a typed cause the safe class names.
#[derive(Clone)]
enum Injected {
  /// `anyhow::bail!` words, as a provider's own message.
  Words(String),
  /// An I/O error of `kind`, its text a stand-in for a path or value the class must not print.
  Io(std::io::ErrorKind, &'static str),
  /// The `serde_json` error of parsing `input` as JSON under `context`, a syntax error.
  JsonSyntax { input: &'static str, context: &'static str },
  /// The `serde_json` error of parsing `input` as `u64` under `context`, a type error whose text quotes the value.
  JsonData { input: &'static str, context: &'static str },
}

impl Injected {
  /// The error the read raises.
  fn raise(&self) -> anyhow::Error {
    match self {
      Self::Words(message) => anyhow::anyhow!("{message}"),
      Self::Io(kind, text) => std::io::Error::new(*kind, *text).into(),
      Self::JsonSyntax { input, context } => {
        anyhow::Error::new(serde_json::from_str::<Value>(input).unwrap_err()).context(*context)
      }
      Self::JsonData { input, context } => {
        anyhow::Error::new(serde_json::from_str::<u64>(input).unwrap_err()).context(*context)
      }
    }
  }
}

/// The fake provider's state for the running test. A test runs on its own thread, so this is its own.
#[derive(Default)]
struct FakeState {
  logins: HashMap<String, Vec<String>>,
  readings: HashMap<(String, String), AccountUsageReading>,
  reserves: bool,
  /// The error each login-list read returns, by option id.
  login_errors: HashMap<String, Injected>,
  /// The error each quota-bucket read returns, by `(option id, login label)`.
  bucket_errors: HashMap<(String, String), Injected>,
  /// The error each usage read returns, by `(option id, login label)`.
  usage_errors: HashMap<(String, String), Injected>,
}

thread_local! {
  static STATE: RefCell<FakeState> = RefCell::new(FakeState::default());
}

fn with_state<T>(update: impl FnOnce(&mut FakeState) -> T) -> T {
  STATE.with(|state| update(&mut state.borrow_mut()))
}

/// A subscription provider whose logins and readings the test sets.
struct FakeLogins;

impl AccountProvider for FakeLogins {
  fn provider_id(&self) -> &'static str {
    "claude"
  }

  fn recorded_label(&self, meta: &SessionMetadata) -> Option<String> {
    meta.extra(CLAUDE_ACCOUNT_FIELD).and_then(Value::as_str).map(str::to_string)
  }

  fn accounts_for_option(
    &self,
    _cfg: &CharlieBotConfig,
    option: &BackendOption,
  ) -> anyhow::Result<Vec<ProviderAccount>> {
    if let Some(failure) = with_state(|state| state.login_errors.get(&option.id).cloned()) {
      return Err(failure.raise());
    }
    Ok(with_state(|state| {
      state
        .logins
        .get(&option.id)
        .map(|labels| {
          labels
            .iter()
            .map(|label| ProviderAccount { label: label.clone(), config_dir: None })
            .collect()
        })
        .unwrap_or_default()
    }))
  }

  fn quota_buckets(
    &self,
    _cfg: &CharlieBotConfig,
    option: &BackendOption,
    label: Option<&str>,
  ) -> anyhow::Result<Vec<QuotaBucketKey>> {
    let key = (option.id.clone(), label.unwrap_or_default().to_string());
    if let Some(failure) = with_state(|state| state.bucket_errors.get(&key).cloned()) {
      return Err(failure.raise());
    }
    Ok(match label {
      Some(label) => vec![
        QuotaBucketKey::Account {
          provider: "fake".to_string(),
          account: label.to_string(),
          scope: "*".to_string(),
        },
        QuotaBucketKey::Account {
          provider: "fake".to_string(),
          account: label.to_string(),
          scope: "family".to_string(),
        },
      ],
      None => option_bucket(option),
    })
  }

  fn read_usage(
    &self,
    _cfg: &CharlieBotConfig,
    option: &BackendOption,
    label: &str,
    _now: UtcDateTime,
  ) -> anyhow::Result<Option<AccountUsageReading>> {
    let key = (option.id.clone(), label.to_string());
    if let Some(failure) = with_state(|state| state.usage_errors.get(&key).cloned()) {
      return Err(failure.raise());
    }
    Ok(with_state(|state| state.readings.get(&(option.id.clone(), label.to_string())).cloned()))
  }

  fn reserves_five_hour_headroom(&self) -> bool {
    with_state(|state| state.reserves)
  }

  fn account_env(&self, _cfg: &CharlieBotConfig, label: &str) -> anyhow::Result<Env> {
    Ok(Env::from([("FAKE_ACCOUNT".to_string(), label.to_string())]))
  }
}

struct NoLaunch;

impl BackendFactory for NoLaunch {
  fn build(
    &self,
    _option: Option<&BackendOption>,
    _cfg: &CharlieBotConfig,
    _launch: LaunchArgs,
  ) -> anyhow::Result<Box<dyn AgentBackend>> {
    anyhow::bail!("the slot selector test backend is not launched")
  }
}

/// A provider with one login that names only its option's own bucket until a reading exists.
struct SingleLoginFallback;

impl AccountProvider for SingleLoginFallback {
  fn provider_id(&self) -> &'static str {
    "single"
  }

  fn accounts_for_option(
    &self,
    _cfg: &CharlieBotConfig,
    _option: &BackendOption,
  ) -> anyhow::Result<Vec<ProviderAccount>> {
    Ok(vec![ProviderAccount { label: "main".to_string(), config_dir: None }])
  }

  fn quota_buckets(
    &self,
    _cfg: &CharlieBotConfig,
    option: &BackendOption,
    _label: Option<&str>,
  ) -> anyhow::Result<Vec<QuotaBucketKey>> {
    Ok(option_bucket(option))
  }

  fn read_usage(
    &self,
    _cfg: &CharlieBotConfig,
    _option: &BackendOption,
    _label: &str,
    _now: UtcDateTime,
  ) -> anyhow::Result<Option<AccountUsageReading>> {
    Ok(None)
  }

  fn account_env(&self, _cfg: &CharlieBotConfig, _label: &str) -> anyhow::Result<Env> {
    Ok(Env::new())
  }
}

/// A provider whose login's buckets are the login's account bucket and then the option's own.
struct PairedLogin;

impl AccountProvider for PairedLogin {
  fn provider_id(&self) -> &'static str {
    "paired"
  }

  fn accounts_for_option(
    &self,
    _cfg: &CharlieBotConfig,
    _option: &BackendOption,
  ) -> anyhow::Result<Vec<ProviderAccount>> {
    Ok(vec![ProviderAccount { label: "main".to_string(), config_dir: None }])
  }

  fn quota_buckets(
    &self,
    _cfg: &CharlieBotConfig,
    option: &BackendOption,
    label: Option<&str>,
  ) -> anyhow::Result<Vec<QuotaBucketKey>> {
    Ok(match label {
      Some(label) => vec![
        QuotaBucketKey::Account {
          provider: "paired".to_string(),
          account: label.to_string(),
          scope: "*".to_string(),
        },
        QuotaBucketKey::Option { option_id: option.id.clone() },
      ],
      None => option_bucket(option),
    })
  }

  fn read_usage(
    &self,
    _cfg: &CharlieBotConfig,
    _option: &BackendOption,
    _label: &str,
    _now: UtcDateTime,
  ) -> anyhow::Result<Option<AccountUsageReading>> {
    Ok(None)
  }

  fn account_env(&self, _cfg: &CharlieBotConfig, _label: &str) -> anyhow::Result<Env> {
    Ok(Env::new())
  }
}

fn register_fake(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  for type_name in [SUB_TYPE, PAYG_TYPE, SINGLE_TYPE, PAIRED_TYPE] {
    registry.backend_type(BackendTypeRegistration {
      type_name,
      traits: BackendTraits {
        resume: ResumeStyle::CliFlag,
        restart_reattach: false,
        preassigned_session_id: false,
        family_prefix: None,
        manual_compact: false,
        compact_hint: None,
        resume_reloads_instructions: true,
        worker_resume_reloads_instructions: false,
        review_image_reads: charliebot_services::backend::ReviewImageReads::None,
      },
      option_model: |_| Ok(()),
      factory: Arc::new(NoLaunch),
      lifecycle: None,
      translate_fallback: false,
    })?;
  }
  registry.account_provider(SUB_TYPE, Arc::new(FakeLogins))?;
  registry.account_provider(SINGLE_TYPE, Arc::new(SingleLoginFallback))?;
  registry.account_provider(PAIRED_TYPE, Arc::new(PairedLogin))
}

/// A home with the config, an empty ledger and fresh owners, and the registry the fake provider is registered in.
struct Fixture {
  home: TempDir,
  cfg: CharlieBotConfig,
  registry: Arc<RuntimeHooks>,
  ledger: Arc<QuotaLedger>,
  reservations: Arc<ReservationTable>,
  positions: Arc<RotationPositions>,
}

impl Fixture {
  fn new(config_body: &str) -> Self {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("config.yaml"), config_body).unwrap();
    std::fs::write(home.path().join("credentials.yaml"), "charliebot: {}\n").unwrap();
    let mut registry = RuntimeHooks::new();
    registry.install_package("test.slot_selector", register_fake).unwrap();
    let cfg = registry.load_config(home.path()).unwrap();
    let ledger = Arc::new(QuotaLedger::open(home.path()));
    Self {
      cfg,
      registry: Arc::new(registry),
      ledger,
      reservations: Arc::new(ReservationTable::new(true)),
      positions: Arc::new(RotationPositions::default()),
      home,
    }
  }

  fn selector(&self) -> SlotSelector<'_> {
    SlotSelector::new(
      &self.cfg,
      Arc::clone(&self.registry),
      Arc::clone(&self.ledger),
      Arc::clone(&self.reservations),
      Arc::clone(&self.positions),
    )
  }

  fn backend_pool(&self) -> crate::backend_pool::BackendPool {
    crate::backend_pool::BackendPool::new(
      Arc::clone(&self.registry),
      Arc::clone(&self.ledger),
      Arc::clone(&self.reservations),
      Arc::clone(&self.positions),
    )
  }

  fn record_out(
    &self,
    provider_account: &str,
    scope: &str,
    reason: CooldownReason,
    resets_at: Option<&str>,
  ) {
    let key = QuotaBucketKey::Account {
      provider: "fake".to_string(),
      account: provider_account.to_string(),
      scope: scope.to_string(),
    };
    self.ledger.record(key, reason, "rate limit rejected", resets_at.map(at), at(NOW)).unwrap();
  }

  fn record_overage_out(&self, provider_account: &str, scope: &str, resets_at: Option<&str>) {
    let key = QuotaBucketKey::Account {
      provider: "fake".to_string(),
      account: provider_account.to_string(),
      scope: scope.to_string(),
    };
    self
      .ledger
      .record_overage(key, "rate limit rejected on overage", resets_at.map(at), at(NOW))
      .unwrap();
  }

  fn ctx(&self) -> SelectionContext {
    SelectionContext::new(at(NOW))
  }
}

fn sub_slot(option: &str, label: &str) -> Slot {
  Slot { option_id: option.to_string(), account_label: Some(label.to_string()) }
}

fn payg_slot(option: &str) -> Slot {
  Slot { option_id: option.to_string(), account_label: None }
}

fn chosen(selection: &Selection) -> Option<Slot> {
  selection.choice.as_ref().map(|choice| choice.slot.clone())
}

fn logins(option: &str, labels: &[&str]) {
  with_state(|state| {
    state.logins.insert(option.to_string(), labels.iter().map(|label| label.to_string()).collect());
  });
}

fn set_reading(option: &str, label: &str, value: AccountUsageReading) {
  with_state(|state| {
    state.readings.insert((option.to_string(), label.to_string()), value);
  });
}

fn set_reservations(enabled: bool) {
  with_state(|state| state.reserves = enabled);
}

/// The login-list read of `option` fails with `message`.
fn fail_logins(option: &str, message: &str) {
  with_state(|state| {
    state.login_errors.insert(option.to_string(), Injected::Words(message.to_string()));
  });
}

/// The quota-bucket read of `option`'s login `label` fails with `message`.
fn fail_buckets(option: &str, label: &str, message: &str) {
  with_state(|state| {
    state
      .bucket_errors
      .insert((option.to_string(), label.to_string()), Injected::Words(message.to_string()));
  });
}

/// The usage read of `option`'s login `label` fails with `message`.
fn fail_usage(option: &str, label: &str, message: &str) {
  fail_usage_with(option, label, Injected::Words(message.to_string()));
}

/// The usage read of `option`'s login `label` raises `failure`.
fn fail_usage_with(option: &str, label: &str, failure: Injected) {
  with_state(|state| {
    state.usage_errors.insert((option.to_string(), label.to_string()), failure);
  });
}

#[test]
fn a_quota_failure_holds_its_claude_login_family_without_holding_the_option() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", &["main", "ext-1"]);
  let mut session = SessionMetadata::new("session", "Session", TaskProfile::Manager);
  session.backend = "haiku".to_string();
  session.set_extra("claude_account", json!("main"));
  let selector = fixture.selector();
  let resets_at = at("2026-12-04T04:00:00Z");

  crate::slot_failure::record_session_failure(
    &selector,
    &session,
    "haiku",
    Some("main"),
    charliebot_core::event_types::QUOTA_REASON_QUOTA_ERROR,
    "main rejected the request",
    Some(resets_at),
    at(NOW),
  )
  .unwrap();

  assert_eq!(
    fixture
      .ledger
      .active(
        &QuotaBucketKey::Account {
          provider: "fake".to_string(),
          account: "main".to_string(),
          scope: "family".to_string(),
        },
        at(NOW),
      )
      .unwrap()
      .unwrap()
      .out_until,
    resets_at,
  );
  assert!(
    fixture
      .ledger
      .active(
        &QuotaBucketKey::Account {
          provider: "fake".to_string(),
          account: "main".to_string(),
          scope: "*".to_string()
        },
        at(NOW),
      )
      .unwrap()
      .is_none(),
    "a quota rejection holds the model family's bucket, not the whole login"
  );
  assert!(
    fixture
      .ledger
      .active(&QuotaBucketKey::Option { option_id: "haiku".to_string() }, at(NOW))
      .unwrap()
      .is_none()
  );
  assert_eq!(
    chosen(&selector.peek("haiku", &fixture.ctx()).unwrap()),
    Some(sub_slot("haiku", "ext-1"))
  );
}

#[test]
fn an_access_refusal_holds_the_entire_account() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", &["main", "ext-1"]);
  let mut session = SessionMetadata::new("session", "Session", TaskProfile::Manager);
  session.backend = "haiku".to_string();
  session.set_extra("claude_account", json!("main"));
  let selector = fixture.selector();

  crate::slot_failure::record_session_failure(
    &selector,
    &session,
    "haiku",
    Some("main"),
    charliebot_core::event_types::QUOTA_REASON_ACCESS_REFUSED,
    "Failed to authenticate. API Error: 401 Unauthorized",
    None,
    at(NOW),
  )
  .unwrap();

  let entry = fixture
    .ledger
    .active(
      &QuotaBucketKey::Account {
        provider: "fake".to_string(),
        account: "main".to_string(),
        scope: "*".to_string(),
      },
      at(NOW),
    )
    .unwrap()
    .unwrap();
  assert_eq!(entry.out_until, UtcDateTime::from(at(NOW).into_inner() + DEFAULT_COOLDOWN));
  assert_eq!(
    chosen(&selector.peek("haiku", &fixture.ctx()).unwrap()),
    Some(sub_slot("haiku", "ext-1"))
  );
}

#[test]
fn a_subscription_failure_without_a_login_writes_no_option_bucket() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", &["main", "ext-1"]);
  let mut session = SessionMetadata::new("session", "Session", TaskProfile::Manager);
  session.backend = "haiku".to_string();
  let selector = fixture.selector();

  assert!(
    crate::slot_failure::record_session_failure(
      &selector,
      &session,
      "haiku",
      None,
      charliebot_core::event_types::QUOTA_REASON_QUOTA_ERROR,
      "relay did not identify a failing login",
      None,
      at(NOW),
    )
    .unwrap()
    .is_none()
  );
  assert!(
    fixture
      .ledger
      .active(&QuotaBucketKey::Option { option_id: "haiku".to_string() }, at(NOW))
      .unwrap()
      .is_none()
  );
  assert_eq!(
    chosen(&selector.peek("haiku", &fixture.ctx()).unwrap()),
    Some(sub_slot("haiku", "main"))
  );

  logins("haiku", &[]);
  assert!(
    crate::slot_failure::record_session_failure(
      &selector,
      &session,
      "haiku",
      None,
      charliebot_core::event_types::QUOTA_REASON_QUOTA_ERROR,
      "subscription account was not identified",
      None,
      at(NOW),
    )
    .unwrap()
    .is_none()
  );
  assert!(
    fixture
      .ledger
      .active(&QuotaBucketKey::Option { option_id: "haiku".to_string() }, at(NOW))
      .unwrap()
      .is_none()
  );
}

#[test]
fn account_pool_failures_without_a_login_never_write_an_option_bucket() {
  let fixture = Fixture::new(CLAUDE_OPTIONS);
  logins("claude-haiku", &["main", "ext-1"]);
  let selector = fixture.selector();
  let pool = fixture.backend_pool();
  let reason = CooldownReason::QuotaError.event_reason();
  let failed = Slot { option_id: "claude-haiku".to_string(), account_label: None };

  assert!(
    pool
      .record_member_failure(&fixture.cfg, "claude-haiku", reason, "upstream quota rejection", None)
      .unwrap()
      .is_none()
  );
  assert!(
    selector
      .record_failure(
        &failed,
        None,
        CooldownReason::QuotaError,
        "upstream quota rejection",
        None,
        at(NOW),
      )
      .unwrap()
      .is_none()
  );

  let option_bucket = QuotaBucketKey::Option { option_id: "claude-haiku".to_string() };
  assert!(fixture.ledger.stored(&option_bucket).unwrap().is_none());
  assert_eq!(
    chosen(&selector.peek("claude-haiku", &fixture.ctx()).unwrap()),
    Some(sub_slot("claude-haiku", "main"))
  );
}

#[test]
fn a_single_login_option_writes_no_option_bucket_without_its_login() {
  let fixture = Fixture::new(CLAUDE_OPTIONS);
  logins("claude-haiku", &["only"]);
  let selector = fixture.selector();
  let pool = fixture.backend_pool();

  let entry = pool
    .record_member_failure(
      &fixture.cfg,
      "claude-haiku",
      CooldownReason::QuotaError.event_reason(),
      "upstream quota rejection",
      Some(at("2026-12-04T04:00:00Z")),
    )
    .unwrap();

  assert!(entry.is_none(), "a claude option never writes its whole-option bucket");
  assert!(
    fixture
      .ledger
      .active(&QuotaBucketKey::Option { option_id: "claude-haiku".to_string() }, at(NOW))
      .unwrap()
      .is_none()
  );
  assert_eq!(
    chosen(&selector.peek("claude-haiku", &fixture.ctx()).unwrap()),
    Some(sub_slot("claude-haiku", "only"))
  );
}

#[test]
fn a_payg_option_still_writes_its_option_bucket_on_a_quota_failure() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  let selector = fixture.selector();
  let pool = fixture.backend_pool();
  let reset = at("2026-12-04T04:00:00Z");

  let entry = pool
    .record_member_failure(
      &fixture.cfg,
      "payg-1",
      CooldownReason::QuotaError.event_reason(),
      "upstream quota rejection",
      Some(reset),
    )
    .unwrap()
    .expect("a payg option has no login pool, so its option bucket records the failure");

  assert_eq!(entry.out_until, reset);
  assert!(selector.peek("payg-1", &fixture.ctx()).unwrap().choice.is_none());
}

#[test]
fn a_single_login_provider_keeps_the_bucket_it_names_for_the_slot() {
  let fixture = Fixture::new(SINGLE_FALLBACK_OPTION);
  let selector = fixture.selector();
  let slot = sub_slot("single-model", "main");
  let reset = at("2026-12-04T04:00:00Z");

  let entry = selector
    .record_failure(
      &slot,
      None,
      CooldownReason::QuotaError,
      "upstream quota rejection",
      Some(reset),
      at(NOW),
    )
    .unwrap()
    .expect("a provider that names only the option bucket still records it");

  assert_eq!(entry.out_until, reset);
  assert!(selector.peek("single-model", &fixture.ctx()).unwrap().choice.is_none());
}

#[test]
fn a_quota_failure_holds_the_login_bucket_and_the_options_own_bucket() {
  let fixture = Fixture::new(PAIRED_OPTION);
  let selector = fixture.selector();
  let slot = sub_slot("paired-model", "main");
  let reset = at("2026-12-04T04:00:00Z");

  let entry = selector
    .record_failure(
      &slot,
      None,
      CooldownReason::QuotaError,
      "upstream quota rejection",
      Some(reset),
      at(NOW),
    )
    .unwrap()
    .expect("the login's bucket records the failure");

  assert_eq!(entry.out_until, reset);
  let account = QuotaBucketKey::Account {
    provider: "paired".to_string(),
    account: "main".to_string(),
    scope: "*".to_string(),
  };
  let option = QuotaBucketKey::Option { option_id: "paired-model".to_string() };
  for bucket in [&account, &option] {
    assert_eq!(
      fixture.ledger.active(bucket, at(NOW)).unwrap().unwrap().out_until,
      reset,
      "{bucket:?} holds the refusal"
    );
  }
  assert!(selector.peek("paired-model", &fixture.ctx()).unwrap().choice.is_none());
}

#[test]
fn a_legacy_option_cooldown_on_disk_does_not_block_account_pool_slots() {
  let fixture = Fixture::new(CLAUDE_OPTIONS);
  logins("claude-opus-5", &["main", "ext-1"]);
  fixture
    .ledger
    .record(
      QuotaBucketKey::Option { option_id: "claude-opus-5".to_string() },
      CooldownReason::QuotaError,
      "legacy option-wide cooldown",
      Some(at("2026-12-04T04:00:00Z")),
      at(NOW),
    )
    .unwrap();

  let ledger = Arc::new(QuotaLedger::open(fixture.home.path()));
  let selector = SlotSelector::new(
    &fixture.cfg,
    Arc::clone(&fixture.registry),
    ledger,
    Arc::clone(&fixture.reservations),
    Arc::clone(&fixture.positions),
  );

  assert_eq!(
    chosen(&selector.peek("claude-opus-5", &fixture.ctx()).unwrap()),
    Some(sub_slot("claude-opus-5", "main"))
  );
  assert!(
    !selector
      .buckets(&sub_slot("claude-opus-5", "main"))
      .unwrap()
      .contains(&QuotaBucketKey::Option { option_id: "claude-opus-5".to_string() })
  );
}

#[test]
fn local_selection_refusals_do_not_write_any_ledger_bucket() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  let selector = fixture.selector();
  let pool = fixture.backend_pool();
  let reason = CooldownReason::QuotaError.event_reason();
  let failed = Slot { option_id: "payg-1".to_string(), account_label: None };

  assert!(
    pool
      .record_member_failure(
        &fixture.cfg,
        "payg-1",
        reason,
        "pool 'payg-1' has no selectable member:\n- payg-1: quota_error",
        None,
      )
      .unwrap()
      .is_none()
  );
  assert!(
    selector
      .record_failure(
        &failed,
        None,
        CooldownReason::QuotaError,
        "excluded by caller",
        None,
        at(NOW)
      )
      .unwrap()
      .is_none()
  );
  assert!(!fixture.home.path().join("state/quota_ledger.json").exists());
}

#[test]
fn a_real_failure_uses_its_attempt_login_instead_of_stale_session_metadata() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", &["main", "ext-1"]);
  let mut session = SessionMetadata::new("session", "Session", TaskProfile::Manager);
  session.backend = "haiku".to_string();
  session.set_extra("claude_account", json!("main"));
  let selector = fixture.selector();

  crate::slot_failure::record_session_failure(
    &selector,
    &session,
    "haiku",
    Some("ext-1"),
    charliebot_core::event_types::QUOTA_REASON_QUOTA_ERROR,
    "ext-1 rate limit rejected",
    None,
    at(NOW),
  )
  .unwrap();

  assert!(
    fixture
      .ledger
      .active(
        &QuotaBucketKey::Account {
          provider: "fake".to_string(),
          account: "ext-1".to_string(),
          scope: "family".to_string(),
        },
        at(NOW),
      )
      .unwrap()
      .is_some()
  );
  assert!(
    fixture
      .ledger
      .active(
        &QuotaBucketKey::Account {
          provider: "fake".to_string(),
          account: "main".to_string(),
          scope: "family".to_string(),
        },
        at(NOW),
      )
      .unwrap()
      .is_none()
  );
  assert!(
    fixture
      .ledger
      .active(&QuotaBucketKey::Option { option_id: "haiku".to_string() }, at(NOW))
      .unwrap()
      .is_none()
  );
  let entry = fixture
    .ledger
    .active(
      &QuotaBucketKey::Account {
        provider: "fake".to_string(),
        account: "ext-1".to_string(),
        scope: "family".to_string(),
      },
      at(NOW),
    )
    .unwrap()
    .unwrap();
  assert_eq!(entry.detail, "ext-1 rate limit rejected");
  assert_eq!(
    chosen(&selector.peek("haiku", &fixture.ctx()).unwrap()),
    Some(sub_slot("haiku", "main"))
  );
}

#[test]
fn a_single_login_failure_records_only_the_attempt_login_not_stale_metadata() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", &["only"]);
  let mut session = SessionMetadata::new("session", "Session", TaskProfile::Manager);
  session.backend = "haiku".to_string();
  session.set_extra("claude_account", json!("stale"));
  let selector = fixture.selector();

  crate::slot_failure::record_session_failure(
    &selector,
    &session,
    "haiku",
    Some("only"),
    charliebot_core::event_types::QUOTA_REASON_QUOTA_ERROR,
    "single login rejected the request",
    None,
    at(NOW),
  )
  .unwrap();

  assert!(
    fixture
      .ledger
      .active(
        &QuotaBucketKey::Account {
          provider: "fake".to_string(),
          account: "only".to_string(),
          scope: "family".to_string(),
        },
        at(NOW),
      )
      .unwrap()
      .is_some()
  );
  for account in ["main", "stale"] {
    assert!(
      fixture
        .ledger
        .active(
          &QuotaBucketKey::Account {
            provider: "fake".to_string(),
            account: account.to_string(),
            scope: "family".to_string(),
          },
          at(NOW),
        )
        .unwrap()
        .is_none()
    );
  }
  assert!(
    fixture
      .ledger
      .active(&QuotaBucketKey::Option { option_id: "haiku".to_string() }, at(NOW))
      .unwrap()
      .is_none()
  );
}

#[test]
fn one_shot_selection_keeps_the_login_slot_and_applies_its_environment() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", &["main", "ext-1"]);
  let pool = Arc::new(crate::backend_pool::BackendPool::new(
    Arc::clone(&fixture.registry),
    Arc::clone(&fixture.ledger),
    Arc::clone(&fixture.reservations),
    Arc::clone(&fixture.positions),
  ));
  let target = CallTarget::Backend("haiku".to_string());
  let choices = crate::backend_pool::one_shot_members(&fixture.cfg, pool, "probe", Some(&target))
    .collect::<anyhow::Result<Vec<_>>>()
    .unwrap();

  assert_eq!(
    choices.iter().map(|choice| choice.slot.clone()).collect::<Vec<_>>(),
    [sub_slot("haiku", "main"), sub_slot("haiku", "ext-1")],
  );
  let env = crate::slot_environment::with_slot_env(
    &Env::from([("PATH".to_string(), "/usr/bin".to_string())]),
    &fixture.registry,
    &fixture.cfg,
    &choices[1].slot,
  )
  .unwrap();
  assert_eq!(env.get("PATH").map(String::as_str), Some("/usr/bin"));
  assert_eq!(env.get("FAKE_ACCOUNT").map(String::as_str), Some("ext-1"));
}

const HAIKU_AND_PAYG: &str = "\
backends:
  options:
    - {id: haiku, label: Haiku, type: fake-sub, model: model-haiku, billing: subscription}
    - {id: codex-a, label: Codex A, type: fake-sub, model: model-codex, billing: subscription}
    - {id: payg-1, label: Payg 1, type: fake-payg, model: model-payg, billing: payg}
    - {id: payg-2, label: Payg 2, type: fake-payg, model: model-payg, billing: payg}
    - {id: payg-3, label: Payg 3, type: fake-payg, model: model-payg, billing: payg}
  pools:
    - id: cheap
      label: Cheap
      rule: priority
      members: [haiku, payg-1, payg-2, payg-3]
    - id: auto
      label: Auto
      rule: priority
      members: [payg-1, haiku]
    - id: duo
      label: Duo
      rule: priority
      members: [haiku, codex-a]
    - id: spin
      label: Spin
      rule: rotate
      members: [haiku, payg-1, payg-2]
    - id: haikus
      label: Haikus
      rule: priority
      members: [haiku]
";

const CLAUDE_OPTIONS: &str = "\
backends:
  options:
    - {id: claude-haiku, label: Claude Haiku, type: fake-sub, model: model-haiku, billing: subscription}
    - {id: claude-opus-5, label: Claude Opus, type: fake-sub, model: model-opus, billing: subscription}
";

/// One subscription option whose single login's provider names the option's own bucket.
const SINGLE_FALLBACK_OPTION: &str = "\
backends:
  options:
    - {id: single-model, label: Single, type: fake-single, model: model-single, billing: subscription}
";

/// One subscription option whose login's provider names the account bucket and the option's own bucket.
const PAIRED_OPTION: &str = "\
backends:
  options:
    - {id: paired-model, label: Paired, type: fake-paired, model: model-paired, billing: subscription}
";

/// Seven `haiku` logins: `main` and `ext-1` through `ext-6`.
const SEVEN_LOGINS: &[&str] = &["main", "ext-1", "ext-2", "ext-3", "ext-4", "ext-5", "ext-6"];

#[test]
fn the_ten_slot_worked_case_takes_the_first_payg_slot_and_records_no_exhaustion_on_the_subscription()
 {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", SEVEN_LOGINS);
  // Every login but `ext-2` is short of the keyed round's token life. `ext-2` is held out in the ledger.
  let short_logins = SEVEN_LOGINS.iter().filter(|label| **label != "ext-2");
  for label in short_logins {
    set_reading(
      "haiku",
      label,
      reading(&[(0.10, Some(300), Some("2026-12-04T08:00:00Z"))], Some(3_600)),
    );
  }
  fixture.record_out("ext-2", "*", CooldownReason::QuotaError, Some("2026-12-04T04:39:00Z"));

  let selector = fixture.selector();
  let selection = selector.select("cheap", &fixture.ctx().with_keyed(true)).unwrap();

  assert_eq!(
    chosen(&selection),
    Some(payg_slot("payg-1")),
    "the first payg slot in declared order"
  );
  let haiku_skips =
    selection.skipped.iter().filter(|skip| skip.slot.option_id == "haiku").collect::<Vec<_>>();
  assert_eq!(haiku_skips.len(), 7, "every haiku login is named with its reason");
  let ext_2 = haiku_skips.iter().find(|skip| skip.slot == sub_slot("haiku", "ext-2")).unwrap();
  assert!(
    ext_2.reason.starts_with("quota_error, recovers at 2026-12-04T04:39"),
    "{}",
    ext_2.reason
  );
  assert_eq!(ext_2.recovers_at, Some(at("2026-12-04T04:39:00Z")));
  assert!(haiku_skips.iter().filter(|skip| skip.slot != sub_slot("haiku", "ext-2")).all(|skip| {
    skip.reason == "token life 3600s is under 14400s" && skip.recovers_at.is_none()
  }));
  assert_eq!(
    fixture
      .ledger
      .active(&QuotaBucketKey::Option { option_id: "haiku".to_string() }, at(NOW))
      .unwrap(),
    None,
    "the subscription option records no exhaustion of its own"
  );
  log_switch(
    Some(&sub_slot("haiku", "ext-2")),
    &payg_slot("payg-1"),
    SwitchMode::Handoff,
    "quota_error",
    &selection.skipped,
  );
}

#[test]
fn an_unkeyed_run_takes_a_healthy_login_whatever_its_token_life() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", &["main"]);
  set_reading(
    "haiku",
    "main",
    reading(&[(0.10, Some(300), Some("2026-12-04T08:00:00Z"))], Some(60)),
  );
  let selection = fixture.selector().select("cheap", &fixture.ctx()).unwrap();
  assert_eq!(chosen(&selection), Some(sub_slot("haiku", "main")));
}

#[test]
fn a_subscription_slot_comes_before_a_payg_slot_declared_first() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", &["main"]);
  let selection = fixture.selector().select("auto", &fixture.ctx()).unwrap();
  assert_eq!(chosen(&selection), Some(sub_slot("haiku", "main")));
}

#[test]
fn a_payg_slot_is_taken_only_when_no_subscription_slot_is_selectable() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", &["main"]);
  set_reading("haiku", "main", reading(&[(1.0, Some(300), Some("2026-12-04T05:00:00Z"))], None));
  let selection = fixture.selector().select("auto", &fixture.ctx()).unwrap();
  assert_eq!(chosen(&selection), Some(payg_slot("payg-1")));
  assert_eq!(selection.skipped[0].reason, "quota exhausted, resets at 2026-12-04T05:00+00:00");
  assert_eq!(selection.skipped[0].recovers_at, Some(at("2026-12-04T05:00:00Z")));
}

/// Hold `label`'s whole login on its overage until `resets_at`: a rejection the login keeps running past, so its use is
/// pay-as-you-go and not the subscription's.
fn record_overage(fixture: &Fixture, label: &str, resets_at: &str) {
  fixture.record_overage_out(label, "*", Some(resets_at));
}

#[test]
fn a_login_rejected_on_its_overage_yields_to_a_subscription_login_with_headroom() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", &["main", "dataset"]);
  record_overage(&fixture, "main", "2026-12-04T05:00:00Z");
  let selection = fixture.selector().select("cheap", &fixture.ctx()).unwrap();
  assert_eq!(chosen(&selection), Some(sub_slot("haiku", "dataset")));
  assert_eq!(selection.choice.unwrap().billing, Some(PoolBilling::Subscription));
}

#[test]
fn an_overage_login_is_used_as_pay_as_you_go_once_every_subscription_login_is_limited() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", &["main", "dataset"]);
  record_overage(&fixture, "main", "2026-12-04T05:00:00Z");
  fixture.record_out("dataset", "*", CooldownReason::QuotaError, Some("2026-12-04T05:00:00Z"));
  let selection = fixture.selector().select("haikus", &fixture.ctx()).unwrap();
  assert_eq!(chosen(&selection), Some(sub_slot("haiku", "main")));
  assert_eq!(selection.choice.unwrap().billing, Some(PoolBilling::Payg));
}

#[test]
fn an_overage_login_yields_to_an_overflow_subscription_login_of_the_same_option() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", &["main", "dataset"]);
  record_overage(&fixture, "main", "2026-12-04T05:00:00Z");
  // `dataset` is in Tier::Overflow (95% 5h usage), matching `main`'s tier, yet still a subscription login.
  set_reading(
    "haiku",
    "dataset",
    reading(&[(0.95, Some(300), Some("2026-12-04T04:00:00Z"))], None),
  );
  let selection = fixture.selector().select("haiku", &fixture.ctx()).unwrap();
  assert_eq!(chosen(&selection), Some(sub_slot("haiku", "dataset")));
  assert_eq!(selection.choice.unwrap().billing, Some(PoolBilling::Subscription));
}

#[test]
fn multiple_overage_buckets_keep_the_latest_reset() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", &["main"]);
  record_overage(&fixture, "main", "2026-12-04T05:00:00Z");
  fixture.record_overage_out("main", "family", Some("2026-12-04T07:00:00Z"));
  let selection = fixture.selector().select("haiku", &fixture.ctx()).unwrap();
  assert_eq!(chosen(&selection), Some(sub_slot("haiku", "main")));
  let choice = selection.choice.unwrap();
  assert_eq!(choice.billing, Some(PoolBilling::Payg));
  assert_eq!(choice.resets_at, Some(at("2026-12-04T07:00:00Z")));
}

#[test]
fn across_subscription_options_the_weekly_pace_ranks_and_the_nearest_reset_does_not_lock() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", &["main"]);
  logins("codex-a", &["main"]);
  // haiku's week resets in 20 hours: 0.90 * 168 / 20 = 7.56. codex-a's week resets in 168 hours: 0.90 * 168 / 168 = 0.90.
  // The faster weekly pace ranks first, across options as within one.
  set_reading(
    "haiku",
    "main",
    reading(&[(0.10, Some(10_080), Some("2026-12-04T23:00:00Z"))], None),
  );
  set_reading(
    "codex-a",
    "main",
    reading(&[(0.10, Some(10_080), Some("2026-12-11T03:00:00Z"))], None),
  );
  let selection = fixture.selector().select("duo", &fixture.ctx()).unwrap();
  assert_eq!(
    chosen(&selection),
    Some(sub_slot("haiku", "main")),
    "the faster weekly pace wins across options"
  );
}

#[test]
fn a_healthy_login_of_any_option_comes_before_a_near_full_login_that_resets_sooner() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", &["main"]);
  logins("codex-a", &["main"]);
  set_reading("haiku", "main", reading(&[(0.95, Some(300), Some("2026-12-04T03:50:00Z"))], None));
  set_reading("codex-a", "main", reading(&[(0.40, Some(300), Some("2026-12-04T09:00:00Z"))], None));
  let selection = fixture.selector().select("duo", &fixture.ctx()).unwrap();
  assert_eq!(chosen(&selection), Some(sub_slot("codex-a", "main")));
}

#[test]
fn among_one_options_logins_the_weekly_score_ranks() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", &["main", "ext-1"]);
  // Both logins have 10% of their week used. `main` resets in 20 hours, `ext-1` has no weekly reset.
  // main: 0.90 * 168 / 20 = 7.56; ext-1: 0.90 * 168 / 168 = 0.90. The gap is wider than the absolute tie band (0.02), so
  // main wins.
  set_reading(
    "haiku",
    "main",
    reading(&[(0.10, Some(10_080), Some("2026-12-04T23:00:00Z"))], None),
  );
  set_reading("haiku", "ext-1", reading(&[(0.10, Some(10_080), None)], None));
  let selector = fixture.selector();
  assert_eq!(
    chosen(&selector.select("auto", &fixture.ctx()).unwrap()),
    Some(sub_slot("haiku", "main"))
  );
}

#[test]
fn logins_inside_the_absolute_tie_band_go_to_the_heavier_weight() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", &["main", "ext-1"]);
  // main: weight 0.61 over 168 hours scores 0.61. ext-1: weight 0.60 over 162 hours scores 0.622. The scores are 0.012
  // apart, inside the absolute band of 0.02, so the tie goes to the heavier weight, main, though ext-1 scores higher.
  set_reading(
    "haiku",
    "main",
    reading(&[(0.39, Some(10_080), Some("2026-12-11T03:00:00Z"))], None),
  );
  set_reading(
    "haiku",
    "ext-1",
    reading(&[(0.40, Some(10_080), Some("2026-12-10T21:00:00Z"))], None),
  );
  let selection = fixture.selector().select("auto", &fixture.ctx()).unwrap();
  assert_eq!(chosen(&selection), Some(sub_slot("haiku", "main")));
}

#[test]
fn a_required_measurement_leaves_an_unmeasured_login_out_for_a_measured_one() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", &["fresh", "main"]);
  // No reading has measured `fresh`, so its full headroom outranks `main`'s half.
  set_reading("haiku", "fresh", reading(&[], None));
  set_reading("haiku", "main", reading(&[(0.50, Some(300), Some("2026-12-04T08:00:00Z"))], None));
  let selector = fixture.selector();
  assert_eq!(
    chosen(&selector.peek("auto", &fixture.ctx()).unwrap()),
    Some(sub_slot("haiku", "fresh"))
  );

  let mut ctx = fixture.ctx();
  ctx.require_measured = true;
  let selection = selector.peek("auto", &ctx).unwrap();
  assert_eq!(chosen(&selection), Some(sub_slot("haiku", "main")));
  assert_eq!(selection.skipped[0].slot, sub_slot("haiku", "fresh"));
  assert_eq!(selection.skipped[0].code, REASON_UNMEASURED);
}

#[test]
fn a_near_full_slot_resetting_within_forty_five_minutes_stays_healthy_and_a_missing_reset_is_never_near_full()
 {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", &["main"]);
  logins("codex-a", &["main"]);
  set_reading("haiku", "main", reading(&[(0.95, Some(300), Some("2026-12-04T03:30:00Z"))], None));
  set_reading("codex-a", "main", reading(&[(0.95, Some(300), None)], None));
  let selection = fixture.selector().select("duo", &fixture.ctx()).unwrap();
  let choice = selection.choice.expect("both slots are selectable");
  assert_eq!(choice.tier, Tier::Healthy, "the reset is 30 minutes away, inside the horizon");
  assert_eq!(
    choice.slot,
    sub_slot("haiku", "main"),
    "the earlier reset ranks first, both being healthy"
  );
}

fn main_login_key() -> QuotaBucketKey {
  QuotaBucketKey::Account { provider: "fake".into(), account: "main".into(), scope: "*".into() }
}

#[test]
fn an_overflow_login_is_taken_only_when_no_healthy_or_near_full_login_is() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  set_reservations(true);
  logins("haiku", &["main", "ext-1"]);
  // `main` has 4% left: its reservation of 5% overflows it. `ext-1` is healthy and takes the run.
  set_reading("haiku", "main", reading(&[(0.96, Some(300), Some("2026-12-04T05:00:00Z"))], None));
  set_reading("haiku", "ext-1", reading(&[(0.10, Some(300), Some("2026-12-04T05:00:00Z"))], None));
  let _hold =
    fixture.reservations.reserve_promoting(&main_login_key(), "run-1", false, None, at(NOW));
  let selection = fixture.selector().select("haikus", &fixture.ctx()).unwrap();
  assert_eq!(chosen(&selection), Some(sub_slot("haiku", "ext-1")));
}

#[test]
fn a_lone_overflow_login_is_the_last_resort_and_reports_its_overflow_tier() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  set_reservations(true);
  logins("haiku", &["main"]);
  set_reading("haiku", "main", reading(&[(0.96, Some(300), Some("2026-12-04T05:00:00Z"))], None));
  let _hold =
    fixture.reservations.reserve_promoting(&main_login_key(), "run-1", false, None, at(NOW));
  let choice = fixture
    .selector()
    .select("haikus", &fixture.ctx())
    .unwrap()
    .choice
    .expect("overflow stays selectable");
  assert_eq!(choice.slot, sub_slot("haiku", "main"));
  assert_eq!(choice.tier, Tier::Overflow);
}

#[test]
fn switching_the_herd_reservation_off_zeroes_its_five_hour_headroom() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  set_reservations(true);
  logins("haiku", &["main"]);
  set_reading("haiku", "main", reading(&[(0.96, Some(300), Some("2026-12-04T05:00:00Z"))], None));
  let _hold =
    fixture.reservations.reserve_promoting(&main_login_key(), "run-1", false, None, at(NOW));
  // 0.04 left less the 0.05 reservation is overflow.
  let on = fixture.selector().select("haikus", &fixture.ctx()).unwrap().choice.unwrap();
  assert_eq!(on.tier, Tier::Overflow);

  // With the switch off, the same live run holds nothing: 0.04 left is near full, not overflow.
  let off = ReservationTable::new(false);
  let _off_hold = off.reserve_promoting(&main_login_key(), "run-1", false, None, at(NOW));
  let selector = SlotSelector::new(
    &fixture.cfg,
    Arc::clone(&fixture.registry),
    Arc::clone(&fixture.ledger),
    Arc::new(off),
    Arc::clone(&fixture.positions),
  );
  let choice = selector.select("haikus", &fixture.ctx()).unwrap().choice.unwrap();
  assert_eq!(choice.tier, Tier::NearFull);
}

#[test]
fn a_subscription_pool_that_is_all_overflow_falls_back_to_the_first_payg_in_config_order() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  set_reservations(true);
  logins("haiku", &["main"]);
  set_reading("haiku", "main", reading(&[(0.96, Some(300), Some("2026-12-04T05:00:00Z"))], None));
  let _hold =
    fixture.reservations.reserve_promoting(&main_login_key(), "run-1", false, None, at(NOW));
  let selection = fixture.selector().select("cheap", &fixture.ctx()).unwrap();
  assert_eq!(
    chosen(&selection),
    Some(payg_slot("payg-1")),
    "overflow gives way to the first payg in config order"
  );
}

#[test]
fn a_keyed_pick_holds_its_login_so_a_second_dispatch_takes_another_and_its_own_key_is_not_penalized()
 {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  set_reservations(true);
  logins("haiku", &["main", "ext-1"]);
  set_reading("haiku", "main", reading(&[(0.10, Some(300), Some("2026-12-04T05:00:00Z"))], None));
  set_reading("haiku", "ext-1", reading(&[(0.10, Some(300), Some("2026-12-04T05:00:00Z"))], None));
  let keyed = |key: &str| {
    let mut ctx = fixture.ctx();
    ctx.pending_hold_key = Some(key.to_string());
    ctx
  };

  let first = chosen(&fixture.selector().select("haikus", &keyed("session:s1")).unwrap());
  assert_eq!(first, Some(sub_slot("haiku", "main")));
  let second = chosen(&fixture.selector().select("haikus", &keyed("session:s2")).unwrap());
  assert_eq!(
    second,
    Some(sub_slot("haiku", "ext-1")),
    "the pending hold of s1 steers s2 to another login"
  );
  let repeat = chosen(&fixture.selector().select("haikus", &keyed("session:s1")).unwrap());
  assert_eq!(repeat, Some(sub_slot("haiku", "main")), "s1 does not penalize its own pending hold");
  assert_eq!(
    fixture.reservations.reserved_count(&main_login_key(), at(NOW)),
    1,
    "one pending hold, not two"
  );
}

#[test]
fn a_peek_and_an_unkeyed_select_leave_no_pending_hold() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  set_reservations(true);
  logins("haiku", &["main"]);
  set_reading("haiku", "main", reading(&[(0.10, Some(300), Some("2026-12-04T05:00:00Z"))], None));
  let mut keyed = fixture.ctx();
  keyed.pending_hold_key = Some("session:s1".to_string());

  fixture.selector().peek("haikus", &keyed).unwrap();
  assert_eq!(
    fixture.reservations.reserved_count(&main_login_key(), at(NOW)),
    0,
    "peek is read-only"
  );
  fixture.selector().select("haikus", &fixture.ctx()).unwrap();
  assert_eq!(
    fixture.reservations.reserved_count(&main_login_key(), at(NOW)),
    0,
    "an unkeyed select holds nothing"
  );
}

#[test]
fn a_login_without_credentials_is_left_out_with_no_recovery() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", &["main"]);
  let mut value = reading(&[(0.10, Some(300), None)], None);
  value.credentials_present = false;
  set_reading("haiku", "main", value);
  let selection = fixture.selector().select("auto", &fixture.ctx()).unwrap();
  assert_eq!(chosen(&selection), Some(payg_slot("payg-1")));
  assert_eq!(selection.skipped[0].reason, "credentials absent");
  assert_eq!(selection.skipped[0].recovers_at, None);
}

#[test]
fn a_rotate_pool_advances_on_select_and_holds_on_peek() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", &["main"]);
  let selector = fixture.selector();
  let ctx = fixture.ctx();
  assert_eq!(chosen(&selector.peek("spin", &ctx).unwrap()), Some(sub_slot("haiku", "main")));
  assert_eq!(
    chosen(&selector.peek("spin", &ctx).unwrap()),
    Some(sub_slot("haiku", "main")),
    "peek moves nothing"
  );
  assert_eq!(chosen(&selector.select("spin", &ctx).unwrap()), Some(sub_slot("haiku", "main")));
  assert_eq!(chosen(&selector.select("spin", &ctx).unwrap()), Some(payg_slot("payg-1")));
  assert_eq!(chosen(&selector.select("spin", &ctx).unwrap()), Some(payg_slot("payg-2")));
  assert_eq!(
    chosen(&selector.select("spin", &ctx).unwrap()),
    Some(sub_slot("haiku", "main")),
    "the walk wraps"
  );
}

#[test]
fn a_rotate_pool_skips_a_member_with_no_selectable_slot() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", &["main"]);
  fixture.record_out("main", "*", CooldownReason::QuotaError, Some("2026-12-04T06:00:00Z"));
  let selector = fixture.selector();
  let ctx = fixture.ctx();
  assert_eq!(chosen(&selector.select("spin", &ctx).unwrap()), Some(payg_slot("payg-1")));
  assert_eq!(chosen(&selector.select("spin", &ctx).unwrap()), Some(payg_slot("payg-2")));
}

#[test]
fn a_hot_relay_selects_only_the_same_option_and_leaves_the_current_login_out() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", &["main", "ext-1"]);
  logins("codex-a", &["main"]);
  let mut ctx = fixture.ctx();
  ctx.same_option = Some("haiku".to_string());
  ctx.excluded_slots.push(sub_slot("haiku", "main"));
  let selector = fixture.selector();
  assert_eq!(chosen(&selector.peek("haiku", &ctx).unwrap()), Some(sub_slot("haiku", "ext-1")));

  // With no other login of the option, the relay finds nothing: the caller hands off to the next member.
  ctx.excluded_slots.push(sub_slot("haiku", "ext-1"));
  let selection = selector.peek("auto", &ctx).unwrap();
  assert_eq!(chosen(&selection), None, "the pay-as-you-go member is not the same option");
  assert!(selection.skipped.iter().all(|skip| skip.reason == "excluded by caller"));

  ctx.same_option = None;
  assert_eq!(
    chosen(&selector.peek("auto", &ctx).unwrap()),
    Some(payg_slot("payg-1")),
    "the cold handoff takes the first available member after the same-option relay finds no login"
  );
}

#[test]
fn an_excluded_option_is_left_out_with_its_reason() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", &["main"]);
  let mut ctx = fixture.ctx();
  ctx.excluded_options.push("payg-1".to_string());
  let selection = fixture.selector().peek("auto", &ctx).unwrap();
  assert_eq!(chosen(&selection), Some(sub_slot("haiku", "main")));
  assert_eq!(selection.skipped[0].reason, "excluded by caller");
}

#[test]
fn an_exhausted_pool_names_each_member_with_its_earliest_recovery() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", &["main"]);
  logins("codex-a", &["ext-1"]);
  fixture.record_out("main", "*", CooldownReason::QuotaError, Some("2026-12-04T06:00:00Z"));
  set_reading("codex-a", "ext-1", reading(&[(1.0, Some(300), Some("2026-12-04T07:00:00Z"))], None));
  let message =
    fixture.selector().exhausted_message("duo", &SelectionContext::new(at(NOW))).unwrap();
  assert_eq!(
    message,
    "pool 'duo' has no selectable member:\n- haiku (subscription): quota_error, recovers at 2026-12-04T06:00+00:00 \
     (rate limit rejected)\n- codex-a (subscription): quota exhausted, resets at 2026-12-04T07:00+00:00"
  );
}

#[test]
fn an_unknown_backend_id_fails_the_selection() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  assert!(fixture.selector().select("missing", &fixture.ctx()).is_err());
}

#[test]
fn a_corrupt_ledger_fails_the_selection_instead_of_reading_as_empty() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", &["main"]);
  let state_dir = fixture.home.path().join("state");
  std::fs::create_dir_all(&state_dir).unwrap();
  std::fs::write(state_dir.join("quota_ledger.json"), "{ not json").unwrap();
  let error = fixture.selector().select("auto", &fixture.ctx()).unwrap_err();
  assert!(format!("{error:#}").contains("quota_ledger.json"), "{error:#}");
}

#[test]
fn a_member_whose_usage_cannot_be_read_is_left_out_for_the_next_member() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", &["main"]);
  logins("codex-a", &["main"]);
  fail_usage("haiku", "main", "the stored reading is not JSON");
  let selector = fixture.selector();

  let selection = selector.select("duo", &fixture.ctx()).unwrap();

  assert_eq!(chosen(&selection), Some(sub_slot("codex-a", "main")));
  let skip = selection
    .skipped
    .iter()
    .find(|skip| skip.slot == sub_slot("haiku", "main"))
    .expect("the unreadable login is named");
  assert_eq!(skip.code, REASON_UNREADABLE);
  assert!(skip.reason.contains("usage unreadable"), "{}", skip.reason);
  assert_eq!(skip.recovers_at, None, "an unreadable member names no recovery");
}

#[test]
fn a_member_whose_login_list_cannot_be_read_is_left_out_for_the_next_member() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("codex-a", &["main"]);
  fail_logins("haiku", "accounts.claude is not readable");
  let selector = fixture.selector();

  let selection = selector.select("duo", &fixture.ctx()).unwrap();

  assert_eq!(chosen(&selection), Some(sub_slot("codex-a", "main")));
  let skip = selection
    .skipped
    .iter()
    .find(|skip| skip.slot.option_id == "haiku")
    .expect("the member whose logins cannot be read is named");
  assert_eq!(skip.slot.account_label, None, "no login list, no login label");
  assert_eq!(skip.code, REASON_UNREADABLE);
  assert!(skip.reason.contains("login list unreadable"), "{}", skip.reason);
}

#[test]
fn a_member_whose_quota_buckets_cannot_be_read_is_left_out_for_the_next_member() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", &["main"]);
  logins("codex-a", &["main"]);
  fail_buckets("haiku", "main", "the bucket file is not JSON");
  let selector = fixture.selector();

  let selection = selector.select("duo", &fixture.ctx()).unwrap();

  assert_eq!(chosen(&selection), Some(sub_slot("codex-a", "main")));
  let skip = selection
    .skipped
    .iter()
    .find(|skip| skip.slot == sub_slot("haiku", "main"))
    .expect("the login whose buckets cannot be read is named");
  assert_eq!(skip.code, REASON_UNREADABLE);
  assert!(skip.reason.contains("quota buckets unreadable"), "{}", skip.reason);
}

#[test]
fn a_pool_with_every_member_unreadable_ends_with_the_no_selectable_member_message() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", &["main"]);
  logins("codex-a", &["main"]);
  fail_usage("haiku", "main", "mock-secret-a");
  fail_usage("codex-a", "main", "mock-secret-b");
  let selector = fixture.selector();
  let ctx = fixture.ctx();

  let selection = selector.select("duo", &ctx).unwrap();
  assert_eq!(chosen(&selection), None);
  assert!(selector.peek("duo", &ctx).unwrap().choice.is_none());
  assert!(selector.ordered(&["duo".to_string()], &ctx).unwrap().is_none());

  let message = selector.exhausted_message("duo", &ctx).unwrap();
  assert!(message.contains("no selectable member"), "{message}");
  for member in ["haiku", "codex-a"] {
    assert!(message.contains(member), "{message}");
  }
  assert_eq!(message.matches("usage unreadable").count(), 2);
  assert!(!message.contains("mock-secret"));
  assert_eq!(
    selector.member_reason_code("haiku", &ctx).unwrap(),
    Some(REASON_UNREADABLE),
    "the member's skip names the unreadable cause"
  );
  assert!(selector.cooling_until("duo", &ctx).unwrap().is_none());
}

#[test]
fn the_cause_class_names_the_safe_shape_of_each_error() {
  let missing = || std::io::Error::new(std::io::ErrorKind::NotFound, "mock-secret-path");
  assert_eq!(cause_class(&anyhow::Error::new(missing())), "io:NotFound");
  assert_eq!(
    cause_class(&anyhow::Error::new(missing()).context("reading mock-secret-path")),
    "io:NotFound"
  );

  let syntax = serde_json::from_str::<Value>("{]").unwrap_err();
  let class = cause_class(&anyhow::Error::new(syntax).context("reading /synthetic/usage.json"));
  assert_eq!(class, "serde:Syntax@1:2", "{class}");

  let data = serde_json::from_str::<u64>("\"mock-secret-value\"").unwrap_err();
  let class = cause_class(&anyhow::Error::new(data).context("reading /synthetic/usage.json"));
  assert_eq!(class, "serde:Data@1:19", "{class}");
  assert!(!class.contains("mock-secret-value") && !class.contains("/synthetic"), "{class}");

  struct FailingReader;
  impl std::io::Read for FailingReader {
    fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
      Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "mock-secret"))
    }
  }
  let json_io = serde_json::from_reader::<_, Value>(FailingReader).unwrap_err();
  assert_eq!(cause_class(&anyhow::Error::new(json_io)), "io:PermissionDenied");

  assert_eq!(cause_class(&anyhow::anyhow!("mock-secret-value")), "unclassified");
}

/// The safe class of an unreadable usage read reaches the skip text and the `account_state_unreadable` log, and the
/// error's own text — a path or a quoted value — reaches neither.
#[test]
fn an_unreadable_usage_read_reports_the_safe_class_of_its_cause() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", &["main"]);
  logins("codex-a", &["main"]);
  let log = LogCapture::default();
  let _capture = log.install();
  let secret = "mock-secret-9f2c";

  for (failure, class) in [
    (Injected::Io(std::io::ErrorKind::NotFound, secret), "io:NotFound"),
    (Injected::JsonSyntax { input: "{]", context: "reading the stored usage" }, "serde:Syntax@1:2"),
    (
      Injected::JsonData {
        input: "\"mock-secret-9f2c\"",
        context: "reading /synthetic/usage.json",
      },
      "serde:Data@",
    ),
  ] {
    fail_usage_with("haiku", "main", failure);
    let selection = fixture.selector().select("duo", &fixture.ctx()).unwrap();
    let skip = selection
      .skipped
      .iter()
      .find(|skip| skip.slot == sub_slot("haiku", "main"))
      .expect("the unreadable login is named");
    assert!(skip.reason.contains("usage unreadable"), "{}", skip.reason);
    assert!(skip.reason.contains(class), "{}", skip.reason);
    assert!(!skip.reason.contains(secret), "{}", skip.reason);
  }

  let text = log.text();
  assert_eq!(text.matches(UNREADABLE_EVENT).count(), 3, "{text}");
  for class in ["io:NotFound", "serde:Syntax@1:2", "serde:Data@"] {
    assert!(text.contains(class), "{text}");
  }
  assert!(!text.contains(secret) && !text.contains("/synthetic/usage.json"), "{text}");
}

#[test]
fn a_session_member_whose_login_list_cannot_be_read_keeps_its_recorded_login() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  fail_logins("haiku", "accounts.claude is not readable");
  let mut session = SessionMetadata::new("session", "Session", TaskProfile::Manager);
  session.backend = "haiku".to_string();
  session.set_extra("claude_account", json!("main"));

  let slot = crate::model_pool::slot_for_session_member(
    &fixture.selector(),
    &fixture.cfg,
    &session,
    "haiku",
  )
  .unwrap();

  assert_eq!(slot.account_label.as_deref(), Some("main"));
}

#[test]
fn the_switch_log_fields_carry_the_slots_mode_and_skips() {
  let skipped = vec![Skip {
    slot: sub_slot("haiku", "ext-2"),
    reason: "quota_error".to_string(),
    code: "quota_error",
    recovers_at: None,
  }];
  assert_eq!(slot_text(&sub_slot("haiku", "ext-2")), "haiku/ext-2");
  assert_eq!(slot_text(&payg_slot("payg-1")), "payg-1/-");
  log_switch(
    Some(&sub_slot("haiku", "main")),
    &sub_slot("haiku", "ext-2"),
    SwitchMode::Relay,
    "warning",
    &skipped,
  );
}

/// A reading of one five-hour window at `utilization`, sampled at `sampled`.
fn sampled_reading(utilization: f64, sampled: &str) -> AccountUsageReading {
  let mut value = reading(&[(utilization, Some(300), Some("2026-12-04T09:00:00Z"))], None);
  value.sampled_at = Some(at(sampled));
  value
}

#[test]
fn a_reading_newer_than_a_quota_hold_with_use_left_lifts_the_hold() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", &["main"]);
  let key =
    QuotaBucketKey::Account { provider: "fake".into(), account: "main".into(), scope: "*".into() };
  let hold = |reason| {
    fixture.ledger.clear(&key).unwrap();
    let (end, recorded) = (at("2026-12-04T08:00:00Z"), at("2026-12-04T04:45:00Z"));
    fixture.ledger.record(key.clone(), reason, "rejected", Some(end), recorded).unwrap();
  };
  let ctx = SelectionContext::new(at("2026-12-04T07:06:00Z"));
  let selectable = || fixture.selector().peek("haiku", &ctx).unwrap().choice.is_some();

  hold(CooldownReason::QuotaError);
  set_reading("haiku", "main", sampled_reading(0.0, "2026-12-04T07:05:00Z"));
  assert!(selectable());
  set_reading("haiku", "main", sampled_reading(0.0, "2026-12-04T04:40:00Z"));
  assert!(!selectable(), "a reading from before the refusal");
  set_reading("haiku", "main", sampled_reading(1.0, "2026-12-04T07:05:00Z"));
  assert!(!selectable(), "a spent window");
  hold(CooldownReason::AccessRefused);
  set_reading("haiku", "main", sampled_reading(0.0, "2026-12-04T07:05:00Z"));
  assert!(!selectable(), "another reason stays");
}

#[test]
fn a_newer_reading_returns_an_overage_login_to_subscription_billing() {
  let fixture = Fixture::new(HAIKU_AND_PAYG);
  logins("haiku", &["main"]);
  record_overage(&fixture, "main", "2026-12-04T08:00:00Z");
  set_reading("haiku", "main", sampled_reading(0.5, "2026-12-04T03:30:00Z"));
  let choice = fixture.selector().select("haiku", &fixture.ctx()).unwrap().choice.unwrap();
  assert_eq!(choice.billing, Some(PoolBilling::Subscription));
}

fn ordered_fixture() -> Fixture {
  Fixture::new(&HAIKU_AND_PAYG.replace(
    "  pools:",
    "    - {id: third, label: Third, type: fake-sub, model: m, billing: subscription}
  pools:
    - {id: by-list, label: List, rule: ordered, members: [haiku, codex-a, third, payg-1]}
    - {id: by-score, label: Score, rule: priority, members: [haiku, codex-a, third, payg-1]}",
  ))
}

#[test]
fn ordered_limits_weekly_ranking_to_the_first_selectable_member() {
  let fixture = ordered_fixture();
  logins("haiku", &["main", "ext-1"]);
  logins("codex-a", &["main"]);
  for (option, label, reset) in [
    ("haiku", "main", "2026-12-11T03:00:00Z"),
    ("haiku", "ext-1", "2026-12-07T03:00:00Z"),
    ("codex-a", "main", "2026-12-04T23:00:00Z"),
  ] {
    set_reading(option, label, reading(&[(0.10, Some(10_080), Some(reset))], None));
  }
  let pick = |id| chosen(&fixture.selector().select(id, &fixture.ctx()).unwrap());
  assert_eq!(pick("by-score"), Some(sub_slot("codex-a", "main")));
  assert_eq!(pick("by-list"), Some(sub_slot("haiku", "ext-1")));
}

#[test]
fn ordered_uses_member_order_within_the_best_tier_then_falls_back_to_payg() {
  let fixture = ordered_fixture();
  set_reservations(true);
  for option in ["haiku", "codex-a", "third"] {
    logins(option, &["main"]);
  }
  let usage = |option, used| {
    set_reading(option, "main", reading(&[(used, Some(300), Some("2026-12-04T05:00:00Z"))], None));
  };
  let pick = || chosen(&fixture.selector().select("by-list", &fixture.ctx()).unwrap());
  usage("codex-a", 0.2);
  usage("third", 0.1);
  let _hold =
    fixture.reservations.reserve_promoting(&main_login_key(), "run-1", false, None, at(NOW));
  for used in [1.0, 0.91, 0.96] {
    usage("haiku", used);
    assert_eq!(pick(), Some(sub_slot("codex-a", "main")));
  }
  usage("haiku", 1.0);
  usage("codex-a", 1.0);
  assert_eq!(pick(), Some(sub_slot("third", "main")));
  usage("third", 1.0);
  assert_eq!(pick(), Some(payg_slot("payg-1")));
  usage("haiku", 0.96);
  assert_eq!(pick(), Some(payg_slot("payg-1")));
}

#[test]
fn ordered_uses_a_primary_payg_before_a_fallback_subscription() {
  let fixture = Fixture::new(&HAIKU_AND_PAYG.replace(
    "rule: rotate\n      members: [haiku, payg-1, payg-2]",
    "rule: ordered\n      members: [payg-1]\n      fallback: [haiku, payg-2]",
  ));
  logins("haiku", &["main"]);
  let pick = |ctx: &SelectionContext| chosen(&fixture.selector().select("spin", ctx).unwrap());
  assert_eq!(pick(&fixture.ctx()), Some(payg_slot("payg-1")));
  assert_eq!(pick(&fixture.ctx().excluding(&["payg-1".into()])), Some(sub_slot("haiku", "main")));
}

#[test]
fn fallback_preserves_rotation_and_reports_recovery() {
  let fixture = Fixture::new(&HAIKU_AND_PAYG.replace(
    "members: [haiku, payg-1, payg-2]",
    "members: [payg-1, payg-2]\n      fallback: [haiku]",
  ));
  logins("haiku", &["main"]);
  let selector = fixture.selector();
  let pick = |ctx: &SelectionContext| chosen(&selector.select("spin", ctx).unwrap());
  for id in ["payg-1", "payg-2", "payg-1", "payg-2"] {
    assert_eq!(pick(&fixture.ctx()), Some(payg_slot(id)));
  }
  assert_eq!(pick(&fixture.ctx().excluding(&["payg-1".into()])), Some(payg_slot("payg-2")));
  assert_eq!(pick(&fixture.ctx()), Some(payg_slot("payg-1")));
  let excluded = fixture.ctx().excluding(&["payg-1".into(), "payg-2".into()]);
  assert_eq!(pick(&excluded), Some(sub_slot("haiku", "main")));
  assert_eq!(pick(&fixture.ctx()), Some(payg_slot("payg-2")));
  let reset = "2026-12-04T06:00:00Z";
  fixture.record_out("main", "*", CooldownReason::QuotaError, Some(reset));
  assert_eq!(selector.cooling_until("spin", &excluded).unwrap(), Some(at(reset)));
  assert!(selector.exhausted_message("spin", &excluded).unwrap().contains("haiku"));
}
