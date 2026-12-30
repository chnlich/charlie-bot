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
    cfg.accounts.claude.push(charliebot_core::accounts::ClaudeAccount {
      label: label.clone(),
      config_dir: String::new(),
    });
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
  let expected =
    |state, weekly| QuotaPace { state, weekly_pace: Some(weekly), five_hour_left: Some(70.0) };
  assert_eq!(two_logins(30.0), expected(QuotaState::Normal, 5.0));
  assert_eq!(two_logins(50.0), expected(QuotaState::Normal, -5.0));
  assert_eq!(two_logins(51.0), expected(QuotaState::Tight, -5.5));
  assert_eq!(two_logins(10.0), expected(QuotaState::Ample, 15.0));
}

#[test]
fn a_short_five_hour_window_is_tight_and_blocks_ample() {
  let one = |used| pace(&[vec![weekly(60, 10.0), five_hour(json!(used))]], Duration::ZERO).state;
  assert_eq!(one(50.0), QuotaState::Ample);
  assert_eq!(one(51.0), QuotaState::Normal);
  assert_eq!(one(71.0), QuotaState::Tight);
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
    QuotaPace { state: QuotaState::Ample, weekly_pace: Some(50.0), five_hour_left: None }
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
  assert_eq!(pace(&[vec![weekly(20, 90.0)]], Duration::HOUR).state, QuotaState::Tight);
}

#[test]
fn no_file_and_an_unparsable_file_are_normal() {
  let home = tempfile::tempdir().unwrap();
  let cfg = synthetic_config(home.path());
  assert_eq!(quota_pace(&cfg, now()), NO_READING);
  let path = quota_readings_path(home.path());
  std::fs::create_dir_all(path.parent().unwrap()).unwrap();
  std::fs::write(path, "{").unwrap();
  assert_eq!(quota_pace(&cfg, now()), NO_READING);
}

#[test]
fn a_run_now_firing_is_off_the_half_minute_grid() {
  for (firing, run_now) in [
    ("2026-12-17T04:07:00-08:00", false),
    ("2026-12-17T12:08:30+00:00", false),
    ("2026-12-17T12:07:00.000123+00:00", true),
    ("2026-12-17T12:07:11+00:00", true),
  ] {
    assert_eq!(is_run_now_firing(firing).unwrap(), run_now, "{firing}");
  }
}
