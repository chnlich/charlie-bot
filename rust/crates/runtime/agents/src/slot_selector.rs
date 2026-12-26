//! The flat slot selector: the one place a backend id becomes the slot a call runs on.
//!
//! A backend id names a `backends.options` entry, which is a one-member pool, or a `backends.pools` entry. The selector
//! expands each member into its slots. A slot is one option paired with one login of the option's provider, or the
//! option alone when the option draws on no login. It then drops the slots the caller excludes, the logins whose
//! credentials are absent, the buckets the [`QuotaLedger`] holds out, the logins short of the keyed token life, and the
//! slots whose usage is spent. The rule of the pool picks one slot from the rest.
//!
//! A priority pool takes subscription slots first, the healthy tier before the near-full one, then the login the weekly
//! score ranks first across every member. Ordered pools rank only the first member in that tier.
//! Pay-as-you-go slots follow in declared order when no subscription slot is
//! selectable or when every subscription slot is in the overflow tier. A login whose run keeps on its overage past a
//! rejection is a pay-as-you-go slot until the rejected window resets, in the process that recorded the rejection. A
//! rotate pool walks its members from a position it keeps in memory.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::anyhow;
use charliebot_core::config::{
  BackendOption, CharlieBotConfig, PoolBilling, PoolConfig, PoolMember, PoolRule,
};
use charliebot_core::event_types::QUOTA_REASON_QUOTA_ERROR;
use charliebot_core::logging::AGENTS_LOG_TARGET;
use charliebot_core::slot::{QuotaBucketKey, Slot};
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_services::RuntimeHooks;
use charliebot_services::account_usage::{
  AccountProvider, AccountUsageReading, ProviderAccount, option_bucket,
};
use charliebot_services::backend::{IMPROVE_TOKEN_MIN_SECONDS, ReviewImageReads};
use charliebot_services::option_model::{
  ENABLE_REVIEW_IMAGE_READS_DEFAULT, ENABLE_REVIEW_IMAGE_READS_KEY, flag,
};
use serde_json::{Value, json};
use time::UtcOffset;
use time::format_description::FormatItem;

use crate::hold_release;
use crate::quota_ledger::{CooldownReason, LedgerEntry, QuotaLedger, REASON_TOKEN_SHORT};
use crate::slot_reservation::ReservationTable;
use crate::slot_scoring::{self, Contender, Tier, rank, weekly_score, weekly_weight};
use crate::slot_skip::left_out;

mod unreadable;

pub use crate::slot_skip::{Skip, slot_text};
pub use unreadable::{REASON_UNREADABLE, UNREADABLE_EVENT, cause_class};

/// The shortest OAuth token life, in seconds, that a login must have to take a keyed improve round's run. The registry
/// owns the value; the launcher checks the same floor.
pub const KEYED_MIN_TOKEN_TTL_SECONDS: i64 = IMPROVE_TOKEN_MIN_SECONDS as i64;

/// The reason code of a login whose credentials are absent. Outage routing reads it as an access failure.
pub const REASON_CREDENTIALS_ABSENT: &str = "credentials_absent";

/// The reason code of a login that no usage reading has measured, when the selection requires a measured login.
pub const REASON_UNMEASURED: &str = "unmeasured";

/// The reason code for skipping an option that cannot read images.
pub const REASON_NO_IMAGE_READS: &str = "needs_image_reads";

/// The reason shown when the run needs images and the option cannot read them.
pub const NEEDS_IMAGE_READS: &str = "run requires image reads";

/// The reason code of a member whose backend type has no member kind the improve launcher accepts, when the selection
/// requires one.
pub const REASON_NO_MEMBER_KIND: &str = "no_member_kind";

/// What one selection reads: the moment, and which slots the caller leaves out or prefers.
#[derive(Clone, Debug)]
pub struct SelectionContext {
  /// The moment the selection reads usage and cooldowns at.
  pub now: UtcDateTime,
  /// The option ids the caller leaves out.
  pub excluded_options: Vec<String>,
  /// The slots the caller leaves out.
  pub excluded_slots: Vec<Slot>,
  /// When set, only the slots of this option are candidates. A hot relay selects among one option's logins.
  pub same_option: Option<String>,
  /// The shortest token life a login may have. Set only for a keyed improve round.
  pub min_token_ttl: Option<i64>,
  /// When set, a login whose usage no reading has measured is left out. A warning relay moves only to a login whose
  /// headroom a reading has measured, since an unmeasured login's full headroom is a default.
  pub require_measured: bool,
  /// When set, a login's headroom ignores the reservations that runs hold on it. A relay's cap judges raw headroom.
  pub ignore_reservations: bool,
  /// The key of the pending hold this selection writes on the slot it takes, when the caller launches that slot under the
  /// same key. The selection leaves out the pending hold of its own key, so a dispatch never penalizes its own launch.
  pub pending_hold_key: Option<String>,
  /// Reviews and work that needs images leave out options that cannot read them.
  pub require_image_reads: bool,
  /// When set, a member whose backend type has no member kind the improve launcher accepts is left out: the check a
  /// keyed improve round's member selection and the `improve_review` resolution share.
  pub require_member_kind: bool,
}

impl SelectionContext {
  /// A selection at `now` that leaves nothing out.
  pub fn new(now: UtcDateTime) -> Self {
    Self {
      now,
      excluded_options: Vec::new(),
      excluded_slots: Vec::new(),
      same_option: None,
      min_token_ttl: None,
      require_measured: false,
      ignore_reservations: false,
      pending_hold_key: None,
      require_image_reads: false,
      require_member_kind: false,
    }
  }

  /// The selection that also leaves out the options that cannot read images, when `required` is set.
  pub fn with_image_reads(mut self, required: bool) -> Self {
    self.require_image_reads = required;
    self
  }

  /// The selection with the keyed round's token-life floor when `keyed` is set, and no floor otherwise.
  pub fn with_keyed(mut self, keyed: bool) -> Self {
    self.min_token_ttl = keyed.then_some(KEYED_MIN_TOKEN_TTL_SECONDS);
    self
  }

  /// The selection that also leaves out members whose backend type has no member kind the improve launcher accepts,
  /// when `required` is set.
  pub fn with_member_kind(mut self, required: bool) -> Self {
    self.require_member_kind = required;
    self
  }

  /// The selection that also leaves out the option ids `excluded` names.
  pub fn excluding(mut self, excluded: &[String]) -> Self {
    self.excluded_options.extend(excluded.iter().cloned());
    self
  }
}

/// The slot a selection took, its option, its tier and the reset of the window that sets its headroom.
#[derive(Clone, Debug, PartialEq)]
pub struct Choice {
  /// The slot the call runs on.
  pub slot: Slot,
  /// The `backends.options` entry the slot runs.
  pub option: BackendOption,
  /// The tier the slot was in when it was taken.
  pub tier: Tier,
  /// When the window that sets the slot's headroom resets, when the window states it.
  pub resets_at: Option<UtcDateTime>,
  /// The billing the run draws on: pay-as-you-go for a login held on its overage, else the option's billing.
  pub billing: Option<PoolBilling>,
}

/// The outcome of one selection: the slot taken, if any, and every slot left out with its reason.
#[derive(Clone, Debug, PartialEq)]
pub struct Selection {
  /// The slot the call runs on, or `None` when no slot is selectable.
  pub choice: Option<Choice>,
  /// Every slot the selection left out, in pool order.
  pub skipped: Vec<Skip>,
}

/// One pool as the selection reads it: its id, its rule and its members in config order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelPool {
  pub id: String,
  pub rule: PoolRule,
  pub members: Vec<PoolMember>,
  primary_count: usize,
}

impl ModelPool {
  /// The pool a `backends.pools` entry configures.
  pub fn from_config(pool: &PoolConfig) -> Self {
    Self {
      id: pool.id.clone(),
      rule: pool.rule,
      members: pool.all_members().cloned().collect(),
      primary_count: pool.members.len(),
    }
  }

  /// The member that names the option `backend_id`, when the pool lists it.
  pub fn member(&self, backend_id: &str) -> Option<&PoolMember> {
    self.members.iter().find(|member| member.backend == backend_id)
  }
}

/// The candidate set for a backend id: its configured pool, or the one option it names as a one-member rotate pool.
pub fn selection_pool_for_id(cfg: &CharlieBotConfig, id: &str) -> anyhow::Result<ModelPool> {
  cfg.backends.check_backend_id(id).map_err(anyhow::Error::msg)?;
  if let Some(pool) = cfg.backends.pool(id) {
    return Ok(ModelPool::from_config(pool));
  }
  let option = cfg
    .get_backend_option(id)
    .ok_or_else(|| anyhow!("backend '{id}' names no backends.options entry"))?;
  Ok(ModelPool {
    id: id.to_string(),
    rule: PoolRule::Rotate,
    primary_count: 1,
    members: vec![PoolMember { backend: option.id.clone() }],
  })
}

/// The position of each rotate pool's walk, kept in process memory. A restart or a new CLI process starts every rotate
/// pool at its first member.
#[derive(Default)]
pub struct RotationPositions {
  positions: Mutex<HashMap<String, usize>>,
}

impl RotationPositions {
  /// The position the rotate pool `pool_id` starts its next walk from.
  pub fn position(&self, pool_id: &str) -> usize {
    let positions = self.positions.lock().expect("rotation position mutex is not poisoned");
    positions.get(pool_id).copied().unwrap_or(0)
  }

  fn set(&self, pool_id: &str, next: usize) {
    let mut positions = self.positions.lock().expect("rotation position mutex is not poisoned");
    positions.insert(pool_id.to_string(), next);
  }
}

/// The selector over the process-wide owners: the config, the registry whose providers expand the slots, the quota
/// ledger, the reservation table and the rotation positions.
pub struct SlotSelector<'a> {
  cfg: &'a CharlieBotConfig,
  registry: Arc<RuntimeHooks>,
  ledger: Arc<QuotaLedger>,
  reservations: Arc<ReservationTable>,
  positions: Arc<RotationPositions>,
}

/// One slot that passed every filter, with what its rule ranks it by.
struct Candidate {
  slot: Slot,
  /// The option's place in the pool's member list.
  member: usize,
  /// Whether the option is a subscription.
  subscription: bool,
  /// The billing the run would draw on, as [`Choice::billing`] states it.
  billing: Option<PoolBilling>,
  tier: Tier,
  resets_at: Option<UtcDateTime>,
  effective: f64,
  /// The reservation held on the slot's login when the slot was screened, which discounts its weekly score.
  reserved: f64,
  reading: Option<AccountUsageReading>,
}

/// One selection's pool, the slots that passed, the slots that did not, and the rotate position it starts from.
struct Plan {
  pool: ModelPool,
  candidates: Vec<Candidate>,
  skipped: Vec<Skip>,
  start: usize,
}

impl<'a> SlotSelector<'a> {
  /// A selector over the given owners.
  pub fn new(
    cfg: &'a CharlieBotConfig,
    registry: Arc<RuntimeHooks>,
    ledger: Arc<QuotaLedger>,
    reservations: Arc<ReservationTable>,
    positions: Arc<RotationPositions>,
  ) -> Self {
    Self { cfg, registry, ledger, reservations, positions }
  }

  /// The quota ledger this selector reads and writes.
  pub fn ledger(&self) -> &QuotaLedger {
    &self.ledger
  }

  /// The reservation table this selector reads.
  pub fn reservations(&self) -> &ReservationTable {
    &self.reservations
  }

  /// The config this selector reads.
  pub(crate) fn config(&self) -> &CharlieBotConfig {
    self.cfg
  }

  /// The provider of an option's backend type, when the type registers one.
  pub fn provider_of(&self, option: &BackendOption) -> Option<Arc<dyn AccountProvider>> {
    self.registry.account_provider_for(&option.backend_type)
  }

  /// Whether a run of `option` can read images: its type declares the read, and an option of a type that
  /// declares a per-option switch reads images unless the switch is false.
  pub fn reads_images(&self, option: &BackendOption) -> anyhow::Result<bool> {
    let registration = self
      .registry
      .backend_type_of(&option.backend_type)
      .expect("the loader accepts only registered backend types");
    Ok(match registration.traits.review_image_reads {
      ReviewImageReads::None => false,
      ReviewImageReads::ViewImage(_) | ReviewImageReads::ReadTool { per_option: false } => true,
      ReviewImageReads::ReadTool { per_option: true } => flag(
        &option.type_fields,
        &option.backend_type,
        ENABLE_REVIEW_IMAGE_READS_KEY,
        ENABLE_REVIEW_IMAGE_READS_DEFAULT,
      )
      .map_err(anyhow::Error::msg)?,
    })
  }

  /// Whether the stored usage reading of `slot`'s login alone keeps the slot out: no hold is in force on it, and a
  /// live window of the reading is spent.
  pub fn reading_alone_spent(&self, slot: &Slot, now: UtcDateTime) -> anyhow::Result<bool> {
    for bucket in self.buckets(slot)? {
      if self.ledger.active(&bucket, now)?.is_some() {
        return Ok(false);
      }
    }
    let option = self.option(&slot.option_id)?;
    let reading = match (self.provider_of(option), slot.account_label.as_deref()) {
      (Some(provider), Some(label)) => provider.read_usage(self.cfg, option, label, now)?,
      _ => None,
    };
    Ok(!slot_scoring::headroom(reading.as_ref(), 0.0).is_selectable())
  }

  /// The quota buckets that constrain `slot`. Its first bucket is the one a run's reservation holds. An account-backed
  /// option never appends its own bucket, so a legacy option bucket cannot hold every login out at once. A provider that
  /// names no account bucket for the slot keeps its own bucket, which a single-login provider shares by construction.
  pub fn buckets(&self, slot: &Slot) -> anyhow::Result<Vec<QuotaBucketKey>> {
    let option = self.option(&slot.option_id)?;
    let accounts = self.accounts_for_option(option)?;
    let account_backed = self.account_backed(option, &accounts);
    let mut buckets = match self.provider_of(option) {
      Some(provider) => provider.quota_buckets(self.cfg, option, slot.account_label.as_deref())?,
      None => Vec::new(),
    };
    if !account_backed {
      for bucket in option_bucket(option) {
        if !buckets.contains(&bucket) {
          buckets.push(bucket);
        }
      }
    }
    Ok(buckets)
  }

  /// The slot a call on `backend_id` runs on, moving the rotate position past it. Under the selection lock, a selection
  /// with a pending-hold key writes that key's pending hold on the slot it takes, so the next selection reads it.
  pub fn select(&self, backend_id: &str, ctx: &SelectionContext) -> anyhow::Result<Selection> {
    let _selecting = self.reservations.lock_selection();
    let plan = self.plan(backend_id, ctx)?;
    let (picked, next) = choose(&plan, ctx);
    if let Some(next) = next {
      self.positions.set(&plan.pool.id, next);
    }
    if let (Some(index), Some(key)) = (picked, ctx.pending_hold_key.as_deref()) {
      self.hold_pending(&plan.candidates[index].slot, key, ctx.now)?;
    }
    Ok(self.selection(&plan, picked))
  }

  /// Write the pending hold of `key` on the first bucket of `slot`, when the slot's provider reserves five-hour headroom.
  /// A provider that reserves none never launches through the reservation, so it writes no hold.
  fn hold_pending(&self, slot: &Slot, key: &str, now: UtcDateTime) -> anyhow::Result<()> {
    let option = self.option(&slot.option_id)?;
    let reserves =
      self.provider_of(option).is_some_and(|provider| provider.reserves_five_hour_headroom());
    if !reserves {
      return Ok(());
    }
    // The slot's reads succeeded at the screen; a failure now only loses the pending hold, so the launch goes on.
    if let Some(bucket) =
      unreadable::logged(slot, self.buckets(slot)).as_ref().and_then(|buckets| buckets.first())
    {
      self.reservations.upsert_pending(bucket, key.to_string(), now);
    }
    Ok(())
  }

  /// The slot the next call on `backend_id` would run on, without moving any position.
  pub fn peek(&self, backend_id: &str, ctx: &SelectionContext) -> anyhow::Result<Selection> {
    let plan = self.plan(backend_id, ctx)?;
    let (picked, _) = choose(&plan, ctx);
    Ok(self.selection(&plan, picked))
  }

  /// The first choice among the router's ordered backend ids. Each id may name an option or a pool.
  pub fn ordered(
    &self,
    backend_ids: &[String],
    ctx: &SelectionContext,
  ) -> anyhow::Result<Option<Choice>> {
    for backend_id in backend_ids {
      if let Some(choice) = self.select(backend_id, ctx)?.choice {
        return Ok(Some(choice));
      }
    }
    Ok(None)
  }

  /// The error that ends a call when no slot of `backend_id` is selectable: one line per member, in pool order.
  pub fn exhausted_message(
    &self,
    backend_id: &str,
    ctx: &SelectionContext,
  ) -> anyhow::Result<String> {
    let plan = self.plan(backend_id, ctx)?;
    let lines = plan
      .pool
      .members
      .iter()
      .map(|member| {
        let label = match (plan.pool.rule, self.billing(&member.backend)) {
          (PoolRule::Priority | PoolRule::Ordered, Some(billing)) => {
            format!(" ({})", billing_label(billing))
          }
          (PoolRule::Priority | PoolRule::Ordered, None) | (PoolRule::Rotate, _) => String::new(),
        };
        let state = member_state(&plan.skipped, &member.backend)
          .unwrap_or_else(|| "not selectable".to_string());
        format!("- {}{label}: {state}", member.backend)
      })
      .collect::<Vec<_>>();
    Ok(format!("pool '{}' has no selectable member:\n{}", plan.pool.id, lines.join("\n")))
  }

  /// The moment `backend_id` becomes selectable again: `None` while one of its slots is selectable, else the earliest
  /// recovery its slots name.
  pub fn cooling_until(
    &self,
    backend_id: &str,
    ctx: &SelectionContext,
  ) -> anyhow::Result<Option<UtcDateTime>> {
    let selection = self.peek(backend_id, ctx)?;
    if selection.choice.is_some() {
      return Ok(None);
    }
    Ok(selection.skipped.iter().filter_map(|skip| skip.recovers_at).min())
  }

  /// Hold `slot`'s buckets out after an upstream failure at `now`, and return the entry the first held bucket keeps
  /// afterwards. An account-backed option whose slot names no login holds nothing out, and a local selection refusal
  /// creates no cooldown. An explicit `scope` names an account bucket; otherwise the failure reason chooses the
  /// account bucket, with the option bucket the fallback of an option with no login pool. When the provider names the
  /// option's own bucket beside the login's, the failure holds it too: a refusal recorded before a login's first
  /// status read stays in force when the read names the model free.
  pub fn record_failure(
    &self,
    slot: &Slot,
    scope: Option<&str>,
    reason: CooldownReason,
    detail: &str,
    resets_at: Option<UtcDateTime>,
    now: UtcDateTime,
  ) -> anyhow::Result<Option<LedgerEntry>> {
    let buckets = self.failure_buckets(slot, scope, reason, detail)?;
    self
      .record_buckets(buckets, |bucket| self.ledger.record(bucket, reason, detail, resets_at, now))
  }

  /// Hold the buckets that [`Self::record_failure`] would hold for a quota rejection, as overage holds: the login's
  /// run keeps on its overage past the rejection, so the hold draws pay-as-you-go until it ends.
  pub fn record_overage_failure(
    &self,
    slot: &Slot,
    scope: Option<&str>,
    detail: &str,
    resets_at: Option<UtcDateTime>,
    now: UtcDateTime,
  ) -> anyhow::Result<Option<LedgerEntry>> {
    let buckets = self.failure_buckets(slot, scope, CooldownReason::QuotaError, detail)?;
    self
      .record_buckets(buckets, |bucket| self.ledger.record_overage(bucket, detail, resets_at, now))
  }

  /// Record `record` on each of `buckets`, and return the entry the first bucket holds afterwards, or `None` for an
  /// empty list.
  fn record_buckets(
    &self,
    buckets: Vec<QuotaBucketKey>,
    record: impl Fn(QuotaBucketKey) -> anyhow::Result<LedgerEntry>,
  ) -> anyhow::Result<Option<LedgerEntry>> {
    let mut recorded = None;
    for bucket in buckets {
      let entry = record(bucket)?;
      if recorded.is_none() {
        recorded = Some(entry);
      }
    }
    Ok(recorded)
  }

  /// The buckets a failure of `reason` on `slot` holds, the chosen bucket first, then the option's own bucket when the
  /// provider lists one beside it. An empty list means the failure holds nothing out; the rules are those of
  /// [`Self::record_failure`].
  fn failure_buckets(
    &self,
    slot: &Slot,
    scope: Option<&str>,
    reason: CooldownReason,
    detail: &str,
  ) -> anyhow::Result<Vec<QuotaBucketKey>> {
    let option = self.option(&slot.option_id)?;
    // A refusal of local selection names no upstream rejection, so it holds nothing out.
    if detail.contains("has no selectable member") || detail.contains("excluded by caller") {
      return Ok(Vec::new());
    }
    // A member whose account state cannot be read is never selectable, so its failure holds nothing out.
    let Some(accounts) = unreadable::logged(slot, self.accounts_for_option(option)) else {
      return Ok(Vec::new());
    };
    let account_backed = self.account_backed(option, &accounts);
    if let Some(label) = slot.account_label.as_deref()
      && account_backed
      && !accounts.iter().any(|account| account.label == label)
    {
      return Err(anyhow!("login '{label}' is not an account of option '{}'", slot.option_id));
    }
    if account_backed && slot.account_label.is_none() {
      return Ok(Vec::new());
    }
    if account_backed
      && !matches!(
        reason,
        CooldownReason::QuotaError | CooldownReason::AccessRefused | CooldownReason::AuthRefused
      )
    {
      return Ok(Vec::new());
    }

    let Some(buckets) = unreadable::logged(slot, self.buckets(slot)) else {
      return Ok(Vec::new());
    };
    let chosen = match scope {
      None if matches!(reason, CooldownReason::AccessRefused | CooldownReason::AuthRefused) => {
        buckets.iter().find(|bucket| matches!(bucket, QuotaBucketKey::Account { .. })).or_else(|| buckets.last())
      }
      None => {
        buckets.iter().rev().find(|bucket| matches!(bucket, QuotaBucketKey::Account { .. })).or_else(|| buckets.last())
      }
      Some(scope) => buckets
        .iter()
        .find(|bucket| matches!(bucket, QuotaBucketKey::Account { scope: bucket_scope, .. } if bucket_scope == scope)),
    };
    let Some(chosen) = chosen else {
      return Err(anyhow!("slot {} has no quota bucket for scope {scope:?}", slot_text(slot)));
    };
    let mut held = vec![chosen.clone()];
    // The option's own bucket, when the provider lists it beside the login's, keeps the refused option out when a
    // later reading narrows the buckets the option checks.
    if let Some(own) = buckets.iter().find(|bucket| matches!(bucket, QuotaBucketKey::Option { .. }))
      && !held.contains(own)
    {
      held.push(own.clone());
    }
    Ok(held)
  }

  /// Why one option is not selectable at `now`: its earliest recovering skip, or `not selectable` when no slot names
  /// a reason.
  pub fn member_state_reason(
    &self,
    option_id: &str,
    ctx: &SelectionContext,
  ) -> anyhow::Result<String> {
    let plan = self.plan(option_id, ctx)?;
    Ok(member_state(&plan.skipped, option_id).unwrap_or_else(|| "not selectable".to_string()))
  }

  /// The reason code of one option's earliest recovering skip under `ctx`: the code a switch event names. `None` when no
  /// slot of the option names a reason.
  pub fn member_reason_code(
    &self,
    option_id: &str,
    ctx: &SelectionContext,
  ) -> anyhow::Result<Option<&'static str>> {
    let plan = self.plan(option_id, ctx)?;
    Ok(
      plan
        .skipped
        .iter()
        .filter(|skip| skip.slot.option_id == option_id)
        .min_by_key(|skip| (skip.recovers_at.is_none(), skip.recovers_at))
        .map(|skip| skip.code),
    )
  }

  fn option(&self, option_id: &str) -> anyhow::Result<&BackendOption> {
    self
      .cfg
      .get_backend_option(option_id)
      .ok_or_else(|| anyhow!("backend '{option_id}' names no backends.options entry"))
  }

  fn accounts_for_option(&self, option: &BackendOption) -> anyhow::Result<Vec<ProviderAccount>> {
    match self.provider_of(option) {
      Some(provider) => provider.accounts_for_option(self.cfg, option),
      None => Ok(Vec::new()),
    }
  }

  /// Whether `option` draws on a login pool: a provider lists its logins, or a subscription option has a login.
  fn account_backed(&self, option: &BackendOption, accounts: &[ProviderAccount]) -> bool {
    self.provider_of(option).is_some()
      && (!accounts.is_empty() || option.billing == Some(PoolBilling::Subscription))
  }

  fn billing(&self, option_id: &str) -> Option<PoolBilling> {
    self.cfg.get_backend_option(option_id).and_then(|option| option.billing)
  }

  fn selection(&self, plan: &Plan, picked: Option<usize>) -> Selection {
    let choice = picked.map(|index| {
      let candidate = &plan.candidates[index];
      Choice {
        slot: candidate.slot.clone(),
        option: self
          .option(&candidate.slot.option_id)
          .expect("a candidate names a backends.options entry")
          .clone(),
        tier: candidate.tier,
        resets_at: candidate.resets_at,
        billing: candidate.billing,
      }
    });
    Selection { choice, skipped: plan.skipped.clone() }
  }

  /// Expand every member of the pool at `backend_id` into its slots, and screen each slot. A member whose backend type
  /// has no member kind the improve launcher accepts is left out whole when the context requires one, with the reason
  /// the pool error carries.
  fn plan(&self, backend_id: &str, ctx: &SelectionContext) -> anyhow::Result<Plan> {
    let pool = selection_pool_for_id(self.cfg, backend_id)?;
    let member_kinds = ctx
      .require_member_kind
      .then(charliebot_services::improve_members::member_kinds)
      .transpose()?;
    let mut candidates = Vec::new();
    let mut skipped = Vec::new();
    let indexed_members = pool.members.iter().enumerate();
    for (member, pool_member) in indexed_members {
      if member == pool.primary_count && !candidates.is_empty() {
        break;
      }
      let option = self.option(&pool_member.backend)?;
      if ctx.same_option.as_ref().is_some_and(|same| same != &option.id) {
        continue;
      }
      if let Some(kinds) = member_kinds.as_deref()
        && !charliebot_services::improve_members::member_kind_accepted(&option.backend_type, kinds)
      {
        skipped.push(left_out(
          &Slot { option_id: option.id.clone(), account_label: None },
          &format!(
            "type '{}' {}",
            option.backend_type,
            charliebot_services::improve_members::member_kind_reason(&option.backend_type)
          ),
          REASON_NO_MEMBER_KIND,
          None,
        ));
        continue;
      }
      let slots = match self.expand(option) {
        Ok(slots) => slots,
        Err(error) => {
          skipped.push(unreadable::unlisted(option, &error));
          continue;
        }
      };
      for slot in slots {
        match self.screen(member, option, slot, ctx)? {
          Ok(candidate) => candidates.push(candidate),
          Err(skip) => skipped.push(skip),
        }
      }
    }
    let start = match pool.rule {
      PoolRule::Rotate => self.positions.position(&pool.id),
      PoolRule::Priority | PoolRule::Ordered => 0,
    };
    Ok(Plan { pool, candidates, skipped, start })
  }

  /// The slots of an option: one per login its provider lists, or the option alone when it lists none.
  fn expand(&self, option: &BackendOption) -> anyhow::Result<Vec<Slot>> {
    let logins = match self.provider_of(option) {
      Some(provider) => provider.accounts_for_option(self.cfg, option)?,
      None => Vec::new(),
    };
    if logins.is_empty() {
      return Ok(vec![Slot { option_id: option.id.clone(), account_label: None }]);
    }
    Ok(
      logins
        .into_iter()
        .map(|login| Slot { option_id: option.id.clone(), account_label: Some(login.label) })
        .collect(),
    )
  }

  /// The quota buckets and the stored usage reading that the screen of `slot` reads.
  fn account_reads(
    &self,
    option: &BackendOption,
    slot: &Slot,
    now: UtcDateTime,
  ) -> Result<(Vec<QuotaBucketKey>, Option<AccountUsageReading>), unreadable::Unreadable> {
    let buckets = self
      .buckets(slot)
      .map_err(|error| unreadable::Unreadable::new("quota buckets unreadable", &error))?;
    let reading = match (self.provider_of(option), slot.account_label.as_deref()) {
      (Some(provider), Some(label)) => provider
        .read_usage(self.cfg, option, label, now)
        .map_err(|error| unreadable::Unreadable::new("usage unreadable", &error))?,
      _ => None,
    };
    Ok((buckets, reading))
  }

  /// Keep the slot when every filter passes, or name the reason it is left out.
  fn screen(
    &self,
    member: usize,
    option: &BackendOption,
    slot: Slot,
    ctx: &SelectionContext,
  ) -> anyhow::Result<Result<Candidate, Skip>> {
    let now = ctx.now;
    if ctx.excluded_options.contains(&slot.option_id) || ctx.excluded_slots.contains(&slot) {
      return Ok(Err(left_out(&slot, "excluded by caller", "excluded", None)));
    }
    if ctx.require_image_reads && !self.reads_images(option)? {
      return Ok(Err(left_out(&slot, NEEDS_IMAGE_READS, REASON_NO_IMAGE_READS, None)));
    }
    let provider = self.provider_of(option);
    let (buckets, reading) = match self.account_reads(option, &slot, now) {
      Ok(reads) => reads,
      Err(failed) => return Ok(Err(unreadable::skip(&slot, failed))),
    };
    if reading.as_ref().is_some_and(|reading| !reading.credentials_present) {
      return Ok(Err(left_out(&slot, "credentials absent", REASON_CREDENTIALS_ABSENT, None)));
    }
    if let Some(min) = ctx.min_token_ttl
      && let Some(ttl) = reading.as_ref().and_then(|reading| reading.token_ttl_seconds)
      && ttl < min
    {
      let reason = format!("token life {ttl}s is under {min}s");
      return Ok(Err(left_out(&slot, &reason, REASON_TOKEN_SHORT, None)));
    }
    let mut overage: Option<UtcDateTime> = None;
    for bucket in &buckets {
      if let Some(entry) = self.ledger.active(bucket, now)? {
        if slot.account_label.is_some()
          && reading.as_ref().is_some_and(|reading| {
            hold_release::lifts(&entry, &reading.windows, reading.sampled_at)
          })
        {
          continue;
        }
        if self.ledger.is_overage(bucket, &entry) {
          overage = Some(overage.map_or(entry.out_until, |prev| prev.max(entry.out_until)));
          continue;
        }
        let reason = cooldown_text(&entry);
        return Ok(Err(left_out(
          &slot,
          &reason,
          entry.reason.event_reason(),
          Some(entry.out_until),
        )));
      }
    }
    if ctx.require_measured
      && slot.account_label.is_some()
      && !slot_scoring::measured(reading.as_ref())
    {
      return Ok(Err(left_out(&slot, "no usage reading yet", REASON_UNMEASURED, None)));
    }
    // An overage login draws pay-as-you-go: its subscription headroom is spent, so no headroom or reservation applies.
    if let Some(resets_at) = overage {
      return Ok(Ok(Candidate {
        slot,
        member,
        subscription: false,
        billing: Some(PoolBilling::Payg),
        tier: Tier::Overflow,
        resets_at: Some(resets_at),
        effective: 0.0,
        reserved: 0.0,
        reading,
      }));
    }
    let reserved = match (&provider, buckets.first()) {
      (Some(provider), Some(bucket))
        if !ctx.ignore_reservations && provider.reserves_five_hour_headroom() =>
      {
        self.reservations.reserved_headroom_excluding(bucket, ctx.pending_hold_key.as_deref(), now)
      }
      _ => 0.0,
    };
    let headroom = slot_scoring::headroom(reading.as_ref(), reserved);
    if !headroom.is_selectable() {
      let reason = match headroom.binding_reset {
        Some(reset) => format!("quota exhausted, resets at {}", format_minutes(reset)),
        None => "quota exhausted".to_string(),
      };
      return Ok(Err(left_out(&slot, &reason, QUOTA_REASON_QUOTA_ERROR, headroom.binding_reset)));
    }
    Ok(Ok(Candidate {
      subscription: option.billing == Some(PoolBilling::Subscription),
      billing: option.billing,
      tier: headroom.tier(now),
      resets_at: headroom.binding_reset,
      effective: headroom.effective,
      reserved,
      reading,
      slot,
      member,
    }))
  }
}

/// The candidate a pool's rule takes, with the rotate position it moves to. `None` when no candidate is selectable.
fn choose(plan: &Plan, ctx: &SelectionContext) -> (Option<usize>, Option<usize>) {
  match plan.pool.rule {
    PoolRule::Priority | PoolRule::Ordered => (choose_by_tier(plan, ctx), None),
    PoolRule::Rotate => {
      let count = plan.pool.primary_count;
      if plan.candidates.first().is_some_and(|candidate| candidate.member >= count) {
        let picked = choose_rotate(&plan.candidates, plan.pool.members.len(), count, ctx);
        return (picked.map(|(index, _)| index), None);
      }
      match choose_rotate(&plan.candidates, count, plan.start, ctx) {
        Some((index, member)) => (Some(index), Some((member + 1) % count)),
        None => (None, None),
      }
    }
  }
}

/// Candidates follow member order. Pay-as-you-go precedes overflow for both billing rules.
fn choose_by_tier(plan: &Plan, ctx: &SelectionContext) -> Option<usize> {
  let candidates = &plan.candidates;
  let payg = candidates.iter().position(|candidate| !candidate.subscription);
  let subscriptions = candidates
    .iter()
    .enumerate()
    .filter(|(_, candidate)| candidate.subscription)
    .collect::<Vec<_>>();
  let Some(tier) = subscriptions.iter().map(|(_, candidate)| candidate.tier).min() else {
    return payg;
  };
  if tier == Tier::Overflow && payg.is_some() {
    return payg;
  }
  let mut in_tier = subscriptions
    .iter()
    .filter(|(_, candidate)| candidate.tier == tier)
    .map(|(index, _)| *index)
    .collect::<Vec<_>>();
  if plan.pool.rule == PoolRule::Ordered {
    let first = candidates[in_tier[0]].member;
    in_tier.retain(|&index| candidates[index].member == first);
  }
  pick_login(candidates, &in_tier, ctx)
}

/// A rotate pool's pick: the first member from `start` with a selectable slot, its best login in its best tier. The
/// result names the candidate and the member it belongs to.
fn choose_rotate(
  candidates: &[Candidate],
  count: usize,
  start: usize,
  ctx: &SelectionContext,
) -> Option<(usize, usize)> {
  if count == 0 {
    return None;
  }
  let rotation = (0..count).map(|offset| (start + offset) % count);
  for member in rotation {
    let mut logins = candidates
      .iter()
      .enumerate()
      .filter(|(_, candidate)| candidate.member == member)
      .map(|(index, _)| index)
      .collect::<Vec<_>>();
    // An overage login bills as pay-as-you-go, so a subscription login of the same member always takes precedence.
    if logins.iter().any(|&index| candidates[index].subscription) {
      logins.retain(|&index| candidates[index].subscription);
    }
    let Some(tier) = logins.iter().map(|&index| candidates[index].tier).min() else {
      continue;
    };
    let in_tier =
      logins.into_iter().filter(|&index| candidates[index].tier == tier).collect::<Vec<_>>();
    if let Some(index) = pick_login(candidates, &in_tier, ctx) {
      return Some((index, member));
    }
  }
  None
}

/// The login a same-option ranking picks among `logins`, by [`rank`] over their weekly scores.
fn pick_login(candidates: &[Candidate], logins: &[usize], ctx: &SelectionContext) -> Option<usize> {
  let contenders = logins
    .iter()
    .enumerate()
    .map(|(index, &candidate_index)| {
      let candidate = &candidates[candidate_index];
      let reading = candidate.reading.as_ref();
      Contender {
        index,
        weight: weekly_weight(reading, candidate.effective),
        score: weekly_score(reading, candidate.effective, candidate.reserved, ctx.now),
        read_at: reading.and_then(|reading| reading.last_event_at),
      }
    })
    .collect::<Vec<_>>();
  rank(&contenders).map(|index| logins[index])
}

/// The text of a ledger entry that holds a bucket out: its reason, its recovery and its first detail line.
fn cooldown_text(entry: &LedgerEntry) -> String {
  let recovery =
    format!("{}, recovers at {}", entry.reason.event_reason(), format_minutes(entry.out_until));
  let detail = entry.detail.lines().next().unwrap_or_default().trim();
  if detail.is_empty() { recovery } else { format!("{recovery} ({detail})") }
}

/// The state a member's line names: its skip that recovers earliest, or its first skip when none recovers.
fn member_state(skipped: &[Skip], option_id: &str) -> Option<String> {
  skipped
    .iter()
    .filter(|skip| skip.slot.option_id == option_id)
    .min_by_key(|skip| (skip.recovers_at.is_none(), skip.recovers_at))
    .map(|skip| skip.reason.clone())
}

fn billing_label(billing: PoolBilling) -> &'static str {
  match billing {
    PoolBilling::Subscription => "subscription",
    PoolBilling::Payg => "pay-as-you-go",
  }
}

/// Render an instant in the minute-resolution UTC form the pool events and errors carry.
pub fn format_minutes(datetime: UtcDateTime) -> String {
  const MINUTES: &[FormatItem<'static>] = time::macros::format_description!(
    "[year]-[month]-[day]T[hour]:[minute][offset_hour sign:mandatory]:[offset_minute]"
  );
  datetime.into_inner().to_offset(UtcOffset::UTC).format(MINUTES).expect("a UTC timestamp formats")
}

/// How a switch moved a session off its slot. A relay moves the run's process onto another login of the same option. A
/// handoff starts a new run on another slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitchMode {
  Relay,
  Handoff,
}

impl SwitchMode {
  fn as_str(self) -> &'static str {
    match self {
      Self::Relay => "relay",
      Self::Handoff => "handoff",
    }
  }
}

/// Log one slot switch: the slot it left and the slot it took, how it moved, why, and every slot the selection left out.
pub fn log_switch(
  from: Option<&Slot>,
  to: &Slot,
  mode: SwitchMode,
  reason: &str,
  skipped: &[Skip],
) {
  let skipped = json!(
    skipped
      .iter()
      .map(|skip| json!({"slot": slot_text(&skip.slot), "reason": skip.reason}))
      .collect::<Vec<Value>>()
  );
  tracing::info!(
    target: AGENTS_LOG_TARGET,
    from = %from.map_or_else(|| "-".to_string(), slot_text),
    to = %slot_text(to),
    mode = mode.as_str(),
    reason,
    skipped = %skipped,
    "slot_switch"
  );
}

#[cfg(test)]
mod tests;
