//! The starts of a login that exits 0 without printing a link. Its check runs in place of the approval: the login is
//! signed in when the check passes, and its row breaks only when the check fails.

use std::fs;

use serde_json::{Value, json};
use time::OffsetDateTime;

use super::tests::{LoginStub, SERIAL, host_entry, login_record, recorded_outcome};
use super::*;
use crate::login_state::LoginStatus;
use crate::{host_auth, rows, timestamps};

/// The output that the bound host's probe fails with, in the shape ssh prints it.
const BOUND_PROBE_OUTPUT: &str = "ssh: connect to host host1 port 22: Connection timed out";

/// A login that exits 3 with no link until its flag file exists, and then exits 0 with no link.
const GATED_LOGIN: &str = "[ -e \"$0.ok\" ] || exit 3\nexit 0\n";

/// The number of lines in `file` under the stub's home. A file that was never written counts no lines.
fn lines_in(stub: &LoginStub, file: &str) -> usize {
  let path = stub.dir.path().join(file);
  if !path.exists() {
    return 0;
  }
  fs::read_to_string(&path).expect("the run log reads").lines().count()
}

/// Records an earlier approval of `name` and returns its time, which a use of the key must leave as it is.
async fn earlier_approval(paths: &AttemptPaths, name: &str) -> String {
  let earlier =
    OffsetDateTime::from_unix_timestamp(1_700_000_000).expect("the timestamp is in range");
  login_state::record_approval(&paths.state, name, earlier).await.expect("the approval records");
  login_record(paths, name).last_approved_at.expect("the earlier approval is recorded")
}

/// The row state of `login` as the page shows it.
fn row_state(paths: &AttemptPaths, login: &BrowserLoginConfig) -> Value {
  let state = host_auth::read_state(&paths.state).expect("the state reads");
  let id = format!("login:{}", login.name);
  rows::row(&state, None, std::slice::from_ref(login), &[], &id, timestamps::utc_now())
    .expect("the rows build")
    .expect("the row is listed")["state"]
    .clone()
}

/// A first start that fails because the flag file is missing, then a second start once it exists. Both starts end
/// recorded, so the caller reads the record the second start leaves.
async fn fail_start_then_sign_in(stub: &LoginStub, paths: &AttemptPaths) {
  let name = stub.login.name.as_str();
  start_login_with_paths(&stub.login, paths.clone()).await.expect_err("the first start fails");
  recorded_outcome(paths, name, Outcome::StartFailed).await;
  assert_eq!(login_record(paths, name).status, Some(LoginStatus::Broken));

  fs::write(stub.dir.path().join(format!("{name}-login.ok")), "").expect("the flag file writes");
  let answer =
    start_login_with_paths(&stub.login, paths.clone()).await.expect("the signed-in check passes");
  assert_eq!(answer, StartAnswer::SignedIn);
  recorded_outcome(paths, name, Outcome::Approved).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "integration"]
async fn a_login_that_exits_zero_without_a_link_is_signed_in_when_its_check_passes() {
  let _serial = SERIAL.lock().await;
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let stub = LoginStub::new("signed-in", "exit 0\n", "echo ran >> \"$0.runs\"\nexit 0\n");
  let paths = stub.paths();
  let approved = earlier_approval(&paths, "signed-in").await;

  let answer = start_login_with_paths(&stub.login, paths.clone()).await.expect("the check passes");
  assert_eq!(answer, StartAnswer::SignedIn);
  let attempt = recorded_outcome(&paths, "signed-in", Outcome::Approved).await;
  assert_eq!(attempt.readback_exit, Some(0));
  assert_eq!(lines_in(&stub, "signed-in-readback.runs"), 1, "the check runs once");
  let record = login_record(&paths, "signed-in");
  assert_eq!(record.status, Some(LoginStatus::Ok));
  assert_eq!(record.last_approved_at, Some(approved), "a use of the key keeps its approval time");
  assert_eq!(row_state(&paths, &stub.login), json!("ok"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "integration"]
async fn a_host_bound_login_that_exits_zero_without_a_link_is_signed_in_when_its_probe_passes() {
  let _serial = SERIAL.lock().await;
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  // The probe is the check, so the readback command, which would fail here, does not run.
  let stub = LoginStub::new("signed-in-bound", "exit 0\n", "echo ran >> \"$0.runs\"\nexit 9\n")
    .bound_to_host1();
  let paths = stub.paths();
  crate::test_support::set_bound_answer(0, "");
  let approved = earlier_approval(&paths, "signed-in-bound").await;
  let probes = crate::test_support::bound_probe_calls();

  let answer = start_login_with_paths(&stub.login, paths.clone()).await.expect("the probe passes");
  assert_eq!(answer, StartAnswer::SignedIn);
  recorded_outcome(&paths, "signed-in-bound", Outcome::Approved).await;
  assert_eq!(crate::test_support::bound_probe_calls() - probes, 1, "the probe is the check");
  assert_eq!(lines_in(&stub, "signed-in-bound-readback.runs"), 0);
  let record = login_record(&paths, "signed-in-bound");
  assert_eq!(record.last_approved_at, Some(approved), "a use of the key keeps its approval time");
  assert_eq!(record.status, None, "a host-bound login's availability is its host's");
  let state = host_auth::read_state(&paths.state).expect("the state reads");
  assert_eq!(host_entry(&state, "host1")["status"], json!("ok"));
  assert_eq!(row_state(&paths, &stub.login), json!("ok"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "integration"]
async fn a_host_bound_signed_in_probe_after_a_rejected_verdict_keeps_the_approval_time() {
  let _serial = SERIAL.lock().await;
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let stub = LoginStub::new("rejected-then-ok", "exit 0\n", "exit 9\n").bound_to_host1();
  let paths = stub.paths();
  let approved = earlier_approval(&paths, "rejected-then-ok").await;
  // An earlier probe found the router rejecting the key, so the host's stored verdict is rejected.
  crate::test_support::set_bound_answer(255, "Permission denied (keyboard-interactive).");
  host_auth::probe_alias_with(
    &paths.state,
    &paths.ssh_config,
    "host1",
    std::slice::from_ref(&stub.login),
    crate::test_support::bound_probe,
  )
  .await
  .expect("the earlier probe records its verdict");
  // The key works now, and the login prints no link. The probe's ok verdict must not stamp a new approval time.
  crate::test_support::set_bound_answer(0, "");
  let answer = start_login_with_paths(&stub.login, paths.clone()).await.expect("the probe passes");
  assert_eq!(answer, StartAnswer::SignedIn);
  recorded_outcome(&paths, "rejected-then-ok", Outcome::Approved).await;
  let record = login_record(&paths, "rejected-then-ok");
  assert_eq!(record.last_approved_at, Some(approved), "a use of the key keeps its approval time");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "integration"]
async fn a_signed_in_check_that_passes_clears_a_broken_row_from_an_earlier_start() {
  let _serial = SERIAL.lock().await;
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let unbound = LoginStub::new("cleared", GATED_LOGIN, "exit 0\n");
  let paths = unbound.paths();
  fail_start_then_sign_in(&unbound, &paths).await;
  assert_eq!(login_record(&paths, "cleared").status, Some(LoginStatus::Ok));
  assert_eq!(row_state(&paths, &unbound.login), json!("ok"));

  let bound = LoginStub::new("cleared-bound", GATED_LOGIN, "exit 0\n").bound_to_host1();
  crate::test_support::set_bound_answer(0, "");
  let paths = bound.paths();
  fail_start_then_sign_in(&bound, &paths).await;
  assert_eq!(login_record(&paths, "cleared-bound").status, None, "the probe clears the break");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "integration"]
async fn a_signed_in_check_that_fails_breaks_the_row_and_answers_its_output() {
  let _serial = SERIAL.lock().await;
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let stub = LoginStub::new("check-failed", "exit 0\n", "echo 'okta session expired'\nexit 2\n");
  let paths = stub.paths();
  let approved = earlier_approval(&paths, "check-failed").await;

  let failure =
    start_login_with_paths(&stub.login, paths.clone()).await.expect_err("the check fails");
  let StartFailed::Failed(body) = failure else {
    panic!("the check's output is the start's answer, not {failure:?}");
  };
  assert_eq!(body.trim(), "okta session expired");
  let attempt = recorded_outcome(&paths, "check-failed", Outcome::ReadbackFailed).await;
  assert_eq!(attempt.readback_exit, Some(2));
  let record = login_record(&paths, "check-failed");
  assert_eq!(record.status, Some(LoginStatus::Broken));
  assert_eq!(record.detail.as_deref().map(str::trim), Some("okta session expired"));
  assert_eq!(record.last_approved_at, Some(approved), "a failed check keeps the approval time");
  assert_eq!(row_state(&paths, &stub.login), json!("broken"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "integration"]
async fn a_host_bound_signed_in_probe_that_fails_breaks_the_row_and_answers_its_output() {
  let _serial = SERIAL.lock().await;
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let stub = LoginStub::new("probe-failed", "exit 0\n", "exit 9\n").bound_to_host1();
  let paths = stub.paths();
  crate::test_support::set_bound_answer(255, BOUND_PROBE_OUTPUT);
  let approved = earlier_approval(&paths, "probe-failed").await;

  let failure =
    start_login_with_paths(&stub.login, paths.clone()).await.expect_err("the probe fails");
  let StartFailed::Failed(body) = failure else {
    panic!("the probe's output is the start's answer, not {failure:?}");
  };
  assert_eq!(body.trim(), BOUND_PROBE_OUTPUT);
  recorded_outcome(&paths, "probe-failed", Outcome::ReadbackFailed).await;
  let record = login_record(&paths, "probe-failed");
  assert_eq!(
    record.status,
    Some(LoginStatus::Broken),
    "the check is the only verdict on a signed-in login"
  );
  assert_eq!(record.last_approved_at, Some(approved), "a failed probe keeps the approval time");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "integration"]
async fn two_clicks_that_join_a_signed_in_start_both_get_its_answer() {
  let _serial = SERIAL.lock().await;
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  // The login sleeps before it exits, so the second click arrives while the start is still pending.
  let stub = LoginStub::new(
    "joined",
    "echo started >> \"$0.starts\"\nsleep 1\nexit 0\n",
    "echo ran >> \"$0.runs\"\nexit 0\n",
  );
  let paths = stub.paths();

  let (first, second) = tokio::join!(
    start_login_with_paths(&stub.login, paths.clone()),
    start_login_with_paths(&stub.login, paths.clone()),
  );
  assert_eq!(first, Ok(StartAnswer::SignedIn));
  assert_eq!(second, Ok(StartAnswer::SignedIn));
  recorded_outcome(&paths, "joined", Outcome::Approved).await;
  assert_eq!(lines_in(&stub, "joined-login.starts"), 1, "the second click joins");
  assert_eq!(lines_in(&stub, "joined-readback.runs"), 1, "the check runs once");
}
