//! The account usage contract. A personal-subscription backend type registers one [`AccountProvider`]. The provider
//! expands an option into the logins it runs under, names the quota buckets each login draws on, and reads each login's
//! live usage from the source the backend already polls.
//!
//! [`quota_windows`] normalizes the windows of every provider the same way: utilization as a fraction in `0..=1`, the
//! window length in minutes when the source states one (`None` for a calendar month), the reset when known, and the
//! scope the window constrains. A window whose reset has passed by the read is dropped.

use std::path::PathBuf;

use anyhow::{Context, anyhow};
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::slot::QuotaBucketKey;
use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_store::metadata::SessionMetadata;
use futures_util::future::BoxFuture;
use serde_json::Value;

use crate::child_env::Env;
use crate::usage::{
  PANEL_RESETS_AT, PANEL_SCOPE_LABEL, PANEL_UTILIZATION, PANEL_WINDOW_MINUTES, PANEL_WINDOW_NAME,
  panel_window_expired,
};

/// One login of a provider, as an option runs under it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderAccount {
  /// The login's label. It is the `account` part of the login's quota bucket keys.
  pub label: String,
  /// The login's isolated config, home or store directory. `None` for a login that uses the host's default paths.
  pub config_dir: Option<PathBuf>,
}

/// The scope of a login's account-wide quota: the whole login, which a window without its own model scope holds. A
/// reading's scope and a bucket's scope must spell this value alike, or the login's quota splits.
pub const ALL_MODELS: &str = "*";

/// The scope that a window's model label names: the label in lower case (`Opus` is `opus`), or
/// [`ALL_MODELS`] when the window states none.
pub fn label_scope(label: Option<&Value>) -> String {
  label
    .and_then(Value::as_str)
    .filter(|label| !label.is_empty())
    .map_or_else(|| ALL_MODELS.to_string(), str::to_lowercase)
}

/// The scope of one window of a quota panel reading.
pub fn window_scope(window: &Value) -> String {
  label_scope(window.get(PANEL_SCOPE_LABEL))
}

/// The first account-wide window of `minutes` in a quota panel reading.
pub fn account_window(windows: &[Value], minutes: i64) -> Option<&Value> {
  windows.iter().find(|window| {
    window.get(PANEL_WINDOW_MINUTES).and_then(Value::as_i64) == Some(minutes)
      && window_scope(window) == ALL_MODELS
  })
}

/// One quota window of a login's reading.
#[derive(Clone, Debug, PartialEq)]
pub struct QuotaWindowReading {
  /// The share of the window that is used, in `0..=1`. `1.0` means the window is exhausted.
  pub utilization: f64,
  /// When the window resets, if the source states it.
  pub resets_at: Option<UtcDateTime>,
  /// The window's length in minutes: `300` for five hours, `1440` for a day, `10080` for a week. `None` for a
  /// calendar-month window, whose length varies.
  pub window_minutes: Option<u32>,
  /// The part of the login that the window constrains: `*` for the whole login, a model family, a model group, or
  /// `go` for a plan's own pool.
  pub scope: String,
}

/// One login's live usage at one instant.
#[derive(Clone, Debug, PartialEq)]
pub struct AccountUsageReading {
  /// When the source sampled the windows: the newest of its samples. `None` before the login has any sample.
  pub sampled_at: Option<UtcDateTime>,
  /// The windows that had not reset by the read.
  pub windows: Vec<QuotaWindowReading>,
  /// When the login last produced a live usage event, for a source that streams them.
  pub last_event_at: Option<UtcDateTime>,
  /// Whether the login's credentials were present when the reading was taken.
  pub credentials_present: bool,
  /// The seconds left on the login's OAuth access token, for a source that reads the token.
  pub token_ttl_seconds: Option<i64>,
}

/// The logins, quota buckets and live usage of one backend type's personal-subscription accounts.
///
/// A provider reads usage from the source its backend already polls. It starts no polling loop of its own.
pub trait AccountProvider: Send + Sync {
  /// The provider's id. It is the `provider` part of the quota bucket keys its logins draw on.
  fn provider_id(&self) -> &'static str;

  /// The logins that `option` runs under. Empty when the option draws on no login, so the option has one slot with no
  /// label.
  fn accounts_for_option(
    &self,
    cfg: &CharlieBotConfig,
    option: &BackendOption,
  ) -> anyhow::Result<Vec<ProviderAccount>>;

  /// The quota buckets that constrain `option` under `label`. `None` names an option with no login, whose bucket is
  /// its own cooldown.
  fn quota_buckets(
    &self,
    cfg: &CharlieBotConfig,
    option: &BackendOption,
    label: Option<&str>,
  ) -> anyhow::Result<Vec<QuotaBucketKey>>;

  /// The live reading of `label` for `option` at `now`. `None` when the source does not read that login at all. A source
  /// that reads a login's credentials reports them before the login's first sample: no `sampled_at`, and no windows.
  fn read_usage(
    &self,
    cfg: &CharlieBotConfig,
    option: &BackendOption,
    label: &str,
    now: UtcDateTime,
  ) -> anyhow::Result<Option<AccountUsageReading>>;

  /// A read of `label`'s usage from the source now, which stores the reading where [`Self::read_usage`] finds it.
  /// `None` for a provider that has no on-demand read.
  fn refresh_usage(
    &self,
    _cfg: &CharlieBotConfig,
    _label: &str,
  ) -> Option<BoxFuture<'static, anyhow::Result<()>>> {
    None
  }

  /// Whether a run may move to another login of the same option without a new process: the transcript moves and the
  /// run resumes. `keyed` is the run's fixed-credential setting.
  fn can_hot_relay(&self, _option: &BackendOption, _keyed: bool) -> bool {
    false
  }

  /// Whether the 5-hour window of this provider's logins takes the herd reservation.
  fn reserves_five_hour_headroom(&self) -> bool {
    false
  }

  /// Whether the newest reading of `label` states that the login has no 5-hour window at all, so it takes no herd
  /// reservation. An unread login states nothing.
  fn states_no_five_hour_limit(&self, _label: &str) -> bool {
    false
  }

  /// The login label that a session's metadata records for this provider's runs, when the provider keeps one. The pool
  /// keeps a session on that login while the option still lists it.
  fn recorded_label(&self, _meta: &SessionMetadata) -> Option<String> {
    None
  }

  /// The environment that launches a run under `label`.
  fn account_env(&self, cfg: &CharlieBotConfig, label: &str) -> anyhow::Result<Env>;
}

/// The bucket of an option that draws on no login: its own cooldown.
pub fn option_bucket(option: &BackendOption) -> Vec<QuotaBucketKey> {
  vec![QuotaBucketKey::Option { option_id: option.id.clone() }]
}

/// Normalize a source's panel windows, sampled at `sampled`, as read at `now`.
///
/// A window whose reset has passed by `now` is dropped. A window with a null or absent utilization is dropped too: the
/// source has no reading for it, as Claude reports a five-hour window that no request has opened. `scope_of` names the
/// scope of each remaining window.
pub fn quota_windows(
  windows: &[Value],
  sampled: UtcDateTime,
  now: UtcDateTime,
  scope_of: impl Fn(&Value) -> String,
) -> anyhow::Result<Vec<QuotaWindowReading>> {
  windows
    .iter()
    .filter(|window| !panel_window_expired(window, sampled, now))
    .filter(|window| {
      window.as_object().is_none_or(|object| {
        object.get(PANEL_UTILIZATION).is_some_and(|utilization| !utilization.is_null())
      })
    })
    .map(|window| {
      let object =
        window.as_object().ok_or_else(|| anyhow!("a quota panel window is not an object"))?;
      let utilization = object
        .get(PANEL_UTILIZATION)
        .and_then(Value::as_f64)
        .ok_or_else(|| anyhow!("a quota panel window has no numeric utilization"))?
        / 100.0;
      let window_name = object.get(PANEL_WINDOW_NAME).and_then(Value::as_str);
      let window_minutes = if window_name == Some("1mo") {
        if object.get(PANEL_WINDOW_MINUTES).is_some_and(|length| !length.is_null()) {
          return Err(anyhow!("a calendar-month quota panel window cannot have a fixed length"));
        }
        None
      } else {
        let minutes = object
          .get(PANEL_WINDOW_MINUTES)
          .and_then(Value::as_i64)
          .ok_or_else(|| anyhow!("a quota panel window has no numeric fixed length"))?;
        Some(
          u32::try_from(minutes)
            .context("a quota panel window has a length outside 0..=u32::MAX")?,
        )
      };
      let resets_at = object
        .get(PANEL_RESETS_AT)
        .and_then(Value::as_str)
        .filter(|reset| !reset.is_empty())
        .map(UtcDateTime::parse)
        .transpose()?;
      Ok(QuotaWindowReading { utilization, resets_at, window_minutes, scope: scope_of(window) })
    })
    .collect()
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;

  fn at(text: &str) -> UtcDateTime {
    UtcDateTime::parse(text).unwrap()
  }

  #[test]
  fn windows_of_every_length_normalize_to_fractions_with_their_lengths() {
    let sampled = at("2026-12-04T10:00:00Z");
    let now = at("2026-12-04T10:05:00Z");
    let windows = [
      json!({"utilization": 40.0, "window_minutes": 300, "resets_at": "2026-12-04T12:00:00Z"}),
      json!({"utilization": 10.0, "window_minutes": 1440, "resets_at": "2026-12-05T00:00:00Z"}),
      json!({"utilization": 75.0, "window_minutes": 10080, "resets_at": "2026-12-10T00:00:00Z"}),
      json!({"utilization": 20.0, "window_name": "1mo", "resets_at": "2027-01-01T00:00:00Z"}),
      json!({"utilization": 55.0, "window_minutes": 300, "resets_at": "2026-12-04T12:00:00Z"}),
    ];
    let normalized = quota_windows(&windows, sampled, now, window_scope).unwrap();
    let minutes = normalized.iter().map(|window| window.window_minutes).collect::<Vec<_>>();
    assert_eq!(minutes, [Some(300), Some(1440), Some(10080), None, Some(300)]);
    assert!((normalized[0].utilization - 0.40).abs() < 1e-12);
    assert_eq!(normalized[3].resets_at, Some(at("2027-01-01T00:00:00Z")));
    assert!(normalized.iter().all(|window| window.scope == "*"));
  }

  #[test]
  fn a_family_scope_label_names_the_window_scope_and_a_window_reset_since_the_sample_is_omitted() {
    // The five-hour window reset at 09:30, after the 09:00 sample and before the 10:00 read.
    let sampled = at("2026-12-04T09:00:00Z");
    let now = at("2026-12-04T10:00:00Z");
    let windows = [
      json!({"utilization": 90.0, "window_minutes": 10080, "scope_label": "Opus", "resets_at": "2026-12-10T00:00:00Z"}),
      json!({"utilization": 99.0, "window_minutes": 300, "resets_at": "2026-12-04T09:30:00Z"}),
    ];
    let normalized = quota_windows(&windows, sampled, now, window_scope).unwrap();
    assert_eq!(normalized.len(), 1, "the five-hour window reset after its sample and is dropped");
    assert_eq!(normalized[0].scope, "opus");
    assert_eq!(normalized[0].window_minutes, Some(10080));
  }

  #[test]
  fn a_non_object_window_or_an_oversized_length_fails_fast() {
    let sampled = at("2026-12-04T10:00:00Z");
    let now = at("2026-12-04T10:00:00Z");
    let scalar = [json!(3)];
    assert!(quota_windows(&scalar, sampled, now, |_| "*".to_string()).is_err());
    let oversized = [json!({"utilization": 1.0, "window_minutes": 5_000_000_000_i64})];
    assert!(quota_windows(&oversized, sampled, now, |_| "*".to_string()).is_err());

    let missing_length = [json!({"utilization": 50.0})];
    assert!(quota_windows(&missing_length, sampled, now, |_| "*".to_string()).is_err());

    let fixed_calendar_month =
      [json!({"utilization": 50.0, "window_name": "1mo", "window_minutes": 43200})];
    assert!(quota_windows(&fixed_calendar_month, sampled, now, |_| "*".to_string()).is_err());

    let text_utilization = [json!({"utilization": "50", "window_minutes": 300})];
    assert!(quota_windows(&text_utilization, sampled, now, |_| "*".to_string()).is_err());
  }

  #[test]
  fn a_window_without_a_utilization_reading_is_dropped() {
    // Claude answers `five_hour: null` for a login that no request has used in the current five hours; the panel
    // stores that window with a null utilization and an empty reset.
    let sampled = at("2026-12-06T08:59:30Z");
    let now = at("2026-12-06T09:00:00Z");
    let windows = [
      json!({"window_minutes": 300, "utilization": null, "resets_at": null}),
      json!({"window_minutes": 300, "resets_at": ""}),
      json!({"window_minutes": 10080, "utilization": 42.0, "resets_at": "2026-12-07T00:59:59.903000+00:00"}),
    ];
    let normalized = quota_windows(&windows, sampled, now, |_| "*".to_string()).unwrap();
    assert_eq!(normalized.len(), 1);
    assert_eq!(normalized[0].window_minutes, Some(10080));
    assert!((normalized[0].utilization - 0.42).abs() < 1e-12);
  }
}
