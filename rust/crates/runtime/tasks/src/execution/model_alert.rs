//! A session route reports each active login or quota failure once across restarts.

use std::fs;
use std::sync::{Mutex, PoisonError};

use anyhow::Context;
use charliebot_agents::slot_selector::{
  REASON_CREDENTIALS_ABSENT, REASON_UNREADABLE, Selection, Skip,
};
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types;
use charliebot_core::fsutil;
use charliebot_core::home;
use charliebot_core::slot::Slot;
use charliebot_store::metadata::UtcDateTime;
use serde::{Deserialize, Serialize};
use time::Duration;

use super::model::TaskExecutionAdapter;
use super::quota_fallback::{TurnState, is_own, label, time_text};

/// The least time between two send attempts of one cause, so a failing sender is tried again at most this often.
const RETRY_AFTER: Duration = Duration::minutes(10);

/// Concurrent dispatches share the read and update lock. Sending happens after the lock is released.
static ALERT_LOCK: Mutex<()> = Mutex::new(());

/// One backend a route or a turn start asked, and what its selection found.
pub(super) type Asked<'a> = (&'a str, &'a Selection);

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Alert {
  Access { slot: Slot, reason: String },
  Quota { pool: String },
}

/// One recorded cause and what the owner was sent for it.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct AlertRecord {
  alert: Alert,
  /// The owner got this cause's message. An attempted send that failed leaves this false, so a later turn retries.
  told: bool,
  /// When the last send was attempted, told or not: the retry of an untold cause waits `RETRY_AFTER` past it.
  attempted_at: UtcDateTime,
}

impl TaskExecutionAdapter {
  /// Note what the asked backend answered at `now`: send the owner one message for each cause that is out and not
  /// recorded, and drop the recorded causes that recovered.
  pub(super) async fn note_backends(
    &self,
    now: UtcDateTime,
    asked: &[Asked<'_>],
    state: TurnState,
  ) {
    let retry_from = now.into_inner() - RETRY_AFTER;
    let due = self.update_alerts(|cfg, active| {
      let mut fresh = causes(cfg, asked, &state);
      active.retain(|record| {
        !recovered(cfg, &record.alert, asked)
          || fresh.iter().any(|(new, _)| same_cause(cfg, &record.alert, new))
      });
      fresh.retain(|(alert, _)| {
        match active.iter_mut().find(|record| same_cause(cfg, &record.alert, alert)) {
          // Told already, or the last attempt is still inside the retry window.
          Some(record) if record.told || record.attempted_at.into_inner() > retry_from => {
            return false;
          }
          Some(record) => record.attempted_at = now,
          None => active.push(AlertRecord { alert: alert.clone(), told: false, attempted_at: now }),
        }
        true
      });
      fresh
    });
    for (alert, text) in due {
      let sent = async { self.features.hooks.owner_dm_sender()?(&self.features, &text).await };
      match sent.await {
        Ok(ts) => {
          tracing::info!(target: "charliebot_tasks", ts = %ts, "model_alert_dm_sent");
          self.update_alerts(|cfg, active| mark_sent(cfg, active, &alert, now));
        }
        Err(error) => {
          tracing::warn!(target: "charliebot_tasks", error = %error, "model_alert_dm_failed");
        }
      }
    }
  }

  /// A run on `backend` succeeded, so its login is no longer refused. This is the only proof: a refusal's cooldown
  /// ends by time alone, and the login is then selectable whether or not it works.
  pub(super) fn note_answered(&self, backend: &str) {
    // Another option on the same login is not proof: a free model can answer where a paid one is refused.
    self.update_alerts(|_, active| {
      active.retain(|record| {
        !matches!(&record.alert, Alert::Access { slot, reason }
          if reason == event_types::QUOTA_REASON_ACCESS_REFUSED && slot.option_id == backend)
      });
    });
  }

  /// Apply `change` to the recorded causes under the lock. A failure is logged and gives the default, since a notice
  /// never changes the turn's outcome.
  fn update_alerts<T: Default>(
    &self,
    change: impl FnOnce(&CharlieBotConfig, &mut Vec<AlertRecord>) -> T,
  ) -> T {
    let update = || {
      let cfg = self.features.config.get()?;
      let state_dir = home::state_dir(&cfg.charliebot_home);
      let path = state_dir.join("model_alerts.json");
      // The lock guards the file alone, so a panic under it leaves nothing half-done in memory.
      let _guard = ALERT_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
      let mut active: Vec<AlertRecord> = if fs::exists(&path)? {
        serde_json::from_slice(&fs::read(&path)?)
          .with_context(|| format!("reading {}", path.display()))?
      } else {
        Vec::new()
      };
      let before = active.clone();
      let changed = change(&cfg, &mut active);
      if active != before {
        fs::create_dir_all(&state_dir)?;
        fsutil::atomic_write_text_synced(&path, &serde_json::to_string(&active)?)?;
      }
      anyhow::Ok(changed)
    };
    update().unwrap_or_else(|error| {
      tracing::warn!(target: "charliebot_tasks", error = %format!("{error:#}"), "model_alert_failed");
      T::default()
    })
  }
}

/// Mark `sent` told, on the record as it stands now: another note may have dropped or replaced it while the send ran.
fn mark_sent(cfg: &CharlieBotConfig, active: &mut [AlertRecord], sent: &Alert, at: UtcDateTime) {
  for record in active {
    record.told |= record.attempted_at == at && same_cause(cfg, &record.alert, sent);
  }
}

/// The causes that are out now, each with the message that states it. A quota cause needs the turn to run nowhere,
/// with every member of every backend that was asked out of quota.
fn causes(cfg: &CharlieBotConfig, asked: &[Asked<'_>], state: &TurnState) -> Vec<(Alert, String)> {
  // The words that tell the owner what the turn does now. A running turn names no backend: an alert is built for
  // a backend whose selection took nothing, so claiming the turn runs on it would be wrong.
  let turn = match state {
    TurnState::Runs => String::new(),
    TurnState::Waits { resume_at, waiting } => {
      let sessions = match waiting {
        1 => "1 session waits".to_string(),
        count => format!("{count} sessions wait"),
      };
      format!("{sessions} for a model. The next attempt is at {}.", time_text(*resume_at))
    }
    TurnState::Failed => "The session does not start.".to_string(),
  };
  // The sentence joins the alert's text with one space; empty adds none.
  let turn = if turn.is_empty() { turn } else { format!(" {turn}") };
  let page = match cfg.server.public_url.as_deref() {
    Some(url) => format!(" ({}/host-auth)", url.trim_end_matches('/')),
    None => String::new(),
  };
  let mut causes = Vec::new();
  for (_, selection) in asked.iter().filter(|(_, selection)| selection.choice.is_none()) {
    for skip in &selection.skipped {
      let Some(reason) = access_reason(skip) else { continue };
      let label = label(cfg, &skip.slot.option_id);
      let login = match &skip.slot.account_label {
        Some(login) => format!("login {login:?}"),
        None => "the model".to_string(),
      };
      let text = format!(
        "CharlieBot: a session cannot start on {label}: {login} {reason}.{turn} \
         Log in again on the /host-auth page{page}."
      );
      causes.push((Alert::Access { slot: skip.slot.clone(), reason: skip.code.to_string() }, text));
    }
  }
  let out_of_quota = |(_, selection): &Asked<'_>| {
    selection.choice.is_none()
      && selection.skipped.iter().all(|skip| skip.code == event_types::QUOTA_REASON_QUOTA_ERROR)
  };
  if matches!(state, TurnState::Waits { .. })
    && asked.iter().all(out_of_quota)
    && let Some((pool, _)) = asked.last()
  {
    let pools =
      asked.iter().map(|(backend, _)| label(cfg, backend)).collect::<Vec<_>>().join(" and ");
    let verb = if asked.len() == 1 { "is" } else { "are" };
    let until = asked
      .iter()
      .flat_map(|(_, selection)| &selection.skipped)
      .filter_map(|skip| skip.recovers_at)
      .min();
    let recovery = until.map_or_else(
      || "No recovery time is known.".to_string(),
      |at| format!("Wait until {} for the first available model.", time_text(at)),
    );
    let text =
      format!("CharlieBot: a session cannot start: {pools} {verb} out of quota. {recovery}{turn}");
    causes.push((Alert::Quota { pool: pool.to_string() }, text));
  }
  causes
}

/// The words after the login for a slot that cannot serve, or `None` for a skip that is not an access cause.
fn access_reason(skip: &Skip) -> Option<&'static str> {
  match skip.code {
    REASON_CREDENTIALS_ABSENT => Some("has missing or unreadable credentials"),
    event_types::QUOTA_REASON_ACCESS_REFUSED => Some("was refused"),
    REASON_UNREADABLE => Some("cannot be read"),
    _ => None,
  }
}

fn same_cause(cfg: &CharlieBotConfig, a: &Alert, b: &Alert) -> bool {
  match (a, b) {
    (Alert::Access { slot: x, reason: r }, Alert::Access { slot: y, reason: s }) => {
      r == s && same_login(cfg, x, y)
    }
    _ => a == b,
  }
}

fn same_login(cfg: &CharlieBotConfig, x: &Slot, y: &Slot) -> bool {
  let kind =
    |slot: &Slot| cfg.get_backend_option(&slot.option_id).map(|option| &option.backend_type);
  x == y || (x.account_label.is_some() && x.account_label == y.account_label && kind(x) == kind(y))
}

/// Whether what one of the asked backends answered shows that the cause of `alert` is gone.
fn recovered(cfg: &CharlieBotConfig, alert: &Alert, asked: &[Asked<'_>]) -> bool {
  asked.iter().any(|(backend, Selection { choice, skipped })| {
    let (slot, reason) = match alert {
      Alert::Quota { pool } => return pool == backend && choice.is_some(),
      Alert::Access { slot, reason } => (slot, reason),
    };
    // Being selectable says nothing about a refused login (`note_answered`).
    let chosen = choice.as_ref().filter(|_| reason != event_types::QUOTA_REASON_ACCESS_REFUSED);
    if chosen.is_some_and(|chosen| same_login(cfg, slot, &chosen.slot)) {
      return true;
    }
    if let Some(skip) = skipped.iter().find(|skip| skip.slot == *slot) {
      return skip.code != reason
        && (access_reason(skip).is_some() || skip.code == event_types::QUOTA_REASON_QUOTA_ERROR);
    }
    chosen.is_some()
      && is_own(cfg, backend, &slot.option_id)
        // An option-wide skip leaves its individual logins untested.
        && !skipped.iter().any(|skip| {
          skip.slot.option_id == slot.option_id && skip.slot.account_label.is_none()
        })
  })
}

#[cfg(test)]
mod tests {
  use charliebot_core::test_support::synthetic_config;

  use super::*;

  #[test]
  fn a_late_success_leaves_a_new_loss_eligible_for_retry() -> anyhow::Result<()> {
    let cfg = synthetic_config("/synthetic/home");
    let first = UtcDateTime::parse("2026-01-01T00:00:00Z")?;
    let second = UtcDateTime::parse("2026-01-01T00:01:00Z")?;
    let sent = Alert::Quota { pool: "pool".into() };
    let mut active = [AlertRecord { alert: sent.clone(), told: false, attempted_at: second }];
    mark_sent(&cfg, &mut active, &sent, first);
    assert!(!active[0].told);
    mark_sent(&cfg, &mut active, &sent, second);
    assert!(active[0].told);
    Ok(())
  }

  #[test]
  fn a_running_turn_names_no_backend_in_the_alert() -> anyhow::Result<()> {
    let cfg = synthetic_config("/synthetic/home");
    let skip = Skip {
      slot: Slot { option_id: "own-model".to_string(), account_label: Some("login-a".to_string()) },
      reason: "credentials absent".to_string(),
      code: REASON_CREDENTIALS_ABSENT,
      recovers_at: None,
    };
    let selection = Selection { choice: None, skipped: vec![skip] };
    let asked: [Asked<'_>; 1] = [("own-model", &selection)];
    let found = causes(&cfg, &asked, &TurnState::Runs);
    assert_eq!(found.len(), 1);
    let text = &found[0].1;
    assert!(text.contains("cannot start"), "{text}");
    assert!(!text.contains("This turn runs on"), "{text}");
    assert!(!text.contains("  "), "{text}");
    Ok(())
  }
}
