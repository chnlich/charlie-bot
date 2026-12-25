//! What one Claude login's observations show: its quota bucket and its live usage windows. The account provider and the
//! usage panel both judge a login through this module.

use charliebot_core::slot::QuotaBucketKey;
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_services::account_usage::{ALL_MODELS, QuotaWindowReading, quota_windows};
use charliebot_services::usage::{CLAUDE_PROVIDER_ID, PANEL_SCOPE_LABEL};
use serde_json::Value;

use super::claude_accounts::{self, ClaudeAccountState};

/// The bucket of one login's quota at one scope.
pub(crate) fn account_bucket(login: &str, scope: &str) -> QuotaBucketKey {
  QuotaBucketKey::Account {
    provider: CLAUDE_PROVIDER_ID.to_string(),
    account: login.to_string(),
    scope: scope.to_string(),
  }
}

/// A window's scope: the lower-cased display name of its model family (`Opus` is `opus`), or `*` for the whole login.
fn window_scope(window: &Value) -> String {
  window
    .get(PANEL_SCOPE_LABEL)
    .and_then(Value::as_str)
    .filter(|label| !label.is_empty())
    .map_or_else(|| ALL_MODELS.to_string(), str::to_lowercase)
}

/// What a login's observations show at one moment, for one model family.
pub(crate) struct LoginWindows {
  /// The time of the oldest statement among `windows`: a newer streamed event counts only when it restates every
  /// panel window, so an event that leaves a family window out does not date that window past a refusal.
  pub sampled_at: Option<UtcDateTime>,
  pub last_event_at: Option<UtcDateTime>,
  /// The live account-wide windows and the family's own. A sibling family's window is another bucket of the login, so
  /// it neither reads nor constrains this family. An empty family keeps the account-wide windows alone.
  pub windows: Vec<QuotaWindowReading>,
}

pub(crate) fn login_windows(
  state: &ClaudeAccountState,
  label: &str,
  family: &str,
  now: UtcDateTime,
) -> anyhow::Result<LoginWindows> {
  let panel = claude_accounts::observations(state, label);
  let event = claude_accounts::event_reading(state, label);
  let of_family = |scope: &str| {
    scope.is_empty() || scope == ALL_MODELS || claude_accounts::family_scope_matches(scope, family)
  };
  let mut windows = match &panel {
    Some((sampled_at, panel_windows)) => {
      quota_windows(panel_windows, *sampled_at, now, window_scope)?
    }
    None => Vec::new(),
  };
  windows.retain(|window| of_family(&window.scope));
  let mut unrestated = windows.len();
  let mut sampled_at = panel.as_ref().map(|(sampled_at, _)| *sampled_at);
  // A streamed observation newer than the panel's sample states its windows before the panel samples them.
  if let Some(event) = &event
    && panel.as_ref().is_none_or(|(sampled_at, _)| event.at > *sampled_at)
  {
    for streamed in event.windows.iter().filter(|streamed| of_family(&streamed.scope)) {
      match windows.iter_mut().find(|window| {
        window.window_minutes == streamed.window_minutes && window.scope == streamed.scope
      }) {
        Some(window) => {
          unrestated -= 1;
          window.utilization = streamed.utilization;
          // The event states a reset for the window it names; another window keeps the panel's reset, so a near-full
          // window is not read as healthy for want of a reset.
          if streamed.resets_at.is_some() {
            window.resets_at = streamed.resets_at;
          }
        }
        None => windows.push(streamed.clone()),
      }
    }
    if unrestated == 0 {
      sampled_at = Some(event.at);
    }
  }
  Ok(LoginWindows { sampled_at, last_event_at: event.map(|event| event.at), windows })
}
