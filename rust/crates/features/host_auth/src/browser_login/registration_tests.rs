//! The `login` watch registration of a login on a Tailscale check-mode host, counted by the connections it opens, and
//! the reads that must open none. The injected probe stands for a new connection. `true` and `false` stand in for the
//! ssh master check of an open and a closed master.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use charliebot_services::host_row::{Finding, ProbeStatus, RowState};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};

use super::tests::{LoginStub, PRINT_LINK, SERIAL, host_entry};
use super::*;
use crate::tailscale_borrow::{Borrow, SKIP_REASON_KEY};
use crate::timestamps::isoformat;
use crate::{host_auth, registration, rows, state_file, timestamps};

const APPROVAL_OUTPUT: &str = "# Tailscale SSH requires an additional check.\nTo authenticate, visit: https://login.example.net/a\n";

/// A login on the listed host `host1`, with its home.
struct Listed {
  stub: LoginStub,
  paths: AttemptPaths,
  connections: Arc<AtomicUsize>,
}

impl Listed {
  /// A home whose state holds `verdict` for `host1`, or no verdict.
  fn new(name: &str, verdict: Option<ProbeStatus>) -> Self {
    let stub =
      LoginStub::new(name, &format!("{PRINT_LINK}\nexec sleep 30\n"), "exit 0\n").bound_to_host1();
    let paths = stub.paths();
    let listed = Listed { stub, paths, connections: Arc::default() };
    if let Some(verdict) = verdict {
      listed.seed(verdict, timestamps::utc_now() - Duration::hours(1), false);
    }
    listed
  }

  fn seed(&self, verdict: ProbeStatus, probed: OffsetDateTime, skipped: bool) {
    let probed = isoformat(probed);
    let mut entry = json!({
      "alias": "host1",
      "hostname": "host1.example.internal",
      "status": verdict.as_str(),
      "detail": "exit 0",
      "last_probe_at": probed,
      "last_change_at": probed,
    });
    if skipped {
      entry[SKIP_REASON_KEY] = json!("no open ssh connection");
    }
    let mut state = state_file::empty_state();
    state.insert("hosts".to_string(), json!([entry]));
    state_file::save_state(&state, &self.paths.state).expect("the state writes");
  }

  fn id(&self) -> String {
    format!("login:{}", self.stub.login.name)
  }

  /// The probe of a new connection: it counts itself, takes a moment, and answers `code`.
  fn probe(
    &self,
    code: i32,
  ) -> impl Fn(String) -> BoxFuture<'static, io::Result<(i32, String)>> + Clone + Send + use<> {
    let connections = Arc::clone(&self.connections);
    move |_alias| {
      connections.fetch_add(1, Ordering::SeqCst);
      let output = if code == 1 { APPROVAL_OUTPUT } else { "" };
      Box::pin(async move {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        Ok((code, output.to_string()))
      })
    }
  }

  fn borrow(&self, master_open: bool) -> Borrow {
    let program = if master_open { "true" } else { "false" };
    Borrow::with_program(&["host1".to_string()], program, self.stub.dir.path().join("masters"))
  }

  async fn register(&self, master_open: bool, code: i32) -> (RowState, Finding) {
    registration::watch_check(
      &self.paths.state,
      &self.paths.ssh_config,
      std::slice::from_ref(&self.stub.login),
      &["host1".to_string()],
      &self.borrow(master_open),
      &self.id(),
      self.probe(code),
    )
    .await
    .expect("the registration check answers")
    .expect("the login has a row")
  }

  fn connections(&self) -> usize {
    self.connections.load(Ordering::SeqCst)
  }

  fn stored_status(&self) -> Value {
    let state = host_auth::read_state(&self.paths.state).expect("the state reads");
    host_entry(&state, "host1")["status"].clone()
  }
}

const EXPIRED: (RowState, Finding) =
  (RowState::NeedsUser, Finding::Probe(ProbeStatus::NeedsInteractiveAuth));

#[tokio::test]
#[ignore = "integration"]
async fn an_open_master_answers_and_stores_its_verdict_with_no_new_connection() {
  let listed = Listed::new("open-master", Some(ProbeStatus::NeedsInteractiveAuth));
  assert_eq!(listed.register(true, 1).await, (RowState::Ok, Finding::Probe(ProbeStatus::Ok)));
  assert_eq!(listed.stored_status(), json!("ok"), "the borrowed verdict is written like a poll");
  assert_eq!(listed.connections(), 0);
}

#[tokio::test]
#[ignore = "integration"]
async fn an_expired_login_with_a_stored_ok_is_probed_once_and_then_read_from_the_state() {
  let listed = Listed::new("expired", Some(ProbeStatus::Ok));
  assert_eq!(listed.register(false, 1).await, EXPIRED);
  assert_eq!(listed.register(false, 1).await, EXPIRED);
  assert_eq!(listed.connections(), 1, "the second registration reads the stored verdict");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_stored_unreachable_or_absent_verdict_is_probed_once() {
  for (name, stored) in [("unreachable", Some(ProbeStatus::Unreachable)), ("unprobed", None)] {
    let listed = Listed::new(name, stored);
    let answer = listed.register(false, 255).await;
    assert_eq!(answer.0, RowState::Unreachable, "{name}");
    assert_eq!(listed.connections(), 1, "{name}");
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn concurrent_registrations_and_a_gate_probe_open_one_connection() {
  for code in [0, 1] {
    let listed = Listed::new("concurrent", Some(ProbeStatus::Ok));
    let (first, second) = tokio::join!(listed.register(false, code), listed.register(false, code));
    assert_eq!(first, second);
    assert_eq!(listed.connections(), 1, "two registrations, exit {code}");

    let listed = Listed::new("beside-gate", Some(ProbeStatus::Ok));
    let gate = registration::fresh_probe(
      &listed.paths.state,
      &listed.paths.ssh_config,
      "host1",
      std::slice::from_ref(&listed.stub.login),
      listed.probe(code),
      false,
    );
    let (gate, _) = tokio::join!(gate, listed.register(false, code));
    gate.expect("the gate probe answers");
    assert_eq!(listed.connections(), 1, "a registration beside a gate probe, exit {code}");
  }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "integration"]
async fn a_live_start_refuses_a_probe_and_leaves_a_needs_user_verdict_standing() {
  let _serial = SERIAL.lock().await;
  let listed = Listed::new("live-start", Some(ProbeStatus::Ok));
  start_login_with_paths(&listed.stub.login, listed.paths.clone()).await.expect("the link");

  assert_eq!(listed.register(false, 1).await, (RowState::Unchecked, Finding::Superseded));
  listed.seed(ProbeStatus::NeedsInteractiveAuth, timestamps::utc_now(), false);
  assert_eq!(listed.register(false, 1).await, EXPIRED);
  assert_eq!(listed.connections(), 0);
  stop_all().await;
}

#[tokio::test]
#[ignore = "integration"]
async fn page_reads_row_checks_the_poll_and_the_watch_read_open_no_connection() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let listed = Listed::new("reads", Some(ProbeStatus::Ok));
  let now = timestamps::utc_now();
  let logins = std::slice::from_ref(&listed.stub.login);
  host_auth::run_round_with_now(
    false,
    &listed.paths.state,
    &listed.paths.ssh_config,
    logins,
    &listed.borrow(false),
    now,
    listed.probe(0),
  )
  .await
  .expect("the round runs");
  let checked = rows::check_row(
    &listed.paths.state,
    &listed.paths.ssh_config,
    logins,
    &["host1".to_string()],
    &listed.id(),
    true,
    listed.probe(0),
  )
  .await
  .expect("the row check answers");
  assert_eq!(checked, Some((RowState::Unchecked, Finding::NothingRead)));
  let state = host_auth::read_state(&listed.paths.state).expect("the state reads");
  assert_eq!(
    rows::rows(&state, None, logins, &[], now).expect("the page rows")[0]["state_label"],
    "Unknown"
  );
  assert_eq!(
    rows::catalog(&state, None, logins, &["host1".to_string()], now).expect("the catalog")[0].state,
    RowState::Unchecked
  );
  assert_eq!(listed.connections(), 0);
}

#[test]
fn a_stored_ok_reads_unknown_only_once_it_is_old_and_could_not_be_renewed() {
  let listed = Listed::new("aging", None);
  let now = timestamps::utc_now();
  let old = now - Duration::hours(2);
  let cases = [
    (ProbeStatus::Ok, now - Duration::minutes(5), true, RowState::Ok, "Available"),
    (ProbeStatus::Ok, old, true, RowState::Unchecked, "Unknown"),
    (ProbeStatus::NeedsInteractiveAuth, old, true, RowState::NeedsUser, "Needs you"),
    // A host outside the list is never skipped.
    (ProbeStatus::Ok, old, false, RowState::Ok, "Available"),
  ];
  for (verdict, probed, skipped, state_wanted, label) in cases {
    listed.seed(verdict, probed, skipped);
    let state = host_auth::read_state(&listed.paths.state).expect("the state reads");
    let logins = std::slice::from_ref(&listed.stub.login);
    let row = &rows::rows(&state, None, logins, &[], now).expect("the rows build")[0];
    assert_eq!(row["state"], json!(state_wanted.id()), "{verdict:?} {probed} {skipped}");
    assert_eq!(row["state_label"], json!(label), "{verdict:?} {probed} {skipped}");
  }
}
