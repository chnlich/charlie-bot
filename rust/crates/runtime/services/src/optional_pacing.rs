//! The `optional` session mark and the Claude subscription quota it follows.
//!
//! A session is covered when it or a session above it holds the mark in its stored web status. A covered session's
//! scheduled work follows the quota state: the scheduler and the bound delegation both ask here. The state is computed
//! fresh from the quota panel's stored readings on each call, so the server keeps no state for it.

use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::PathBuf;

use anyhow::{Context, anyhow};
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types::WEB_STATUS;
use charliebot_core::home::quota_readings_path;
use charliebot_store::metadata::{SessionMetadata, UtcDateTime, read_session_metadata};
use charliebot_store::sidebar_state::OPTIONAL;
use charliebot_store::{Store, layout};
use serde_json::{Map, Value};
use time::Duration;

use crate::usage::{
  CLAUDE_PROVIDER_ID, FIVE_HOUR_WINDOW_MINUTES, PANEL_FETCHED_AT, PANEL_RESETS_AT,
  PANEL_SCOPE_LABEL, PANEL_UTILIZATION, PANEL_WINDOW_MINUTES, PANEL_WINDOWS, WEEKLY_WINDOW_MINUTES,
};

/// A reading older than this leaves its login out.
const READING_MAX_AGE: Duration = Duration::HOUR;

/// Tight below this weekly pace, in percentage points, or below this much of the five-hour window left, in percent.
const TIGHT_PACE: f64 = -5.0;
const TIGHT_FIVE_HOUR_LEFT: f64 = 30.0;
/// Ample above this weekly pace with at least this much of the five-hour window left.
const AMPLE_PACE: f64 = 10.0;
const AMPLE_FIVE_HOUR_LEFT: f64 = 50.0;

/// Whether `session` or a session above it holds the status mark `mark`. `session_dir` names the directory of a session
/// id, and `visit` sees each unmarked session's metadata on the way up.
pub fn line_marked(
  session_dir: impl Fn(&str) -> PathBuf,
  session: &str,
  mark: &str,
  mut visit: impl FnMut(SessionMetadata),
) -> anyhow::Result<bool> {
  let mut seen = HashSet::new();
  let mut next = Some(session.to_owned());
  while let Some(id) = next {
    anyhow::ensure!(seen.insert(id.clone()), "cycle in task ancestry at {id}");
    let Some(meta) = read_session_metadata(&layout::metadata_path(&session_dir(&id)))
      .map_err(|error| anyhow!("read metadata of {id}: {error}"))?
    else {
      break;
    };
    if meta.extra.get(WEB_STATUS).is_some_and(|status| status[mark] == true) {
      return Ok(true);
    }
    next = meta.task_parent_id.clone();
    visit(meta);
  }
  Ok(false)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuotaState {
  Tight,
  Normal,
  Ample,
}

/// The quota state and its two numbers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct QuotaPace {
  pub state: QuotaState,
  /// The mean over logins of the share of the week gone minus the share used, in percentage points. `None` when no
  /// login has a usable reading.
  pub weekly_pace: Option<f64>,
  /// The mean over logins of the five-hour window left, in percent. `None` when no counted login has that limit.
  pub five_hour_left: Option<f64>,
}

const NO_READING: QuotaPace =
  QuotaPace { state: QuotaState::Normal, weekly_pace: None, five_hour_left: None };

/// The quota state at `now`, over the logins of `accounts.claude`. No readings file and no usable login are normal; a
/// file that cannot be read is normal too, and logged.
pub fn quota_pace(cfg: &CharlieBotConfig, now: UtcDateTime) -> QuotaPace {
  let path = quota_readings_path(&cfg.charliebot_home);
  let pace = match std::fs::read_to_string(&path) {
    Ok(text) => serde_json::from_str(&text)
      .map_err(anyhow::Error::from)
      .and_then(|readings| pace_of(cfg, &readings, now)),
    Err(error) if error.kind() == ErrorKind::NotFound => return NO_READING,
    Err(error) => Err(error.into()),
  };
  pace.unwrap_or_else(|error| {
    tracing::warn!(path = %path.display(), error = %format!("{error:#}"), "quota_pace_read_failed");
    NO_READING
  })
}

/// Why a covered session's scheduled work does not start at `now`: the state is tight. `None` for an uncovered session
/// and in every other state.
pub fn tight_refusal(
  store: &Store,
  cfg: &CharlieBotConfig,
  session: &str,
  now: UtcDateTime,
) -> anyhow::Result<Option<String>> {
  if !covered(store, session)? {
    return Ok(None);
  }
  let pace = quota_pace(cfg, now);
  let (QuotaState::Tight, Some(weekly)) = (pace.state, pace.weekly_pace) else { return Ok(None) };
  let five_hour =
    pace.five_hour_left.map_or_else(|| "no limit".to_string(), |left| format!("{left:.1}%"));
  Ok(Some(format!(
    "optional work waits: Claude quota is tight (weekly pace {weekly:+.1} points, five-hour left {five_hour})"
  )))
}

/// Whether the optional mark covers `session`.
pub fn covered(store: &Store, session: &str) -> anyhow::Result<bool> {
  line_marked(|id| store.session_dir(id), session, OPTIONAL, |_| {})
}

/// Whether a scheduled task's firing came from a run-now. A scheduled firing is a cron time or the midpoint of two, so
/// it lies on a half minute; a run-now firing is the clock of its request, to the microsecond.
pub fn is_run_now_firing(firing: &str) -> anyhow::Result<bool> {
  let instant = UtcDateTime::parse(firing)
    .with_context(|| format!("the firing {firing} is not a time"))?
    .into_inner();
  Ok(instant.nanosecond() != 0 || instant.second() % 30 != 0)
}

fn pace_of(
  cfg: &CharlieBotConfig,
  readings: &Map<String, Value>,
  now: UtcDateTime,
) -> anyhow::Result<QuotaPace> {
  let mut paces = Vec::new();
  let mut five_hour = Vec::new();
  for account in &cfg.accounts.claude {
    let Some(entry) = readings.get(&format!("{CLAUDE_PROVIDER_ID}:{}", account.label)) else {
      continue;
    };
    let sampled = entry.get(PANEL_FETCHED_AT).and_then(Value::as_str).context("no sample time")?;
    if now.into_inner() - UtcDateTime::parse(sampled)?.into_inner() > READING_MAX_AGE {
      continue;
    }
    let windows =
      entry.get(PANEL_WINDOWS).and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
    let Some(weekly) = account_window(windows, WEEKLY_WINDOW_MINUTES) else { continue };
    let (Some(used), Some(reset)) = (used(weekly, now)?, reset(weekly)?) else { continue };
    // A window listed without a number is no reading, so the login is unread; a login that lists no five-hour window
    // has no such limit.
    let left = match account_window(windows, FIVE_HOUR_WINDOW_MINUTES as i64) {
      Some(window) => match self::used(window, now)? {
        Some(used) => Some(100.0 - used),
        None => continue,
      },
      None => None,
    };
    let week = Duration::WEEK.whole_seconds();
    let to_reset = (reset.into_inner() - now.into_inner()).whole_seconds();
    // A reset that has passed started the running week.
    let gone =
      if to_reset > 0 { (week - to_reset).max(0) } else { to_reset.unsigned_abs() as i64 % week };
    paces.push(gone as f64 * 100.0 / week as f64 - used);
    five_hour.extend(left);
  }
  let mean =
    |values: &[f64]| (!values.is_empty()).then(|| values.iter().sum::<f64>() / values.len() as f64);
  let weekly_pace = mean(&paces);
  let five_hour_left = mean(&five_hour);
  let state = match weekly_pace {
    None => QuotaState::Normal,
    Some(pace)
      if pace < TIGHT_PACE || five_hour_left.is_some_and(|left| left < TIGHT_FIVE_HOUR_LEFT) =>
    {
      QuotaState::Tight
    }
    Some(pace)
      if pace > AMPLE_PACE && five_hour_left.is_none_or(|left| left >= AMPLE_FIVE_HOUR_LEFT) =>
    {
      QuotaState::Ample
    }
    Some(_) => QuotaState::Normal,
  };
  Ok(QuotaPace { state, weekly_pace, five_hour_left })
}

/// The account-wide window of `minutes`: the first of that length with no scope label.
fn account_window(windows: &[Value], minutes: i64) -> Option<&Value> {
  windows.iter().find(|window| {
    window.get(PANEL_SCOPE_LABEL).and_then(Value::as_str).is_none_or(str::is_empty)
      && window.get(PANEL_WINDOW_MINUTES).and_then(Value::as_i64) == Some(minutes)
  })
}

fn reset(window: &Value) -> anyhow::Result<Option<UtcDateTime>> {
  window
    .get(PANEL_RESETS_AT)
    .and_then(Value::as_str)
    .filter(|reset| !reset.is_empty())
    .map(|reset| UtcDateTime::parse(reset).with_context(|| format!("reset time {reset:?}")))
    .transpose()
}

/// The used share of a window in percent. A window whose reset has passed is unused; `None` for one without a number.
fn used(window: &Value, now: UtcDateTime) -> anyhow::Result<Option<f64>> {
  if reset(window)?.is_some_and(|reset| reset <= now) {
    return Ok(Some(0.0));
  }
  Ok(window.get(PANEL_UTILIZATION).and_then(Value::as_f64))
}

#[cfg(test)]
#[path = "optional_pacing_tests.rs"]
mod tests;
