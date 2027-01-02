//! The Claude logins as the pool's slots. A run is placed on one login through the pool's `SlotSelector`, holds that
//! login's headroom in the reservation table while it lives, and records the login's rejections and refused
//! authentications in the quota ledger. Every choice of login goes through this module.

use std::collections::{BTreeSet, HashSet};
use std::sync::{Arc, OnceLock};

use anyhow::anyhow;
use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::quota_ledger::{CooldownReason, REASON_TOKEN_SHORT};
use charliebot_agents::slot_reservation::{ReservationHandle, ReservationTable, session_hold_key};
use charliebot_agents::slot_scoring::Tier;
use charliebot_agents::slot_selector::{SelectionContext, Skip};
use charliebot_core::accounts::ClaudeAccount;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::event_types::{QUOTA_REASON_ACCESS_REFUSED, QUOTA_REASON_QUOTA_ERROR};
use charliebot_core::slot::{QuotaBucketKey, Slot};
use charliebot_services::account_usage::ALL_MODELS;
use charliebot_services::backend::MemberFailure;
use charliebot_store::metadata::{SessionMetadata, UtcDateTime};

use crate::drivers::claude_code::claude_accounts::{self, ClaudeAccountState, Rejection};
use crate::drivers::claude_code::login_windows::account_bucket;
use crate::drivers::claude_code::{claude_compaction, claude_metadata};

/// The pool a Claude lifecycle places its runs through. The startup step binds it once the owners exist.
pub type BoundPool = Arc<OnceLock<Arc<BackendPool>>>;

/// The bound pool, or the refusal that a launch before the startup step bound it raises.
pub fn bound(cell: &BoundPool) -> anyhow::Result<Arc<BackendPool>> {
  cell.get().cloned().ok_or_else(|| {
    anyhow!("the backend pool is not bound: the startup step binds it before a Claude launch")
  })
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
  /// Whether the placement keeps to the option's own logins, as a hot relay does.
  pub same_option: bool,
  /// The tier a warning relay prefers: a login of this tier when one is selectable, else the regular selection.
  pub preferred_tier: Option<Tier>,
  /// Whether the placement takes only a login that a usage reading has measured. A warning relay sets it.
  pub require_measured: bool,
  /// The key of the pending hold that the placement's dispatch wrote, which the launch promotes into the run's handle.
  /// `None` for a placement that no dispatch keyed, so it promotes no pending hold.
  pub pending_hold_key: Option<String>,
  pub now: UtcDateTime,
}

impl<'a> PlaceRequest<'a> {
  /// A placement of a run that leaves nothing out.
  pub fn new(run_id: &'a str, keyed: bool, now: UtcDateTime) -> Self {
    Self {
      run_id,
      keyed,
      excluded: Vec::new(),
      same_option: false,
      preferred_tier: None,
      require_measured: false,
      pending_hold_key: None,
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
  // The run already has `option`: this selection places it on a login.
  let mut ctx =
    SelectionContext::new(request.now).with_keyed(request.keyed).admitting_manager_turns_only(true);
  ctx.excluded_slots = request.excluded.clone();
  ctx.require_measured = request.require_measured;
  ctx.pending_hold_key = request.pending_hold_key.clone();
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
      let handle = reserve(
        pool,
        cfg,
        &choice.slot,
        request.run_id,
        request.keyed,
        request.pending_hold_key.as_deref(),
        request.now,
      )?;
      Ok(Ok(Placement { account, handle, skipped }))
    }
    None => {
      // A used set can leave the placement empty while non-overage logins remain. That ends no member availability.
      let mut judged = SelectionContext::new(request.now)
        .with_keyed(request.keyed)
        .admitting_manager_turns_only(true);
      judged.require_measured = request.require_measured;
      judged.same_option = request.same_option.then(|| option.id.clone());
      let judged_selection = selector.peek(&option.id, &judged)?;
      if let Some(choice) = judged_selection.choice {
        if choice.billing == option.billing {
          return Ok(Err(Exhaustion {
            message: format!(
              "all selectable logins of option '{}' were already used by this turn",
              option.id
            ),
            failure: MemberFailure::Other,
            recovers_at: None,
          }));
        }
        // Only overage logins remain selectable and this turn already used them, so subscription headroom is gone.
        let recovers_at = judged_selection
          .skipped
          .iter()
          .filter_map(|skip| skip.recovers_at)
          .chain(choice.resets_at)
          .min();
        return Ok(Err(Exhaustion {
          message: format!(
            "all overage logins of option '{}' were already used by this turn",
            option.id
          ),
          failure: MemberFailure::Quota,
          recovers_at,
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
  let label = slot
    .account_label
    .as_deref()
    .ok_or_else(|| anyhow!("slot {} names no login", slot.option_id))?;
  claude_accounts::account_by_label(cfg, Some(label))?
    .ok_or_else(|| anyhow!("login '{label}' is not in accounts.claude"))
}

/// Reserve the headroom a run takes on `slot`: its first quota bucket. The handle holds the
/// reservation while it lives, and `keyed` marks a keyed round, whose login a renewal leaves alone
/// while the round lives. The pending hold of `pending_hold_key`, when one is named, is promoted
/// into that handle.
pub fn reserve(
  pool: &BackendPool,
  cfg: &CharlieBotConfig,
  slot: &Slot,
  run_id: &str,
  keyed: bool,
  pending_hold_key: Option<&str>,
  now: UtcDateTime,
) -> anyhow::Result<Arc<ReservationHandle>> {
  let bucket = pool
    .selector(cfg)
    .buckets(slot)?
    .into_iter()
    .next()
    .ok_or_else(|| anyhow!("login {:?} has no quota bucket", slot.account_label))?;
  Ok(pool.reservations().reserve_promoting(&bucket, run_id, keyed, pending_hold_key, now))
}

/// The hold a run that outlived a restart keeps on `label`: the login's first bucket, held by `run_id` at its reattach.
pub fn reattach(
  pool: &BackendPool,
  label: &str,
  run_id: &str,
  keyed: bool,
  now: UtcDateTime,
) -> Arc<ReservationHandle> {
  pool.reservations().reattach_hold(&account_bucket(label, ALL_MODELS), run_id, keyed, now)
}

/// The logins that a live keyed round uses, read from the pool's reservation table. A login's first
/// bucket is its account bucket, so each live keyed handle names its login. A keyed handle on a
/// bucket that names no login is an error.
pub fn keyed_logins_in_use(reservations: &ReservationTable) -> anyhow::Result<BTreeSet<String>> {
  reservations
    .live_keyed_buckets()
    .into_iter()
    .map(|bucket| match bucket {
      QuotaBucketKey::Account { account, .. } => Ok(account),
      _ => Err(anyhow!("a keyed round holds a bucket that names no login")),
    })
    .collect()
}

/// Hold the scope a rejection names out on `label` until the rejection's reset, or the default cooldown when it names
/// none. A rejection the run keeps on overage holds the login as a quota error that this process marks as
/// pay-as-you-go.
pub fn record_rejection(
  pool: &BackendPool,
  cfg: &CharlieBotConfig,
  option: &BackendOption,
  label: &str,
  rejection: &Rejection,
  detail: &str,
  now: UtcDateTime,
) -> anyhow::Result<()> {
  let slot = login_slot(option, label);
  let selector = pool.selector(cfg);
  if rejection.overage {
    selector.record_overage_failure(
      &slot,
      Some(&rejection.scope),
      detail,
      rejection.resets_at,
      now,
    )?;
  } else {
    selector.record_failure(
      &slot,
      Some(&rejection.scope),
      CooldownReason::QuotaError,
      detail,
      rejection.resets_at,
      now,
    )?;
  }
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
  used: &HashSet<String>,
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
  used: &HashSet<String>,
  now: UtcDateTime,
  require_measured: bool,
) -> anyhow::Result<Option<Tier>> {
  destination_tier(pool, cfg, option, used, now, true, require_measured)
}

fn destination_tier(
  pool: &BackendPool,
  cfg: &CharlieBotConfig,
  option: &BackendOption,
  used: &HashSet<String>,
  now: UtcDateTime,
  ignore_reservations: bool,
  require_measured: bool,
) -> anyhow::Result<Option<Tier>> {
  let mut ctx = SelectionContext::new(now).admitting_manager_turns_only(true);
  ctx.same_option = Some(option.id.clone());
  ctx.excluded_slots = used.iter().map(|label| login_slot(option, label)).collect();
  ctx.ignore_reservations = ignore_reservations;
  ctx.require_measured = require_measured;
  Ok(pool.selector(cfg).peek(&option.id, &ctx)?.choice.map(|choice| choice.tier))
}

/// The slots of the other logins of `option` than `label`: what a selection leaves out to judge `label` alone.
fn others_than(
  cfg: &CharlieBotConfig,
  option: &BackendOption,
  label: &str,
) -> anyhow::Result<Vec<Slot>> {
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
  let mut ctx = SelectionContext::new(now).admitting_manager_turns_only(true);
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
  let mut ctx = SelectionContext::new(now).admitting_manager_turns_only(true);
  ctx.same_option = Some(option.id.clone());
  ctx.excluded_slots = others_than(cfg, option, current)?;
  let choice = pool.selector(cfg).peek(&option.id, &ctx)?.choice;
  Ok(choice.is_some_and(|choice| {
    choice.slot.account_label.as_deref() == Some(current) && choice.billing == option.billing
  }))
}

/// The login a master turn runs on, and whether the turn starts cold (its prompt cache expired).
///
/// The stay rule: a warm continuation turn, which resumes a conversation whose prompt cache has not expired, keeps its
/// current login while the selection can still take that login and its latest reading is under the warning line, or no
/// reading is held yet. Another running turn on the login does not move the turn. A login that the selection cannot
/// take now (cooling down after a quota rejection or a refused authentication, or without headroom) or whose reading is
/// at the warning line gives way to the selection's pick. Every other turn takes the selection's pick.
#[allow(clippy::too_many_arguments)]
pub fn choose_turn(
  pool: &BackendPool,
  cfg: &CharlieBotConfig,
  state: &ClaudeAccountState,
  option: &BackendOption,
  session_meta: &SessionMetadata,
  last_request_at: Option<UtcDateTime>,
  is_resuming: bool,
  run_id: &str,
  now: UtcDateTime,
) -> anyhow::Result<Result<(Placement, bool), Exhaustion>> {
  let cold = claude_compaction::cache_expired(last_request_at, Some(now));
  if let Some(current) = claude_metadata::account_of(session_meta)
    && is_resuming
    && !cold
    && warm_under_line(state, option, &current, now)
    && selectable(pool, cfg, option, &current, now)?
  {
    let account = claude_accounts::account_by_label(cfg, Some(&current))?
      .ok_or_else(|| anyhow!("login '{current}' is not in accounts.claude"))?;
    // A master turn is never a keyed round, so its stay holds its login without the keyed mark.
    let handle = reserve(pool, cfg, &login_slot(option, &current), run_id, false, None, now)?;
    return Ok(Ok((Placement { account, handle, skipped: Vec::new() }, cold)));
  }
  // A cold turn launches the dispatch its session made, so the launch promotes the session's pending hold.
  let request = PlaceRequest {
    pending_hold_key: Some(session_hold_key(&session_meta.id)),
    ..PlaceRequest::new(run_id, false, now)
  };
  Ok(place(pool, cfg, option, &request)?.map(|placement| (placement, cold)))
}

/// Whether `current`'s latest reading sits under the warning line, or no reading is held yet.
fn warm_under_line(
  state: &ClaudeAccountState,
  option: &BackendOption,
  current: &str,
  now: UtcDateTime,
) -> bool {
  claude_accounts::latest_reading(state, current, Some(&option.model), Some(now))
    .is_none_or(|reading| reading.utilization < claude_accounts::WARNING_UTILIZATION)
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;
  use crate::drivers::claude_code::test_support::{claude_config, pool_fixture};

  #[test]
  fn a_login_at_the_warning_line_is_not_warm_under_the_line() {
    let root = tempfile::tempdir().unwrap();
    let a = root.path().join("a");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::write(
      a.join(crate::drivers::claude_code::login_dirs::CREDENTIALS_FILE),
      r#"{"claudeAiOauth":{"accessToken":"synthetic"}}"#,
    )
    .unwrap();
    let fixture = pool_fixture(&root.path().join("home"), &claude_config(&[("a", &a)])).unwrap();
    let option = fixture.cfg.backends.options[0].clone();
    let now = UtcDateTime::parse("2025-01-01T12:00:00Z").unwrap();
    assert!(warm_under_line(&fixture.state, &option, "a", now), "no reading is held yet");

    claude_accounts::observe_rate_limit(
      &fixture.state,
      "a",
      &json!({"unifiedWindows": {"five_hour": {"utilization": claude_accounts::WARNING_UTILIZATION}}}),
      Some(now),
    );

    assert!(
      !warm_under_line(&fixture.state, &option, "a", now),
      "a reading at the line is past it"
    );
  }

  #[test]
  fn a_rejection_on_overage_marks_its_hold_as_overage_and_a_plain_rejection_does_not() {
    let now = UtcDateTime::parse("2025-01-01T12:00:00Z").unwrap();
    let resets_at = UtcDateTime::parse("2025-01-01T14:00:00Z").unwrap();
    let held_after_rejection = |overage: bool| {
      let root = tempfile::tempdir().unwrap();
      let a = root.path().join("a");
      std::fs::create_dir_all(&a).unwrap();
      std::fs::write(
        a.join(crate::drivers::claude_code::login_dirs::CREDENTIALS_FILE),
        r#"{"claudeAiOauth":{"accessToken":"synthetic"}}"#,
      )
      .unwrap();
      let fixture = pool_fixture(&root.path().join("home"), &claude_config(&[("a", &a)])).unwrap();
      let option = fixture.cfg.backends.options[0].clone();
      let rejection =
        Rejection { scope: ALL_MODELS.to_string(), resets_at: Some(resets_at), overage };
      record_rejection(&fixture.pool, &fixture.cfg, &option, "a", &rejection, "rate limit", now)
        .unwrap();
      let ledger = fixture.pool.ledger();
      let key = account_bucket("a", ALL_MODELS);
      let entry = ledger.active(&key, now).unwrap()?;
      Some((entry.reason, ledger.is_overage(&key, &entry)))
    };
    assert_eq!(held_after_rejection(true), Some((CooldownReason::QuotaError, true)));
    assert_eq!(held_after_rejection(false), Some((CooldownReason::QuotaError, false)));
  }

  #[test]
  fn an_overage_login_is_not_kept_warm_and_its_exhausted_relay_counts_as_quota() {
    let root = tempfile::tempdir().unwrap();
    let a = root.path().join("a");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::write(
      a.join(crate::drivers::claude_code::login_dirs::CREDENTIALS_FILE),
      r#"{"claudeAiOauth":{"accessToken":"synthetic"}}"#,
    )
    .unwrap();
    let fixture = pool_fixture(&root.path().join("home"), &claude_config(&[("a", &a)])).unwrap();
    let option = fixture.cfg.backends.options[0].clone();
    let now = UtcDateTime::parse("2025-01-01T12:00:00Z").unwrap();
    let resets_at = UtcDateTime::parse("2025-01-01T14:00:00Z").unwrap();

    assert!(selectable(&fixture.pool, &fixture.cfg, &option, "a", now).unwrap());
    let excluded_healthy = PlaceRequest {
      excluded: vec![login_slot(&option, "a")],
      ..PlaceRequest::new("run-healthy", false, now)
    };
    let healthy_exhaustion =
      place(&fixture.pool, &fixture.cfg, &option, &excluded_healthy).unwrap().unwrap_err();
    assert_eq!(healthy_exhaustion.failure, MemberFailure::Other);
    assert_eq!(healthy_exhaustion.recovers_at, None);

    let rejection =
      Rejection { scope: ALL_MODELS.to_string(), resets_at: Some(resets_at), overage: true };
    record_rejection(&fixture.pool, &fixture.cfg, &option, "a", &rejection, "rate limit", now)
      .unwrap();

    assert!(
      !selectable(&fixture.pool, &fixture.cfg, &option, "a", now).unwrap(),
      "an overage login bills as pay-as-you-go so a warm turn does not stay on it as subscription"
    );
    let excluded_overage = PlaceRequest {
      excluded: vec![login_slot(&option, "a")],
      ..PlaceRequest::new("run-overage", false, now)
    };
    let overage_exhaustion =
      place(&fixture.pool, &fixture.cfg, &option, &excluded_overage).unwrap().unwrap_err();
    assert_eq!(overage_exhaustion.failure, MemberFailure::Quota);
    assert_eq!(overage_exhaustion.recovers_at, Some(resets_at));
  }
}
