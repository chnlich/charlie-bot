//! What one Claude login's observations show: its quota bucket and its live usage windows. The account provider and the
//! usage panel both judge a login through this module.

use charliebot_core::slot::QuotaBucketKey;
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_services::account_usage::{ALL_MODELS, QuotaWindowReading, quota_windows};
use charliebot_services::usage::{
  CLAUDE_PROVIDER_ID, FIVE_HOUR_WINDOW_MINUTES, PANEL_SCOPE_LABEL, PANEL_WINDOW_MINUTES,
  WEEKLY_WINDOW_MINUTES,
};
use serde_json::{Map, Value};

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

/// Whether the login's newest reading states that it has no five-hour limit: the panel reading lists an account-wide
/// weekly window and no account-wide five-hour one, and no newer streamed event states a live five-hour window. An
/// unread login states nothing, so its limit applies.
pub(crate) fn states_no_five_hour_limit(state: &ClaudeAccountState, label: &str) -> bool {
  let Some((sampled_at, panel)) = claude_accounts::observations(state, label) else {
    return false;
  };
  panel_omits_five_hour(&panel)
    && claude_accounts::five_hour_since_panel(state, label, sampled_at).is_none()
}

/// Whether the response states that the login has no five-hour limit: no five-hour field, and a `limits` list without
/// the plan-wide `session` entry that an account with the limit keeps, also when idle. The stored reading says so by
/// leaving the account-wide five-hour window out. A listed window without a number means no reading.
pub(crate) fn response_states_no_five_hour_limit(raw: &Map<String, Value>) -> bool {
  let five_hour = raw.get("fiveHour").or_else(|| raw.get("five_hour"));
  let Some(Value::Array(limits)) = raw.get("limits") else {
    return false;
  };
  five_hour.is_none_or(Value::is_null)
    && !limits.iter().any(|limit| {
      limit.get("group").and_then(Value::as_str) == Some("session")
        && limit.get("scope").is_none_or(Value::is_null)
    })
}

fn panel_omits_five_hour(panel: &[Value]) -> bool {
  let lists = |minutes: i64| {
    panel.iter().any(|window| {
      window_scope(window) == ALL_MODELS
        && window.get(PANEL_WINDOW_MINUTES).and_then(Value::as_i64) == Some(minutes)
    })
  };
  lists(WEEKLY_WINDOW_MINUTES) && !lists(FIVE_HOUR_WINDOW_MINUTES as i64)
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
  if let Some((at, panel)) = &panel
    && panel_omits_five_hour(panel)
    && !windows.iter().any(|window| {
      window.scope == ALL_MODELS
        && window.window_minutes.map(u64::from) == Some(FIVE_HOUR_WINDOW_MINUTES)
    })
    && let Some(window) = claude_accounts::five_hour_since_panel(state, label, *at)
    && window.resets_at.is_none_or(|reset| reset > now)
  {
    windows.push(window);
    sampled_at = Some(*at);
  }
  Ok(LoginWindows { sampled_at, last_event_at: event.map(|event| event.at), windows })
}
