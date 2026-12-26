//! Record a run's member failure against the slot that actually ran it.
//!
//! The failing login identifies an account-backed slot: the one the run names, else the option's only login, since
//! only a driver that moves runs between logins names one. Recording that slot leaves other logins eligible and shares
//! account-wide quota through the provider's bucket mapping.

use anyhow::anyhow;
use charliebot_core::config::PoolBilling;
use charliebot_core::logging::AGENTS_LOG_TARGET;
use charliebot_core::slot::Slot;
use charliebot_store::metadata::{SessionMetadata, UtcDateTime};

use crate::model_pool;
use crate::quota_ledger::{CooldownReason, LedgerEntry};
use crate::slot_selector::{SlotSelector, UNREADABLE_EVENT, cause_class};
use crate::temporary_unavailable::is_temporary_unavailable_error;

/// Record `reason` against one already selected slot.
pub fn record_slot_failure(
  selector: &SlotSelector<'_>,
  slot: &Slot,
  reason: &str,
  detail: &str,
  resets_at: Option<UtcDateTime>,
  now: UtcDateTime,
) -> anyhow::Result<Option<LedgerEntry>> {
  let reason = CooldownReason::from_event_reason(reason)
    .ok_or_else(|| anyhow!("failure reason '{reason}' names no cooldown reason"))?;
  selector.record_failure(slot, None, reason, detail, resets_at, now)
}

/// Record `reason` on the slot `session` ran as `backend_id`.
#[allow(clippy::too_many_arguments)]
pub fn record_session_failure(
  selector: &SlotSelector<'_>,
  session: &SessionMetadata,
  backend_id: &str,
  account_label: Option<&str>,
  reason: &str,
  detail: &str,
  resets_at: Option<UtcDateTime>,
  now: UtcDateTime,
) -> anyhow::Result<Option<LedgerEntry>> {
  let option = selector
    .config()
    .get_backend_option(backend_id)
    .ok_or_else(|| anyhow!("backend '{backend_id}' names no backends.options entry"))?;
  // A login list that cannot be read leaves the failure nothing to hold: the member is not selectable while its
  // account state is unreadable, and the read is logged where it failed.
  let accounts = match selector.provider_of(option) {
    Some(provider) => match provider.accounts_for_option(selector.config(), option) {
      Ok(accounts) => Some(accounts),
      Err(error) => {
        tracing::error!(
          target: AGENTS_LOG_TARGET,
          option = %backend_id,
          error = "login list unreadable",
          cause = %cause_class(&error),
          "{UNREADABLE_EVENT}"
        );
        None
      }
    },
    None => None,
  };
  let account_backed = accounts.as_ref().is_some_and(|accounts| {
    !accounts.is_empty() || option.billing == Some(PoolBilling::Subscription)
  });
  let failed = if account_backed {
    // A temporary failure says nothing about the login's quota, so it gets no login it did not name.
    let only_login = accounts
      .filter(|accounts| accounts.len() == 1 && !is_temporary_unavailable_error(detail))
      .and_then(|mut accounts| accounts.pop())
      .map(|account| account.label);
    Slot {
      option_id: backend_id.to_string(),
      account_label: account_label.map(str::to_string).or(only_login),
    }
  } else {
    model_pool::slot_for_session_member(selector, selector.config(), session, backend_id)?
  };
  record_slot_failure(selector, &failed, reason, detail, resets_at, now)
}
