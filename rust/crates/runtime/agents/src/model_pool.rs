//! The pool turn start: the member a pool session's turn runs on, and the change that records it.
//!
//! A backend id names one option, or a pool of options. The selection of a call is [`crate::slot_selector`]. This module
//! applies it to a session. A session whose backend is a pool id runs each turn on the member the selection picks, and
//! records that member in its `pool_member` slot. The member keeps its place while its slot stays selectable, except
//! when a subscription becomes selectable for a pay-as-you-go member, when an earlier pay-as-you-go member that differs
//! only in its credential becomes selectable for one, or when the member runs near or past its quota and a healthy
//! subscription is selectable. The stay is judged on the login's own use: quota that other running
//! jobs only reserve never moves the session. A member that cannot run now is replaced, and the replacement is
//! recorded as a [`MemberChange`].

use charliebot_core::config::{CharlieBotConfig, PoolBilling};
use charliebot_core::event_types;
use charliebot_core::logging::AGENTS_LOG_TARGET;
use charliebot_core::metadata_slot::{MetadataFile, MetadataSlot, SlotField};
use charliebot_core::slot::Slot;
use charliebot_services::hooks::FeatureContext;
use charliebot_services::{HookError, RuntimeHooks};
use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
use serde_json::{Map, Value, json};
use time::Duration;

use crate::backend_pool::BackendPool;
use crate::slot_reservation::session_hold_key;
use crate::slot_scoring::Tier;
use crate::slot_selector::{
  self, Choice, ModelPool, Selection, SelectionContext, Skip, SlotSelector, SwitchMode,
  UNREADABLE_EVENT, log_switch, selection_pool_for_id,
};

pub mod unresolved;

/// The owner of the session metadata slot holding the member a pool session's current turn runs on.
pub const OWNER: &str = "model_pool";

/// The session metadata field holding the member a pool session's current turn runs on.
pub const POOL_MEMBER_FIELD: &str = "pool_member";

/// The reason a first member assignment logs. It changes no member, so it names no switch reason.
pub const FIRST_ASSIGNMENT_REASON: &str = "first_assignment";

/// The selection that looks at a session's members as the session's own turns do: a manager session's turns may run on
/// `manager_turns_only` options, and no other session's may.
pub fn session_look(meta: &SessionMetadata, now: UtcDateTime) -> SelectionContext {
  SelectionContext::new(now).admitting_manager_turns_only(meta.profile == TaskProfile::Manager)
}

/// The selection a session's member choice reads. A keyed improve round takes only the logins whose access-token life
/// clears the round's floor and only members whose backend type has a member kind the launcher accepts, so its turn
/// start and its retries choose a member the launcher runs.
pub fn session_selection(meta: &SessionMetadata, now: UtcDateTime) -> SelectionContext {
  let keyed = meta.improve_host().is_some();
  session_look(meta, now)
    .with_keyed(keyed)
    .with_member_kind(keyed)
    .with_image_reads(meta.needs_images())
}

/// One member change a turn start made.
#[derive(Clone, Debug, PartialEq)]
pub struct MemberChange {
  /// The pool whose member changed: the `quota_failover` event's `set`.
  pub pool: String,
  /// The member the session left. Empty for its first assignment, which records no change event.
  pub from: String,
  /// The member the session now runs on.
  pub to: String,
  /// Why the member changed: a switch reason the event vocabulary names, such as `quota_error` or `near_exhaustion`.
  pub reason: String,
  /// The moment the member left recovers, in the minute-resolution event format.
  pub recovers_at: Option<String>,
  /// The handoff summary state of the retry a mid-turn change started. A turn-start change leaves it `None`: its
  /// summary is recorded in its event instead.
  pub summary: Option<String>,
}

/// Slot details needed to log a turn-start choice, kept apart from the chat event record. `from` is `None` for a first
/// assignment.
#[derive(Debug)]
struct SlotSwitch {
  from: Option<Slot>,
  to: Slot,
  skipped: Vec<Skip>,
}

impl MemberChange {
  /// A turn-start change starts no retry. Its handoff summary is recorded in its event, not in this struct.
  fn at_turn_start(
    pool: &str,
    from: String,
    to: String,
    reason: String,
    recovers_at: Option<String>,
  ) -> Self {
    Self { pool: pool.to_string(), from, to, reason, recovers_at, summary: None }
  }

  /// The `quota_failover` chat event that records the member switch and its reason.
  pub fn event(&self) -> Value {
    let mut event = Map::from_iter([
      ("type".to_string(), json!(event_types::QUOTA_FAILOVER)),
      ("from".to_string(), json!(self.from)),
      ("to".to_string(), json!(self.to)),
      (event_types::QUOTA_FAILOVER_REASON.to_string(), json!(self.reason)),
      (event_types::QUOTA_FAILOVER_SET.to_string(), json!(self.pool)),
      (
        event_types::QUOTA_FAILOVER_RECOVERS_AT.to_string(),
        json!(self.recovers_at.clone().unwrap_or_default()),
      ),
    ]);
    if let Some(summary) = &self.summary {
      event.insert(event_types::QUOTA_FAILOVER_SUMMARY.to_string(), json!(summary));
    }
    Value::Object(event)
  }
}

/// What a turn start decided for a session about to dispatch.
#[derive(Clone, Debug, PartialEq)]
pub enum TurnStart {
  /// The session keeps its member and dispatches no change event.
  Kept,
  /// The session switched members. The caller appends the change event.
  Changed(MemberChange),
  /// No member is selectable: the turn ends with this error listing every member.
  Exhausted(String),
}

/// Register the `pool_member` session slot.
pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.metadata_slot_with_validator(
    MetadataSlot {
      owner: OWNER,
      on: MetadataFile::Session,
      after: Some("backend"),
      fields: vec![SlotField { name: POOL_MEMBER_FIELD, default: Value::Null }],
    },
    validate_pool_member,
  )
}

fn validate_pool_member(values: &mut Map<String, Value>) -> Option<String> {
  values
    .get(POOL_MEMBER_FIELD)
    .is_some_and(|value| !value.is_null() && !value.is_string())
    .then(|| format!("{POOL_MEMBER_FIELD} must be a string or null"))
}

/// Choose the member for a turn that is about to dispatch, record it, and return the change to log.
///
/// A model id resolves to itself. A pool session with no recorded member, or whose member cannot run now, gets a fresh
/// selection. The first assignment records the member without a change event. A pool moves a
/// pay-as-you-go session to an available subscription, else to an earlier pay-as-you-go member that
/// shares its conversation. It moves a near-full or exhausted member to a healthy subscription when
/// available. With no selectable member the turn ends with an error listing every member.
pub async fn start_turn(
  features: &FeatureContext,
  pool: &BackendPool,
  cfg: &CharlieBotConfig,
  meta: &mut SessionMetadata,
  now: UtcDateTime,
) -> anyhow::Result<TurnStart> {
  let selector = pool.selector(cfg);
  match decide_turn(&selector, cfg, meta, now, true)? {
    TurnDecision::Keep(_) => Ok(TurnStart::Kept),
    TurnDecision::Move { member, change, switch } => {
      if cfg.backends.pool(&meta.backend).is_some() {
        record_member(features, meta, &member).await?;
      }
      // Every choice logs its skipped members, a first assignment included, so a login the floor or a quota left out
      // is visible in the same record as any other skip.
      let reason = change.as_ref().map_or(FIRST_ASSIGNMENT_REASON, |change| change.reason.as_str());
      log_switch(switch.from.as_ref(), &switch.to, SwitchMode::Handoff, reason, &switch.skipped);
      Ok(change.map_or(TurnStart::Kept, TurnStart::Changed))
    }
    TurnDecision::Exhausted(message) => Ok(TurnStart::Exhausted(message)),
  }
}

/// The age past which a stored reading is read again before a session leaves its login on it.
const STALE_READING: Duration = Duration::minutes(1);

/// Read the use of the session's own login again when the turn start would leave it on a stored reading older than a
/// minute: a near-exhaustion move, or a login that only its reading shows as spent. The caller runs this before it takes
/// the session lock, and [`start_turn`] then decides on whatever reading is stored.
pub async fn refresh_before_move(
  pool: &BackendPool,
  cfg: &CharlieBotConfig,
  meta: &SessionMetadata,
  now: UtcDateTime,
) -> anyhow::Result<()> {
  let selector = pool.selector(cfg);
  let Some(member) = cfg
    .backends
    .pool(&meta.backend)
    .map_or_else(|| Some(meta.backend.as_str()), |_| recorded_member_id(meta))
  else {
    return Ok(());
  };
  let Some(option) = cfg.get_backend_option(member) else { return Ok(()) };
  let Some(provider) = selector.provider_of(option) else { return Ok(()) };
  let slot = slot_for_session_member(&selector, cfg, meta, member)?;
  let Some(label) = slot.account_label.clone() else { return Ok(()) };
  let sampled_at = provider
    .read_usage(cfg, option, &label, now)
    .map_err(|error| anyhow::anyhow!("usage unreadable ({})", slot_selector::cause_class(&error)))?
    .and_then(|reading| reading.sampled_at);
  if !sampled_at
    .is_some_and(|sampled_at| now.into_inner() - sampled_at.into_inner() > STALE_READING)
  {
    return Ok(());
  }
  let leaves_near_exhaustion = matches!(
    decide_turn(&selector, cfg, meta, now, false)?,
    TurnDecision::Move { change: Some(change), .. }
      if change.reason == event_types::QUOTA_REASON_NEAR_EXHAUSTION
  );
  if !leaves_near_exhaustion
    && !selector.reading_alone_spent(&slot, now).map_err(|error| {
      anyhow::anyhow!("account state unreadable ({})", slot_selector::cause_class(&error))
    })?
  {
    return Ok(());
  }
  let Some(read) = provider.refresh_usage(cfg, &label) else { return Ok(()) };
  pool.usage_reads().read((provider.provider_id(), label), || read).await;
  Ok(())
}

/// The member a turn of the session runs on, as the turn start decides it, read without recording
/// anything. `None` when no member is selectable: the turn then ends with the exhausted error and
/// runs nothing.
pub fn turn_member(
  pool: &BackendPool,
  cfg: &CharlieBotConfig,
  meta: &SessionMetadata,
) -> anyhow::Result<Option<String>> {
  let selector = pool.selector(cfg);
  Ok(match decide_turn(&selector, cfg, meta, UtcDateTime::now(), false)? {
    TurnDecision::Keep(member) | TurnDecision::Move { member, .. } => Some(member),
    TurnDecision::Exhausted(_) => None,
  })
}

/// What a turn start decides for a session, before it records anything.
#[derive(Debug)]
enum TurnDecision {
  /// The session keeps the member it records.
  Keep(String),
  /// The session moves to `member`, which the turn start records. `change` is the event to log. A first assignment
  /// logs none, but its `switch` still lists the members the selection left out.
  Move { member: String, change: Option<MemberChange>, switch: Box<SlotSwitch> },
  /// No member is selectable: the turn ends with this error.
  Exhausted(String),
}

/// The context the look at a session's own member reads: the reservations other runs hold on the member's login do
/// not count, since they are not the login's own use.
fn own_member_ctx(ctx: &SelectionContext) -> SelectionContext {
  SelectionContext { ignore_reservations: true, ..ctx.clone() }
}

/// The turn start's decision for `meta` at `now`, computed without recording it. [`start_turn`] applies it with
/// `advance` set, and [`turn_member`] reads it with `advance` unset, so both answer from the one selection path.
fn decide_turn(
  selector: &SlotSelector<'_>,
  cfg: &CharlieBotConfig,
  meta: &SessionMetadata,
  now: UtcDateTime,
  advance: bool,
) -> anyhow::Result<TurnDecision> {
  let pool = selection_pool_for_id(cfg, &meta.backend)?;
  // A dispatch that advances the turn writes the session's pending hold, so the launch that follows takes it over.
  let mut ctx = session_selection(meta, now);
  ctx.pending_hold_key = advance.then(|| session_hold_key(&meta.id));
  let current = cfg.backends.pool(&meta.backend).and_then(|_| {
    meta
      .extra(POOL_MEMBER_FIELD)
      .and_then(Value::as_str)
      .filter(|backend_id| pool.member(backend_id).is_some())
      .map(str::to_string)
  });
  let current_slot = current
    .as_deref()
    .map(|option_id| slot_for_session_member(selector, cfg, meta, option_id))
    .transpose()?;

  // The look at the session's own member ignores the reservations other runs hold on its login: reserved quota is
  // not the login's own use, so it never moves the session. The pool's pick and every move keep them.
  let own_ctx = own_member_ctx(&ctx);
  if let Some(current) = &current
    && let Some(own) = selector.peek(current, &own_ctx)?.choice
  {
    return decide_keep_or_switch(
      selector,
      &ctx,
      &pool,
      current,
      &own,
      current_slot.as_ref(),
      advance,
    );
  }
  decide_fresh(selector, &ctx, &meta.backend, current.as_deref(), current_slot.as_ref(), advance)
}

/// The current slot recorded for a member, when its account provider can identify it from session metadata. A login
/// list that cannot be read leaves the label the session recorded as the answer.
pub fn slot_for_session_member(
  selector: &SlotSelector<'_>,
  cfg: &CharlieBotConfig,
  meta: &SessionMetadata,
  option_id: &str,
) -> anyhow::Result<Slot> {
  let option = cfg
    .get_backend_option(option_id)
    .ok_or_else(|| anyhow::anyhow!("backend '{option_id}' names no backends.options entry"))?;
  let account_label = match selector.provider_of(option) {
    None => None,
    Some(provider) => match provider.accounts_for_option(cfg, option) {
      Ok(accounts) => {
        let remembered = provider
          .recorded_label(meta)
          .filter(|label| accounts.iter().any(|account| account.label == *label));
        remembered.or_else(|| (accounts.len() == 1).then(|| accounts[0].label.clone()))
      }
      Err(error) => {
        tracing::error!(
          target: AGENTS_LOG_TARGET,
          option = %option_id,
          error = "login list unreadable",
          cause = %slot_selector::cause_class(&error),
          "{UNREADABLE_EVENT}"
        );
        provider.recorded_label(meta)
      }
    },
  };
  Ok(Slot { option_id: option_id.to_string(), account_label })
}

/// Select a member for a session whose current member cannot run now. The change, when there was a current member,
/// names it, the reason its slots are out, and the moment it recovers.
fn decide_fresh(
  selector: &SlotSelector<'_>,
  ctx: &SelectionContext,
  pool_id: &str,
  current: Option<&str>,
  current_slot: Option<&Slot>,
  advance: bool,
) -> anyhow::Result<TurnDecision> {
  let selection =
    if advance { selector.select(pool_id, ctx)? } else { selector.peek(pool_id, ctx)? };
  let Some(choice) = selection.choice else {
    return Ok(TurnDecision::Exhausted(selector.exhausted_message(pool_id, ctx)?));
  };
  let skipped = selection.skipped;
  // The first assignment is not a change between members, so it leaves no failover event. A current member that cannot
  // run is never selected, so the selection always differs from it.
  let change = match current {
    None => None,
    Some(from) => {
      let skip = selector
        .peek(from, &own_member_ctx(ctx))?
        .skipped
        .into_iter()
        .filter(|skip| skip.slot.option_id == from)
        .min_by_key(|skip| (skip.recovers_at.is_none(), skip.recovers_at));
      let (reason, recovers_at) = match skip {
        Some(skip) => (skip.code.to_string(), skip.recovers_at.map(slot_selector::format_minutes)),
        None => (event_types::QUOTA_REASON_QUOTA_ERROR.to_string(), None),
      };
      Some(MemberChange::at_turn_start(
        pool_id,
        from.to_string(),
        choice.option.id.clone(),
        reason,
        recovers_at,
      ))
    }
  };
  let switch =
    Box::new(SlotSwitch { from: current_slot.cloned(), to: choice.slot.clone(), skipped });
  Ok(TurnDecision::Move { member: choice.option.id, change, switch })
}

/// Compare the pool's choice with the current member's best slot. A move takes its new member
/// through `select` when the turn advances.
fn decide_keep_or_switch(
  selector: &SlotSelector<'_>,
  ctx: &SelectionContext,
  pool: &ModelPool,
  current: &str,
  own: &Choice,
  current_slot: Option<&Slot>,
  advance: bool,
) -> anyhow::Result<TurnDecision> {
  let pool_id = pool.id.as_str();
  let Selection { choice, skipped } = selector.peek(pool_id, ctx)?;
  let Some(chosen) = choice else {
    return Ok(TurnDecision::Exhausted(selector.exhausted_message(pool_id, ctx)?));
  };
  let chosen_subscription = chosen.billing == Some(PoolBilling::Subscription);
  let current_payg = own.billing == Some(PoolBilling::Payg);
  if current_payg
    && !chosen_subscription
    && let Some(back) = earlier_sibling(selector, ctx, pool, current)?
  {
    let Selection { choice, .. } =
      if advance { selector.select(&back, ctx)? } else { selector.peek(&back, ctx)? };
    if let Some(moved) = choice {
      let reason = event_types::QUOTA_REASON_EARLIER_MEMBER_AVAILABLE.to_string();
      let change =
        MemberChange::at_turn_start(pool_id, current.to_string(), back.clone(), reason, None);
      let switch = Box::new(SlotSwitch { from: current_slot.cloned(), to: moved.slot, skipped });
      return Ok(TurnDecision::Move { member: back, change: Some(change), switch });
    }
  }
  if chosen.option.id == current {
    return Ok(TurnDecision::Keep(current.to_string()));
  }
  let (reason, recovers_at) = if current_payg && chosen_subscription {
    (event_types::QUOTA_REASON_SUBSCRIPTION_RESET.to_string(), None)
  } else if own.tier != Tier::Healthy && chosen_subscription && chosen.tier == Tier::Healthy {
    let reason = match own.tier {
      Tier::Overflow => event_types::QUOTA_REASON_QUOTA_ERROR,
      Tier::NearFull | Tier::Healthy => event_types::QUOTA_REASON_NEAR_EXHAUSTION,
    };
    (reason.to_string(), own.resets_at.map(slot_selector::format_minutes))
  } else {
    return Ok(TurnDecision::Keep(current.to_string()));
  };
  // Another turn can take a slot between `peek` and `select`, so a move records the choice `select` takes.
  let selection =
    if advance { selector.select(pool_id, ctx)? } else { selector.peek(pool_id, ctx)? };
  let Some(moved) = selection.choice else {
    return Ok(TurnDecision::Exhausted(selector.exhausted_message(pool_id, ctx)?));
  };
  let skipped = selection.skipped;
  let member = moved.option.id;
  let change =
    MemberChange::at_turn_start(pool_id, current.to_string(), member.clone(), reason, recovers_at);
  let switch = Box::new(SlotSwitch { from: current_slot.cloned(), to: moved.slot, skipped });
  Ok(TurnDecision::Move { member, change: Some(change), switch })
}

/// The first pay-as-you-go member that `pool` lists before the pay-as-you-go member `current`, shares its conversation
/// and is selectable. A move to it undoes a move off a spent key once that key is reset.
fn earlier_sibling(
  selector: &SlotSelector<'_>,
  ctx: &SelectionContext,
  pool: &ModelPool,
  current: &str,
) -> anyhow::Result<Option<String>> {
  let payg = |id: &str| {
    selector
      .config()
      .get_backend_option(id)
      .filter(|option| option.billing == Some(PoolBilling::Payg))
  };
  let Some(own) = payg(current) else { return Ok(None) };
  for member in pool.members.iter().take_while(|member| member.backend != current) {
    if payg(&member.backend).is_some_and(|earlier| own.shares_conversation_with(earlier))
      && selector.peek(&member.backend, ctx)?.choice.is_some()
    {
      return Ok(Some(member.backend.clone()));
    }
  }
  Ok(None)
}

/// Persist `member` as the session's current member and mirror it into the in-memory metadata the resolver reads.
async fn record_member(
  features: &FeatureContext,
  meta: &mut SessionMetadata,
  member: &str,
) -> anyhow::Result<()> {
  set_current_member(features, &meta.id, member).await?;
  meta.set_extra(POOL_MEMBER_FIELD, json!(member));
  Ok(())
}

/// Persist `member` as the session's current member for a caller that holds no mutable metadata, as a mid-turn switch
/// does.
pub async fn set_current_member(
  features: &FeatureContext,
  session_id: &str,
  member: &str,
) -> anyhow::Result<()> {
  let values = Map::from_iter([(POOL_MEMBER_FIELD.to_string(), json!(member))]);
  let updated = features.store.update_slot_fields(session_id, OWNER, values).await?;
  if updated.is_none() {
    return Err(anyhow::anyhow!(
      "session '{session_id}' disappeared while recording {POOL_MEMBER_FIELD}"
    ));
  }
  tracing::info!(target: AGENTS_LOG_TARGET, session_id, member, "pool_member_recorded");
  Ok(())
}

/// The refusal of a session whose backend resolves to no `backends.options` entry.
pub const MISSING_BACKEND_OPTION: &str =
  "session backend resolution requires a configured backends.options entry";

/// The session's backend id: the one its metadata records, else the config's new-session default.
///
/// A config whose `backends.options` names no entry is a refusal, and so is an id that names no option.
pub fn session_backend_id_or_default(
  cfg: &CharlieBotConfig,
  meta: &SessionMetadata,
) -> anyhow::Result<String> {
  let backend_id = if meta.backend.is_empty() {
    cfg.backends.new_session_backend().ok_or_else(|| anyhow::anyhow!(MISSING_BACKEND_OPTION))?
  } else {
    meta.backend.clone()
  };
  cfg.backends.check_backend_id(&backend_id).map_err(anyhow::Error::msg)?;
  Ok(backend_id)
}

/// The member a pool session recorded for its current turn, or `None` when the turn recorded none.
pub fn recorded_member_id(meta: &SessionMetadata) -> Option<&str> {
  meta.extra(POOL_MEMBER_FIELD).and_then(Value::as_str).filter(|backend_id| !backend_id.is_empty())
}

/// The member a session runs on now, for the resolver. A model session resolves to its backend id. A pool session
/// resolves to its recorded member. A pool with no recorded member or a member it no longer lists is a refusal.
pub fn current_member_id(cfg: &CharlieBotConfig, meta: &SessionMetadata) -> anyhow::Result<String> {
  let backend_id = session_backend_id_or_default(cfg, meta)?;
  let Some(pool) = cfg.backends.pool(&backend_id) else { return Ok(backend_id) };
  let member = recorded_member_id(meta).ok_or_else(|| {
    anyhow::anyhow!(
      "session backend '{}' has no recorded {POOL_MEMBER_FIELD}; turn start records one before every run",
      backend_id
    )
  })?;
  if pool.members.iter().all(|pool_member| pool_member.backend != member) {
    return Err(anyhow::anyhow!(
      "session backend '{}' records {POOL_MEMBER_FIELD} '{member}', which {} backends.pools no longer lists",
      backend_id,
      cfg.config_file_name()
    ));
  }
  Ok(member.to_string())
}

#[cfg(test)]
mod tests;
