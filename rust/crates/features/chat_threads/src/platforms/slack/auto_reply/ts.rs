//! Slack's message times: `secs.micros` with six digits after the point, held as microseconds so that order and offsets
//! are exact.

use std::fmt::{self, Display, Formatter};
use std::str::FromStr;

use anyhow::{Context, Result, anyhow, bail};
use charliebot_core::config::CharlieBotConfig;
use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;
use serde::{Serialize, Serializer};

/// The configured timezone.
pub fn timezone(cfg: &CharlieBotConfig) -> Result<Tz> {
  let name = &cfg.timezone;
  name.parse().map_err(|error| anyhow!("timezone {name} is not known: {error}"))
}

const MICROS_PER_SEC: i64 = 1_000_000;

/// A Slack message time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SlackTs(i64);

impl SlackTs {
  pub fn from_secs(secs: i64) -> SlackTs {
    SlackTs(secs * MICROS_PER_SEC)
  }

  /// The time in microseconds since the epoch.
  pub fn as_micros(self) -> i64 {
    self.0
  }

  pub fn plus_secs(self, secs: i64) -> SlackTs {
    SlackTs(self.0 + secs * MICROS_PER_SEC)
  }

  pub fn minus_secs(self, secs: i64) -> SlackTs {
    SlackTs(self.0 - secs * MICROS_PER_SEC)
  }

  /// Whether `self` comes less than `secs` seconds after `earlier`.
  pub fn within_secs_after(self, earlier: SlackTs, secs: i64) -> bool {
    self.0 - earlier.0 < secs * MICROS_PER_SEC
  }

  /// Whole seconds from `earlier` to `self`, rounded down.
  pub fn secs_since(self, earlier: SlackTs) -> i64 {
    (self.0 - earlier.0).div_euclid(MICROS_PER_SEC)
  }

  /// The UTC calendar day that holds `self`.
  pub fn utc_date(self) -> Result<NaiveDate> {
    Ok(self.utc_instant()?.date_naive())
  }

  /// The calendar day in `tz` that holds `self`.
  pub fn local_date(self, tz: Tz) -> Result<NaiveDate> {
    Ok(self.utc_instant()?.with_timezone(&tz).date_naive())
  }

  /// The UTC instant of `self` to the second, as RFC 3339.
  pub fn rfc3339(self) -> Result<String> {
    Ok(self.utc_instant()?.format("%Y-%m-%dT%H:%M:%SZ").to_string())
  }

  fn utc_instant(self) -> Result<DateTime<Utc>> {
    let secs = self.0.div_euclid(MICROS_PER_SEC);
    Utc
      .timestamp_opt(secs, 0)
      .single()
      .with_context(|| format!("Slack ts {self} is out of the calendar range"))
  }

  /// Midnight at the start of `date` in `tz`.
  pub fn start_of_day(date: NaiveDate, tz: Tz) -> Result<SlackTs> {
    let midnight = date.and_hms_opt(0, 0, 0).context("the day has no midnight")?;
    let local = tz
      .from_local_datetime(&midnight)
      .single()
      .with_context(|| format!("midnight of {date} is ambiguous in the configured timezone"))?;
    Ok(SlackTs::from_secs(local.timestamp()))
  }
}

impl FromStr for SlackTs {
  type Err = anyhow::Error;

  fn from_str(text: &str) -> Result<Self> {
    let (secs, micros) =
      text.split_once('.').with_context(|| format!("Slack ts {text} has no fraction"))?;
    if micros.len() != 6 || !micros.bytes().all(|byte| byte.is_ascii_digit()) {
      bail!("Slack ts {text} does not carry six fraction digits");
    }
    let secs: i64 = secs.parse().with_context(|| format!("Slack ts {text} has no seconds"))?;
    let micros: i64 = micros.parse().with_context(|| format!("Slack ts {text} has no micros"))?;
    Ok(SlackTs(secs * MICROS_PER_SEC + micros))
  }
}

impl Display for SlackTs {
  fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
    write!(f, "{}.{:06}", self.0.div_euclid(MICROS_PER_SEC), self.0.rem_euclid(MICROS_PER_SEC))
  }
}

impl Serialize for SlackTs {
  fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(self)
  }
}

#[cfg(test)]
mod tests {
  use super::SlackTs;

  #[test]
  fn a_slack_ts_round_trips_and_orders_by_value() {
    let earlier: SlackTs = "1700000000.000100".parse().unwrap();
    let later: SlackTs = "1700000000.000200".parse().unwrap();
    assert!(earlier < later);
    assert_eq!(earlier.to_string(), "1700000000.000100");
  }

  #[test]
  fn offsets_and_gaps_are_exact() {
    let start: SlackTs = "1700000000.999999".parse().unwrap();
    let ten_minutes_on = start.plus_secs(600);
    assert_eq!(ten_minutes_on.to_string(), "1700000600.999999");
    assert_eq!(ten_minutes_on.secs_since(start), 600);
    assert!(!ten_minutes_on.within_secs_after(start, 600));
    assert!(start.plus_secs(599).within_secs_after(start, 600));
  }

  #[test]
  fn a_ts_without_six_fraction_digits_is_refused() {
    assert!("1700000000".parse::<SlackTs>().is_err());
    assert!("1700000000.1".parse::<SlackTs>().is_err());
    assert!("1700000000.1234567".parse::<SlackTs>().is_err());
  }
}
