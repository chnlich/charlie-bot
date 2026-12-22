//! The switch a pool makes when the member a run ran on failed: a spent quota, a refused access, or a token shortage.
//!
//! Every pool switch goes through [`switch_member`]. The failed member's own bucket is held out with the failure's
//! reason when the failure has one. A login-backed member's failed login is held by the run that failed on it, so the
//! member's own bucket constrains only an option with no login. A token shortage records nothing out, and the caller
//! keeps that member off the pool's next pick. The selector picks the next member. The switch record is persisted in
//! the session that owns the switch, and a pool session's current member moves. The caller registers the retry run on
//! the chosen member. The retry's switch note is built when it launches, from the same `handoff` assembly every retry
//! uses.

use anyhow::anyhow;
use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::model_pool::{self, MemberChange};
use charliebot_agents::quota_ledger::{
  CooldownReason, REASON_TOKEN_SHORT, switch_cause, switch_recovery_label,
};
use charliebot_agents::slot_reservation::session_hold_key;
use charliebot_agents::slot_selector::{SelectionContext, SwitchMode, format_minutes, log_switch};
use charliebot_core::slot::Slot;
use charliebot_services::hooks::FeatureContext;
use charliebot_services::sequence::QuotaFailure;
use charliebot_store::metadata::{SessionMetadata, UtcDateTime};
use charliebot_store::run_records::RunKind;

use crate::handoff::{self, HandoffSource};

/// The outcome of one worker or cron switch.
#[derive(Debug, PartialEq)]
pub enum MemberSwitch {
  /// The retry runs on `member`, the next selectable member.
  Moved { member: String },
  /// No member is selectable; the message lists every member and why it is out.
  Exhausted(String),
}

/// Move the work of `pool_id` off `from`, whose member failure ended on `failure`.
///
/// `pool_id` is the `backends.pools` entry the run's member was selected from. `session` is the session whose chat
/// records the switch and, when its backend is that pool, whose `pool_member` moves. A verify or cold-read session
/// leaves the initiating session's current member out, as its first selection does. `source` is the failed run: the
/// handoff note reads its history. `left` are the members the failover chain already left, `from` among them; a
/// token shortage records none of them out, so the chain is what keeps them out of this selection.
#[allow(clippy::too_many_arguments)]
pub async fn switch_member(
  features: &FeatureContext,
  pool: &BackendPool,
  pool_id: &str,
  session: &SessionMetadata,
  source: HandoffSource<'_>,
  from: &str,
  failure: &QuotaFailure,
  left: &[String],
) -> anyhow::Result<MemberSwitch> {
  let cfg = features.config.get()?;
  let selector = pool.selector(&cfg);
  let now = UtcDateTime::now();
  let member_slot = Slot { option_id: from.to_string(), account_label: None };
  let failed = model_pool::slot_for_session_member(&selector, &cfg, session, from)?;
  // A member with a login that can still run is not out: the failed login holds its own rejection, so the member keeps
  // its place. The selector records no option row for an account-backed member.
  let own_login_runs = selector
    .peek(from, &SelectionContext::new(now))?
    .choice
    .is_some_and(|choice| choice.slot.account_label.is_some());
  let held = match failure.reason.as_deref() {
    Some(reason) if !own_login_runs => {
      let reason = CooldownReason::from_event_reason(reason)
        .ok_or_else(|| anyhow!("failure reason '{reason}' names no cooldown reason"))?;
      // An explicit reset governs the row. Without one, the row runs to the member's earliest login recovery, which the
      // login rejections already hold; a member with no login keeps the default cooldown.
      let resets_at = match failure.resets_at {
        Some(at) => Some(at),
        None => selector.cooling_until(from, &SelectionContext::new(now))?,
      };
      selector
        .record_failure(&member_slot, None, reason, &failure.message, resets_at, now)?
        .map(|entry| entry.out_until)
        .or(resets_at)
    }
    _ => None,
  };
  let needs_image_reads = source.run().kind == RunKind::Review;
  let mut ctx = model_pool::session_selection(session, now).with_image_reads(needs_image_reads);
  let excluded = crate::spawner_backends::switch_exclusions(&cfg, &features.store, session).await?;
  ctx.excluded_options.extend(excluded.iter().cloned());
  ctx.excluded_options.extend(left.iter().cloned());
  ctx.pending_hold_key = Some(session_hold_key(&session.id));
  let selection = selector.select(pool_id, &ctx)?;
  let Some(choice) = selection.choice else {
    return Ok(MemberSwitch::Exhausted(selector.exhausted_message(
      pool_id,
      &model_pool::session_selection(session, now).with_image_reads(needs_image_reads),
    )?));
  };
  let reason_code = failure.reason.as_deref().unwrap_or(REASON_TOKEN_SHORT);
  let (recovers_at, recovery) = match held {
    Some(until) => {
      let recovers_at = format_minutes(until);
      let recovery = format!(", {} {recovers_at}", switch_recovery_label(reason_code));
      (Some(recovers_at), recovery)
    }
    None => (None, String::new()),
  };
  let reason = format!(
    "pool '{pool_id}' switched from {from} to {}: {}{recovery}",
    choice.option.id,
    switch_cause(reason_code),
  );
  let handoff = handoff::handoff(features, session, source, &reason)?;
  log_switch(Some(&failed), &choice.slot, SwitchMode::Handoff, reason_code, &selection.skipped);
  let change = MemberChange {
    pool: pool_id.to_string(),
    from: from.to_string(),
    to: choice.option.id.clone(),
    reason: reason_code.to_string(),
    recovers_at,
    summary: Some(handoff.summary),
  };
  features.store.persist_and_broadcast(&session.id, change.event()).await?;
  if session.backend == pool_id && cfg.backends.pool(&session.backend).is_some() {
    model_pool::set_current_member(features, &session.id, &choice.option.id).await?;
  }
  Ok(MemberSwitch::Moved { member: choice.option.id })
}
