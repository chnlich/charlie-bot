//! The Claude logins as the pool's slots. A run is placed on one login through the pool's `SlotSelector`, holds that
//! login's headroom in the reservation table while it lives, and records the login's rejections and refused
//! authentications in the quota ledger. Every choice of login goes through this module.

use std::collections::BTreeSet;
use std::sync::{Arc, OnceLock};

use anyhow::anyhow;
use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::quota_ledger::{CooldownReason, REASON_TOKEN_SHORT};
use charliebot_agents::slot_reservation::ReservationHandle;
use charliebot_agents::slot_selector::{SelectionContext, Skip};
use charliebot_core::accounts::ClaudeAccount;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::event_types::{QUOTA_REASON_ACCESS_REFUSED, QUOTA_REASON_QUOTA_ERROR};
use charliebot_core::slot::Slot;
use charliebot_registry::backend::MemberFailure;
use charliebot_store::metadata::{SessionMetadata, UtcDateTime};

use crate::account_provider::account_bucket;
use crate::claude_accounts::{self, ALL_MODELS, ClaudeAccountState, Rejection};
use crate::{claude_compaction, claude_metadata};

/// The pool a Claude lifecycle places its runs through. The startup step binds it once the owners exist.
pub type BoundPool = Arc<OnceLock<Arc<BackendPool>>>;

/// The bound pool, or the refusal that a launch before the startup step bound it raises.
pub fn bound(cell: &BoundPool) -> anyhow::Result<Arc<BackendPool>> {
  cell
    .get()
    .cloned()
    .ok_or_else(|| anyhow!("the backend pool is not bound: the startup step binds it before a Claude launch"))
}

/// The slot of one login of `option`.
pub fn login_slot(option: &BackendOption, label: &str) -> Slot {
  Slot { option_id: option.id.clone(), account_label: Some(label.to_string()) }
}

/// One login a run is placed on, with the reservation that holds its headroom while the run lives.
#[derive(Debug)]
pub struct Placement {
  pub account: ClaudeAccount,
  pub handle: Arc<ReservationHandle>,
  pub skipped: Vec<Skip>,
}

/// Why no login of an option can take a run now: the message the run ends with, the failure it is classified as, and
/// the earliest moment a login recovers.
#[derive(Debug)]
pub struct Exhaustion {
  pub message: String,
  pub failure: MemberFailure,
  pub recovers_at: Option<UtcDateTime>,
}

/// The selection a run's placement makes.
pub struct PlaceRequest<'a> {
  pub run_id: &'a str,
  pub keyed: bool,
  /// The logins the placement leaves out: the logins a relay already used.
  pub excluded: Vec<Slot>,
  /// The logins other running turns hold. The selection ranks them last among one option's logins.
  pub busy: BTreeSet<Slot>,
  /// Whether the placement keeps to the option's own logins, as a hot relay does.
  pub same_option: bool,
  pub now: UtcDateTime,
}

impl<'a> PlaceRequest<'a> {
  /// A placement of a run that leaves nothing out.
  pub fn new(run_id: &'a str, keyed: bool, now: UtcDateTime) -> Self {
    Self { run_id, keyed, excluded: Vec::new(), busy: BTreeSet::new(), same_option: false, now }
  }
}

/// Select a login of `option` for a run and reserve its headroom. `Err` carries the exhaustion a run ends with.
pub fn place(
  pool: &BackendPool,
  cfg: &CharlieBotConfig,
  option: &BackendOption,
  request: &PlaceRequest<'_>,
) -> anyhow::Result<Result<Placement, Exhaustion>> {
  let selector = pool.selector(cfg);
  let mut ctx = SelectionContext::new(request.now).with_keyed(request.keyed);
  ctx.excluded_slots = request.excluded.clone();
  ctx.busy = request.busy.clone();
  if request.same_option {
    ctx.same_option = Some(option.id.clone());
  }
  let selection = selector.select(&option.id, &ctx)?;
  let skipped = selection.skipped;
  match selection.choice {
    Some(choice) => {
      let account = account_of(cfg, &choice.slot)?;
      let handle = reserve(pool, cfg, &choice.slot, request.run_id, request.now)?;
      Ok(Ok(Placement { account, handle, skipped }))
    }
    None => {
      // The option's own state judges the exhaustion, so a login the request left out still counts: a relay that has
      // used every login reports the quota its logins hold, not an empty skip list. A keyed round judges token life
      // too.
      let judged = SelectionContext::new(request.now).with_keyed(request.keyed);
      let failure = match selector.member_reason_code(&option.id, &judged)? {
        Some(QUOTA_REASON_QUOTA_ERROR) => MemberFailure::Quota,
        Some(QUOTA_REASON_ACCESS_REFUSED) => MemberFailure::AccessRefused,
        Some(REASON_TOKEN_SHORT) => MemberFailure::TokenShort,
        _ => MemberFailure::Other,
      };
      Ok(Err(Exhaustion {
        message: selector.exhausted_message(&option.id, &judged)?,
        failure,
        recovers_at: selector.cooling_until(&option.id, &judged)?,
      }))
    }
  }
}

/// The login that `slot` names, as its configured account.
pub fn account_of(cfg: &CharlieBotConfig, slot: &Slot) -> anyhow::Result<ClaudeAccount> {
  let label = slot.account_label.as_deref().ok_or_else(|| anyhow!("slot {} names no login", slot.option_id))?;
  claude_accounts::account_by_label(cfg, Some(label))?
    .ok_or_else(|| anyhow!("login '{label}' is not in accounts.claude"))
}

/// Reserve the headroom a run takes on `slot`: its first quota bucket. The handle holds the reservation while it lives.
pub fn reserve(
  pool: &BackendPool,
  cfg: &CharlieBotConfig,
  slot: &Slot,
  run_id: &str,
  now: UtcDateTime,
) -> anyhow::Result<Arc<ReservationHandle>> {
  let bucket = pool
    .selector(cfg)
    .buckets(slot)?
    .into_iter()
    .next()
    .ok_or_else(|| anyhow!("login {:?} has no quota bucket", slot.account_label))?;
  Ok(pool.reservations().reserve(&bucket, run_id, now))
}

/// The hold a run that outlived a restart keeps on `label`: the login's first bucket, held by `run_id` at its reattach.
pub fn reattach(pool: &BackendPool, label: &str, run_id: &str, now: UtcDateTime) -> Arc<ReservationHandle> {
  pool.reservations().reattach_hold(&account_bucket(label, ALL_MODELS), run_id, now)
}

/// Hold the scope a rejection names out on `label` until the rejection's reset, or the default cooldown when it names
/// none.
pub fn record_rejection(
  pool: &BackendPool,
  cfg: &CharlieBotConfig,
  option: &BackendOption,
  label: &str,
  rejection: &Rejection,
  detail: &str,
  now: UtcDateTime,
) -> anyhow::Result<()> {
  pool.selector(cfg).record_failure(
    &login_slot(option, label),
    Some(&rejection.scope),
    CooldownReason::QuotaError,
    detail,
    rejection.resets_at,
    now,
  )?;
  Ok(())
}

/// Hold `label` out of every model after its authentication was refused, for the default cooldown.
pub fn record_auth_failure(
  pool: &BackendPool,
  cfg: &CharlieBotConfig,
  option: &BackendOption,
  label: &str,
  now: UtcDateTime,
) -> anyhow::Result<()> {
  pool.selector(cfg).record_failure(
    &login_slot(option, label),
    Some(ALL_MODELS),
    CooldownReason::AuthRefused,
    "authentication refused",
    None,
    now,
  )?;
  Ok(())
}

/// Whether the selection can take a login of `option` other than `current` at `now`. An empty `current` leaves none
/// out.
pub fn other_login_selectable(
  pool: &BackendPool,
  cfg: &CharlieBotConfig,
  option: &BackendOption,
  current: &str,
  now: UtcDateTime,
) -> anyhow::Result<bool> {
  let mut ctx = SelectionContext::new(now);
  ctx.same_option = Some(option.id.clone());
  ctx.excluded_slots = if current.is_empty() { Vec::new() } else { vec![login_slot(option, current)] };
  Ok(pool.selector(cfg).peek(&option.id, &ctx)?.choice.is_some())
}

/// The slots of the other logins of `option` than `label`: what a selection leaves out to judge `label` alone.
fn others_than(cfg: &CharlieBotConfig, option: &BackendOption, label: &str) -> anyhow::Result<Vec<Slot>> {
  Ok(
    claude_accounts::pool(cfg)?
      .into_iter()
      .filter(|account| account.label != label)
      .map(|account| login_slot(option, &account.label))
      .collect(),
  )
}

/// The moment `label` can take a run on `option` again: the earliest recovery of its skip when the other logins are
/// left out, or `None` when `label` is selectable at `now`.
pub fn login_recovery(
  pool: &BackendPool,
  cfg: &CharlieBotConfig,
  option: &BackendOption,
  label: &str,
  now: UtcDateTime,
) -> anyhow::Result<Option<UtcDateTime>> {
  let mut ctx = SelectionContext::new(now);
  ctx.same_option = Some(option.id.clone());
  ctx.excluded_slots = others_than(cfg, option, label)?;
  let selection = pool.selector(cfg).peek(&option.id, &ctx)?;
  Ok(
    selection
      .skipped
      .iter()
      .filter(|skip| skip.slot.account_label.as_deref() == Some(label))
      .filter_map(|skip| skip.recovers_at)
      .min(),
  )
}

/// Whether `current` is still selectable on `option` at `now`: it is the only login the selection can take once every
/// other login is left out.
fn selectable(
  pool: &BackendPool,
  cfg: &CharlieBotConfig,
  option: &BackendOption,
  current: &str,
  now: UtcDateTime,
) -> anyhow::Result<bool> {
  let mut ctx = SelectionContext::new(now);
  ctx.same_option = Some(option.id.clone());
  ctx.excluded_slots = others_than(cfg, option, current)?;
  let choice = pool.selector(cfg).peek(&option.id, &ctx)?.choice;
  Ok(choice.is_some_and(|choice| choice.slot.account_label.as_deref() == Some(current)))
}

/// The login a master turn runs on, and whether the turn starts cold (its prompt cache expired).
///
/// A resuming turn keeps its warm login while the login is selectable, under the warning line, and not held by another
/// running turn. Otherwise the turn takes the selection's pick, ranking the logins of the running turns last.
#[allow(clippy::too_many_arguments)]
pub fn choose_turn(
  pool: &BackendPool,
  cfg: &CharlieBotConfig,
  state: &ClaudeAccountState,
  option: &BackendOption,
  session_meta: &SessionMetadata,
  last_request_at: Option<UtcDateTime>,
  is_resuming: bool,
  running_turns: &[SessionMetadata],
  run_id: &str,
  now: UtcDateTime,
) -> anyhow::Result<Result<(Placement, bool), Exhaustion>> {
  let cold = claude_compaction::cache_expired(last_request_at, Some(now));
  let busy = running_turns
    .iter()
    .filter(|metadata| metadata.id != session_meta.id)
    .filter_map(claude_metadata::account_of)
    .map(|label| login_slot(option, &label))
    .collect::<BTreeSet<_>>();
  if let Some(current) = claude_metadata::account_of(session_meta)
    && is_resuming
    && !cold
    && !busy.contains(&login_slot(option, &current))
    && warm_under_line(state, option, &current, now)
    && selectable(pool, cfg, option, &current, now)?
  {
    let account = claude_accounts::account_by_label(cfg, Some(&current))?
      .ok_or_else(|| anyhow!("login '{current}' is not in accounts.claude"))?;
    let handle = reserve(pool, cfg, &login_slot(option, &current), run_id, now)?;
    return Ok(Ok((Placement { account, handle, skipped: Vec::new() }, cold)));
  }
  let request = PlaceRequest { busy, ..PlaceRequest::new(run_id, false, now) };
  Ok(place(pool, cfg, option, &request)?.map(|placement| (placement, cold)))
}

/// Whether `current`'s latest reading sits under the warning line, or no reading is held yet.
fn warm_under_line(state: &ClaudeAccountState, option: &BackendOption, current: &str, now: UtcDateTime) -> bool {
  claude_accounts::latest_reading(state, current, Some(&option.model), Some(now))
    .is_none_or(|reading| reading.utilization < claude_accounts::WARNING_UTILIZATION)
}
