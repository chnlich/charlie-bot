//! The `quota_paced` session mark and the Claude subscription quota it follows.
//!
//! A session is covered when it or a session above it holds the mark in its stored web status. A covered session's
//! scheduled work runs more or less often by the quota step: the scheduler, the quota-error retry and the bound
//! delegation all ask here. The step is computed fresh from the quota panel's stored readings on each call, so the
//! server keeps no state for it.

use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::PathBuf;

use anyhow::{Context, anyhow};
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types::WEB_STATUS;
use charliebot_core::home::quota_readings_path;
use charliebot_store::metadata::{SessionMetadata, UtcDateTime, read_session_metadata};
use charliebot_store::sidebar_state::QUOTA_PACED;
use charliebot_store::{Store, layout};
use serde_json::{Map, Value};
use time::Duration;

use crate::usage::{
  CLAUDE_PROVIDER_ID, FIVE_HOUR_WINDOW_MINUTES, PANEL_FETCHED_AT, PANEL_RESETS_AT,
  PANEL_SCOPE_LABEL, PANEL_UTILIZATION, PANEL_WINDOW_MINUTES, PANEL_WINDOWS, WEEKLY_WINDOW_MINUTES,
};

/// A reading older than this leaves its login out.
const READING_MAX_AGE: Duration = Duration::HOUR;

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

/// How often a covered session's scheduled work runs, against its cron times. The order is from least to most often, so
/// a cap is the smaller of two steps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum QuotaStep {
  Stop,
  Quarter,
  Half,
  Cron,
  Double,
  Quadruple,
}

impl QuotaStep {
  /// The step of a weekly pace, in percentage points.
  fn of_pace(pace: f64) -> Self {
    match pace {
      pace if pace > 25.0 => Self::Quadruple,
      pace if pace > 10.0 => Self::Double,
      pace if pace >= -5.0 => Self::Cron,
      pace if pace >= -15.0 => Self::Half,
      _ => Self::Quarter,
    }
  }

  /// The highest step that `left` percent of the five-hour window allows.
  fn cap(left: f64) -> Self {
    match left {
      left if left < 30.0 => Self::Half,
      left if left < 50.0 => Self::Cron,
      _ => Self::Quadruple,
    }
  }

  /// The equal parts that the interval between two cron times is cut into. A fire starts each part.
  pub fn parts(self) -> i32 {
    match self {
      Self::Double => 2,
      Self::Quadruple => 4,
      _ => 1,
    }
  }

  /// Whether the cron time with this place in the schedule's sequence of times fires.
  pub fn fires(self, ordinal: u64) -> bool {
    match self {
      Self::Stop => false,
      Self::Quarter => ordinal.is_multiple_of(4),
      Self::Half => ordinal.is_multiple_of(2),
      Self::Cron | Self::Double | Self::Quadruple => true,
    }
  }

  fn label(self) -> &'static str {
    match self {
      Self::Stop => "0",
      Self::Quarter => "1/4",
      Self::Half => "1/2",
      Self::Cron => "1",
      Self::Double => "2",
      Self::Quadruple => "4",
    }
  }
}

/// The quota is nearly gone under this much of the week's quota left, or of the five-hour window left, in percent.
const WEEK_GONE_LEFT: f64 = 5.0;
const FIVE_HOUR_GONE_LEFT: f64 = 15.0;

/// The quota step and the numbers it comes from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct QuotaPace {
  pub step: QuotaStep,
  /// The mean over logins of the share of the week gone minus the share used, in percentage points. `None` when no
  /// login has a usable reading.
  pub weekly_pace: Option<f64>,
  /// The mean over logins of the five-hour window left, in percent. `None` when no counted login has that limit.
  pub five_hour_left: Option<f64>,
  /// The mean over logins of the week's quota left, in percent. `None` when no login has a usable reading.
  pub week_left: Option<f64>,
}

impl QuotaPace {
  /// The step of the numbers: 0 when the quota is nearly gone, else the weekly pace's step capped by the five-hour
  /// window left. No reading is the cron times.
  fn new(weekly_pace: Option<f64>, five_hour_left: Option<f64>, week_left: Option<f64>) -> Self {
    let gone = week_left.is_some_and(|left| left < WEEK_GONE_LEFT)
      || five_hour_left.is_some_and(|left| left < FIVE_HOUR_GONE_LEFT);
    let step = weekly_pace.map_or(QuotaStep::Cron, |pace| {
      if gone {
        return QuotaStep::Stop;
      }
      let step = QuotaStep::of_pace(pace);
      five_hour_left.map_or(step, |left| step.min(QuotaStep::cap(left)))
    });
    Self { step, weekly_pace, five_hour_left, week_left }
  }

  /// Why a covered session's scheduled work does not start: the step, the weekly pace and the five-hour window left,
  /// and the week's quota left when that gives step 0.
  pub fn waits_reason(&self) -> String {
    let weekly = self
      .weekly_pace
      .map_or_else(|| "no reading".to_string(), |pace| format!("{pace:+.1} points"));
    let five_hour =
      self.five_hour_left.map_or_else(|| "no limit".to_string(), |left| format!("{left:.1}%"));
    let week = self
      .week_left
      .filter(|left| *left < WEEK_GONE_LEFT)
      .map_or_else(String::new, |left| format!(", week left {left:.1}%"));
    format!(
      "quota-paced work waits: Claude quota step {} (weekly pace {weekly}, five-hour left {five_hour}{week})",
      self.step.label()
    )
  }
}

const NO_READING: QuotaPace =
  QuotaPace { step: QuotaStep::Cron, weekly_pace: None, five_hour_left: None, week_left: None };

/// The quota pace at `now`, over the logins of `accounts.claude`. No readings file and no usable login are the cron
/// times' step; a file that cannot be read is that step too, and logged.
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

/// Why no scheduled work of `session` starts at `now`: it is covered and the step is 0. `None` otherwise.
pub fn stop_refusal(
  store: &Store,
  cfg: &CharlieBotConfig,
  session: &str,
  now: UtcDateTime,
) -> anyhow::Result<Option<String>> {
  if !covered(store, session)? {
    return Ok(None);
  }
  let pace = quota_pace(cfg, now);
  Ok((pace.step == QuotaStep::Stop).then(|| pace.waits_reason()))
}

/// Whether the quota_paced mark covers `session`.
pub fn covered(store: &Store, session: &str) -> anyhow::Result<bool> {
  line_marked(|id| store.session_dir(id), session, QUOTA_PACED, |_| {})
}

/// Whether a scheduled task's firing came from a run-now. A scheduled firing is a cron time or a half or quarter point
/// between two, so it lies on a quarter minute; a run-now firing is the clock of its request, to the microsecond.
pub fn is_run_now_firing(firing: &str) -> anyhow::Result<bool> {
  let instant = UtcDateTime::parse(firing)
    .with_context(|| format!("the firing {firing} is not a time"))?
    .into_inner();
  Ok(instant.nanosecond() != 0 || instant.second() % 15 != 0)
}

fn pace_of(
  cfg: &CharlieBotConfig,
  readings: &Map<String, Value>,
  now: UtcDateTime,
) -> anyhow::Result<QuotaPace> {
  let mut paces = Vec::new();
  let mut week_left = Vec::new();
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
    week_left.push(100.0 - used);
  }
  let mean =
    |values: &[f64]| (!values.is_empty()).then(|| values.iter().sum::<f64>() / values.len() as f64);
  let weekly_pace = mean(&paces);
  let five_hour_left = mean(&five_hour);
  Ok(QuotaPace::new(weekly_pace, five_hour_left, mean(&week_left)))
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
#[path = "quota_paced_tests.rs"]
mod tests;
