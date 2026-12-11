use std::os::unix::fs::PermissionsExt;

use charliebot_registry::usage::PANEL_EXPIRED;

use super::*;
use crate::drivers::claude_code::test_support;

#[test]
fn backoff_starts_at_sixty_seconds_doubles_and_caps_at_thirty_minutes() {
  let mut seconds = 0.0;
  let mut ladder = Vec::new();
  for _ in 0..7 {
    seconds = next_backoff_seconds(seconds);
    ladder.push(seconds);
  }
  assert_eq!(ladder, [60.0, 120.0, 240.0, 480.0, 960.0, 1800.0, 1800.0]);
}

#[test]
fn renewed_credentials_publish_privately_in_one_step() {
  let root = tempfile::tempdir().unwrap();
  let path = root.path().join(".credentials.json");
  fs::write(&path, r#"{"claudeAiOauth":{"accessToken":"old","refreshToken":"r","expiresAt":1},"kept":true}"#).unwrap();

  write_renewed_credentials(&path, "new-access", Value::String("new-refresh".to_string()), Some(42)).unwrap();

  let published: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
  assert_eq!(published["claudeAiOauth"]["accessToken"], "new-access");
  assert_eq!(published["claudeAiOauth"]["refreshToken"], "new-refresh");
  assert_eq!(published["claudeAiOauth"]["expiresAt"], 42);
  assert_eq!(published["kept"], true);
  assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
  // No staged sibling survives the swap.
  assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
}

#[test]
fn a_renewed_expiry_reads_absolute_seconds_milliseconds_or_a_relative_span() {
  let seconds: Map<String, Value> = serde_json::from_str(r#"{"expires_at": 1700000000}"#).unwrap();
  assert_eq!(expires_at_ms(&seconds), Some(1_700_000_000_000));
  let millis: Map<String, Value> = serde_json::from_str(r#"{"expires_at": 1700000000000}"#).unwrap();
  assert_eq!(expires_at_ms(&millis), Some(1_700_000_000_000));
  let flag: Map<String, Value> = serde_json::from_str(r#"{"expires_at": true}"#).unwrap();
  assert_eq!(expires_at_ms(&flag), None);
  let relative: Map<String, Value> = serde_json::from_str(r#"{"expires_in": 3600}"#).unwrap();
  let stamp = expires_at_ms(&relative).unwrap();
  assert!((stamp as f64 - (now_seconds() + 3600.0) * 1000.0).abs() < 60_000.0);
}

#[test]
fn abspath_resolves_dot_segments_lexically() {
  assert_eq!(abspath(Path::new("/a/b/../c/./d/")).unwrap(), PathBuf::from("/a/c/d"));
  assert_eq!(abspath(Path::new("/../a")).unwrap(), PathBuf::from("/a"));
}

#[test]
fn the_transform_sorts_scoped_windows_and_skips_what_it_cannot_identify() {
  let raw = json!({
    "five_hour": {"utilization": 12.0, "resets_at": "2026-07-29T23:00:00+00:00"},
    "sevenDay": {"utilization": 34, "resetsAt": "2026-08-03T19:00:00+00:00"},
    "limits": [
      {"kind": "weekly-opus", "group": "weekly", "scope": {"model": {"display_name": "Opus"}}, "percent": 9.5, "resets_at": "2026-08-03T19:00:00+00:00"},
      {"group": "session", "scope": {"model": {"display_name": "Sonnet"}}, "percent": 4},
      {"group": "monthly", "scope": {"model": {"display_name": "Haiku"}}, "percent": 1},
      {"group": "session", "scope": {"model": {}}, "percent": 2},
      {"group": "session", "scope": null, "percent": 50},
      "not an entry"
    ],
    "extra": {"utilization": 3}
  });
  let state = QuotaState::default();

  let usage = transform_response(&raw, "main", &state).unwrap();

  let windows = usage[PANEL_WINDOWS].as_array().unwrap();
  let shape: Vec<(i64, Option<&str>, Option<f64>)> = windows
    .iter()
    .map(|window| {
      (
        window[PANEL_WINDOW_MINUTES].as_i64().unwrap(),
        window.get(PANEL_SCOPE_LABEL).and_then(Value::as_str),
        window[PANEL_UTILIZATION].as_f64(),
      )
    })
    .collect();
  assert_eq!(
    shape,
    vec![
      (300, None, Some(12.0)),
      (300, Some("Sonnet"), Some(4.0)),
      (10080, None, Some(34.0)),
      (10080, Some("Opus"), Some(9.5)),
    ]
  );
  assert_eq!(windows[0][PANEL_RESETS_AT], json!("2026-07-29T23:00:00+00:00"));
  assert_eq!(windows[1].get(PANEL_RESETS_AT), Some(&json!("")));
  assert_eq!(usage[PANEL_PROVIDER], json!("claude"));
  assert!(usage[PANEL_FETCHED_AT].as_str().unwrap().ends_with("+00:00"));
}

#[test]
fn a_window_whose_reset_passed_since_the_sample_is_marked_expired_on_the_copy_only() {
  let entry = json!({
    PANEL_FETCHED_AT: "2026-01-01T00:00:00+00:00",
    PANEL_WINDOWS: [
      {PANEL_WINDOW_MINUTES: 300, PANEL_UTILIZATION: 5.0, PANEL_RESETS_AT: "2026-01-01T03:00:00+00:00"},
      {PANEL_WINDOW_MINUTES: 10080, PANEL_UTILIZATION: 6.0, PANEL_RESETS_AT: "2026-01-07T00:00:00+00:00"},
    ],
  });
  let entry = entry.as_object().unwrap();
  let sampled = UtcDateTime::parse("2026-01-01T00:00:00+00:00").unwrap();
  let now = UtcDateTime::parse("2026-01-02T00:00:00+00:00").unwrap();

  let emitted = mark_expired_windows(entry, Some(sampled), now);

  let marks: Vec<Option<&Value>> =
    emitted[PANEL_WINDOWS].as_array().unwrap().iter().map(|window| window.get(PANEL_EXPIRED)).collect();
  assert_eq!(marks, vec![Some(&Value::Bool(true)), None]);
  assert!(entry[PANEL_WINDOWS].as_array().unwrap().iter().all(|window| window.get(PANEL_EXPIRED).is_none()));
}

fn host_at(home: &Path) -> ClaudeHost {
  ClaudeHost { home: home.to_path_buf(), claude_config_dir: home.join(".claude") }
}

fn accounts() -> QuotaAccounts {
  QuotaAccounts::new(Arc::new(ClaudeAccountState::default()), Arc::new(test_support::quota_http()))
}

fn pool_config(home: &Path, pool: &[(&str, &Path)]) -> CharlieBotConfig {
  test_support::load_config(home, pool, &home.join("worktrees"))
}

#[test]
fn a_pool_label_shared_with_the_default_login_skips_the_pool_entry() {
  let root = tempfile::tempdir().unwrap();
  let host = host_at(root.path());
  let first = root.path().join("accounts/main");
  let second = root.path().join(".claude-invite-1");
  let cfg = pool_config(root.path(), &[("main", &first), ("invite-1", &second)]);

  let labels: Vec<String> =
    accounts().derive(&host, &cfg).unwrap().iter().map(|account| account.label().to_string()).collect();

  assert_eq!(labels, ["main", "invite-1"]);
}

#[test]
fn a_login_that_stays_keeps_its_account_and_backoff_and_a_dropped_one_is_forgotten() {
  let root = tempfile::tempdir().unwrap();
  let host = host_at(root.path());
  let invite_dir = root.path().join(".claude-invite-1");
  let accounts = accounts();
  let with_invite = pool_config(root.path(), &[("invite-1", &invite_dir)]);
  accounts.derive(&host, &with_invite).unwrap();
  let invite = accounts.by_dir.lock().unwrap().get(&invite_dir).cloned().unwrap();
  invite.0.arm_backoff();
  let armed_until = invite.0.round.lock().unwrap().backoff_until;

  accounts.derive(&host, &with_invite).unwrap();
  let again = accounts.by_dir.lock().unwrap().get(&invite_dir).cloned().unwrap();
  assert!(Arc::ptr_eq(&invite, &again));
  assert!(armed_until > 0.0);
  assert_eq!(again.0.round.lock().unwrap().backoff_until, armed_until);

  accounts.derive(&host, &pool_config(root.path(), &[])).unwrap();
  assert!(!accounts.by_dir.lock().unwrap().contains_key(&invite_dir));
  accounts.derive(&host, &with_invite).unwrap();
  let readded = accounts.by_dir.lock().unwrap().get(&invite_dir).cloned().unwrap();
  assert!(!Arc::ptr_eq(&invite, &readded));
  assert_eq!(readded.0.round.lock().unwrap().backoff_until, 0.0);
}

#[test]
fn a_pool_login_without_credentials_is_marked_and_expired_windows_mark_only_the_emitted_copy() {
  let root = tempfile::tempdir().unwrap();
  let host = host_at(root.path());
  let pool_dir = root.path().join(".claude-invite-1");
  let cfg = pool_config(root.path(), &[("invite-1", &pool_dir)]);
  let accounts = accounts();
  let logins = accounts.derive(&host, &cfg).unwrap();
  let (main, invite) = (&logins[0], &logins[1]);
  let entry_json = json!({
    "provider": "claude",
    "account": "invite-1",
    "fetched_at": "2026-01-01T00:00:00+00:00",
    "windows": [
      {"window_minutes": 300, "utilization": 5.0, "resets_at": "2026-01-01T03:00:00+00:00"},
      {"window_minutes": 10080, "utilization": 6.0, "resets_at": "2026-01-07T00:00:00+00:00"},
    ],
  });
  let mut entry = entry_json.as_object().unwrap().clone();

  invite.mark_login_required(&mut entry, UtcDateTime::now()).unwrap();
  assert_eq!(entry["login_required"], json!(pool_dir.display().to_string()));
  fs::create_dir_all(&pool_dir).unwrap();
  fs::write(pool_dir.join(CREDENTIALS_FILE), r#"{"claudeAiOauth":{"accessToken":"synthetic"}}"#).unwrap();
  invite.mark_login_required(&mut entry, UtcDateTime::now()).unwrap();
  assert!(!entry.contains_key("login_required"));

  let emitted = invite.mark_expired(&entry, UtcDateTime::parse("2026-01-02T00:00:00+00:00").unwrap()).unwrap();
  let marks: Vec<Option<&Value>> =
    emitted[PANEL_WINDOWS].as_array().unwrap().iter().map(|window| window.get(PANEL_EXPIRED)).collect();
  assert_eq!(marks, vec![Some(&Value::Bool(true)), None]);
  assert!(entry[PANEL_WINDOWS].as_array().unwrap().iter().all(|window| window.get(PANEL_EXPIRED).is_none()));

  main.mark_login_required(&mut entry, UtcDateTime::now()).unwrap();
  assert!(!entry.contains_key("login_required"));
}

#[test]
fn the_login_mark_follows_the_credentials_and_the_reason_of_an_active_all_models_hold() {
  let root = tempfile::tempdir().unwrap();
  let host = host_at(root.path());
  let pool_dir = root.path().join(".claude-invite-1");
  let cfg = pool_config(root.path(), &[("invite-1", &pool_dir)]);
  let logins = accounts().derive(&host, &cfg).unwrap();
  let invite = &logins[1];
  let ledger = QuotaLedger::open(root.path());
  let hold = account_bucket("invite-1", ALL_MODELS);
  let now = UtcDateTime::now();
  let is_marked = || {
    let mut entry = Map::new();
    invite.mark_login_required(&mut entry, now).unwrap();
    entry.contains_key("login_required")
  };

  assert!(is_marked(), "absent credentials need a login");
  fs::create_dir_all(&pool_dir).unwrap();
  fs::write(pool_dir.join(CREDENTIALS_FILE), r#"{"claudeAiOauth":{"accessToken":"synthetic"}}"#).unwrap();
  assert!(!is_marked(), "present credentials and no hold need no login");

  for reason in [
    CooldownReason::QuotaError,
    CooldownReason::AccessRefused,
    CooldownReason::Timeout,
    CooldownReason::IterationFailure,
  ] {
    ledger.record(hold.clone(), reason, "synthetic", None, now).unwrap();
    assert!(!is_marked(), "an active {reason:?} hold leaves the login unmarked");
    ledger.clear(&hold).unwrap();
  }

  ledger.record(hold.clone(), CooldownReason::AuthRefused, "authentication refused", None, now).unwrap();
  assert!(is_marked(), "an active refused authentication needs a login");
  ledger.clear(&hold).unwrap();

  let past = UtcDateTime::parse("2000-01-01T00:00:00+00:00").unwrap();
  ledger.record(hold.clone(), CooldownReason::AuthRefused, "authentication refused", Some(past), now).unwrap();
  assert!(!is_marked(), "a refused authentication that has passed its cooldown needs no login");
}
