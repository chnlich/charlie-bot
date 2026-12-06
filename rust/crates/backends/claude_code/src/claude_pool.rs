//! The Claude logins as the pool's slots. A run is placed on one login through the pool's `SlotSelector`, holds that
//! login's headroom in the reservation table while it lives, and records the login's rejections and refused
//! authentications in the quota ledger. Every choice of login goes through this module.

use std::collections::BTreeSet;
use std::sync::{Arc, OnceLock};

use anyhow::anyhow;
use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::quota_ledger::{CooldownReason, REASON_TOKEN_SHORT};
use charliebot_agents::slot_reservation::ReservationHandle;
use charliebot_agents::slot_scoring::Tier;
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
  /// The tier a warning relay prefers: a login of this tier when one is selectable, else the regular selection.
  pub preferred_tier: Option<Tier>,
  /// Whether the placement takes only a login that a usage reading has measured. A warning relay sets it.
  pub require_measured: bool,
  pub now: UtcDateTime,
}

impl<'a> PlaceRequest<'a> {
  /// A placement of a run that leaves nothing out.
  pub fn new(run_id: &'a str, keyed: bool, now: UtcDateTime) -> Self {
    Self {
      run_id,
      keyed,
      excluded: Vec::new(),
      busy: BTreeSet::new(),
      same_option: false,
      preferred_tier: None,
      require_measured: false,
      now,
    }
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
  ctx.require_measured = request.require_measured;
  if request.same_option {
    ctx.same_option = Some(option.id.clone());
  }
  // A preferred tier takes the login that holds it when one is selectable. Otherwise the regular selection takes over,
  // as a relay did before the tier preference.
  let selection = match request.preferred_tier {
    Some(tier) => {
      let preferred = selector.peek(&option.id, &ctx)?;
      if preferred.choice.as_ref().is_some_and(|choice| choice.tier == tier) {
        preferred
      } else {
        selector.select(&option.id, &ctx)?
      }
    }
    None => selector.select(&option.id, &ctx)?,
  };
  let skipped = selection.skipped;
  match selection.choice {
    Some(choice) => {
      let account = account_of(cfg, &choice.slot)?;
      let handle = reserve(pool, cfg, &choice.slot, request.run_id, request.now)?;
      Ok(Ok(Placement { account, handle, skipped }))
    }
    None => {
      // A used set can leave the placement empty while selectable logins remain. That ends no member availability.
      let mut judged = SelectionContext::new(request.now).with_keyed(request.keyed);
      judged.busy = request.busy.clone();
      judged.require_measured = request.require_measured;
      judged.same_option = request.same_option.then(|| option.id.clone());
      if selector.peek(&option.id, &judged)?.choice.is_some() {
        return Ok(Err(Exhaustion {
          message: format!("all selectable logins of option '{}' were already used by this turn", option.id),
          failure: MemberFailure::Other,
          recovers_at: None,
        }));
      }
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

/// The best tier among the unused logins of `option` at `now`, with the reservations the runs hold on them. A warning
/// relay's destination must be strictly below the line after those reservations. With `require_measured`, a login that
/// no usage reading has measured is no destination.
pub fn relay_destination_tier(
  pool: &BackendPool,
  cfg: &CharlieBotConfig,
  option: &BackendOption,
  used: &std::collections::HashSet<String>,
  now: UtcDateTime,
  require_measured: bool,
) -> anyhow::Result<Option<Tier>> {
  destination_tier(pool, cfg, option, used, now, false, require_measured)
}

/// The best tier among the unused logins of `option` at `now`, judged on raw headroom: the reservations the runs hold
/// do not count. The relay cap judges a destination this way, so a login that other runs reserve still counts as a
/// destination rather than as a quota fact. `require_measured` as in [`relay_destination_tier`].
pub fn raw_relay_destination_tier(
  pool: &BackendPool,
  cfg: &CharlieBotConfig,
  option: &BackendOption,
  used: &std::collections::HashSet<String>,
  now: UtcDateTime,
  require_measured: bool,
) -> anyhow::Result<Option<Tier>> {
  destination_tier(pool, cfg, option, used, now, true, require_measured)
}

fn destination_tier(
  pool: &BackendPool,
  cfg: &CharlieBotConfig,
  option: &BackendOption,
  used: &std::collections::HashSet<String>,
  now: UtcDateTime,
  ignore_reservations: bool,
  require_measured: bool,
) -> anyhow::Result<Option<Tier>> {
  let mut ctx = SelectionContext::new(now);
  ctx.same_option = Some(option.id.clone());
  ctx.excluded_slots = used.iter().map(|label| login_slot(option, label)).collect();
  ctx.ignore_reservations = ignore_reservations;
  ctx.require_measured = require_measured;
  Ok(pool.selector(cfg).peek(&option.id, &ctx)?.choice.map(|choice| choice.tier))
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

#[cfg(test)]
mod tests {
  use std::collections::HashSet;

  use charliebot_store::metadata::UtcDateTime;

  use super::*;

  #[test]
  fn exhausting_used_logins_is_not_a_quota_failure_when_selectable_logins_remain() {
    let root = tempfile::tempdir().unwrap();
    let labels = ["used-1", "used-2", "used-3", "used-4", "rejected-1", "rejected-2"];
    let directories = labels.iter().map(|label| root.path().join(label)).collect::<Vec<_>>();
    for directory in &directories {
      std::fs::create_dir_all(directory).unwrap();
      std::fs::write(
        directory.join(crate::login_dirs::CREDENTIALS_FILE),
        r#"{"claudeAiOauth":{"accessToken":"synthetic"}}"#,
      )
      .unwrap();
    }
    let accounts =
      labels.iter().zip(&directories).map(|(label, directory)| (*label, directory.as_path())).collect::<Vec<_>>();
    let fixture =
      crate::test_support::pool_fixture(&root.path().join("home"), &crate::test_support::claude_config(&accounts))
        .unwrap();
    let option = &fixture.cfg.backends.options[0];
    let now = UtcDateTime::now();
    let reset = UtcDateTime::from(now.into_inner() + time::Duration::hours(2));
    for label in ["rejected-1", "rejected-2"] {
      record_rejection(
        &fixture.pool,
        &fixture.cfg,
        option,
        label,
        &Rejection { scope: ALL_MODELS.to_string(), resets_at: Some(reset) },
        "rate limit rejected",
        now,
      )
      .unwrap();
    }
    let used = HashSet::from(["used-1", "used-2", "used-3", "used-4"]);
    let request = PlaceRequest {
      excluded: used.iter().map(|label| login_slot(option, label)).collect(),
      same_option: true,
      ..PlaceRequest::new("run", false, now)
    };

    let exhaustion = place(&fixture.pool, &fixture.cfg, option, &request).unwrap().unwrap_err();
    assert_eq!(exhaustion.failure, MemberFailure::Other);
    assert!(!exhaustion.failure.fails_over(), "used-set exhaustion does not trigger PAYG failover");
    assert_eq!(exhaustion.recovers_at, None);
    assert!(exhaustion.message.contains("already used by this turn"));
  }
}
