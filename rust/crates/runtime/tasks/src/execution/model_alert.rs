//! A session route reports each active login or quota failure once across restarts.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::{Mutex, PoisonError};

use anyhow::Context;
use charliebot_agents::model_pool::ExhaustedTurn;
use charliebot_agents::slot_selector::{REASON_CREDENTIALS_ABSENT, REASON_UNREADABLE, Skip};
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types;
use charliebot_core::fsutil;
use charliebot_core::home;
use charliebot_core::slot::Slot;
use charliebot_services::hooks::FeatureContext;
use charliebot_store::metadata::UtcDateTime;
use serde::{Deserialize, Serialize};
use time::Duration;

use super::backend_text::{is_own, label, time_text};

/// The least time between two send attempts of one cause, so a failing sender is tried again at most this often.
const RETRY_AFTER: Duration = Duration::minutes(10);

/// Concurrent dispatches share the read and update lock. Sending happens after the lock is released.
static ALERT_LOCK: Mutex<()> = Mutex::new(());

/// One backend a route or a turn start asked: whether it had a selectable member, and every slot it left out.
pub(super) struct BackendAsk {
  pub(super) backend: String,
  pub(super) selected: Option<Slot>,
  pub(super) skipped: Vec<Skip>,
}

/// What the turn can do with the backends it asked.
pub(super) enum TurnState {
  /// The turn runs: on the own backend, or on the default pool when the own backend has no selectable member.
  Runs,
  /// No backend can run the turn. The session tries again at `resume_at`, and `waiting` sessions wait for a model.
  Waits { resume_at: UtcDateTime, waiting: usize },
  /// The route failed with an error, so the turn did not start.
  Failed,
}

/// What one route or turn start saw about the backends it asked.
pub(super) struct Ask {
  /// The session's own backend.
  pub(super) own: BackendAsk,
  /// The default manager pool, when the route asked it.
  pub(super) default: Option<BackendAsk>,
  pub(super) state: TurnState,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Alert {
  Access { slot: Slot, reason: String },
  Quota { pool: String },
}

/// One recorded cause and what the owner was sent for it.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct AlertRecord {
  /// The cause itself.
  alert: Alert,
  /// The owner got this cause's message. An attempted send that failed leaves this false, so a later turn retries.
  told: bool,
  /// When the last send was attempted, told or not: the retry of an untold cause waits `RETRY_AFTER` past it.
  attempted_at: Option<UtcDateTime>,
}

/// Note what `ask` saw at `now`: send the owner one message for each cause that is out and not recorded, and drop the
/// recorded causes that recovered. Errors are logged, since a notice never changes the turn's outcome.
pub(super) async fn note(features: &FeatureContext, now: UtcDateTime, ask: Ask) {
  if let Err(error) = note_inner(features, now, ask).await {
    tracing::warn!(target: "charliebot_tasks", error = %format!("{error:#}"), "model_alert_failed");
  }
}

/// A run on `backend` succeeded, so its login is no longer refused. This is the only proof: a refusal's cooldown ends
/// by time alone, and the login is then selectable whether or not it works.
pub(super) fn note_answered(features: &FeatureContext, backend: &str) {
  let answered = || -> anyhow::Result<()> {
    let cfg = features.config.get()?;
    let path = home::model_alerts_path(&cfg.charliebot_home);
    let _guard = ALERT_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let mut active = read_alerts(&path)?;
    let before = active.len();
    // Another option on the same login is not proof: a free model can answer where a paid one is refused.
    active.retain(|record| {
      !matches!(&record.alert, Alert::Access { slot, reason }
        if reason == event_types::QUOTA_REASON_ACCESS_REFUSED && slot.option_id == backend)
    });
    if active.len() != before {
      write_alerts(&cfg, &path, &active)?;
    }
    Ok(())
  };
  if let Err(error) = answered() {
    tracing::warn!(target: "charliebot_tasks", error = %format!("{error:#}"), "model_alert_failed");
  }
}

/// The owner learns which login or pool stopped a session whose turn found no selectable member.
pub(super) async fn note_exhausted(
  features: &FeatureContext,
  now: UtcDateTime,
  exhausted: ExhaustedTurn,
) {
  let own = BackendAsk { backend: exhausted.backend, selected: None, skipped: exhausted.skipped };
  note(features, now, Ask { own, default: None, state: TurnState::Failed }).await;
}

async fn note_inner(features: &FeatureContext, now: UtcDateTime, ask: Ask) -> anyhow::Result<()> {
  let cfg = features.config.get()?;
  let path = home::model_alerts_path(&cfg.charliebot_home);
  // The lock guards the file alone, so a panic under it leaves nothing half-done in memory.
  let guard = ALERT_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
  let mut active = read_alerts(&path)?;
  let before = active.clone();
  let fresh = causes(&cfg, &ask);
  active.retain(|record| {
    !recovered(&cfg, &record.alert, &ask)
      || fresh.iter().any(|(new, _)| same_cause(&cfg, &record.alert, new))
  });
  let mut messages = Vec::new();
  for (alert, text) in fresh {
    match active.iter_mut().find(|record| same_cause(&cfg, &record.alert, &alert)) {
      // Told already, or the last attempt is still inside the retry window.
      Some(record) if record.told || !retry_due(record, now) => {}
      Some(record) => {
        record.attempted_at = Some(now);
        messages.push((alert, text));
      }
      None => {
        active.push(AlertRecord { alert: alert.clone(), told: false, attempted_at: Some(now) });
        messages.push((alert, text));
      }
    }
  }
  if active != before {
    write_alerts(&cfg, &path, &active)?;
  }
  drop(guard);
  let mut sent = Vec::new();
  for (alert, text) in messages {
    if send(features, &text).await {
      sent.push(alert);
    }
  }
  if sent.is_empty() {
    return Ok(());
  }
  // Mark each delivered cause told under the lock again, on the record as it stands now: another note may have
  // dropped or replaced it while the send ran.
  let _guard = ALERT_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
  let mut active = read_alerts(&path)?;
  if mark_sent(&cfg, &mut active, &sent, now) {
    write_alerts(&cfg, &path, &active)?;
  }
  Ok(())
}

fn mark_sent(
  cfg: &CharlieBotConfig,
  active: &mut [AlertRecord],
  sent: &[Alert],
  attempted_at: UtcDateTime,
) -> bool {
  let mut changed = false;
  for record in active {
    if !record.told
      && record.attempted_at == Some(attempted_at)
      && sent.iter().any(|alert| same_cause(cfg, &record.alert, alert))
    {
      record.told = true;
      changed = true;
    }
  }
  changed
}

fn read_alerts(path: &Path) -> anyhow::Result<Vec<AlertRecord>> {
  match fs::read(path) {
    Ok(data) => {
      serde_json::from_slice(&data).with_context(|| format!("reading {}", path.display()))
    }
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
    Err(error) => Err(error.into()),
  }
}

fn write_alerts(cfg: &CharlieBotConfig, path: &Path, active: &[AlertRecord]) -> anyhow::Result<()> {
  fs::create_dir_all(home::state_dir(&cfg.charliebot_home))?;
  fsutil::atomic_write_text_synced(path, &serde_json::to_string(active)?)?;
  Ok(())
}

/// Whether an untold cause may be sent again at `now`: never attempted, or the last attempt is `RETRY_AFTER` old.
fn retry_due(record: &AlertRecord, now: UtcDateTime) -> bool {
  record.attempted_at.is_none_or(|at| now.into_inner() >= at.into_inner() + RETRY_AFTER)
}

/// The causes that are out now, each with the message that states it. A quota cause needs the turn to run nowhere,
/// with every member of every backend that was asked out of quota.
fn causes(cfg: &CharlieBotConfig, ask: &Ask) -> Vec<(Alert, String)> {
  let mut causes = Vec::new();
  for backend in out_backends(ask) {
    for skip in &backend.skipped {
      let Some(reason) = access_reason(skip) else { continue };
      let label = label(cfg, &skip.slot.option_id);
      let text = format!(
        "CharlieBot: a session cannot start on {label}: {reason}. {} {}",
        state_text(cfg, ask),
        login_hint(cfg)
      );
      causes.push((Alert::Access { slot: skip.slot.clone(), reason: skip.code.to_string() }, text));
    }
  }
  if matches!(ask.state, TurnState::Waits { .. }) && ask.asks().all(all_quota) {
    let out = ask.asks().collect::<Vec<_>>();
    let pools =
      out.iter().map(|backend| label(cfg, &backend.backend)).collect::<Vec<_>>().join(" and ");
    let verb = if out.len() == 1 { "is" } else { "are" };
    let until = out
      .iter()
      .flat_map(|backend| backend.skipped.iter())
      .filter_map(|skip| skip.recovers_at)
      .min();
    let recovery = match until {
      Some(at) => format!("Wait until {} for the first available model.", time_text(at)),
      None => "No recovery time is known.".to_string(),
    };
    let text = format!(
      "CharlieBot: a session cannot start: {pools} {verb} out of quota. {recovery} {}",
      state_text(cfg, ask)
    );
    let pool = ask
      .default
      .as_ref()
      .map_or_else(|| ask.own.backend.clone(), |default| default.backend.clone());
    causes.push((Alert::Quota { pool }, text));
  }
  causes
}

/// The words that tell the owner what the turn does now.
fn state_text(cfg: &CharlieBotConfig, ask: &Ask) -> String {
  match &ask.state {
    TurnState::Runs => ask.default.as_ref().map_or_else(String::new, |default| {
      format!("This turn runs on {}.", label(cfg, &default.backend))
    }),
    TurnState::Waits { resume_at, waiting } => {
      format!("{} The next attempt is at {}.", sessions_wait(*waiting), time_text(*resume_at))
    }
    TurnState::Failed => "The session does not start.".to_string(),
  }
}

fn sessions_wait(waiting: usize) -> String {
  match waiting.max(1) {
    1 => "1 session waits for a model.".to_string(),
    count => format!("{count} sessions wait for a model."),
  }
}

fn login_hint(cfg: &CharlieBotConfig) -> String {
  match cfg.server.public_url.as_deref() {
    Some(url) => {
      format!("Log in again on the /host-auth page ({}/host-auth).", url.trim_end_matches('/'))
    }
    None => "Log in again on the /host-auth page.".to_string(),
  }
}

/// The words after the model's label for a slot that cannot serve, or `None` for a skip that is not an access cause.
fn access_reason(skip: &Skip) -> Option<String> {
  let login = skip
    .slot
    .account_label
    .as_deref()
    .map_or_else(|| "the model".to_string(), |label| format!("login {label:?}"));
  match skip.code {
    REASON_CREDENTIALS_ABSENT => Some(format!("{login} has missing or unreadable credentials")),
    event_types::QUOTA_REASON_ACCESS_REFUSED => Some(format!("{login} was refused")),
    REASON_UNREADABLE => Some(format!("{login} cannot be read")),
    _ => None,
  }
}

/// The backends that were asked and have no selectable member.
fn out_backends(ask: &Ask) -> impl Iterator<Item = &BackendAsk> {
  ask.asks().filter(|backend| backend.selected.is_none())
}

/// Whether every slot of `backend` is out of quota.
fn all_quota(backend: &BackendAsk) -> bool {
  backend.selected.is_none()
    && !backend.skipped.is_empty()
    && backend.skipped.iter().all(|skip| skip.code == event_types::QUOTA_REASON_QUOTA_ERROR)
}

impl Ask {
  fn asks(&self) -> impl Iterator<Item = &BackendAsk> {
    std::iter::once(&self.own).chain(self.default.iter())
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
  x == y
    || (x.account_label.is_some()
      && x.account_label == y.account_label
      && cfg
        .get_backend_option(&x.option_id)
        .zip(cfg.get_backend_option(&y.option_id))
        .is_some_and(|(left, right)| left.backend_type == right.backend_type))
}

fn recovered(cfg: &CharlieBotConfig, alert: &Alert, ask: &Ask) -> bool {
  match alert {
    Alert::Access { slot, reason } => ask.asks().any(|backend| {
      // Being selectable says nothing about a refused login (`note_answered`).
      let refused = reason == event_types::QUOTA_REASON_ACCESS_REFUSED;
      if !refused && backend.selected.as_ref().is_some_and(|chosen| same_login(cfg, slot, chosen)) {
        return true;
      }
      if !is_own(cfg, &backend.backend, &slot.option_id) {
        return false;
      }
      match backend.skipped.iter().find(|skip| skip.slot == *slot) {
        Some(skip) => {
          skip.code != reason
            && (access_reason(skip).is_some() || skip.code == event_types::QUOTA_REASON_QUOTA_ERROR)
        }
        None => {
          !refused
            && backend.selected.as_ref().is_some_and(|chosen| {
              // An option-wide skip leaves its individual logins untested.
              if backend.skipped.iter().any(|skip| {
                skip.slot.option_id == slot.option_id && skip.slot.account_label.is_none()
              }) {
                return false;
              }
              // A primary choice stops selection before the fallback members are screened.
              cfg.backends.pool(&backend.backend).is_none_or(|pool| {
                pool.members.iter().any(|member| member.backend == slot.option_id)
                  || pool.fallback.iter().any(|member| member.backend == chosen.option_id)
              })
            })
        }
      }
    }),
    Alert::Quota { pool } => {
      ask.asks().any(|backend| &backend.backend == pool && backend.selected.is_some())
    }
  }
}

/// One owner DM. `true` when the hook accepted it; a failure is logged and the cause stays untold for a later retry.
async fn send(features: &FeatureContext, text: &str) -> bool {
  let sent = match features.hooks.owner_dm_sender() {
    Ok(send) => send(features, text).await,
    Err(error) => Err(error),
  };
  match sent {
    Ok(ts) => {
      tracing::info!(target: "charliebot_tasks", ts = %ts, "model_alert_dm_sent");
      true
    }
    Err(error) => {
      tracing::warn!(target: "charliebot_tasks", error = %error, "model_alert_dm_failed");
      false
    }
  }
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
    let sent = [Alert::Quota { pool: "pool".into() }];
    let mut active =
      [AlertRecord { alert: sent[0].clone(), told: false, attempted_at: Some(second) }];
    assert!(!mark_sent(&cfg, &mut active, &sent, first));
    assert!(!active[0].told);
    assert!(mark_sent(&cfg, &mut active, &sent, second));
    assert!(active[0].told);
    Ok(())
  }

  /// A skip whose code is `unreadable`, on a backend with no selectable member, is one access cause whose message
  /// names the login.
  #[test]
  fn an_unreadable_skip_names_the_login() {
    let cfg = synthetic_config("/synthetic/home");
    let slot =
      Slot { option_id: "own-pool".to_string(), account_label: Some("acct-a".to_string()) };
    let ask = Ask {
      own: BackendAsk {
        backend: "own-pool".to_string(),
        selected: None,
        skipped: vec![Skip {
          slot: slot.clone(),
          reason: String::new(),
          code: REASON_UNREADABLE,
          recovers_at: None,
        }],
      },
      default: None,
      state: TurnState::Failed,
    };
    let causes = causes(&cfg, &ask);
    assert_eq!(causes.len(), 1, "{causes:?}");
    let (alert, text) = &causes[0];
    assert_eq!(*alert, Alert::Access { slot, reason: REASON_UNREADABLE.to_string() });
    assert!(text.contains("login \"acct-a\""), "{text}");
  }
}
