use super::*;
use crate::login_state::{LinkMatch, LoginStatus};
use crate::probe::{ProbeStatus, build_detail};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use time::Duration;

fn entry(alias: &str, hostname: &str, overrides: &[(&str, Value)]) -> Map<String, Value> {
  let mut entry = new_entry(alias, hostname);
  for (key, value) in overrides {
    entry.insert(key.to_string(), value.clone());
  }
  entry
}

fn at(text: &str) -> OffsetDateTime {
  timestamps::parse(text).expect("the fixed stamp parses")
}

#[test]
fn only_a_router_or_interactive_host_that_answers_ok_is_approved() {
  let moment = "2026-09-15T08:05:00+00:00";
  let mut router = entry(
    "login-a",
    "login-a.example.internal",
    &[("status", json!(ProbeStatus::RouterRejected.as_str()))],
  );
  assert!(
    apply_probe_result(&mut router, ProbeStatus::Ok, "exit 0", moment),
    "router-rejected to ok approves"
  );
  assert_eq!(router["last_ok_at"], json!(moment));

  let mut interactive = entry(
    "login-b",
    "login-b.example.internal",
    &[("status", json!(ProbeStatus::NeedsInteractiveAuth.as_str()))],
  );
  assert!(
    apply_probe_result(&mut interactive, ProbeStatus::Ok, "exit 0", moment),
    "needs-interactive-auth to ok approves"
  );

  let mut held = entry(
    "login-c",
    "login-c.example.internal",
    &[("status", json!(ProbeStatus::NeedsOkta.as_str()))],
  );
  assert!(
    !apply_probe_result(&mut held, ProbeStatus::Ok, "exit 0", moment),
    "needs-okta to ok does not approve a login"
  );

  let mut repeat =
    entry("login-d", "login-d.example.internal", &[("status", json!(ProbeStatus::Ok.as_str()))]);
  assert!(
    !apply_probe_result(&mut repeat, ProbeStatus::Ok, "exit 0", moment),
    "a repeated ok approves nothing"
  );
}

#[test]
fn an_approving_probe_records_the_bound_logins_approval_in_the_same_state() {
  let logins = vec![BrowserLoginConfig {
    name: "router-login-a".to_string(),
    label: "login-a router".to_string(),
    host: Some("login-a".to_string()),
    login_command: vec!["/usr/bin/true".to_string()],
    approval_url_pattern: r"https://\S*".to_string(),
    readback_command: vec!["/usr/bin/true".to_string()],
    use_pty: false,
    enter_after_pattern: None,
    user_code_pattern: None,
    input_prompt: None,
    lifetime_sec: None,
    on_demand: false,
    claude_config_dir: None,
  }];
  let mut state = empty_state();
  state.insert(
    "hosts".to_string(),
    json!([entry(
      "login-a",
      "login-a.example.internal",
      &[("status", json!(ProbeStatus::RouterRejected.as_str()))]
    )]),
  );
  let probed = "2026-09-15T08:05:00+00:00";
  fold_probe(&mut state, &logins, 0, &["login-a"], (ProbeStatus::Ok, "exit 0"), probed, true)
    .expect("the probe folds");
  let record = login_state::login_state(&state, "router-login-a").expect("the record reads");
  assert_eq!(record.last_approved_at.as_deref(), Some(probed));
  fold_probe(
    &mut state,
    &logins,
    0,
    &["login-a"],
    (ProbeStatus::Unreachable, "exit 255"),
    "2026-09-15T08:35:00+00:00",
    true,
  )
  .expect("the probe folds");
  let record = login_state::login_state(&state, "router-login-a").expect("the record reads");
  assert_eq!(
    record.last_approved_at.as_deref(),
    Some(probed),
    "a failing probe leaves the approval"
  );
}

#[test]
fn an_ok_probe_of_the_bound_host_clears_the_broken_status_and_a_row_check_does_not() {
  let logins = vec![BrowserLoginConfig {
    name: "router-login-a".to_string(),
    label: "login-a router".to_string(),
    host: Some("login-a".to_string()),
    login_command: vec!["/usr/bin/true".to_string()],
    approval_url_pattern: r"https://\S*".to_string(),
    readback_command: vec!["/usr/bin/true".to_string()],
    use_pty: false,
    enter_after_pattern: None,
    user_code_pattern: None,
    input_prompt: None,
    lifetime_sec: None,
    on_demand: false,
    claude_config_dir: None,
  }];
  let mut state = empty_state();
  state.insert(
    "hosts".to_string(),
    json!([entry(
      "login-a",
      "login-a.example.internal",
      &[("status", json!(ProbeStatus::RouterRejected.as_str()))]
    )]),
  );
  let broken = |state: &mut State| {
    login_state::change_login(state, "router-login-a", |record| {
      record.status = Some(LoginStatus::Broken);
      record.link_match = Some(LinkMatch::Fail);
    })
    .expect("the record changes");
  };
  let probed = "2026-11-19T09:54:09+00:00";

  broken(&mut state);
  fold_probe(&mut state, &[], 0, &["login-a"], (ProbeStatus::Ok, "exit 0"), probed, true)
    .expect("the row check's probe folds");
  let record = login_state::login_state(&state, "router-login-a").expect("the record reads");
  assert_eq!(
    record.status,
    Some(LoginStatus::Broken),
    "a host row check passes no login, so it clears nothing"
  );
  assert_eq!(record.link_match, Some(LinkMatch::Fail));

  fold_probe(
    &mut state,
    &logins,
    0,
    &["login-a"],
    (ProbeStatus::Unreachable, "exit 255"),
    probed,
    true,
  )
  .expect("the probe folds");
  let record = login_state::login_state(&state, "router-login-a").expect("the record reads");
  assert_eq!(
    record.status,
    Some(LoginStatus::Broken),
    "a probe that does not answer ok keeps the broken status"
  );

  fold_probe(&mut state, &logins, 0, &["login-a"], (ProbeStatus::Ok, "exit 0"), probed, true)
    .expect("the bound probe folds");
  let record = login_state::login_state(&state, "router-login-a").expect("the record reads");
  assert_eq!(record.status, None, "the bound host's ok clears the stored broken status");
  assert_eq!(record.link_match, None, "and its stored link result");
}

#[test]
fn ok_deletes_dm_status_and_non_ok_leaves_it() {
  let mut item = entry(
    "login-a",
    "login-a.example.internal",
    &[
      ("status", json!(ProbeStatus::NeedsInteractiveAuth.as_str())),
      ("dm_status", json!("needs-interactive-auth")),
    ],
  );
  apply_probe_result(&mut item, ProbeStatus::Ok, "exit 0", "2026-09-15T08:00:00+00:00");
  assert_eq!(item.get("dm_status"), None);

  let mut awaiting = entry(
    "login-b",
    "login-b.example.internal",
    &[("status", json!(ProbeStatus::NeedsOkta.as_str())), ("dm_status", json!("needs-okta"))],
  );
  apply_probe_result(
    &mut awaiting,
    ProbeStatus::NeedsInteractiveAuth,
    "check required",
    "2026-09-15T08:00:00+00:00",
  );
  assert_eq!(awaiting["dm_status"], json!("needs-okta"));
}

#[test]
fn a_held_host_backs_off_twelve_times_the_standing_period() {
  assert_eq!(BLOCKED_BACKOFF_SEC, 21600);
  let now = at("2026-09-15T08:00:00+00:00");
  let probed_30_min_ago = json!("2026-09-15T07:30:00+00:00");
  let held = entry(
    "login-a",
    "login-a.example.internal",
    &[
      ("status", json!(ProbeStatus::NeedsOkta.as_str())),
      ("last_probe_at", probed_30_min_ago.clone()),
    ],
  );
  let direct = entry(
    "login-b",
    "login-b.example.internal",
    &[("status", json!(ProbeStatus::Ok.as_str())), ("last_probe_at", probed_30_min_ago)],
  );
  assert!(!host_due(Some(&held), now).expect("the stamp parses"));
  assert!(host_due(Some(&held), now + Duration::seconds(21600)).expect("the stamp parses"));
  assert!(host_due(Some(&direct), now).expect("the stamp parses"));
  assert!(host_due(None, now).expect("no record is due"));
}

#[test]
fn the_state_file_is_json_with_indent_two_and_a_newline() {
  let dir = tempfile::tempdir().expect("a temporary home");
  let path = dir.path().join("nested").join(STATE_FILENAME);
  save_state(&empty_state(), &path).expect("the state is written");
  let expected = "{\n  \"probed_at\": null,\n  \"probe_running\": false,\n  \"interval_sec\": 1620,\n  \
                  \"hosts\": []\n}\n";
  assert_eq!(fs::read_to_string(&path).expect("the state reads back"), expected);
}

#[test]
fn a_corrupt_or_wrong_shaped_state_file_serves_the_empty_state() {
  let dir = tempfile::tempdir().expect("a temporary home");
  let path = dir.path().join(STATE_FILENAME);
  for text in ["{not json", "[1, 2]", "{\"hosts\": {}}"] {
    fs::write(&path, text).expect("the fixture writes");
    assert_eq!(load_state(&path), empty_state(), "for {text}");
  }
  assert_eq!(load_state(&dir.path().join("absent.json")), empty_state());
}

#[tokio::test]
async fn a_round_probes_due_hosts_and_publishes_the_state() {
  let dir = tempfile::tempdir().expect("a temporary home");
  let config = dir.path().join("ssh_config");
  fs::write(
    &config,
    "Host login-a\n  HostName login-a.example.internal\n\nHost gpu-box-1\n  HostName gpu-box-1.example.internal\n",
  )
  .expect("the config writes");
  let state_path = dir.path().join("state.json");
  let minute_ago = isoformat(timestamps::utc_now() - Duration::minutes(1));
  let mut seed = empty_state();
  seed.insert(
    "hosts".to_string(),
    json!([entry(
      "login-a",
      "login-a.example.internal",
      &[("status", json!(ProbeStatus::NeedsOkta.as_str())), ("last_probe_at", json!(minute_ago)),]
    )]),
  );
  fs::write(&state_path, format!("{}\n", Value::Object(seed))).expect("the seed writes");

  let probed = Mutex::new(Vec::new());
  let probe = |alias: String| {
    probed.lock().expect("the probe log is not poisoned").push(alias.clone());
    let outcome = if alias == "login-a" {
      (0, String::new())
    } else {
      (255, "ssh: connect to host port 22: Connection timed out".to_string())
    };
    async move { Ok(outcome) }
  };

  let state = run_round_with(false, &state_path, &config, &[], &Borrow::new(&[]), &probe)
    .await
    .expect("the round runs");
  // The held host probed a minute ago is inside its backoff. The new host is always due.
  assert_eq!(*probed.lock().expect("the probe log"), ["gpu-box-1"]);
  let hosts = host_entries(&state).expect("the hosts read");
  assert_eq!(hosts[0]["alias"], json!("login-a"));
  assert_eq!(hosts[0]["status"], json!(ProbeStatus::NeedsOkta.as_str()));
  assert_eq!(hosts[1]["status"], json!(ProbeStatus::Unreachable.as_str()));
  assert_eq!(state["probe_running"], json!(false));
  assert_eq!(state["interval_sec"], json!(1620));
  let published = load_state(&state_path);
  let aliases: Vec<&str> = host_entries(&published)
    .expect("the hosts read")
    .iter()
    .map(|e| e["alias"].as_str().unwrap())
    .collect();
  assert_eq!(aliases, ["login-a", "gpu-box-1"]);

  let state = run_round_with(true, &state_path, &config, &[], &Borrow::new(&[]), &probe)
    .await
    .expect("the forced round runs");
  assert_eq!(*probed.lock().expect("the probe log"), ["gpu-box-1", "login-a", "gpu-box-1"]);
  // The manual round ignores the backoff, and the held host's answer is now the host's status.
  let hosts = host_entries(&state).expect("the hosts read");
  assert_eq!(hosts[0]["status"], json!(ProbeStatus::Ok.as_str()));
  assert!(hosts[0]["last_ok_at"].is_string());
}

#[tokio::test]
async fn a_failed_probe_leaves_the_claim_released_and_the_state_unmerged() {
  let dir = tempfile::tempdir().expect("a temporary home");
  let config = dir.path().join("ssh_config");
  fs::write(&config, "Host gpu-box-1\n  HostName gpu-box-1.example.internal\n")
    .expect("the config writes");
  let state_path = dir.path().join("state.json");
  let probe =
    |_alias: String| async { Err::<(i32, String), _>(io::Error::other("ssh is missing")) };
  let error = run_round_with(true, &state_path, &config, &[], &Borrow::new(&[]), probe)
    .await
    .expect_err("the round fails");
  assert!(format!("{error:#}").contains("ssh is missing"));
  let published = load_state(&state_path);
  assert_eq!(published["probe_running"], json!(false));
  assert!(host_entries(&published).expect("the hosts read").is_empty());
}

const LOGIN_CONFIG: &str = "Host gpu-box-2\n  HostName gpu-box-2.example.internal\n\n\
                            Host gpu-box-1\n  HostName gpu-box-1.example.internal\n";
const CHECK_OUTPUT: &str = "# Tailscale SSH requires an additional check.\nTo authenticate, visit: https://login.example.net/a\n";

#[tokio::test]
async fn a_gate_probe_writes_its_verdict_and_returns_the_host_record() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let dir = tempfile::tempdir().expect("a temporary home");
  let config = dir.path().join("ssh_config");
  fs::write(&config, LOGIN_CONFIG).expect("the config writes");
  let state_path = dir.path().join("state.json");
  let check = |_alias: String| async { Ok::<_, io::Error>((1, CHECK_OUTPUT.to_string())) };

  let login = probe_alias_with(&state_path, &config, "gpu-box-2", &[], check)
    .await
    .expect("the probe answers")
    .login;
  assert_eq!(login.status, ProbeStatus::NeedsInteractiveAuth.as_str());
  assert!(login.awaits_approval);
  assert_eq!(login.detail, build_detail(1, CHECK_OUTPUT));
  // The state holds the verdict. gpu-box-1 has no record until a probe answers it, so the read lists gpu-box-2 alone.
  let state = read_state(&state_path).expect("the state reads");
  assert_eq!(host_logins(&state, None).expect("the records read"), std::slice::from_ref(&login));

  // The same verdict again keeps the time it first changed.
  let again = probe_alias_with(&state_path, &config, "gpu-box-2", &[], check)
    .await
    .expect("the probe answers")
    .login;
  assert_eq!(again.last_change_at, login.last_change_at);

  let cleared = probe_alias_with(&state_path, &config, "gpu-box-2", &[], |_alias: String| async {
    Ok::<_, io::Error>((0, String::new()))
  })
  .await
  .expect("the probe answers")
  .login;
  assert_eq!(cleared.status, ProbeStatus::Ok.as_str());
  assert!(!cleared.awaits_approval);
  assert_eq!(cleared.detail, "exit 0");
}

#[tokio::test]
async fn a_gate_probe_refuses_an_alias_the_ssh_config_does_not_name_before_it_probes() {
  let dir = tempfile::tempdir().expect("a temporary home");
  let config = dir.path().join("ssh_config");
  fs::write(&config, LOGIN_CONFIG).expect("the config writes");
  let state_path = dir.path().join("state.json");
  let probed = AtomicBool::new(false);
  let probe = |_alias: String| {
    probed.store(true, Ordering::Relaxed);
    async { Ok::<_, io::Error>((0, String::new())) }
  };

  let error = probe_alias_with(&state_path, &config, "host9", &[], probe)
    .await
    .expect_err("the alias is unknown");
  assert!(format!("{error:#}").contains("host9"), "{error:#}");
  assert!(!probed.load(Ordering::Relaxed), "an unknown alias runs no probe");
  let state = read_state(&state_path).expect("the state reads");
  let hosts = host_entries(&state).expect("the hosts read");
  let aliases: Vec<Value> = hosts.iter().map(|entry| entry["alias"].clone()).collect();
  assert_eq!(aliases, vec![json!("gpu-box-2"), json!("gpu-box-1")], "the state lists the config");
  assert!(
    hosts.iter().all(|entry| entry["status"].is_null()),
    "an unknown alias writes no verdict"
  );
}

#[tokio::test]
async fn a_round_keeps_a_gate_verdict_that_landed_during_its_probes() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let dir = tempfile::tempdir().expect("a temporary home");
  let config = dir.path().join("ssh_config");
  fs::write(&config, LOGIN_CONFIG).expect("the config writes");
  let state_path = dir.path().join("state.json");
  // The round is stamped an hour back, so the gate's probe, stamped now, is newer than the round's probe of its host.
  let started = timestamps::utc_now() - Duration::hours(1);
  let probe = |alias: String| {
    let (state_path, config) = (&state_path, &config);
    async move {
      if alias == "gpu-box-1" {
        let ok = |_alias: String| async { Ok::<_, io::Error>((0, String::new())) };
        probe_alias_with(state_path, config, "gpu-box-1", &[], ok)
          .await
          .expect("the gate's probe writes its verdict");
      }
      Ok::<_, io::Error>((255, "ssh: connect to host port 22: Connection timed out".to_string()))
    }
  };
  let state =
    run_round_with_now(true, &state_path, &config, &[], &Borrow::new(&[]), started, probe)
      .await
      .expect("the round runs");
  let hosts = host_entries(&state).expect("the hosts read");
  let gate_host = hosts
    .iter()
    .find(|entry| entry["alias"] == json!("gpu-box-1"))
    .expect("the gate's host is listed");
  assert_eq!(gate_host["status"], json!(ProbeStatus::Ok.as_str()), "the older probe is dropped");
  assert_eq!(state["probe_running"], json!(false));
}

#[tokio::test]
async fn a_gate_write_refuses_a_state_file_it_cannot_read_and_leaves_it_as_it_is() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let dir = tempfile::tempdir().expect("a temporary home");
  let config = dir.path().join("ssh_config");
  fs::write(&config, LOGIN_CONFIG).expect("the config writes");
  let state_path = dir.path().join("state.json");
  fs::write(&state_path, "{not json").expect("the corrupt state writes");
  let error = probe_alias_with(&state_path, &config, "gpu-box-2", &[], |_alias: String| async {
    Ok::<_, io::Error>((0, String::new()))
  })
  .await
  .expect_err("the state file is corrupt");
  assert!(format!("{error:#}").contains(&state_path.display().to_string()), "{error:#}");
  assert_eq!(fs::read_to_string(&state_path).expect("the state reads"), "{not json");
}

#[test]
fn read_state_refuses_a_corrupt_file_and_reads_an_absent_one_as_empty() {
  let dir = tempfile::tempdir().expect("a temporary home");
  let path = dir.path().join(STATE_FILENAME);
  fs::write(&path, "[1, 2]").expect("the fixture writes");
  assert!(read_state(&path).is_err());
  assert_eq!(
    read_state(&dir.path().join("absent.json")).expect("an absent state is empty"),
    empty_state()
  );
}
