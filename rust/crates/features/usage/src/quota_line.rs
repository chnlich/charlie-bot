//! The folded Claude quota line: the overall Claude quota left, in percent, and the earliest reset that adds quota.
//!
//! This module owns the calculation. The first paint (`initial_strip`), the `/api/ext-usage` snapshot and the websocket
//! emit all send the `quota` value that [`read`] returns, and `ext_usage.js` paints the bar from that value without
//! recalculating it.

use anyhow::{Context, anyhow};
use charliebot_services::usage::{
  CLAUDE_PROVIDER_ID, FIVE_HOUR_WINDOW_MINUTES, PANEL_EXPIRED, PANEL_PROVIDER, PANEL_RESETS_AT,
  PANEL_SCOPE_LABEL, PANEL_UTILIZATION, PANEL_WINDOW_MINUTES, PANEL_WINDOWS, WEEKLY_WINDOW_MINUTES,
};
use charliebot_store::metadata::UtcDateTime;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;

/// 1% of a login's 7-day limit is worth about this many percent of its 5-hour limit. A login's quota left is the smaller
/// of its 5-hour remainder and this many times its 7-day remainder. A login without a 5-hour limit has no such
/// conversion: its quota left is its 7-day remainder.
pub(crate) const FIVE_HOUR_PER_SEVEN_DAY: f64 = 9.0;

/// The quota line: the overall percent left (`None` when no Claude login has a reading), the earliest reset that adds
/// quota, and the logins without a reading, which stay out of the mean.
#[derive(Debug, PartialEq)]
pub(crate) struct Quota {
  pub(crate) percent: Option<i64>,
  pub(crate) next: Option<Reset>,
  pub(crate) unread: Vec<String>,
}

/// The earliest reset that adds quota: its moment, and every login whose reset falls at that moment.
#[derive(Debug, PartialEq)]
pub(crate) struct Reset {
  pub(crate) at_ms: i64,
  pub(crate) who: Vec<String>,
}

impl Quota {
  /// The fill tone of the bar: more than 50 left is normal, more than 10 is a warning, else critical.
  pub(crate) fn tone(&self) -> Option<&'static str> {
    self.percent.map(|percent| {
      if percent > 50 {
        "ok"
      } else if percent > 10 {
        "warn"
      } else {
        "critical"
      }
    })
  }

  /// The quota as the strip's payload carries it under `quota`.
  pub(crate) fn to_json(&self) -> Value {
    json!({
      "percent": self.percent,
      "tone": self.tone(),
      "next": self.next.as_ref().map(|next| json!({
        "at_ms": next.at_ms,
        "who": next.who,
      })),
      "unread": self.unread,
    })
  }
}

/// The `quota` value of an emit: the quota line as JSON, or `null` when the panel holds no Claude login.
pub(crate) fn emitted(providers: &Map<String, Value>, now: UtcDateTime) -> anyhow::Result<Value> {
  Ok(read(providers, now)?.map_or(Value::Null, |quota| quota.to_json()))
}

/// A login's account-wide 5-hour and 7-day readings, with the reset of each. `five_used` and `five_reset` are `None`
/// for a login without a 5-hour limit.
struct Login<'a> {
  name: &'a str,
  five_used: Option<f64>,
  five_reset: Option<i64>,
  seven_used: f64,
  seven_reset: Option<i64>,
}

/// A candidate reset: one login's reset that adds quota, before the earliest moment is taken.
struct Event<'a> {
  at_ms: i64,
  who: &'a str,
}

/// The quota line of the providers at `now`, or `None` when the panel holds no Claude login. Each entry is one login's
/// annotated panel entry (`Panel::annotated`).
pub(crate) fn read(
  providers: &Map<String, Value>,
  now: UtcDateTime,
) -> anyhow::Result<Option<Quota>> {
  let now_ms = millis(now.into_inner());
  let mut logins = Vec::new();
  let mut unread = Vec::new();
  let mut any_claude = false;
  for (key, value) in providers {
    let data =
      value.as_object().ok_or_else(|| anyhow!("ext_usage: entry {key} is not an object"))?;
    let provider = data
      .get(PANEL_PROVIDER)
      .and_then(Value::as_str)
      .ok_or_else(|| anyhow!("ext_usage: entry {key} has no provider"))?;
    if provider != CLAUDE_PROVIDER_ID {
      continue;
    }
    any_claude = true;
    let name = data.get("account").and_then(Value::as_str).unwrap_or(key.as_str());
    match login(name, data)? {
      Some(login) => logins.push(login),
      None => unread.push(name.to_string()),
    }
  }
  if !any_claude {
    return Ok(None);
  }
  if logins.is_empty() {
    return Ok(Some(Quota { percent: None, next: None, unread }));
  }

  let count = logins.len() as f64;
  let mut total_left = 0.0;
  let mut events = Vec::new();
  for login in &logins {
    let left_now = left(login.five_used, login.seven_used);
    total_left += left_now;
    events.extend(reset_events(login, left_now, now_ms));
  }

  let percent = (total_left / count).round_ties_even() as i64;
  // Array#sort-style stable order: the earliest moment first, then the logins that reset at it in panel order.
  events.sort_by_key(|event| event.at_ms);
  let next = events.first().map(|first| Reset {
    at_ms: first.at_ms,
    who: events
      .iter()
      .take_while(|event| event.at_ms == first.at_ms)
      .map(|event| event.who.to_string())
      .collect(),
  });
  Ok(Some(Quota { percent: Some(percent), next, unread }))
}

/// One login's readings, or `None` when the login is unread: no account-wide 7-day number, or an account-wide 5-hour
/// window listed without one. An entry that lists no account-wide 5-hour window states that the login has no such limit.
fn login<'a>(name: &'a str, data: &Map<String, Value>) -> anyhow::Result<Option<Login<'a>>> {
  let windows = data.get(PANEL_WINDOWS).and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
  let Some(seven) = account_window(windows, WEEKLY_WINDOW_MINUTES) else {
    return Ok(None);
  };
  let Some(seven_used) = used(seven) else {
    return Ok(None);
  };
  let (five_used, five_reset) = match account_window(windows, FIVE_HOUR_WINDOW_MINUTES as i64) {
    Some(five) => match used(five) {
      Some(five_used) => (Some(five_used), reset(five)?),
      None => return Ok(None),
    },
    None => (None, None),
  };
  Ok(Some(Login { name, five_used, five_reset, seven_used, seven_reset: reset(seven)? }))
}

/// The first window of the given length that has no scope label, so it is account-wide.
fn account_window(windows: &[Value], minutes: i64) -> Option<&Value> {
  windows.iter().find(|window| {
    window.get(PANEL_SCOPE_LABEL).is_none_or(Value::is_null)
      && window.get(PANEL_WINDOW_MINUTES).and_then(Value::as_i64) == Some(minutes)
  })
}

/// A window's use in percent, or `None` when it has no number. An expired window reads as unused: its reset has passed
/// and the next reading has not arrived.
fn used(window: &Value) -> Option<f64> {
  if is_expired(window) {
    return Some(0.0);
  }
  window.get(PANEL_UTILIZATION).and_then(Value::as_f64)
}

/// A window's reset in epoch milliseconds: `None` when it has none, or when it expired and its next reset is unknown.
fn reset(window: &Value) -> anyhow::Result<Option<i64>> {
  if is_expired(window) {
    return Ok(None);
  }
  let Some(text) = window.get(PANEL_RESETS_AT).and_then(Value::as_str) else {
    return Ok(None);
  };
  let parsed = UtcDateTime::parse(text).with_context(|| format!("ext_usage: resets_at {text}"))?;
  Ok(Some(millis(parsed.into_inner())))
}

fn is_expired(window: &Value) -> bool {
  window.get(PANEL_EXPIRED) == Some(&Value::Bool(true))
}

/// The quota left of a login: the smaller of its 5-hour remainder and its 7-day remainder in 5-hour units. Without a
/// 5-hour limit it is the 7-day remainder.
fn left(five_used: Option<f64>, seven_used: f64) -> f64 {
  match five_used {
    Some(five_used) => (100.0 - five_used).min(FIVE_HOUR_PER_SEVEN_DAY * (100.0 - seven_used)),
    None => 100.0 - seven_used,
  }
  .max(0.0)
}

/// The resets of a login that restore quota, one event per moment. At a moment, a window whose reset lies at or
/// before it counts as unused, and the other window keeps its reading. A 5-hour and a 7-day reset at the same moment
/// are one event when they restore quota together. A reset at or before `now` already shows in the reading, and a
/// reset that leaves the login with the quota it holds now is no event.
fn reset_events<'a>(login: &Login<'a>, left_now: f64, now_ms: i64) -> Vec<Event<'a>> {
  let mut moments: Vec<i64> =
    [login.five_reset, login.seven_reset].into_iter().flatten().filter(|at| *at > now_ms).collect();
  moments.sort_unstable();
  moments.dedup();
  moments
    .into_iter()
    .filter_map(|at_ms| {
      let five_used = if login.five_reset.is_some_and(|reset| reset <= at_ms) {
        Some(0.0)
      } else {
        login.five_used
      };
      let seven_used =
        if login.seven_reset.is_some_and(|reset| reset <= at_ms) { 0.0 } else { login.seven_used };
      (left(five_used, seven_used) > left_now).then_some(Event { at_ms, who: login.name })
    })
    .collect()
}

fn millis(moment: OffsetDateTime) -> i64 {
  (moment.unix_timestamp_nanos() / 1_000_000) as i64
}

#[cfg(test)]
mod tests {
  use super::*;

  const NOW: &str = "2026-12-17T00:00:00Z";
  const IN_30_MIN: &str = "2026-12-17T00:30:00Z";
  const IN_1_HOUR: &str = "2026-12-17T01:00:00Z";
  const IN_4_HOURS: &str = "2026-12-17T04:00:00Z";
  const IN_3_DAYS: &str = "2026-12-20T00:00:00Z";
  const IN_4_DAYS: &str = "2026-12-21T00:00:00Z";

  fn now() -> UtcDateTime {
    UtcDateTime::parse(NOW).unwrap()
  }

  fn millis_of(text: &str) -> i64 {
    millis(UtcDateTime::parse(text).unwrap().into_inner())
  }

  fn window(minutes: i64, utilization: f64, resets_at: Option<&str>) -> Value {
    json!({"window_minutes": minutes, "utilization": utilization, "resets_at": resets_at})
  }

  fn login(account: &str, windows: Vec<Value>) -> (String, Value) {
    (
      format!("claude:{account}"),
      json!({"provider": "claude", "account": account, "windows": windows}),
    )
  }

  fn providers(entries: Vec<(String, Value)>) -> Map<String, Value> {
    entries.into_iter().collect()
  }

  #[test]
  fn the_mean_of_readable_logins_and_the_earliest_reset_that_adds_quota() {
    let quota = read(
      &providers(vec![
        login(
          "north",
          vec![window(300, 50.0, Some(IN_30_MIN)), window(10_080, 60.0, Some(IN_3_DAYS))],
        ),
        login(
          "south",
          vec![window(300, 20.0, Some(IN_30_MIN)), window(10_080, 40.0, Some(IN_4_DAYS))],
        ),
      ]),
      now(),
    )
    .unwrap()
    .unwrap();

    // north: min(50, 9 x 40) = 50 left; south: min(80, 9 x 60) = 80 left. Mean 65.
    assert_eq!(quota.percent, Some(65));
    // Both 5-hour resets fall at the same moment and restore quota, so both logins name it.
    assert_eq!(
      quota.next,
      Some(Reset {
        at_ms: millis_of(IN_30_MIN),
        who: vec!["north".to_string(), "south".to_string()],
      })
    );
    assert!(quota.unread.is_empty());
    assert_eq!(quota.tone(), Some("ok"));
  }

  #[test]
  fn a_login_whose_two_windows_reset_together_is_named_once() {
    // 5-hour used 50 and 7-day used 95 leave min(50, 9 x 5) = 45 left. Both resets at one moment make it 100.
    let quota = read(
      &providers(vec![login(
        "north",
        vec![window(300, 50.0, Some(IN_30_MIN)), window(10_080, 95.0, Some(IN_30_MIN))],
      )]),
      now(),
    )
    .unwrap()
    .unwrap();

    assert_eq!(quota.percent, Some(45));
    assert_eq!(
      quota.next,
      Some(Reset { at_ms: millis_of(IN_30_MIN), who: vec!["north".to_string()] })
    );
  }

  #[test]
  fn a_reset_after_an_earlier_reset_of_the_same_login_is_the_one_that_adds_quota() {
    // 5-hour used 50 and 7-day used 95 leave 45 left. The 5-hour reset at 30 minutes leaves the login at 45, the quota
    // it holds now, so it is no event. At the 7-day reset the 5-hour window is unused already: 100 left.
    let login = Login {
      name: "north",
      five_used: Some(50.0),
      five_reset: Some(millis_of(IN_30_MIN)),
      seven_used: 95.0,
      seven_reset: Some(millis_of(IN_3_DAYS)),
    };
    let events = reset_events(&login, left(Some(50.0), 95.0), millis_of(NOW));
    assert_eq!(
      events.iter().map(|event| (event.at_ms, event.who)).collect::<Vec<_>>(),
      vec![(millis_of(IN_3_DAYS), "north")]
    );
  }

  #[test]
  fn resets_at_one_moment_name_every_login_that_resets_then() {
    // north's two resets at 30 minutes restore it from 45 to 100. south's 5-hour reset restores it from 75 to 100.
    // Both reset at the same moment, so both are named, and the mean of 60 is the percent now.
    let quota = read(
      &providers(vec![
        login(
          "north",
          vec![window(300, 50.0, Some(IN_30_MIN)), window(10_080, 95.0, Some(IN_30_MIN))],
        ),
        login(
          "south",
          vec![window(300, 25.0, Some(IN_30_MIN)), window(10_080, 10.0, Some(IN_4_DAYS))],
        ),
      ]),
      now(),
    )
    .unwrap()
    .unwrap();

    assert_eq!(quota.percent, Some(60));
    assert_eq!(
      quota.next,
      Some(Reset {
        at_ms: millis_of(IN_30_MIN),
        who: vec!["north".to_string(), "south".to_string()],
      })
    );
  }

  #[test]
  fn a_login_without_a_reading_stays_out_of_the_mean_and_is_named_unread() {
    let quota = read(
      &providers(vec![
        login("north", vec![window(300, 10.0, None), window(10_080, 10.0, None)]),
        (
          "claude:gamma".to_string(),
          json!({"provider": "claude", "account": "gamma", "pending": true}),
        ),
      ]),
      now(),
    )
    .unwrap()
    .unwrap();

    assert_eq!(quota.percent, Some(90));
    assert_eq!(quota.next, None);
    assert_eq!(quota.unread, vec!["gamma".to_string()]);
  }

  #[test]
  fn a_run_out_forecast_before_the_reset_is_not_the_next_change() {
    // The 5-hour window opened an hour ago with 40 used. At that rate its 60 left would run out in 1.5 hours, before
    // the 4-hour reset. The bar names the reset, because a run-out is not a change of the quota.
    let quota = read(
      &providers(vec![login(
        "delta",
        vec![window(300, 40.0, Some(IN_4_HOURS)), window(10_080, 10.0, Some(IN_4_DAYS))],
      )]),
      now(),
    )
    .unwrap()
    .unwrap();

    assert_eq!(quota.percent, Some(60));
    assert_eq!(
      quota.next,
      Some(Reset { at_ms: millis_of(IN_4_HOURS), who: vec!["delta".to_string()] })
    );
  }

  #[test]
  fn a_login_at_its_five_hour_limit_reads_zero_with_its_reset_as_the_next_change() {
    let quota = read(
      &providers(vec![login(
        "epsilon",
        vec![window(300, 100.0, Some(IN_1_HOUR)), window(10_080, 50.0, Some(IN_3_DAYS))],
      )]),
      now(),
    )
    .unwrap()
    .unwrap();

    assert_eq!(quota.percent, Some(0));
    assert_eq!(quota.tone(), Some("critical"));
    assert_eq!(
      quota.next,
      Some(Reset { at_ms: millis_of(IN_1_HOUR), who: vec!["epsilon".to_string()] })
    );
  }

  #[test]
  fn an_expired_window_reads_unused_and_names_no_reset() {
    let expired =
      json!({"window_minutes": 300, "utilization": 90.0, "resets_at": IN_1_HOUR, "expired": true});
    let quota = read(
      &providers(vec![login("zeta", vec![expired, window(10_080, 30.0, Some(IN_4_DAYS))])]),
      now(),
    )
    .unwrap()
    .unwrap();

    // 5-hour unused: min(100, 9 x 70) = 100 left, and the 7-day reset restores nothing.
    assert_eq!(quota.percent, Some(100));
    assert_eq!(quota.next, None);
  }

  #[test]
  fn a_scoped_window_stays_out_of_the_login_reading() {
    let scoped = json!({"window_minutes": 300, "utilization": 99.0, "resets_at": IN_1_HOUR, "scope_label": "Fable"});
    let quota = read(
      &providers(vec![login(
        "eta",
        vec![scoped, window(300, 20.0, None), window(10_080, 20.0, None)],
      )]),
      now(),
    )
    .unwrap()
    .unwrap();

    assert_eq!(quota.percent, Some(80));
  }

  #[test]
  fn a_panel_without_a_claude_login_has_no_quota_line() {
    let codex =
      ("codex:main".to_string(), json!({"provider": "codex", "account": "main", "windows": []}));
    assert_eq!(read(&providers(vec![codex]), now()).unwrap(), None);
  }
}
