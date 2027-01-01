use charliebot_core::accounts::ClaudeAccount;
use charliebot_core::test_support::synthetic_config;
use serde_json::json;
use time::Duration;

use super::*;

const NOW: &str = "2026-12-17T12:00:00Z";

fn now() -> UtcDateTime {
  UtcDateTime::parse(NOW).unwrap()
}

fn at(offset: Duration) -> String {
  UtcDateTime::from(now().into_inner() + offset).to_str()
}

/// A weekly window with `gone` percent of its week behind it and `used` percent used.
fn weekly(gone: i64, used: f64) -> Value {
  let to_reset = Duration::seconds(Duration::WEEK.whole_seconds() * (100 - gone) / 100);
  json!({"window_minutes": 10080, "utilization": used, "resets_at": at(to_reset)})
}

fn five_hour(used: Value) -> Value {
  json!({"window_minutes": 300, "utilization": used, "resets_at": at(Duration::HOUR)})
}

/// The pace of the listed logins, each with its windows, sampled `age` ago.
fn pace(logins: &[Vec<Value>], age: Duration) -> QuotaPace {
  let home = tempfile::tempdir().unwrap();
  let mut cfg = synthetic_config(home.path());
  let mut readings = Map::new();
  for (index, windows) in logins.iter().enumerate() {
    let label = format!("login-{index}");
    cfg.accounts.claude.push(ClaudeAccount { label: label.clone(), config_dir: String::new() });
    readings.insert(
      format!("claude:{label}"),
      json!({"fetched_at": at(-age), "windows": windows.clone()}),
    );
  }
  let path = quota_readings_path(home.path());
  std::fs::create_dir_all(path.parent().unwrap()).unwrap();
  std::fs::write(path, Value::Object(readings).to_string()).unwrap();
  quota_pace(&cfg, now())
}

fn two_logins(second_used: f64) -> QuotaPace {
  pace(
    &[
      vec![weekly(60, 40.0), five_hour(json!(20.0))],
      vec![weekly(20, second_used), five_hour(json!(40.0))],
    ],
    Duration::ZERO,
  )
}

#[test]
fn the_pace_and_the_five_hour_left_are_means_over_the_logins() {
  let reading = two_logins(30.0);
  assert_eq!((reading.weekly_pace, reading.five_hour_left), (Some(5.0), Some(70.0)));
}

#[test]
fn each_pace_limit_and_each_cap_gives_its_step() {
  use QuotaStep::{Cron, Double, Half, Quadruple, Quarter, Stop};
  let step = |pace, five_hour, week| QuotaPace::new(Some(pace), five_hour, Some(week)).step;
  for (pace, expected) in [
    (25.1, Quadruple),
    (25.0, Double),
    (21.8, Double),
    (10.1, Double),
    (10.0, Cron),
    (-5.0, Cron),
    (-5.1, Half),
    (-15.0, Half),
    (-15.1, Quarter),
    (-90.0, Quarter),
  ] {
    assert_eq!(step(pace, None, 50.0), expected, "pace {pace}");
  }
  for (five_hour, expected) in [
    (87.4, Quadruple),
    (50.0, Quadruple),
    (49.9, Cron),
    (30.0, Cron),
    (29.9, Half),
    (15.0, Half),
    (14.9, Stop),
  ] {
    assert_eq!(step(40.0, Some(five_hour), 50.0), expected, "five-hour left {five_hour}");
  }
  assert_eq!(step(40.0, None, 5.0), Quadruple);
  assert_eq!(step(40.0, None, 4.9), Stop);
  assert_eq!(step(21.8, Some(87.4), 50.0), Double);
  assert_eq!(step(-20.0, Some(20.0), 50.0), Quarter, "a cap never raises the step");

  // The same 10% of the week gone: much of the week left still runs, nearly none stops.
  let early = |used| pace(&[vec![weekly(10, used)]], Duration::ZERO).step;
  assert_eq!(early(36.0), Quarter);
  assert_eq!(early(97.0), Stop);
}

#[test]
fn a_passed_reset_counts_as_unused_from_that_reset() {
  // The weekly reset passed a tenth of a week ago, and the five-hour one a minute ago.
  let passed = |minutes: i64, ago: Duration| json!({"window_minutes": minutes, "utilization": 99.0, "resets_at": at(-ago)});
  let reading = pace(
    &[vec![passed(10080, Duration::WEEK / 10), passed(300, Duration::MINUTE)]],
    Duration::ZERO,
  );
  assert_eq!(reading.weekly_pace, Some(10.0));
  assert_eq!(reading.five_hour_left, Some(100.0));
}

#[test]
fn a_login_without_a_five_hour_limit_counts_in_the_pace_alone() {
  let reading = pace(&[vec![weekly(60, 10.0)]], Duration::ZERO);
  assert_eq!(
    reading,
    QuotaPace {
      step: QuotaStep::Quadruple,
      weekly_pace: Some(50.0),
      five_hour_left: None,
      week_left: Some(90.0),
    }
  );
  let mixed =
    pace(&[vec![weekly(60, 10.0)], vec![weekly(60, 90.0), five_hour(json!(0.0))]], Duration::ZERO);
  assert_eq!((mixed.weekly_pace, mixed.five_hour_left), (Some(10.0), Some(100.0)));
}

#[test]
fn unread_and_stale_logins_and_scoped_windows_stay_out() {
  let null_five_hour = vec![weekly(20, 90.0), five_hour(Value::Null)];
  assert_eq!(pace(&[null_five_hour], Duration::ZERO), NO_READING);
  let mut scoped = weekly(20, 90.0);
  scoped["scope_label"] = json!("family");
  assert_eq!(pace(&[vec![scoped]], Duration::ZERO), NO_READING);
  assert_eq!(pace(&[vec![weekly(20, 90.0)]], Duration::HOUR + Duration::SECOND), NO_READING);
  assert_eq!(pace(&[vec![weekly(20, 90.0)]], Duration::HOUR).step, QuotaStep::Quarter);
}

#[test]
fn no_file_and_an_unparsable_file_leave_the_cron_times() {
  let home = tempfile::tempdir().unwrap();
  let cfg = synthetic_config(home.path());
  assert_eq!(quota_pace(&cfg, now()), NO_READING);
  let path = quota_readings_path(home.path());
  std::fs::create_dir_all(path.parent().unwrap()).unwrap();
  std::fs::write(path, "{").unwrap();
  assert_eq!(quota_pace(&cfg, now()), NO_READING);
}

#[test]
fn a_run_now_firing_is_off_the_quarter_minute_grid() {
  for (firing, run_now) in [
    ("2026-12-17T04:07:00-08:00", false),
    ("2026-12-17T12:08:30+00:00", false),
    ("2026-12-17T12:08:45+00:00", false),
    ("2026-12-17T12:07:00.000123+00:00", true),
    ("2026-12-17T12:07:11+00:00", true),
  ] {
    assert_eq!(is_run_now_firing(firing).unwrap(), run_now, "{firing}");
  }
}
