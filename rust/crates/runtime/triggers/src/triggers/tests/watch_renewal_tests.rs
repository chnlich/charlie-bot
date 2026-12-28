//! The tests of the long-watch wait limits and of watch renewal (`watch_renewal.rs`).

use super::{
  Arc, Duration, FeatureContext, LogCapture, MAX_TRIGGER_DELAY_SECONDS, MAX_WATCH_WAIT_SECONDS,
  Method, Path, PendingTrigger, SESSION_ID, StatusCode, TRIGGER_ID_FIELD, TriggerManager,
  TriggerStatus, UtcDateTime, Value, WatchTarget, add_session, add_task_node, fake_argv,
  fake_probe_manager, feature_context, install_dispatcher, manager_over, near_future,
  pending_trigger, probe_behavior, response_json, routes, scheduled_inputs, send, sleep,
  spawn_sleeper, stop_waiters, wait_until_fired,
};

impl TriggerManager {
  /// The test builder with the liveness checks of a watch at the given interval.
  fn with_check_interval(mut self, interval: Duration) -> Self {
    self.renewal.check_interval =
      time::Duration::try_from(interval).expect("the test interval is representable");
    self
  }
}

/// A manager whose watches are checked every `check`, with interval probes every 10 ms.
fn renewing_manager(
  features: Arc<FeatureContext>,
  root: &Path,
  ssh_behavior: Value,
  check: Duration,
) -> Arc<TriggerManager> {
  let empty = probe_behavior("", "", 0);
  Arc::new(
    fake_probe_manager(
      features,
      root,
      ssh_behavior,
      empty.clone(),
      empty,
      Duration::from_millis(10),
    )
    .with_check_interval(check),
  )
}

/// A live local process that is killed and reaped when the test ends it or drops it, so a failed assertion
/// leaves no process behind.
struct Sleeper(std::process::Child);

impl Sleeper {
  fn spawn() -> Sleeper {
    Sleeper(spawn_sleeper())
  }

  fn pid(&self) -> u32 {
    self.0.id()
  }

  fn target(&self) -> WatchTarget {
    WatchTarget::LocalPid {
      pid: i64::from(self.pid()),
      exit_file: None,
      log: None,
      pid_start: None,
    }
  }

  fn end(self) {}
}

impl Drop for Sleeper {
  fn drop(&mut self) {
    let _ = self.0.kill();
    let _ = self.0.wait();
  }
}

fn dark_remote_pid() -> WatchTarget {
  WatchTarget::RemotePid {
    host: "synthetic-host".to_string(),
    pid: 41,
    exit_file: None,
    log: None,
    pid_start: None,
  }
}

/// The wait until one trigger's file holds at least `count` renewals.
async fn wait_for_renewals(
  manager: &Arc<TriggerManager>,
  trigger_id: &str,
  count: usize,
) -> PendingTrigger {
  for _ in 0..1000 {
    if let Ok(trigger) = manager.load_trigger(SESSION_ID, trigger_id).await
      && trigger.renewed_at.len() >= count
    {
      return trigger;
    }
    sleep(Duration::from_millis(10)).await;
  }
  panic!("trigger {trigger_id} never reached {count} renewals");
}

/// A watch whose targets live past the check interval is renewed in its file, with no input admitted. A target
/// that finishes in one leg stays finished in the next, and the wake fires once when the last target ends.
#[tokio::test]
#[ignore = "integration"]
async fn a_live_watch_is_renewed_without_a_wake_and_fires_once_when_its_targets_finish() {
  let (home, features) = feature_context();
  add_task_node(&features, SESSION_ID).await;
  install_dispatcher(&features);
  let manager = renewing_manager(
    Arc::clone(&features),
    home.path(),
    probe_behavior("", "", 0),
    Duration::from_millis(100),
  );
  let log = LogCapture::default();
  let _capture = log.install();
  let (first, second) = (Sleeper::spawn(), Sleeper::spawn());
  let (first_pid, second_pid) = (first.pid(), second.pid());
  let targets = vec![first.target(), second.target()];
  let trigger = pending_trigger("synthetic-renewed-watch", SESSION_ID, near_future(120), targets);
  manager.save_trigger(&trigger).await.expect("save trigger");
  manager.start_task(trigger.clone(), false);

  let renewed = wait_for_renewals(&manager, &trigger.id, 2).await;
  assert_eq!(renewed.status, TriggerStatus::Pending);
  assert_eq!(renewed.fire_at, trigger.fire_at, "a renewal keeps the trigger's own deadline");
  assert!(scheduled_inputs(&features).is_empty(), "a renewal admits no input");
  assert!(
    log.text().lines().any(|line| line.contains("trigger_renewed") && line.contains(&trigger.id))
  );

  first.end();
  let after_first_end =
    wait_for_renewals(&manager, &trigger.id, renewed.renewed_at.len() + 2).await;
  assert_eq!(
    after_first_end.status,
    TriggerStatus::Pending,
    "one finished target does not end the watch"
  );
  assert!(scheduled_inputs(&features).is_empty());

  second.end();
  let fired = wait_until_fired(&manager, &trigger.id).await;
  assert_eq!(fired.fire_reason.as_deref(), Some("completed"));
  assert!(
    fired.renewed_at.len() >= after_first_end.renewed_at.len(),
    "the fired record keeps its renewals"
  );
  let inputs = scheduled_inputs(&features);
  assert_eq!(inputs.len(), 1, "{inputs:?}");
  assert!(inputs[0].contains("[Scheduled trigger fired | completed]"), "{}", inputs[0]);
  assert!(
    inputs[0].contains(&first_pid.to_string()),
    "the wake names the target an earlier leg saw end: {}",
    inputs[0]
  );
  assert!(inputs[0].contains(&second_pid.to_string()), "{}", inputs[0]);
}

/// The trigger's own deadline is the ceiling of its renewals: a target that is still alive then wakes the session
/// as a timeout.
#[tokio::test]
#[ignore = "integration"]
async fn a_renewed_watch_fires_timeout_at_its_own_deadline() {
  let (home, features) = feature_context();
  add_task_node(&features, SESSION_ID).await;
  install_dispatcher(&features);
  let manager = renewing_manager(
    Arc::clone(&features),
    home.path(),
    probe_behavior("", "", 0),
    Duration::from_millis(200),
  );
  let sleeper = Sleeper::spawn();
  let trigger =
    pending_trigger("synthetic-ceiling", SESSION_ID, near_future(1), vec![sleeper.target()]);
  manager.save_trigger(&trigger).await.expect("save trigger");
  manager.wait_and_fire(trigger.clone(), false).await.expect("fire at the deadline");
  let fired = manager.load_trigger(SESSION_ID, &trigger.id).await.expect("read fired trigger");
  assert_eq!(fired.status, TriggerStatus::Fired);
  assert_eq!(fired.fire_reason.as_deref(), Some("timeout"));
  assert!(!fired.renewed_at.is_empty(), "the watch was renewed before its deadline");
  assert!(fired.fired_at.expect("fire time") >= trigger.fire_at, "the wake waits for the deadline");
  let inputs = scheduled_inputs(&features);
  assert_eq!(inputs.len(), 1, "{inputs:?}");
  assert!(inputs[0].contains(&format!("(still alive: {})", sleeper.pid())), "{}", inputs[0]);
}

#[tokio::test]
#[ignore = "integration"]
async fn the_liveness_check_asks_remote_targets_and_trusts_a_local_pidfd() {
  let (home, features) = feature_context();
  let dark = probe_behavior("", "synthetic ssh refusal\n", 255);
  let manager = renewing_manager(Arc::clone(&features), home.path(), dark, Duration::from_secs(1));
  let local = WatchTarget::LocalPid {
    pid: 7,
    exit_file: None,
    log: Some("/synthetic/log".to_string()),
    pid_start: None,
  };
  let slurm = WatchTarget::SlurmJob { host: Some("synthetic-host".to_string()), job_id: 123 };

  let local_only = manager.check_liveness(std::slice::from_ref(&local), "synthetic-check").await;
  assert!(local_only.all_answered);
  assert_eq!(local_only.labels, ["7, log /synthetic/log"]);
  assert!(
    !home.path().join("fake-bin/fake-ssh.argv.jsonl").exists(),
    "a local pid starts no probe"
  );

  let mixed = manager.check_liveness(&[local, dark_remote_pid(), slurm], "synthetic-check").await;
  assert!(!mixed.all_answered);
  assert_eq!(
    mixed.labels,
    [
      "7, log /synthetic/log",
      "synthetic-host:41 (unreachable: synthetic ssh refusal)",
      "synthetic-host:slurm:123 (unreachable: sacct exit 255: synthetic ssh refusal)",
    ]
  );
  let checks = fake_argv(home.path(), "fake-ssh");
  assert_eq!(checks.len(), 2, "one ssh per remote pid and one per Slurm host");
  assert!(
    checks.iter().all(|argv| !argv.last().expect("remote command").contains(".end")),
    "a check leaves the end file for the wait's own probe: {checks:?}"
  );
}

/// A restart keeps the renewal schedule the trigger file holds. A check that came due with no record of it, as
/// after a server that died mid-renewal, runs at once and fires nothing. A recorded renewal is not repeated: the
/// next one comes a full interval after it.
#[tokio::test]
#[ignore = "integration"]
async fn a_restart_resumes_the_renewal_schedule_from_the_trigger_file() {
  let (home, features) = feature_context();
  add_task_node(&features, SESSION_ID).await;
  install_dispatcher(&features);
  let interval = Duration::from_millis(400);
  let sleeper = Sleeper::spawn();
  let mut trigger = pending_trigger(
    "synthetic-restart-renewal",
    SESSION_ID,
    near_future(120),
    vec![sleeper.target()],
  );
  trigger.created_at =
    UtcDateTime::from(time::OffsetDateTime::now_utc() - time::Duration::hours(1));

  let first_boot =
    renewing_manager(Arc::clone(&features), home.path(), probe_behavior("", "", 0), interval);
  first_boot.save_trigger(&trigger).await.expect("save trigger");
  first_boot.recover_pending().await.expect("recover the overdue watch");
  let overdue = wait_for_renewals(&first_boot, &trigger.id, 1).await;
  assert_eq!(overdue.status, TriggerStatus::Pending);
  stop_waiters(&first_boot);
  let stored = first_boot.load_trigger(SESSION_ID, &trigger.id).await.expect("read trigger");
  let recorded = *stored.renewed_at.last().expect("the renewal is on file");

  let second_root = home.path().join("second-boot");
  let second_boot =
    renewing_manager(Arc::clone(&features), &second_root, probe_behavior("", "", 0), interval);
  second_boot.recover_pending().await.expect("recover the renewed watch");
  let next = wait_for_renewals(&second_boot, &trigger.id, stored.renewed_at.len() + 1).await;
  let gap = next.renewed_at[stored.renewed_at.len()].into_inner() - recorded.into_inner();
  assert!(gap >= interval, "the next renewal waits a full interval after the recorded one: {gap}");
  assert_eq!(next.status, TriggerStatus::Pending);
  assert!(scheduled_inputs(&features).is_empty(), "a restart mid-renewal fires nothing");

  sleeper.end();
  let fired = wait_until_fired(&second_boot, &trigger.id).await;
  assert_eq!(fired.fire_reason.as_deref(), Some("completed"));
  assert_eq!(scheduled_inputs(&features).len(), 1);
}

/// A watch may wait past the pure-delay limit, up to the watch limit.
#[tokio::test]
#[ignore = "integration"]
async fn schedule_route_takes_a_watch_up_to_the_watch_limit() {
  let (_home, features) = feature_context();
  add_session(&features, SESSION_ID);
  let manager = manager_over(&features);
  let sleeper = Sleeper::spawn();
  let post = |delay: i64| {
    let body = format!(
      r#"{{"session_id":"{SESSION_ID}","delay_seconds":{delay},"message":"long job","watch_targets":[{{"kind":"local_pid","pid":{}}}]}}"#,
      sleeper.pid()
    );
    let router = routes(&manager);
    async move { send(&router, Method::POST, "/api/internal/schedule-trigger", &body).await }
  };

  let refused = post(MAX_WATCH_WAIT_SECONDS + 1).await;
  assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
  let detail = response_json(refused).await["detail"].as_str().expect("detail text").to_string();
  assert!(detail.contains(&MAX_WATCH_WAIT_SECONDS.to_string()), "{detail}");
  assert!(manager.list_triggers(SESSION_ID).await.expect("trigger list").is_empty());

  let accepted = post(MAX_WATCH_WAIT_SECONDS).await;
  assert_eq!(accepted.status(), StatusCode::OK);
  let body = response_json(accepted).await;
  let id = body[TRIGGER_ID_FIELD].as_str().expect("trigger id");
  let stored = manager.load_trigger(SESSION_ID, id).await.expect("saved trigger");
  let wait = stored.fire_at.into_inner() - stored.created_at.into_inner();
  assert!(
    wait > time::Duration::seconds(MAX_TRIGGER_DELAY_SECONDS),
    "the deadline is the requested one: {wait}"
  );
  manager.cancel_trigger(SESSION_ID, id).await.expect("cancel the watch");
}
