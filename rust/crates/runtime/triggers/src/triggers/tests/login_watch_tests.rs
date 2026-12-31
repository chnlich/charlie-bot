//! The tests of the `login` watch kind (`login_watch.rs`): the registration refusals, the cached-row wait leg, and
//! the derived Waiting on you items.

use std::path::{Path, PathBuf};

use charliebot_services::hooks::HostRowReaders;
use charliebot_services::host_row::{Finding, HostLoginRow, LoginRenewal, ProbeStatus, RowState};
use tempfile::TempDir;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::time::Instant;

use super::{
  ACCESS_KEY, Arc, BoxFuture, CREDENTIALS_FILENAME, Duration, FeatureContext, MAX_PENDING_TRIGGERS,
  RuntimeHooks, SESSION_ID, SessionMetadata, StdMutex, TaskProfile, TriggerCreateError,
  TriggerManager, TriggerStatus, UtcDateTime, WaitReason, WatchTarget, add_session, add_task_node,
  archive_task, manager_over, manager_value_over, near_future, pending_trigger, sleep, timeout,
};
use crate::triggers::login_watch::{derived_waiting_rows, login_waits};

/// The login rows the stub catalog serves, each with the profile home it belongs to.
static LOGIN_ROWS: StdMutex<Vec<(PathBuf, HostLoginRow)>> = StdMutex::new(Vec::new());

/// The check answer of each login, with the profile home it belongs to. A name with no entry fails the check.
#[derive(Clone, Copy)]
enum StubAnswer {
  Answer(Option<(RowState, Finding)>),
  Hang,
}

static LOGIN_CHECKS: StdMutex<Vec<(PathBuf, String, StubAnswer)>> = StdMutex::new(Vec::new());

fn login_row(name: &str, state: RowState) -> HostLoginRow {
  HostLoginRow {
    name: name.to_string(),
    label: format!("{name} label"),
    alias: Some(name.to_string()),
    state,
    detail: "Synthetic readback".to_string(),
    approved_at: None,
    renewal: None,
  }
}

/// A catalog row whose login still works and is due for renewal, ending at `ends_at`.
fn due_row(name: &str, ends_at: OffsetDateTime) -> HostLoginRow {
  HostLoginRow { renewal: Some(LoginRenewal::Due { ends_at }), ..login_row(name, RowState::Ok) }
}

/// Set the login rows that the stub catalog serves for the profile home `home`, replacing the earlier ones.
fn set_login_rows(home: &Path, rows: Vec<HostLoginRow>) {
  let mut stored = LOGIN_ROWS.lock().expect("the login rows are not poisoned");
  stored.retain(|(owner, _)| owner != home);
  stored.extend(rows.into_iter().map(|row| (home.to_path_buf(), row)));
}

/// Set the stub check answer of login `name` for the profile home `home`, replacing the earlier one.
fn set_login_check(home: &Path, name: &str, answer: StubAnswer) {
  let mut stored = LOGIN_CHECKS.lock().expect("the login checks are not poisoned");
  stored.retain(|(owner, login, _)| !(owner == home && login == name));
  stored.push((home.to_path_buf(), name.to_string(), answer));
}

fn stub_login_rows(features: &FeatureContext) -> anyhow::Result<Vec<HostLoginRow>> {
  let home = features.config.get()?.charliebot_home.clone();
  let stored = LOGIN_ROWS.lock().expect("the login rows are not poisoned");
  Ok(stored.iter().filter(|(owner, _)| *owner == home).map(|(_, row)| row.clone()).collect())
}

fn stub_login_check<'a>(
  features: &'a FeatureContext,
  id: &'a str,
) -> BoxFuture<'a, anyhow::Result<Option<(RowState, Finding)>>> {
  Box::pin(async move {
    let home = features.config.get()?.charliebot_home.clone();
    let name = id.strip_prefix("login:").unwrap_or(id).to_string();
    let answer = {
      let stored = LOGIN_CHECKS.lock().expect("the login checks are not poisoned");
      stored
        .iter()
        .find(|(owner, login, _)| *owner == home && *login == name)
        .map(|(_, _, answer)| *answer)
        .ok_or_else(|| anyhow::anyhow!("no stub check serves login {name:?}"))?
    };
    match answer {
      StubAnswer::Hang => std::future::pending().await,
      StubAnswer::Answer(found) => Ok(found),
    }
  })
}

/// The feature context over an isolated home whose host row readers are the login stubs.
fn login_features() -> (TempDir, Arc<FeatureContext>) {
  let home = tempfile::tempdir().expect("temporary home");
  std::fs::write(
    home.path().join(CREDENTIALS_FILENAME),
    format!("charliebot:\n  access_key: {ACCESS_KEY}\n"),
  )
  .expect("credentials file");
  let mut hooks = RuntimeHooks::new();
  hooks
    .host_rows(HostRowReaders {
      attention: |_| Ok(Vec::new()),
      rows: stub_login_rows,
      check: stub_login_check,
      watch_check: stub_login_check,
    })
    .expect("register host rows");
  let features = charliebot_services::test_home::features_over(home.path(), Arc::new(hooks));
  (home, features)
}

/// A session with `name`, as `add_session` writes it but under the given name.
fn add_named_session(features: &FeatureContext, session_id: &str, name: &str) {
  let metadata = SessionMetadata::new(session_id, name, TaskProfile::Manager);
  let directory = features.store.session_dir(session_id);
  std::fs::create_dir_all(directory.join("data")).expect("session data directory");
  std::fs::write(
    directory.join("metadata.json"),
    metadata.to_json_string(&features.hooks.metadata_slots(), true),
  )
  .expect("session metadata");
  std::fs::write(directory.join("data").join("chat_events.jsonl"), "").expect("empty event stream");
  features.store.invalidate_cache(session_id);
}

/// One pending `login` watch trigger of `session_id`, saved so the session scan finds it.
async fn save_login_watch(
  manager: &TriggerManager,
  session_id: &str,
  id: &str,
  names: &[&str],
  created_at: &str,
) {
  let mut trigger = pending_trigger(
    id,
    session_id,
    near_future(3600),
    names.iter().map(|name| WatchTarget::Login { name: name.to_string() }).collect(),
  );
  trigger.created_at = UtcDateTime::parse(created_at).expect("the fixture time parses");
  manager.save_trigger(&trigger).await.expect("save the login watch");
}

fn needs_user_check() -> StubAnswer {
  StubAnswer::Answer(Some((RowState::NeedsUser, Finding::Check { exit: Some(1) })))
}

fn login_target(name: &str) -> WatchTarget {
  WatchTarget::Login { name: name.to_string() }
}

/// A fire time `millis` ahead of the wall clock. A leg ends at its fire time on the wall clock, which paused tokio
/// time does not advance, so a test whose leg runs out at its fire time waits this long in real time.
fn near_future_millis(millis: i64) -> UtcDateTime {
  let deadline = UtcDateTime::now().into_inner() + time::Duration::milliseconds(millis);
  let text = deadline.format(&Rfc3339).expect("format");
  UtcDateTime::parse(&text).expect("parse")
}

#[tokio::test]
async fn a_login_watch_registration_refuses_an_unknown_row_a_working_row_and_a_duplicate() {
  let (home, features) = login_features();
  add_session(&features, SESSION_ID);
  set_login_rows(home.path(), vec![login_row("rancher", RowState::NeedsUser)]);
  set_login_check(home.path(), "rancher", needs_user_check());
  let manager = manager_over(&features);

  let unknown = manager
    .create_trigger(SESSION_ID, 3600, "wake", Some(vec![login_target("ghost")]), None, None, true)
    .await
    .expect_err("an unknown row refuses");
  assert!(matches!(unknown, TriggerCreateError::Verify(_)), "{unknown:?}");
  assert!(unknown.to_string().contains("not a configured"), "{unknown}");

  // A row whose readback finds it working has no approval to wait for.
  set_login_check(
    home.path(),
    "rancher",
    StubAnswer::Answer(Some((RowState::Ok, Finding::Check { exit: Some(0) }))),
  );
  let working = manager
    .create_trigger(SESSION_ID, 3600, "wake", Some(vec![login_target("rancher")]), None, None, true)
    .await
    .expect_err("a working row refuses");
  assert!(working.to_string().contains("already valid"), "{working}");

  // The seven-day bound registers.
  set_login_check(home.path(), "rancher", needs_user_check());
  manager
    .create_trigger(
      SESSION_ID,
      604_800,
      "wake",
      Some(vec![login_target("rancher")]),
      None,
      None,
      true,
    )
    .await
    .expect("the largest watch wait registers");

  // The same session waits on the row once.
  let duplicate = manager
    .create_trigger(
      SESSION_ID,
      3600,
      "wake again",
      Some(vec![login_target("rancher")]),
      None,
      None,
      true,
    )
    .await
    .expect_err("a second watch on the same row refuses");
  assert!(duplicate.to_string().contains("already waits"), "{duplicate}");
}

/// The five-slot pending cap counts a login watch like any other trigger: a sixth registration refuses even when
/// it is a login watch.
#[tokio::test]
async fn the_pending_cap_counts_a_login_watch() {
  let (home, features) = login_features();
  add_session(&features, SESSION_ID);
  let names: Vec<String> =
    (0..=MAX_PENDING_TRIGGERS).map(|index| format!("login-{index}")).collect();
  set_login_rows(
    home.path(),
    names.iter().map(|name| login_row(name, RowState::NeedsUser)).collect(),
  );
  for name in &names {
    set_login_check(home.path(), name, needs_user_check());
  }
  let manager = manager_over(&features);
  for name in names.iter().take(MAX_PENDING_TRIGGERS) {
    manager
      .create_trigger(SESSION_ID, 3600, "wake", Some(vec![login_target(name)]), None, None, true)
      .await
      .expect("a login watch fits a pending slot");
  }
  let refused = manager
    .create_trigger(
      SESSION_ID,
      3600,
      "wake",
      Some(vec![login_target(&names[MAX_PENDING_TRIGGERS])]),
      None,
      None,
      true,
    )
    .await
    .expect_err("the sixth pending trigger refuses even as a login watch");
  assert!(matches!(refused, TriggerCreateError::PendingLimit(_)), "{refused:?}");
}

#[tokio::test(start_paused = true)]
async fn a_login_watch_registration_refuses_a_readback_timeout() {
  let (home, features) = login_features();
  add_session(&features, SESSION_ID);
  set_login_rows(home.path(), vec![login_row("rancher", RowState::NeedsUser)]);
  set_login_check(home.path(), "rancher", StubAnswer::Hang);
  let manager = manager_over(&features);

  let refused = manager
    .create_trigger(SESSION_ID, 3600, "wake", Some(vec![login_target("rancher")]), None, None, true)
    .await
    .expect_err("a readback that never answers refuses");
  assert!(refused.to_string().contains("did not answer within"), "{refused}");
}

#[tokio::test(start_paused = true)]
async fn the_login_wait_leg_fires_within_one_poll_of_the_row_recovering() {
  let (home, features) = login_features();
  set_login_rows(home.path(), vec![login_row("rancher", RowState::NeedsUser)]);
  let mut manager = manager_value_over(&features);
  manager.timing.login_poll = Duration::from_millis(50);
  let trigger =
    pending_trigger("tr-login", SESSION_ID, near_future(3600), vec![login_target("rancher")]);
  let home_path = home.path().to_path_buf();

  let (leg, ()) = timeout(Duration::from_secs(10), async {
    tokio::join!(manager.wait_one_leg(&trigger), async {
      sleep(Duration::from_millis(120)).await;
      set_login_rows(&home_path, vec![login_row("rancher", RowState::Ok)]);
    })
  })
  .await
  .expect("the leg ends");
  let leg = leg.expect("the leg");

  assert_eq!(leg.outcome.reason, WaitReason::Completed);
  assert!(
    leg.outcome.finished.iter().any(|label| label == "login:rancher"),
    "{:?}",
    leg.outcome.finished
  );
}

#[tokio::test(start_paused = true)]
async fn the_login_wait_leg_fails_when_its_row_leaves_the_catalog() {
  let (home, features) = login_features();
  set_login_rows(home.path(), vec![login_row("rancher", RowState::NeedsUser)]);
  let mut manager = manager_value_over(&features);
  manager.timing.login_poll = Duration::from_millis(50);
  let trigger =
    pending_trigger("tr-gone", SESSION_ID, near_future(3600), vec![login_target("rancher")]);
  let home_path = home.path().to_path_buf();

  let (leg, ()) = timeout(Duration::from_secs(10), async {
    tokio::join!(manager.wait_one_leg(&trigger), async {
      sleep(Duration::from_millis(120)).await;
      set_login_rows(&home_path, Vec::new());
    })
  })
  .await
  .expect("the leg ends");
  let leg = leg.expect("the leg");

  assert_eq!(leg.outcome.reason, WaitReason::WatchFailed);
}

#[tokio::test]
async fn a_multi_login_watch_waits_for_every_row_and_a_broken_row_keeps_waiting() {
  let (home, features) = login_features();
  // Rancher has recovered and okta is broken before the leg starts. The leg reads both rows, then runs out at its
  // fire time 40 ms of real time away, with okta still watched.
  set_login_rows(
    home.path(),
    vec![login_row("rancher", RowState::Ok), login_row("okta", RowState::Broken)],
  );
  let mut manager = manager_value_over(&features);
  manager.timing.login_poll = Duration::from_millis(50);
  let targets = vec![login_target("rancher"), login_target("okta")];
  let trigger = pending_trigger("tr-two", SESSION_ID, near_future_millis(40), targets);

  let leg = timeout(Duration::from_secs(10), manager.wait_one_leg(&trigger))
    .await
    .expect("the leg ends")
    .expect("the leg");

  // One row recovered and the broken one kept its state: the leg ran out with okta still watched. The row that
  // recovered stays renewable, so the next leg still watches it.
  assert_eq!(leg.outcome.reason, WaitReason::Timeout);
  assert!(
    leg.outcome.finished.iter().any(|label| label == "login:rancher"),
    "{:?}",
    leg.outcome.finished
  );
  assert_eq!(leg.outcome.still_alive, ["login:okta".to_string()]);
  assert_eq!(leg.renewable, vec![login_target("rancher"), login_target("okta")]);
}

#[tokio::test(start_paused = true)]
async fn a_multi_login_watch_fires_only_when_every_row_reads_ok_in_one_poll() {
  let (home, features) = login_features();
  set_login_rows(
    home.path(),
    vec![login_row("rancher", RowState::NeedsUser), login_row("okta", RowState::NeedsUser)],
  );
  let mut manager = manager_value_over(&features);
  manager.timing.login_poll = Duration::from_millis(50);
  let trigger = pending_trigger(
    "tr-flip",
    SESSION_ID,
    near_future(3),
    vec![login_target("rancher"), login_target("okta")],
  );
  let home_path = home.path().to_path_buf();
  // Rancher recovers, then needs the user again while okta recovers. The wait keeps watching rancher, so it fires
  // only at the last step, when both rows read ok.
  tokio::spawn(async move {
    sleep(Duration::from_millis(120)).await;
    set_login_rows(
      &home_path,
      vec![login_row("rancher", RowState::Ok), login_row("okta", RowState::NeedsUser)],
    );
    sleep(Duration::from_millis(200)).await;
    set_login_rows(
      &home_path,
      vec![login_row("rancher", RowState::NeedsUser), login_row("okta", RowState::Ok)],
    );
    sleep(Duration::from_millis(400)).await;
    set_login_rows(
      &home_path,
      vec![login_row("rancher", RowState::Ok), login_row("okta", RowState::Ok)],
    );
  });

  let started = Instant::now();
  let leg = timeout(Duration::from_secs(10), manager.wait_one_leg(&trigger))
    .await
    .expect("the leg ends")
    .expect("the leg");

  assert_eq!(leg.outcome.reason, WaitReason::Completed);
  assert!(
    started.elapsed() >= Duration::from_millis(700),
    "the wait fired before both rows read ok: {:?}",
    started.elapsed()
  );
}

#[tokio::test]
async fn the_derived_reader_gives_one_item_per_needs_user_row_held_by_the_ranked_watcher() {
  let (home, features) = login_features();
  add_named_session(&features, "session-a", "Session A");
  add_named_session(&features, "session-b", "Session B");
  add_named_session(&features, "session-multi", "Session Multi");
  let manager = manager_over(&features);
  set_login_rows(
    home.path(),
    vec![login_row("rancher", RowState::NeedsUser), login_row("okta", RowState::NeedsUser)],
  );

  // The multi-login watch registers first; the two single-login watches register later.
  save_login_watch(
    &manager,
    "session-multi",
    "tr-multi",
    &["rancher", "okta"],
    "2026-12-04T09:00:00Z",
  )
  .await;
  save_login_watch(&manager, "session-a", "tr-a", &["rancher"], "2026-12-04T09:10:00Z").await;
  save_login_watch(&manager, "session-b", "tr-b", &["rancher"], "2026-12-04T09:20:00Z").await;

  let rows = derived_waiting_rows(&features).await.expect("the derived rows read");
  let rancher = rows
    .iter()
    .find(|row| row.link.as_deref() == Some("/host-auth#login:rancher"))
    .expect("the rancher row");
  assert_eq!(rancher.session_id, "session-a", "the earliest single-login watch holds");
  assert_eq!(
    rancher.text, "synthetic wake",
    "a single-login holder keeps its message beside a multi-login watch"
  );
  let context = rancher.context.as_deref().expect("the item carries its readback context");
  assert!(context.starts_with("Readback: Synthetic readback"), "{context}");
  assert!(context.contains("Also waiting (2):"), "{context}");
  assert!(context.contains("Session B") && context.contains("Session Multi"), "{context}");

  // Each needs_user row derives its own item; the multi watch holds okta, the only watcher of that row.
  let okta = rows
    .iter()
    .find(|row| row.link.as_deref() == Some("/host-auth#login:okta"))
    .expect("the okta row");
  assert_eq!(okta.session_id, "session-multi");
  assert_eq!(okta.text, "Log in to okta label");
  assert_eq!(rows.len(), 2, "{rows:?}");

  // The holder's watch ends: the next ranked watcher of the row takes the item over.
  let mut fired =
    pending_trigger("tr-a", "session-a", near_future(3600), vec![login_target("rancher")]);
  fired.status = TriggerStatus::Fired;
  manager.save_trigger(&fired).await.expect("fire the holder's watch");
  let rows = derived_waiting_rows(&features).await.expect("the derived rows read");
  let rancher = rows
    .iter()
    .find(|row| row.link.as_deref() == Some("/host-auth#login:rancher"))
    .expect("the rancher row");
  assert_eq!(rancher.session_id, "session-b", "the next watcher holds after the first ends");
  assert!(
    rancher.context.as_deref().unwrap().contains("Also waiting (1):"),
    "{:?}",
    rancher.context
  );

  // The row recovers: no item derives for it.
  set_login_rows(
    home.path(),
    vec![login_row("rancher", RowState::Ok), login_row("okta", RowState::NeedsUser)],
  );
  let rows = derived_waiting_rows(&features).await.expect("the derived rows read");
  assert!(
    rows.iter().all(|row| row.link.as_deref() != Some("/host-auth#login:rancher")),
    "{rows:?}"
  );
  assert_eq!(rows.len(), 1, "only okta still needs the user: {rows:?}");
}

#[tokio::test]
async fn a_watch_on_several_logins_names_each_login_in_its_own_item() {
  let (home, features) = login_features();
  add_named_session(&features, "session-multi", "Session Multi");
  let manager = manager_over(&features);
  set_login_rows(
    home.path(),
    vec![login_row("rancher", RowState::NeedsUser), login_row("okta", RowState::NeedsUser)],
  );
  save_login_watch(&manager, "session-multi", "tr-m", &["rancher", "okta"], "2026-12-04T09:00:00Z")
    .await;

  let rows = derived_waiting_rows(&features).await.expect("the derived rows read");

  let mut texts: Vec<&str> = rows.iter().map(|row| row.text.as_str()).collect();
  texts.sort_unstable();
  assert_eq!(texts, ["Log in to okta label", "Log in to rancher label"]);
  for row in &rows {
    let context = row.context.as_deref().expect("the item carries its context");
    assert!(context.ends_with("\nServes: synthetic wake"), "{context}");
  }
}

#[tokio::test]
async fn the_derived_reader_skips_a_closed_session_and_a_row_that_is_not_needs_user() {
  let (home, features) = login_features();
  add_task_node(&features, "session-a").await;
  add_named_session(&features, "session-b", "Session B");
  let manager = manager_over(&features);
  set_login_rows(
    home.path(),
    vec![login_row("rancher", RowState::NeedsUser), login_row("okta", RowState::Broken)],
  );
  save_login_watch(&manager, "session-a", "tr-a", &["rancher"], "2026-12-04T09:10:00Z").await;
  save_login_watch(&manager, "session-b", "tr-b", &["rancher", "okta"], "2026-12-04T09:20:00Z")
    .await;

  // session-a's watch ends and its session closes: session-b holds the rancher row alone, and the broken okta row
  // derives nothing.
  let mut fired =
    pending_trigger("tr-a", "session-a", near_future(3600), vec![login_target("rancher")]);
  fired.status = TriggerStatus::Fired;
  manager.save_trigger(&fired).await.expect("fire the first watch");
  archive_task(&features, "session-a").await;

  let rows = derived_waiting_rows(&features).await.expect("the derived rows read");
  assert_eq!(rows.len(), 1, "the broken okta row derives nothing: {rows:?}");
  let rancher = &rows[0];
  assert_eq!(rancher.session_id, "session-b");
  assert_eq!(rancher.link.as_deref(), Some("/host-auth#login:rancher"));
  let context = rancher.context.as_deref().unwrap();
  assert!(context.starts_with("Readback: Synthetic readback"), "{context}");
  assert!(!context.contains("Also waiting"), "{context}");

  // The waits, which the login message reads, keep a watched row that is not needs_user: its session still waits.
  let mut waits = login_waits(&features).await.expect("the login waits read");
  waits.sort_by(|a, b| a.login.cmp(&b.login));
  let held: Vec<(&str, &str, &str)> = waits
    .iter()
    .map(|wait| (wait.login.as_str(), wait.session_name.as_str(), wait.message.as_str()))
    .collect();
  assert_eq!(
    held,
    [("okta", "Session B", "synthetic wake"), ("rancher", "Session B", "synthetic wake")]
  );
}

#[tokio::test]
async fn each_login_watch_refusal_names_its_reason() {
  let (home, features) = login_features();
  add_session(&features, SESSION_ID);
  set_login_rows(home.path(), vec![login_row("rancher", RowState::NeedsUser)]);
  let manager = manager_over(&features);
  let cases = [
    (RowState::Unchecked, Finding::Superseded, "has an attempt in progress"),
    (RowState::Unchecked, Finding::NothingRead, "has nothing to read"),
    (RowState::Unreachable, Finding::Probe(ProbeStatus::Unreachable), "did not answer the probe"),
    (RowState::Ok, Finding::Probe(ProbeStatus::Ok), "already valid"),
  ];
  for (state, finding, reason) in cases {
    set_login_check(home.path(), "rancher", StubAnswer::Answer(Some((state, finding))));
    let refused = manager
      .create_trigger(
        SESSION_ID,
        3600,
        "wake",
        Some(vec![login_target("rancher")]),
        None,
        None,
        true,
      )
      .await
      .expect_err("the answer refuses");
    assert!(refused.to_string().contains(reason), "{refused}");
  }
}

#[tokio::test(start_paused = true)]
async fn a_registered_watch_holds_one_waiting_item_while_expired_and_fires_on_a_fresh_ok() {
  let (home, features) = login_features();
  add_named_session(&features, SESSION_ID, "Session A");
  set_login_rows(home.path(), vec![login_row("rancher", RowState::NeedsUser)]);
  set_login_check(
    home.path(),
    "rancher",
    StubAnswer::Answer(Some((
      RowState::NeedsUser,
      Finding::Probe(ProbeStatus::NeedsInteractiveAuth),
    ))),
  );
  manager_over(&features)
    .create_trigger(SESSION_ID, 3600, "wake", Some(vec![login_target("rancher")]), None, None, true)
    .await
    .expect("an expired login registers");
  assert_eq!(derived_waiting_rows(&features).await.expect("the derived rows").len(), 1);

  set_login_rows(home.path(), vec![login_row("rancher", RowState::Ok)]);
  let mut manager = manager_value_over(&features);
  manager.timing.login_poll = Duration::from_millis(50);
  let trigger =
    pending_trigger("tr-fresh", SESSION_ID, near_future(3600), vec![login_target("rancher")]);
  let leg = timeout(Duration::from_secs(10), manager.wait_one_leg(&trigger))
    .await
    .expect("the leg ends")
    .expect("the leg");
  assert_eq!(leg.outcome.reason, WaitReason::Completed);
}

/// A watch on two logins, where `first` is how the earlier approved one reads once the other is approved.
async fn two_login_leg(first: HostLoginRow, fire_at: UtcDateTime) -> WaitReason {
  let (home, features) = login_features();
  set_login_rows(home.path(), vec![first, login_row("okta", RowState::Ok)]);
  let mut manager = manager_value_over(&features);
  manager.timing.login_poll = Duration::from_millis(10);
  let mut trigger = pending_trigger(
    "tr-aged",
    SESSION_ID,
    fire_at,
    vec![login_target("rancher"), login_target("okta")],
  );
  trigger.created_at = UtcDateTime::parse("2026-12-04T09:00:00Z").expect("the time parses");
  timeout(Duration::from_secs(10), manager.wait_one_leg(&trigger))
    .await
    .expect("the leg ends")
    .expect("the leg")
    .outcome
    .reason
}

#[tokio::test]
async fn a_login_watch_registration_accepts_a_login_due_for_renewal() {
  let (home, features) = login_features();
  add_session(&features, SESSION_ID);
  let ends = OffsetDateTime::now_utc() + time::Duration::hours(60);
  set_login_rows(home.path(), vec![due_row("okta", ends)]);
  set_login_check(
    home.path(),
    "okta",
    StubAnswer::Answer(Some((RowState::Ok, Finding::Check { exit: Some(0) }))),
  );
  let manager = manager_over(&features);

  manager
    .create_trigger(SESSION_ID, 3600, "wake", Some(vec![login_target("okta")]), None, None, true)
    .await
    .expect("a login due for renewal registers");
}

#[tokio::test]
async fn a_login_watch_registration_refuses_a_check_mode_login_that_cannot_renew_early() {
  let (home, features) = login_features();
  add_session(&features, SESSION_ID);
  let held =
    HostLoginRow { renewal: Some(LoginRenewal::Held), ..login_row("rancher", RowState::Ok) };
  set_login_rows(home.path(), vec![held]);
  set_login_check(
    home.path(),
    "rancher",
    StubAnswer::Answer(Some((RowState::Ok, Finding::Probe(ProbeStatus::Ok)))),
  );
  let manager = manager_over(&features);

  let refused = manager
    .create_trigger(SESSION_ID, 3600, "wake", Some(vec![login_target("rancher")]), None, None, true)
    .await
    .expect_err("a check-mode login that cannot renew early refuses");
  assert!(refused.to_string().contains("check-mode"), "{refused}");
}

#[tokio::test(start_paused = true)]
async fn a_due_login_keeps_the_watch_until_its_login_is_renewed() {
  let (home, features) = login_features();
  let ends = OffsetDateTime::now_utc() + time::Duration::hours(60);
  set_login_rows(home.path(), vec![due_row("okta", ends)]);
  let mut manager = manager_value_over(&features);
  manager.timing.login_poll = Duration::from_millis(50);
  let trigger =
    pending_trigger("tr-due", SESSION_ID, near_future(3600), vec![login_target("okta")]);
  let home_path = home.path().to_path_buf();
  let changer = tokio::spawn(async move {
    // The login stays due for most of a second of polls, then a renewal moves its end out of the limit.
    sleep(Duration::from_millis(300)).await;
    sleep(Duration::from_millis(300)).await;
    set_login_rows(&home_path, vec![login_row("okta", RowState::Ok)]);
  });

  let started = Instant::now();
  let leg = timeout(Duration::from_secs(10), manager.wait_one_leg(&trigger))
    .await
    .expect("the leg ends")
    .expect("the leg");
  changer.await.expect("the row change runs");

  assert!(
    started.elapsed() >= Duration::from_millis(550),
    "the watch ended before the renewal: {:?}",
    started.elapsed()
  );
  assert_eq!(leg.outcome.reason, WaitReason::Completed);
  assert!(
    leg.outcome.finished.iter().any(|label| label == "login:okta"),
    "{:?}",
    leg.outcome.finished
  );
}

#[tokio::test]
async fn a_login_past_its_end_under_the_cached_ok_keeps_its_watch_and_ask() {
  let (home, features) = login_features();
  add_named_session(&features, "session-a", "Session A");
  let past = OffsetDateTime::now_utc() - time::Duration::hours(1);
  let overdue = HostLoginRow {
    renewal: Some(LoginRenewal::Overdue { ends_at: past }),
    ..login_row("okta", RowState::Ok)
  };
  set_login_rows(home.path(), vec![overdue]);
  let manager = manager_over(&features);
  save_login_watch(&manager, "session-a", "tr-over", &["okta"], "2026-12-04T09:10:00Z").await;

  // The ask still derives, with the needs_user context: no path ends a watch only because the end passed.
  let rows = derived_waiting_rows(&features).await.expect("the derived rows read");
  assert_eq!(rows.len(), 1, "{rows:?}");
  let context = rows[0].context.as_deref().expect("the item carries its context");
  assert!(context.starts_with("Readback: "), "{context}");

  // And the wait leg does not finish on the ok alone.
  let mut manager = manager_value_over(&features);
  manager.timing.login_poll = Duration::from_millis(10);
  let trigger =
    pending_trigger("tr-over-leg", SESSION_ID, near_future_millis(40), vec![login_target("okta")]);
  let leg = timeout(Duration::from_secs(10), manager.wait_one_leg(&trigger))
    .await
    .expect("the leg ends")
    .expect("the leg");
  assert_eq!(leg.outcome.reason, WaitReason::Timeout);
  assert_eq!(leg.outcome.still_alive, ["login:okta".to_string()]);
}

#[tokio::test]
async fn a_due_login_derives_an_ask_that_names_its_end_and_the_time_left() {
  let (home, features) = login_features();
  add_named_session(&features, "session-a", "Session A");
  let manager = manager_over(&features);
  // The end sits half an hour past sixty hours from the read, so the whole hours stay sixty for most of an hour.
  let ends = OffsetDateTime::now_utc() + time::Duration::hours(60) + time::Duration::minutes(30);
  set_login_rows(home.path(), vec![due_row("okta", ends)]);
  save_login_watch(&manager, "session-a", "tr-due-ask", &["okta"], "2026-12-04T09:10:00Z").await;

  let rows = derived_waiting_rows(&features).await.expect("the derived rows read");
  assert_eq!(rows.len(), 1, "{rows:?}");
  let row = &rows[0];
  assert_eq!(row.session_id, "session-a");
  assert_eq!(row.link.as_deref(), Some("/host-auth#login:okta"));
  let context = row.context.as_deref().expect("the item carries its context");
  assert!(context.starts_with("Still works. Ends "), "{context}");
  assert!(context.contains("in 60 h."), "{context}");
}

#[tokio::test]
async fn a_watch_on_a_needs_user_and_a_due_login_keeps_waiting_for_the_second() {
  let (home, features) = login_features();
  add_named_session(&features, "session-a", "Session A");
  let ends = OffsetDateTime::now_utc() + time::Duration::hours(60);
  let manager = manager_over(&features);
  save_login_watch(&manager, "session-a", "tr-mixed", &["rancher", "okta"], "2026-12-04T09:10:00Z")
    .await;

  // Both ask while rancher needs the user and okta is due.
  set_login_rows(
    home.path(),
    vec![login_row("rancher", RowState::NeedsUser), due_row("okta", ends)],
  );
  let rows = derived_waiting_rows(&features).await.expect("the derived rows read");
  assert_eq!(rows.len(), 2, "{rows:?}");

  // Rancher is approved: it reads ok and is not due, so only okta still asks.
  set_login_rows(home.path(), vec![login_row("rancher", RowState::Ok), due_row("okta", ends)]);
  let rows = derived_waiting_rows(&features).await.expect("the derived rows read");
  assert_eq!(rows.len(), 1, "{rows:?}");
  assert_eq!(rows[0].link.as_deref(), Some("/host-auth#login:okta"));

  // The wait leg keeps waiting for okta alone.
  let mut manager = manager_value_over(&features);
  manager.timing.login_poll = Duration::from_millis(10);
  let trigger = pending_trigger(
    "tr-mixed-leg",
    SESSION_ID,
    near_future_millis(40),
    vec![login_target("rancher"), login_target("okta")],
  );
  let leg = timeout(Duration::from_secs(10), manager.wait_one_leg(&trigger))
    .await
    .expect("the leg ends")
    .expect("the leg");
  assert_eq!(leg.outcome.reason, WaitReason::Timeout);
  assert!(
    leg.outcome.finished.iter().any(|label| label == "login:rancher"),
    "{:?}",
    leg.outcome.finished
  );
  assert_eq!(leg.outcome.still_alive, ["login:okta".to_string()]);
}

#[tokio::test]
async fn a_login_approved_during_the_watch_stays_finished_after_its_ok_ages_out() {
  let approved = Some("2026-12-04T09:30:00+00:00".to_string());
  let aged =
    HostLoginRow { approved_at: approved.clone(), ..login_row("rancher", RowState::Unchecked) };
  assert_eq!(two_login_leg(aged, near_future(3600)).await, WaitReason::Completed);
  let expired = HostLoginRow { approved_at: approved, ..login_row("rancher", RowState::NeedsUser) };
  assert_eq!(two_login_leg(expired, near_future_millis(40)).await, WaitReason::Timeout);
}

#[tokio::test]
async fn a_needs_user_login_renewed_in_a_terminal_ends_its_watch_on_the_new_ok() {
  // ok with an approval older than the watch's registration: the wait finishes on the ok alone.
  let old = Some("2026-12-04T08:00:00+00:00".to_string());
  let renewed = HostLoginRow { approved_at: old, ..login_row("rancher", RowState::Ok) };
  assert_eq!(two_login_leg(renewed, near_future(3600)).await, WaitReason::Completed);
}
