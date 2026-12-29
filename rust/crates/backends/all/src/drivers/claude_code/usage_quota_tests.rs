use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::thread;

use charliebot_agents::slot_reservation::ReservationTable;
use charliebot_services::usage::PANEL_EXPIRED;
use time::format_description::well_known::Rfc3339;

use super::*;
use crate::drivers::claude_code::test_support;
use charliebot_agents::slot_scoring::Tier;
use charliebot_agents::slot_selector::SelectionContext;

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
fn extra_usage_keys_are_not_windows_and_raise_no_shape_warning() {
  let raw = json!({
    "five_hour": {"utilization": 12.0, "resets_at": "2026-07-29T23:00:00+00:00"},
    "extra_usage": {"utilization": 40.0, "is_enabled": true},
    "extraUsage": {"utilization": 41.0},
  });
  let state = QuotaState::default();

  let usage = transform_response(&raw, "main", &state).unwrap();

  // The two plan windows are always present; the extra-usage keys add none.
  assert_eq!(usage[PANEL_WINDOWS].as_array().unwrap().len(), 2);
  assert!(state.warned.lock().unwrap().limit_shapes.is_empty());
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

  let marks: Vec<Option<&Value>> = emitted[PANEL_WINDOWS]
    .as_array()
    .unwrap()
    .iter()
    .map(|window| window.get(PANEL_EXPIRED))
    .collect();
  assert_eq!(marks, vec![Some(&Value::Bool(true)), None]);
  assert!(
    entry[PANEL_WINDOWS]
      .as_array()
      .unwrap()
      .iter()
      .all(|window| window.get(PANEL_EXPIRED).is_none())
  );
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

  let labels: Vec<String> = accounts()
    .derive(&host, &cfg)
    .unwrap()
    .iter()
    .map(|account| account.label().to_string())
    .collect();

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
  invite.0.arm_backoff(None);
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
  let logins = accounts().derive(&host, &cfg).unwrap();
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
  let entry = entry_json.as_object().unwrap().clone();

  let mut emitted = entry.clone();
  invite.annotate(&mut emitted, UtcDateTime::now()).unwrap();
  assert_eq!(emitted["login_required"], json!(pool_dir.display().to_string()));
  fs::create_dir_all(&pool_dir).unwrap();
  fs::write(pool_dir.join(CREDENTIALS_FILE), r#"{"claudeAiOauth":{"accessToken":"synthetic"}}"#)
    .unwrap();
  let mut emitted = entry.clone();
  invite.annotate(&mut emitted, UtcDateTime::now()).unwrap();
  assert!(!emitted.contains_key("login_required"));

  let mut expired = entry.clone();
  invite.annotate(&mut expired, UtcDateTime::parse("2026-01-02T00:00:00+00:00").unwrap()).unwrap();
  let marks: Vec<Option<&Value>> = expired[PANEL_WINDOWS]
    .as_array()
    .unwrap()
    .iter()
    .map(|window| window.get(PANEL_EXPIRED))
    .collect();
  assert_eq!(marks, vec![Some(&Value::Bool(true)), None]);
  assert!(
    entry[PANEL_WINDOWS]
      .as_array()
      .unwrap()
      .iter()
      .all(|window| window.get(PANEL_EXPIRED).is_none())
  );

  let mut main_emitted = entry.clone();
  main.annotate(&mut main_emitted, UtcDateTime::now()).unwrap();
  assert!(!main_emitted.contains_key("login_required"));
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
    let mut emitted = Map::new();
    invite.annotate(&mut emitted, now).unwrap();
    emitted.contains_key("login_required")
  };

  assert!(is_marked(), "absent credentials need a login");
  fs::create_dir_all(&pool_dir).unwrap();
  fs::write(pool_dir.join(CREDENTIALS_FILE), r#"{"claudeAiOauth":{"accessToken":"synthetic"}}"#)
    .unwrap();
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

  ledger
    .record(hold.clone(), CooldownReason::AuthRefused, "authentication refused", None, now)
    .unwrap();
  assert!(is_marked(), "an active refused authentication needs a login");
  ledger.clear(&hold).unwrap();

  let past = UtcDateTime::parse("2000-01-01T00:00:00+00:00").unwrap();
  ledger
    .record(hold.clone(), CooldownReason::AuthRefused, "authentication refused", Some(past), now)
    .unwrap();
  assert!(!is_marked(), "a refused authentication that has passed its cooldown needs no login");
}

#[test]
fn only_a_quota_hold_lists_as_a_cooldown_and_only_a_refused_authentication_marks_the_login() {
  let root = tempfile::tempdir().unwrap();
  let host = host_at(root.path());
  let pool_dir = root.path().join(".claude-invite-1");
  let cfg = pool_config(root.path(), &[("invite-1", &pool_dir)]);
  let logins = accounts().derive(&host, &cfg).unwrap();
  let invite = &logins[1];
  fs::create_dir_all(&pool_dir).unwrap();
  fs::write(pool_dir.join(CREDENTIALS_FILE), r#"{"claudeAiOauth":{"accessToken":"synthetic"}}"#)
    .unwrap();
  let ledger = QuotaLedger::open(root.path());
  let hold = account_bucket("invite-1", ALL_MODELS);
  let now = UtcDateTime::now();
  let emit = || {
    let mut emitted = Map::new();
    invite.annotate(&mut emitted, now).unwrap();
    emitted
  };

  for (reason, listed) in [
    (CooldownReason::QuotaError, true),
    (CooldownReason::AccessRefused, false),
    (CooldownReason::Timeout, false),
    (CooldownReason::IterationFailure, false),
  ] {
    ledger.record(hold.clone(), reason, "synthetic", None, now).unwrap();
    let emitted = emit();
    assert_eq!(emitted.contains_key("cooldowns"), listed, "{reason:?}");
    assert!(!emitted.contains_key("login_required"), "{reason:?}");
    ledger.clear(&hold).unwrap();
  }

  ledger
    .record(hold.clone(), CooldownReason::AuthRefused, "authentication refused", None, now)
    .unwrap();
  let emitted = emit();
  assert!(emitted.contains_key("login_required"));
  assert!(!emitted.contains_key("cooldowns"));
}

#[test]
fn a_stale_reading_names_the_refresh_refusal_that_keeps_it_or_says_stale() {
  let root = tempfile::tempdir().unwrap();
  let host = host_at(root.path());
  let pool_dir = root.path().join(".claude-invite-1");
  let cfg = pool_config(root.path(), &[("invite-1", &pool_dir)]);
  let accounts = accounts();
  let logins = accounts.derive(&host, &cfg).unwrap();
  let invite = accounts.by_dir.lock().unwrap().get(&pool_dir).cloned().unwrap();
  let entry = json!({
    "provider": "claude",
    "account": "invite-1",
    "fetched_at": "2026-01-01T00:00:00+00:00",
    "windows": [],
  })
  .as_object()
  .unwrap()
  .clone();
  let stale_reason_at = |at: &str| {
    let mut emitted = entry.clone();
    logins[1].annotate(&mut emitted, UtcDateTime::parse(at).unwrap()).unwrap();
    emitted.get("stale_reason").cloned()
  };

  assert_eq!(
    stale_reason_at("2026-01-01T00:09:00+00:00"),
    None,
    "a reading under ten minutes old is fresh"
  );
  assert_eq!(stale_reason_at("2026-01-01T00:11:00+00:00"), Some(json!("stale")));
  invite.0.set_refresh_failure(Some("refresh 429".to_string()));
  assert_eq!(
    stale_reason_at("2026-01-01T00:09:00+00:00"),
    Some(json!("refresh 429")),
    "a refusal explains the kept reading whatever its age"
  );
  invite.0.set_refresh_failure(None);
  assert_eq!(
    stale_reason_at("2026-01-01T00:11:00+00:00"),
    Some(json!("stale")),
    "a success clears the refusal"
  );
}

#[tokio::test]
async fn a_token_that_a_peer_already_renewed_is_reused_without_a_refresh_call() {
  let root = tempfile::tempdir().unwrap();
  let path = root.path().join(CREDENTIALS_FILE);
  fs::write(&path, r#"{"claudeAiOauth":{"accessToken":"renewed-by-peer","refreshToken":"r"}}"#)
    .unwrap();
  let account = ClaudeQuotaAccount::new(
    "invite-1",
    path,
    Arc::new(ClaudeAccountState::default()),
    Arc::new(QuotaLedger::open(root.path())),
    Arc::new(test_support::quota_http()),
  );

  let access = account.reauthenticate("stale-token").await.unwrap();

  assert_eq!(access, Some("renewed-by-peer".to_string()));
}

/// A loopback usage endpoint that answers its one request with `401`.
fn unauthorized_usage_endpoint() -> String {
  let listener = TcpListener::bind("127.0.0.1:0").unwrap();
  let url = format!("http://{}/usage", listener.local_addr().unwrap());
  thread::spawn(move || {
    let (mut stream, _) = listener.accept().unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    while reader.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
      line.clear();
    }
    stream
      .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
      .unwrap();
  });
  url
}

#[ignore = "integration"]
#[tokio::test]
async fn a_401_leaves_a_login_that_a_live_keyed_round_uses_unrenewed() {
  let root = tempfile::tempdir().unwrap();
  let credentials = root.path().join(CREDENTIALS_FILE);
  let before =
    r#"{"claudeAiOauth":{"accessToken":"tok-held","refreshToken":"ref-held","expiresAt":1000}}"#;
  fs::write(&credentials, before).unwrap();
  let runs = root.path().join("runs");
  let program = root.path().join("stub-claude");
  charliebot_shell_harness::write_executable(
    &program,
    format!("#!/bin/sh\necho run >> '{}'\nexit 1\n", runs.display()),
  );

  let state = Arc::new(ClaudeAccountState::default());
  state.quota.user_agent.get_or_init(|| async { "claude-code/test".to_string() }).await;
  let reservations = Arc::new(ReservationTable::new(true));
  state.bind_reservations(Arc::clone(&reservations)).unwrap();
  let round = reservations.reserve_promoting(
    &account_bucket("ext-held", ALL_MODELS),
    "round-a",
    true,
    None,
    UtcDateTime::now(),
  );
  let http = QuotaHttp::new(
    test_support::quota_http().client,
    &unauthorized_usage_endpoint(),
    CliRenewal::with_program(program.into_os_string()),
  );
  let account = ClaudeQuotaAccount::new(
    "ext-held",
    credentials.clone(),
    Arc::clone(&state),
    Arc::new(QuotaLedger::open(root.path())),
    Arc::new(http),
  );

  assert!(account.read_round().await.unwrap().is_none());
  assert!(!runs.exists(), "the stub CLI does not run for a login a live round uses");
  assert_eq!(fs::read_to_string(&credentials).unwrap(), before);

  drop(round);
  assert!(account.reauthenticate("tok-held").await.unwrap().is_none());
  assert!(runs.exists(), "a login whose round has ended is renewed by the stub CLI");
}

#[test]
fn retry_after_reads_delta_seconds_and_an_rfc_2822_date() {
  let now = OffsetDateTime::parse("2026-12-04T10:00:00Z", &Rfc3339).unwrap();
  assert_eq!(retry_after(Some("120"), now), Some(Duration::from_secs(120)));
  assert_eq!(retry_after(Some(" 60 "), now), Some(Duration::from_secs(60)));
  assert_eq!(
    retry_after(Some("Fri, 04 Dec 2026 10:30:00 GMT"), now),
    Some(Duration::from_secs(1800))
  );
  assert_eq!(retry_after(Some("Fri, 04 Dec 2026 09:00:00 GMT"), now), Some(Duration::ZERO));
  assert_eq!(retry_after(Some("soon"), now), None);
  assert_eq!(retry_after(None, now), None);
}

/// The usage response of an account without a five-hour limit: no five-hour field and no `session` entry in `limits`.
fn no_five_hour_limit_response() -> Value {
  json!({
    "five_hour": null,
    "seven_day": {"utilization": 58.0, "resets_at": "2027-01-04T00:48:00+00:00"},
    "limits": [
      {"kind": "weekly_all", "group": "weekly", "percent": 58, "resets_at": "2027-01-04T00:48:00+00:00", "scope": null},
      {"kind": "weekly_scoped", "group": "weekly", "percent": 0, "resets_at": "2027-01-04T00:48:00+00:00",
       "scope": {"model": {"display_name": "Fable"}}},
    ],
  })
}

/// The account-wide five-hour window the panel stores for `raw`, when it stores one.
fn stored_five_hour(raw: &Value) -> Option<Value> {
  let usage = transform_response(raw, "main", &QuotaState::default()).unwrap();
  usage[PANEL_WINDOWS]
    .as_array()
    .unwrap()
    .iter()
    .find(|window| window[PANEL_WINDOW_MINUTES] == 300 && window.get(PANEL_SCOPE_LABEL).is_none())
    .cloned()
}

#[test]
fn only_a_response_that_states_no_five_hour_limit_stores_no_five_hour_window() {
  let without = no_five_hour_limit_response();
  assert_eq!(stored_five_hour(&without), None);
  let mut absent_field = without.clone();
  absent_field.as_object_mut().unwrap().remove("five_hour");
  assert_eq!(stored_five_hour(&absent_field), None);

  let session = json!({"kind": "session", "group": "session", "percent": 0, "scope": null});
  let mut idle = without.clone();
  idle["limits"].as_array_mut().unwrap().push(session);
  assert_eq!(stored_five_hour(&idle).unwrap()[PANEL_UTILIZATION], Value::Null);
  idle["five_hour"] = json!({"utilization": 0, "resets_at": null});
  assert_eq!(stored_five_hour(&idle).unwrap()[PANEL_UTILIZATION], json!(0.0));

  let mut no_list = without;
  no_list.as_object_mut().unwrap().remove("limits");
  assert_eq!(stored_five_hour(&no_list).unwrap()[PANEL_UTILIZATION], Value::Null);
}

#[test]
fn a_login_without_a_five_hour_limit_takes_no_reservation_until_an_event_states_a_five_hour_window()
{
  let root = tempfile::tempdir().unwrap();
  let dir = root.path().join("north");
  fs::create_dir_all(&dir).unwrap();
  fs::write(dir.join(CREDENTIALS_FILE), r#"{"claudeAiOauth":{"accessToken":"synthetic"}}"#)
    .unwrap();
  let fixture = test_support::pool_fixture(
    &root.path().join("home"),
    &test_support::claude_config(&[("north", &dir)]),
  )
  .unwrap();
  let account = ClaudeQuotaAccount::new(
    "north",
    dir.join(CREDENTIALS_FILE),
    Arc::clone(&fixture.state),
    Arc::new(QuotaLedger::open(root.path())),
    Arc::new(test_support::quota_http()),
  );
  let mut entry =
    transform_response(&no_five_hour_limit_response(), "north", &QuotaState::default()).unwrap();
  entry.insert(PANEL_FETCHED_AT.to_string(), json!("2026-12-29T23:00:00+00:00"));
  account.restore(&entry).unwrap();
  let now = UtcDateTime::parse("2026-12-29T23:00:04+00:00").unwrap();
  // Twenty runs hold the whole of a five-hour window.
  let bucket = account_bucket("north", ALL_MODELS);
  let _holds: Vec<_> = (0..20)
    .map(|run| {
      let key = format!("run-{run}");
      fixture.pool.reservations().reserve_promoting(&bucket, &key, false, None, now)
    })
    .collect();
  let option = fixture.cfg.backends.options[0].id.clone();
  let tier = || {
    let selector = fixture.pool.selector(&fixture.cfg);
    selector.peek(&option, &SelectionContext::new(now)).unwrap().choice.unwrap().tier
  };
  let reserved = || {
    let mut emitted = entry.clone();
    account.annotate(&mut emitted, now).unwrap();
    emitted.get(PANEL_RESERVED_PCT).cloned()
  };

  assert_eq!(tier(), Tier::Healthy);
  assert_eq!(reserved(), None);

  claude_accounts::observe_rate_limit(
    &fixture.state,
    "north",
    &json!({"unifiedWindows": {"five_hour": {"utilization": 0.10}}}),
    Some(UtcDateTime::parse("2026-12-29T23:00:01+00:00").unwrap()),
  );
  assert_eq!(tier(), Tier::Overflow);
  assert_eq!(reserved(), Some(json!(100)));

  claude_accounts::observe_rate_limit(
    &fixture.state,
    "north",
    &json!({"unifiedWindows": {"seven_day": {"utilization": 0.58}}}),
    Some(UtcDateTime::parse("2026-12-29T23:00:02+00:00").unwrap()),
  );
  assert_eq!(tier(), Tier::Overflow);
  assert_eq!(reserved(), Some(json!(100)));

  entry.insert(PANEL_FETCHED_AT.to_string(), json!("2026-12-29T23:00:03+00:00"));
  account.restore(&entry).unwrap();
  assert_eq!(tier(), Tier::Healthy);
}
