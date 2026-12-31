use super::*;

#[tokio::test]
async fn a_row_broken_by_a_stored_link_failure_runs_no_link_probe_and_keeps_the_failure() {
  let dir = tempfile::tempdir().expect("a temporary home");
  let state_path = dir.path().join("host_auth.json");
  let mut state = crate::state_file::empty_state();
  state.insert(
    "hosts".to_string(),
    json!([{"alias": "host1", "hostname": "host1.example.internal", "status": "router-rejected", "detail": ""}]),
  );
  state.insert("logins".to_string(), json!({"router-host1": {"link_match": "fail"}}));
  crate::state_file::save_state(&state, &state_path).expect("the state writes");
  let login: BrowserLoginConfig = serde_json::from_value(json!({
    "name": "router-host1",
    "label": "host1 login router",
    "host": "host1",
    "login_command": ["/nonexistent/login"],
    "approval_url_pattern": "https://device\\.example\\S*",
    "readback_command": ["/bin/true"],
  }))
  .expect("the login config parses");

  let ran = probe_waiting_login(&state_path, &dir.path().join("ssh_config"), &login)
    .await
    .expect("a broken row skips its probe without an error");
  assert!(!ran, "a broken row does not probe");
  let kept = crate::state_file::read_state(&state_path).expect("the state reads");
  assert_eq!(
    login_state::login_state(&kept, "router-host1").expect("the record reads").link_match,
    Some(LinkMatch::Fail)
  );
}

#[tokio::test]
async fn a_row_that_needs_approval_runs_its_link_probe() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let dir = tempfile::tempdir().expect("a temporary home");
  let state_path = dir.path().join("host_auth.json");
  let mut state = crate::state_file::empty_state();
  state.insert(
    "hosts".to_string(),
    json!([{"alias": "host1", "hostname": "host1.example.internal", "status": "router-rejected", "detail": ""}]),
  );
  crate::state_file::save_state(&state, &state_path).expect("the state writes");
  let login: BrowserLoginConfig = serde_json::from_value(json!({
    "name": "router-host1",
    "label": "host1 login router",
    "host": "host1",
    "login_command": ["/nonexistent/login"],
    "approval_url_pattern": "https://device\\.example\\S*",
    "readback_command": ["/bin/true"],
  }))
  .expect("the login config parses");

  let ran = probe_waiting_login(&state_path, &dir.path().join("ssh_config"), &login)
    .await
    .expect("a row that needs approval probes");
  assert!(ran, "a row that needs approval runs its probe");
  let kept = crate::state_file::read_state(&state_path).expect("the state reads");
  assert_eq!(
    login_state::login_state(&kept, "router-host1").expect("the record reads").link_match,
    Some(LinkMatch::Fail),
    "the probe ran: its missing login command records a failed link"
  );
}

#[test]
fn the_countdown_shows_its_two_largest_units() {
  assert_eq!(format_remaining(3 * 86400 + 21 * 3600 + 59), "3 d 21 h");
  assert_eq!(format_remaining(12 * 3600 + 36 * 60 + 5), "12 h 36 m");
  assert_eq!(format_remaining(9 * 60 + 30), "9 m");
}

#[test]
fn a_row_id_names_a_login_or_a_host_and_nothing_else() {
  assert!(matches!(parse_id("login:router-host1"), Some(RowId::Login("router-host1"))));
  assert!(matches!(parse_id("host:host0"), Some(RowId::Host("host0"))));
  assert!(parse_id("hosts:host0").is_none());
  assert!(parse_id("host0").is_none());
}

#[test]
fn a_stored_link_failure_breaks_only_a_row_that_needs_a_login() {
  let now = timestamps::parse("2026-11-18T16:00:00+00:00").expect("the stamp parses");
  let config = |name: &str| -> BrowserLoginConfig {
    serde_json::from_value(json!({
      "name": name,
      "label": name,
      "login_command": ["/bin/true"],
      "approval_url_pattern": "https://device\\.example\\S*",
      "readback_command": ["/bin/true"],
    }))
    .expect("the login config parses")
  };
  let logins = vec![config("working"), config("needing")];
  let mut state = crate::state_file::empty_state();
  let checked = "2026-11-18T16:00:00+00:00";
  state.insert(
    "logins".to_string(),
    json!({
      "working": {"status": "ok", "detail": "valid", "last_check_at": checked, "link_match": "fail"},
      "needing": {"status": "needs_user", "detail": "not logged in", "last_check_at": checked, "link_match": "fail"},
    }),
  );
  let table = rows(&state, None, &logins, &[], now).expect("the rows build");
  let row_of =
    |id: &str| table.iter().find(|row| row["id"] == json!(id)).expect("the row is listed").clone();
  assert_eq!(
    row_of("login:working")["state"],
    json!("ok"),
    "a passing check is not broken by its link failure"
  );
  let needing = row_of("login:needing");
  assert_eq!(
    needing["state"],
    json!("broken"),
    "a row that needs a login with a failed link probe is broken"
  );
  assert_eq!(needing["detail"], json!(LINK_NOT_FOUND_DETAIL));
}

#[test]
fn the_status_route_summary_lists_each_row_once() {
  let rows = vec![
    json!({"id": "login:a", "state": "needs_user"}),
    json!({"id": "login:b", "state": "broken"}),
    json!({"id": "host:c", "state": "unreachable"}),
    json!({"id": "host:d", "state": "ok"}),
  ];
  assert_eq!(
    summary(&rows, &[]),
    json!({"needs_user": ["login:a"], "broken": ["login:b"], "due_for_renewal": []})
  );
}

/// The table of one login named `login`, with its stored status and last approval, and the hosts in `hosts`.
fn table_of(
  lifetime: Option<u64>,
  status: &str,
  approved: Option<&str>,
  now: OffsetDateTime,
) -> Vec<Value> {
  let logins = vec![login_config("login", lifetime)];
  let mut state = crate::state_file::empty_state();
  state.insert(
    "logins".to_string(),
    json!({"login": {"status": status, "detail": "", "last_approved_at": approved}}),
  );
  rows(&state, None, &logins, &[], now).expect("the rows build")
}

fn login_config(name: &str, lifetime: Option<u64>) -> BrowserLoginConfig {
  serde_json::from_value(json!({
    "name": name,
    "label": name,
    "login_command": ["/bin/true"],
    "approval_url_pattern": "https://device\\.example\\S*",
    "readback_command": ["/bin/true"],
    "lifetime_sec": lifetime,
  }))
  .expect("the login config parses")
}

#[test]
fn a_login_with_a_lifetime_and_an_approval_shows_both_times() {
  let now = timestamps::parse("2026-11-20T12:00:00+00:00").expect("the stamp parses");
  let approved = now - Duration::seconds(2 * 86400 + 9 * 3600);
  let row = table_of(Some(7 * 86400), "ok", Some(&isoformat(approved)), now).remove(0);
  assert!(
    row["approved_text"].as_str().expect("the text").ends_with("\n2 d 9 h ago"),
    "{}",
    row["approved_text"]
  );
  let expires = row["expires_text"].as_str().expect("the text");
  assert!(expires.ends_with("\nin 4 d 15 h"), "{expires}");
  assert_eq!(
    row["expires_unix"],
    json!((approved + Duration::seconds(7 * 86400)).unix_timestamp())
  );
  assert_eq!(row["expiry_soon"], json!(false));
}

#[test]
fn an_approval_without_a_lifetime_shows_its_time_and_a_dash_for_the_expiry() {
  let now = timestamps::parse("2026-11-20T12:00:00+00:00").expect("the stamp parses");
  let approved = now - Duration::seconds(5400);
  let row = table_of(None, "ok", Some(&isoformat(approved)), now).remove(0);
  assert!(
    row["approved_text"].as_str().expect("the text").ends_with("\n1 h 30 m ago"),
    "{}",
    row["approved_text"]
  );
  assert_eq!(row["expires_text"], json!(NO_LIFETIME));
  assert_eq!(row["expires_unix"], json!(null));
}

#[test]
fn a_login_never_approved_shows_the_reason_in_each_cell() {
  let now = timestamps::parse("2026-11-20T12:00:00+00:00").expect("the stamp parses");
  let with_lifetime = table_of(Some(86400), "needs_user", None, now).remove(0);
  assert_eq!(with_lifetime["approved_text"], json!(NO_APPROVAL));
  assert_eq!(with_lifetime["expires_text"], json!(NO_APPROVAL));
  let without_lifetime = table_of(None, "needs_user", None, now).remove(0);
  assert_eq!(without_lifetime["approved_text"], json!(NO_APPROVAL));
  assert_eq!(
    without_lifetime["expires_text"],
    json!(NO_LIFETIME),
    "the lifetime is the first missing input"
  );
}

#[test]
fn a_host_row_without_a_login_shows_no_browser_login_in_both_cells() {
  let now = timestamps::parse("2026-11-20T12:00:00+00:00").expect("the stamp parses");
  let mut state = crate::state_file::empty_state();
  state.insert(
    "hosts".to_string(),
    json!([{"alias": "host0", "hostname": "host0.example.internal", "status": "ok"}]),
  );
  let row = rows(&state, None, &[], &[], now).expect("the rows build").remove(0);
  assert_eq!(row["copy_command"], json!(""), "an available host asks for no command");
  assert_eq!(row["approved_text"], json!(NO_BROWSER_LOGIN));
  assert_eq!(row["expires_text"], json!(NO_BROWSER_LOGIN));
  assert_eq!(row["expires_unix"], json!(null));
}

#[test]
fn a_lifetime_that_passed_reads_ended_and_stays_available_while_the_check_passes() {
  let now = timestamps::parse("2026-11-20T00:00:00+00:00").expect("the stamp parses");
  let approved = Some("2026-11-18T00:16:29+00:00");
  let row = table_of(Some(86400), "ok", approved, now).remove(0);
  assert_eq!(
    row["state"],
    json!("ok"),
    "a passed lifetime with a passing check is still available"
  );
  assert!(
    row["expires_text"].as_str().expect("the text").ends_with("\nended 23 h 43 m ago"),
    "{}",
    row["expires_text"]
  );
  assert_eq!(row["expiry_soon"], json!(false));
  let row = table_of(Some(86400), "needs_user", approved, now).remove(0);
  assert_eq!(row["state"], json!("needs_user"), "a row that no longer answers is not available");
  assert!(
    row["expires_text"].as_str().expect("the text").ends_with("\nended 23 h 43 m ago"),
    "{}",
    row["expires_text"]
  );
}

fn last_attempt_row(already_signed_in: bool) -> Value {
  let now = timestamps::parse("2026-12-10T21:00:00+00:00").expect("the stamp parses");
  let logins = vec![login_config("login", None)];
  let mut last_attempt = json!({
    "outcome": "approved",
    "started_at": "2026-12-10T20:00:00+00:00",
    "finished_at": "2026-12-10T20:01:00+00:00",
    "last_line": "",
    "readback_exit": 0,
    "readback_output": ""
  });
  if already_signed_in {
    last_attempt["already_signed_in"] = json!(true);
  }
  let mut state = crate::state_file::empty_state();
  state.insert(
    "logins".to_string(),
    json!({"login": {
      "status": "ok",
      "last_approved_at": "2026-12-10T19:00:00+00:00",
      "last_attempt": last_attempt
    }}),
  );
  rows(&state, None, &logins, &[], now).expect("the rows build").remove(0)
}

#[test]
fn a_signed_in_attempt_keeps_its_label_in_the_row_and_debug_message() {
  let row = last_attempt_row(true);
  assert!(
    row["last_text"]
      .as_str()
      .expect("the row text")
      .starts_with("Last attempt: already signed in, finished ")
  );
  assert!(
    row["debug_message"]
      .as_str()
      .expect("the debug message")
      .contains("Last attempt: already signed in\n"),
    "{}",
    row["debug_message"]
  );
}

#[test]
fn a_real_approval_keeps_its_label_in_the_row_and_debug_message() {
  let row = last_attempt_row(false);
  assert!(
    row["last_text"]
      .as_str()
      .expect("the row text")
      .starts_with("Last attempt: approved, finished ")
  );
  assert!(
    row["debug_message"].as_str().expect("the debug message").contains("Last attempt: approved\n"),
    "{}",
    row["debug_message"]
  );
}

#[test]
fn a_login_is_soon_under_three_days_and_a_short_lived_one_in_its_last_quarter() {
  let now = timestamps::parse("2026-11-20T12:00:00+00:00").expect("the stamp parses");
  let row_with = |lifetime: i64, left: i64| {
    let approved = now - Duration::seconds(lifetime - left);
    let lifetime = u64::try_from(lifetime).expect("a lifetime");
    table_of(Some(lifetime), "ok", Some(&isoformat(approved)), now).remove(0)
  };
  let (day, hour) = (86400, 3600);
  let cases = [
    ("2 d 23 h left of a week", 7 * day, 3 * day - hour, true),
    ("3 d 1 h left of a week", 7 * day, 3 * day + hour, false),
    ("5 h left of a day", day, 5 * hour, true),
    ("7 h left of a day", day, 7 * hour, false),
    ("17 h left of three days", 3 * day, 17 * hour, true),
    ("19 h left of three days", 3 * day, 19 * hour, false),
    ("a login past its end", 7 * day, -hour, false),
  ];
  for (name, lifetime, left, soon) in cases {
    let row = row_with(lifetime, left);
    assert_eq!(row["expiry_soon"], json!(soon), "{name}");
    assert_eq!(row["state"], json!("ok"), "{name}");
    assert_eq!(row["state_label"] == json!("Renew soon"), soon, "{name}");
  }
}

/// One login's catalog renewal verdict: the state file holds `login`'s record under its own name with `status` and
/// `approved` as its approval, and `check_hosts` is the Tailscale check-mode list.
fn renewal_of(
  login: &BrowserLoginConfig,
  status: &str,
  approved: Option<OffsetDateTime>,
  check_hosts: &[String],
  now: OffsetDateTime,
) -> Option<LoginRenewal> {
  let mut state = crate::state_file::empty_state();
  let mut logins = Map::new();
  logins.insert(
    login.name.clone(),
    json!({"status": status, "last_approved_at": approved.map(isoformat)}),
  );
  state.insert("logins".to_string(), Value::Object(logins));
  catalog(&state, None, std::slice::from_ref(login), check_hosts, now)
    .expect("the catalog builds")
    .remove(0)
    .renewal
}

#[test]
fn the_catalog_gives_a_working_login_its_renewal_verdict() {
  let now = timestamps::parse("2026-11-20T12:00:00+00:00").expect("the stamp parses");
  let day = 86400i64;
  // ends_at is the approval plus the lifetime; left is ends_at minus now. `approved` places the end `left` ahead.
  let approved = |lifetime: i64, left: Duration| now + left - Duration::seconds(lifetime);
  let end = |left: Duration| now + left;
  // Due inside the page's limit: under three days for a login whose lifetime is longer, the last quarter of a short
  // one — the boundary the page's `expiry_soon` mark and the watch registration share.
  for (name, lifetime, left) in [
    ("a week left of three days", 7 * day, Duration::days(3) - Duration::minutes(1)),
    ("six hours left of a day", day, Duration::hours(6) - Duration::minutes(1)),
  ] {
    let login = login_config("login", Some(u64::try_from(lifetime).expect("a lifetime")));
    assert_eq!(
      renewal_of(&login, "ok", Some(approved(lifetime, left)), &[], now),
      Some(LoginRenewal::Due { ends_at: end(left) }),
      "{name}"
    );
  }
  // Not due a minute past the limit, while the row needs the user, on demand, or has no end to count.
  for (name, lifetime, left) in [
    ("three days and a minute of a week", 7 * day, Duration::days(3) + Duration::minutes(1)),
    ("six hours and a minute of a day", day, Duration::hours(6) + Duration::minutes(1)),
  ] {
    let login = login_config("login", Some(u64::try_from(lifetime).expect("a lifetime")));
    assert_eq!(renewal_of(&login, "ok", Some(approved(lifetime, left)), &[], now), None, "{name}");
  }
  let week = login_config("login", Some(u64::try_from(7 * day).expect("a lifetime")));
  let in_window = approved(7 * day, Duration::days(2));
  assert_eq!(renewal_of(&week, "needs_user", Some(in_window), &[], now), None);
  let mut on_demand = week.clone();
  on_demand.on_demand = true;
  assert_eq!(renewal_of(&on_demand, "ok", Some(in_window), &[], now), None);
  assert_eq!(
    renewal_of(&login_config("login", None), "ok", Some(now - Duration::days(1)), &[], now),
    None,
    "a login with no lifetime has no end to be due by"
  );
  // Past its end while the cached ok still stands.
  assert_eq!(
    renewal_of(&week, "ok", Some(approved(7 * day, Duration::days(-1))), &[], now),
    Some(LoginRenewal::Overdue { ends_at: end(Duration::days(-1)) })
  );
}

#[test]
fn a_check_mode_login_inside_the_limit_is_held_not_due() {
  let now = timestamps::parse("2026-11-20T12:00:00+00:00").expect("the stamp parses");
  let mut login = login_config("login", Some(7 * 86400));
  login.host = Some("host1".to_string());
  let mut state = crate::state_file::empty_state();
  state.insert(
    "hosts".to_string(),
    json!([{"alias": "host1", "hostname": "host1.example.internal", "status": "ok", "detail": "",
      "last_probe_at": "2026-11-20T11:59:00+00:00"}]),
  );
  let check_hosts = vec!["host1".to_string()];
  // The same host under another of its names is held too: Start gives no early link for it either.
  let ssh_hosts =
    crate::ssh_config::parse_hosts("Host host1 host1-alias\n  HostName host1.example.internal\n")
      .expect("the ssh config parses");
  let aliased = BrowserLoginConfig { host: Some("host1-alias".to_string()), ..login.clone() };
  let mut aliased_state = state.clone();
  aliased_state.insert(
    "logins".to_string(),
    json!({"login": {"status": "ok", "last_approved_at": isoformat(now - Duration::days(5))}}),
  );
  let row =
    catalog(&aliased_state, Some(&ssh_hosts), std::slice::from_ref(&aliased), &check_hosts, now)
      .expect("the catalog builds")
      .remove(0);
  assert_eq!(row.renewal, Some(LoginRenewal::Held), "{row:?}");
  let mut row_of = |approved: OffsetDateTime| {
    state.insert(
      "logins".to_string(),
      json!({"login": {"status": "ok", "last_approved_at": isoformat(approved)}}),
    );
    catalog(&state, None, std::slice::from_ref(&login), &check_hosts, now)
      .expect("the catalog builds")
      .remove(0)
      .renewal
  };
  // Two days left of a week: inside the limit, but Tailscale gives a new link only after the approval ends.
  assert_eq!(row_of(now - Duration::days(5)), Some(LoginRenewal::Held));
  // Six days left: outside the limit. One day past the end: the approval has ended, so a new link is available and
  // the login asks as an overdue one does.
  assert_eq!(row_of(now - Duration::days(1)), None);
  // The host probe of 11:59 is later than this end, so it read `ok` since the end.
  assert_eq!(row_of(now - Duration::days(8)), None);
  // An end a second ago is later than that probe: the `ok` is from before the end.
  let ends_at = now - Duration::seconds(1);
  assert_eq!(row_of(ends_at - Duration::days(7)), Some(LoginRenewal::Overdue { ends_at }));
}

#[test]
fn an_ok_read_after_the_recorded_end_asks_nothing() {
  let now = timestamps::parse("2026-11-20T12:00:00+00:00").expect("the stamp parses");
  let login = login_config("login", Some(7 * 86400));
  // Approved eight days ago, so the recorded end passed a day ago.
  let row_of = |checked: OffsetDateTime| {
    let mut state = crate::state_file::empty_state();
    state.insert(
      "logins".to_string(),
      json!({"login": {"status": "ok", "last_approved_at": isoformat(now - Duration::days(8)),
        "last_check_at": isoformat(checked)}}),
    );
    catalog(&state, None, std::slice::from_ref(&login), &[], now)
      .expect("the catalog builds")
      .remove(0)
  };
  // Renewed in a terminal: the check reads `ok` after the end, and the approval stays old.
  let renewed = row_of(now - Duration::hours(1));
  assert_eq!(renewed.renewal, None);
  assert!(!renewed.asks());
  // The cached `ok` from before the end keeps asking.
  let cached = row_of(now - Duration::days(2));
  assert_eq!(cached.renewal, Some(LoginRenewal::Overdue { ends_at: now - Duration::days(1) }));
  assert!(cached.asks());
}

#[test]
fn a_claude_login_is_due_by_its_credentials_end_and_a_new_far_end_clears_it() {
  let config_dir = tempfile::tempdir().expect("the Claude config directory is created");
  let mut login = login_config("claude-x", None);
  login.claude_config_dir = Some(config_dir.path().to_path_buf());
  let now = timestamps::parse("2026-12-17T18:10:00+00:00").expect("the stamp parses");
  let credentials = config_dir.path().join(".credentials.json");
  let state = crate::state_file::empty_state();
  let ends_at = |left: Duration| now + left;
  let row_of = |left: Duration| {
    let end_ms = ends_at(left).unix_timestamp() * 1000;
    let access_ms = (now.unix_timestamp() + 3600) * 1000;
    std::fs::write(
      &credentials,
      format!(
        r#"{{"claudeAiOauth":{{"accessToken":"synthetic","expiresAt":{access_ms},"refreshToken":"synthetic","refreshTokenExpiresAt":{end_ms}}}}}"#
      ),
    )
    .expect("the credential file writes");
    catalog(&state, None, std::slice::from_ref(&login), &[], now)
      .expect("the catalog builds")
      .remove(0)
      .renewal
  };
  // Two days twelve hours left: due. The recorded boundary: three days and a minute is not, three days minus one
  // minute is.
  assert_eq!(
    row_of(Duration::days(2) + Duration::hours(12)),
    Some(LoginRenewal::Due { ends_at: ends_at(Duration::days(2) + Duration::hours(12)) })
  );
  assert_eq!(row_of(Duration::days(3) + Duration::minutes(1)), None);
  assert_eq!(
    row_of(Duration::days(3) - Duration::minutes(1)),
    Some(LoginRenewal::Due { ends_at: ends_at(Duration::days(3) - Duration::minutes(1)) })
  );
  // A renewal that moves the end seven days out clears the verdict: the watch finishes and the ask is gone.
  assert_eq!(row_of(Duration::days(7)), None);
  // Past its end under the cached ok it asks as a needs_user login does.
  assert_eq!(
    row_of(Duration::days(-1)),
    Some(LoginRenewal::Overdue { ends_at: ends_at(Duration::days(-1)) })
  );
}

#[test]
fn the_due_list_names_the_logins_due_for_renewal_for_the_status_summary() {
  let now = timestamps::parse("2026-11-20T12:00:00+00:00").expect("the stamp parses");
  let day = 86400i64;
  let mut held = login_config("held", Some(u64::try_from(7 * day).expect("a lifetime")));
  held.host = Some("host1".to_string());
  let logins = vec![
    login_config("due", Some(u64::try_from(7 * day).expect("a lifetime"))),
    login_config("fine", Some(u64::try_from(7 * day).expect("a lifetime"))),
    login_config("needs", None),
    held,
  ];
  let mut state = crate::state_file::empty_state();
  state.insert(
    "hosts".to_string(),
    json!([{"alias": "host1", "hostname": "host1.example.internal", "status": "ok", "detail": "",
      "last_probe_at": "2026-11-20T11:59:00+00:00"}]),
  );
  let approved = isoformat(now - Duration::days(5));
  state.insert(
    "logins".to_string(),
    json!({
      "due": {"status": "ok", "last_approved_at": approved},
      "fine": {"status": "ok", "last_approved_at": isoformat(now - Duration::days(1))},
      "needs": {"status": "needs_user"},
      "held": {"status": "ok", "last_approved_at": approved},
    }),
  );
  let due =
    renewal_due(&state, None, &logins, &["host1".to_string()], now).expect("the list builds");
  assert_eq!(due, ["login:due"], "the held check-mode login is not due: {due:?}");
}

#[test]
fn the_table_lists_needs_user_attention_renew_soon_unchecked_then_by_expiry_in_config_order() {
  let now = timestamps::parse("2026-11-20T12:00:00+00:00").expect("the stamp parses");
  let ago = |seconds: i64| isoformat(now - Duration::seconds(seconds));
  let logins = vec![
    login_config("unchecked", None),
    login_config("ok-late", Some(7 * 86400)),
    login_config("needs", None),
    login_config("ok-early", Some(86400)),
    login_config("ok-passed", Some(86400)),
    login_config("ok-none", None),
    login_config("broken", Some(86400)),
    login_config("ok-none-2", None),
    login_config("ok-soon", Some(7 * 86400)),
  ];
  let mut state = crate::state_file::empty_state();
  state.insert(
    "logins".to_string(),
    json!({
      "ok-late": {"status": "ok", "last_approved_at": ago(86400)},
      "needs": {"status": "needs_user", "last_approved_at": null},
      "ok-early": {"status": "ok", "last_approved_at": ago(20 * 3600)},
      "ok-passed": {"status": "ok", "last_approved_at": ago(3 * 86400)},
      "ok-none": {"status": "ok"},
      "broken": {"status": "broken", "last_approved_at": ago(2 * 86400)},
      "ok-none-2": {"status": "ok"},
      "ok-soon": {"status": "ok", "last_approved_at": ago(5 * 86400)},
    }),
  );
  state.insert(
    "hosts".to_string(),
    json!([
      {"alias": "host0", "hostname": "host0.example.internal", "status": "ok"},
      {"alias": "host9", "hostname": "host9.example.internal", "status": "unreachable"},
    ]),
  );
  let table = rows(&state, None, &logins, &[], now).expect("the rows build");
  let ids: Vec<&str> = table.iter().map(|row| row["id"].as_str().expect("the id")).collect();
  assert_eq!(
    ids,
    [
      "login:needs",
      "login:broken",
      "host:host9",
      "login:ok-early",
      "login:ok-soon",
      "login:unchecked",
      "login:ok-passed",
      "login:ok-late",
      "login:ok-none",
      "login:ok-none-2",
      "host:host0",
    ]
  );
  let position = |id: &str| {
    table.iter().find(|row| row["id"] == json!(id)).expect("the row")["position"].clone()
  };
  assert_eq!(position("login:needs"), json!(2), "a row keeps its config position");
  assert_eq!(position("host:host9"), json!(10), "host rows follow the logins");
}

#[test]
fn a_host_row_that_needs_the_user_carries_the_command_its_next_step_names() {
  let now = timestamps::parse("2026-11-20T12:00:00+00:00").expect("the stamp parses");
  let mut state = crate::state_file::empty_state();
  state.insert(
    "hosts".to_string(),
    json!([{"alias": "host0", "hostname": "host0.example.internal", "status": "needs-okta"}]),
  );
  let row = rows(&state, None, &[], &[], now).expect("the rows build").remove(0);
  assert_eq!(row["copy_command"], json!("ssh host0 true"));
  assert!(row["next"].as_str().expect("the next step").contains("ssh host0 true"));
}

/// Tailscale gives a check-mode host no new approval link before the current approval ends, so the row and the Start
/// answer name that end. Every other login reads as if no host were in check mode.
#[test]
fn only_a_check_mode_login_names_the_end_it_can_be_renewed_after() {
  let approved = "2026-12-23T00:44:14+00:00";
  let now = timestamps::parse("2026-12-29T20:30:00+00:00").expect("the stamp parses");
  let check_hosts = vec!["checked".to_string()];
  let login = |host: Option<&str>| {
    let mut login = login_config("login", Some(7 * 86400));
    login.host = host.map(str::to_string);
    login
  };
  let state_at = |now: OffsetDateTime| {
    let mut state = crate::state_file::empty_state();
    state.insert(
      "logins".to_string(),
      json!({"login": {"status": "ok", "last_approved_at": approved}}),
    );
    let probed = isoformat(now);
    state.insert(
      "hosts".to_string(),
      json!([
        {"alias": "checked", "status": "ok", "last_probe_at": probed},
        {"alias": "other", "status": "ok", "last_probe_at": probed},
      ]),
    );
    state
  };
  let row = |host: Option<&str>, check_hosts: &[String], now: OffsetDateTime| {
    let logins = [login(host)];
    super::row(&state_at(now), None, &logins, check_hosts, "login:login", now)
      .expect("the rows build")
      .expect("the row is listed")
  };
  let end = |host: Option<&str>, now: OffsetDateTime| {
    pending_check_end(&state_at(now), &[login(host)], &login(host), &check_hosts, now)
      .expect("the record reads")
  };

  let marked = row(Some("checked"), &check_hosts, now);
  assert_eq!(marked["expiry_soon"], json!(true));
  let cell = marked["expires_text"].as_str().expect("the cell").lines().next().expect("the time");
  assert_eq!(end(Some("checked"), now).as_deref(), Some(cell));
  let next = marked["next"].as_str().expect("the next step");
  assert!(next.contains(cell), "the next step names the cell's time: {next}");

  let four_days_left = now - Duration::days(4);
  assert_eq!(row(Some("checked"), &check_hosts, four_days_left)["next"], json!(""));
  assert!(end(Some("checked"), four_days_left).is_some(), "a Start still names the end");
  let past_the_end = now + Duration::days(1);
  assert_eq!(row(Some("checked"), &check_hosts, past_the_end)["next"], json!(""));
  assert_eq!(end(Some("checked"), past_the_end), None);

  for host in [Some("other"), None] {
    assert_eq!(row(host, &check_hosts, now), row(host, &[], now), "{host:?}");
    assert_eq!(end(host, now), None, "{host:?}");
  }
}

/// One approval renews every check-mode login of the same lifetime, so their rows and the Start answer count from the
/// newest one. Every other login counts from its own.
#[test]
fn check_mode_logins_of_one_lifetime_share_the_newest_approval() {
  let older = "2026-12-23T00:44:14+00:00";
  let newest = "2026-12-30T00:46:58+00:00";
  let now = timestamps::parse("2026-12-30T00:53:00+00:00").expect("the stamp parses");
  let week = 7 * 86400;
  let login = |name: &str, lifetime: u64| {
    let mut login = login_config(name, Some(lifetime));
    login.host = Some(name.to_string());
    login
  };
  let logins = [
    login("stale", week),
    login("fresh", week),
    login("never", week),
    login("longer", 2 * week),
    login("unlisted", week),
    login("alone", 3 * week),
  ];
  let check_hosts: Vec<String> =
    ["stale", "fresh", "never", "longer", "alone"].map(str::to_string).to_vec();
  let mut state = crate::state_file::empty_state();
  state.insert(
    "logins".to_string(),
    json!({
      "stale": {"status": "ok", "last_approved_at": older},
      "fresh": {"status": "ok", "last_approved_at": newest},
      "longer": {"status": "ok", "last_approved_at": older},
      "unlisted": {"status": "ok", "last_approved_at": older},
    }),
  );
  let table =
    |check_hosts: &[String]| rows(&state, None, &logins, check_hosts, now).expect("the rows build");
  let shared = table(&check_hosts);
  let own = table(&[]);
  let of = |table: &[Value], name: &str| {
    table.iter().find(|row| row["name"] == json!(name)).expect("the row is listed").clone()
  };

  for name in ["stale", "never"] {
    for field in ["approved_text", "expires_text", "expires_unix", "expiry_soon", "next"] {
      assert_eq!(of(&shared, name)[field], of(&shared, "fresh")[field], "{name} {field}");
    }
  }
  for name in ["longer", "unlisted", "alone"] {
    let (mut with, mut without) = (of(&shared, name), of(&own, name));
    // The sort position is the config's, so the whole row compares.
    assert_eq!(with["position"].take(), without["position"].take());
    assert_eq!(with, without, "{name}");
  }
  assert_eq!(of(&shared, "alone")["approved_text"], json!(NO_APPROVAL));

  let end = pending_check_end(&state, &logins, &logins[0], &check_hosts, now)
    .expect("the records read")
    .expect("the shared approval has not ended");
  let cell = of(&shared, "stale")["expires_text"].as_str().expect("the cell").to_string();
  assert_eq!(cell.lines().next(), Some(end.as_str()));
  eprintln!("RECORDED {} | {} | {end}", of(&shared, "stale")["approved_text"], cell);
}

#[test]
fn a_status_that_is_not_a_probe_verdict_is_refused() {
  assert_eq!(probe_row_state("ok").expect("a probe verdict"), RowState::Ok);
  assert!(probe_row_state("no-such-verdict").is_err());
}

#[test]
fn a_row_on_demand_asks_nobody_and_stands_by_its_state() {
  let now = timestamps::parse("2026-11-20T12:00:00+00:00").expect("the stamp parses");
  let on_demand = |name: &str, lifetime| {
    let mut login = login_config(name, lifetime);
    login.on_demand = true;
    login
  };
  let mut renewing = on_demand("ended", None);
  renewing.host = Some("host1".to_string());
  let mut unreachable = on_demand("unreachable", None);
  unreachable.host = Some("host2".to_string());
  let logins = vec![
    on_demand("ending", Some(7 * 86400)),
    login_config("ok", None),
    renewing,
    on_demand("unchecked", None),
    on_demand("broken", None),
    unreachable,
    login_config("needs", None),
  ];
  let mut state = crate::state_file::empty_state();
  state.insert(
    "logins".to_string(),
    json!({
      "ending": {"status": "ok", "last_approved_at": isoformat(now - Duration::days(6))},
      "broken": {"status": "broken"},
      "needs": {"status": "needs_user"},
      "ok": {"status": "ok"},
    }),
  );
  state.insert(
    "hosts".to_string(),
    json!([
      {"alias": "host1", "hostname": "host1.example.internal", "status": "needs-okta", "detail": "",
        "last_probe_at": "2026-11-20T11:59:00+00:00"},
      {"alias": "host2", "hostname": "host2.example.internal", "status": "unreachable", "detail": "",
        "last_probe_at": "2026-11-20T11:59:00+00:00"},
    ]),
  );
  let table = rows(&state, None, &logins, &[], now).expect("the rows build");
  let ids: Vec<&str> = table.iter().map(|row| row["id"].as_str().expect("the id")).collect();
  assert_eq!(
    ids,
    [
      "login:needs",
      "login:broken",
      "login:unreachable",
      "login:ended",
      "login:unchecked",
      "login:ok",
      "login:ending",
    ]
  );
  assert_eq!(
    summary(&table, &[]),
    json!({"needs_user": ["login:needs"], "broken": ["login:broken"], "due_for_renewal": []})
  );
  // The state stays what a login watch reads, both in the row and in the catalog the watch takes.
  assert_eq!(table[3]["state"], json!("needs_user"));
  assert_eq!(table[3]["on_demand"], json!(true));
  let watched = catalog(&state, None, &logins, &[], now).expect("the catalog builds");
  assert_eq!(watched[2].state, RowState::NeedsUser);
  assert_eq!(table[6]["expiry_soon"], json!(false));
  let home: Vec<String> = crate::attention_rows::attention(&state, None, &logins, now)
    .expect("the attention rows build")
    .into_iter()
    .map(|row| row.id)
    .collect();
  assert_eq!(home, ["login:broken", "login:needs"]);
  assert!(renewed_on_demand(&logins, None, "host1"), "no approval DM names this host");
}
