//! The tests of the cancel that ends a `--cmd` command (`launch_end.rs`). Each test runs real processes: a wrapper
//! group shaped as the CLI launches one, a `--watch` sleeper, or a pid that another process has taken.

use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use charliebot_core::proc_identity::read_pid_stat;
use charliebot_tasks::completion::PendingTriggerCancel;

use super::{
  Arc, CANCELLED_TRIGGERS_FIELD, CallerIdentity, CreateTask, Duration, FeatureContext, LateCancel,
  Map, PendingTrigger, SESSION_ID, StatusCode, TaskCaller, TaskProfile, TaskSpec, TriggerManager,
  TriggerStatus, Value, WatchTarget, add_session, add_task_node, fake_probe_manager,
  feature_context, install_dispatcher, json, manager_over, near_future, pending_trigger,
  post_cancel, probe_behavior, response_json, routes, run_probe_shell, scheduled_inputs, sleep,
  spawn_sleeper, stop_waiters, wait_until, wait_until_fired,
};
use crate::triggers::launch_end::end_command_line;

/// A `--cmd`-shaped process group: a leader that leads its own group, whose command line names the launch's exit file,
/// and one background child in that group. The leader writes the child's PID to `child-pid` in the launch directory.
/// The test kills the group and reaps the leader when it ends or drops, so a failed assertion leaves no process.
struct CmdGroup {
  leader: Child,
  child_pid: u32,
}

impl CmdGroup {
  async fn start(launch_dir: &Path) -> Self {
    std::fs::create_dir_all(launch_dir).expect("the launch directory");
    let child_file = launch_dir.join("child-pid");
    let exit_file = launch_dir.join("exit");
    let script = format!(
      "sleep 600 & echo $! > '{}'; sleep 600; echo 0 > '{}'",
      child_file.display(),
      exit_file.display()
    );
    let leader = Command::new("sh")
      .args(["-c", &script])
      .stdin(Stdio::null())
      .stdout(Stdio::null())
      .stderr(Stdio::null())
      .process_group(0)
      .spawn()
      .expect("the command group starts");
    wait_until(|| child_file.exists(), "the background child writes its pid").await;
    let child_pid =
      std::fs::read_to_string(&child_file).expect("the child pid").trim().parse().expect("a pid");
    Self { leader, child_pid }
  }

  fn pid(&self) -> u32 {
    self.leader.id()
  }

  fn start_tick(&self) -> String {
    read_pid_stat(self.pid()).expect("the leader has a stat").pid_start
  }
}

impl Drop for CmdGroup {
  fn drop(&mut self) {
    kill_group(self.pid());
    if let Err(error) = self.leader.wait() {
      eprintln!("reaping the test command group {}: {error}", self.pid());
    }
  }
}

/// A `--cmd`-shaped wrapper whose inner command waits for a release file and then exits 0. The outer shell writes the
/// exit file as the launcher writes it, so the watch can complete without a signal.
struct ControlledCmd {
  leader: Child,
  release_file: PathBuf,
}

impl ControlledCmd {
  async fn start(launch_dir: &Path) -> Self {
    std::fs::create_dir_all(launch_dir).expect("the launch directory");
    let release_file = launch_dir.join("release");
    let exit_file = launch_dir.join("exit");
    let inner = format!("while [ ! -f '{}' ]; do sleep 0.05; done", release_file.display());
    let script = format!("({inner}\n) </dev/null; echo $? > '{}'", exit_file.display());
    let leader = Command::new("bash")
      .args(["-lc", &script])
      .stdin(Stdio::null())
      .stdout(Stdio::null())
      .stderr(Stdio::null())
      .process_group(0)
      .spawn()
      .expect("the controlled command starts");
    wait_until(|| read_pid_stat(leader.id()).is_some(), "the controlled command has a stat").await;
    Self { leader, release_file }
  }

  fn pid(&self) -> u32 {
    self.leader.id()
  }

  fn start_tick(&self) -> String {
    read_pid_stat(self.pid()).expect("the controlled command has a stat").pid_start
  }

  fn release(&self) {
    std::fs::write(&self.release_file, "go\n").expect("write the release file");
  }
}

impl Drop for ControlledCmd {
  fn drop(&mut self) {
    match self.leader.try_wait() {
      Ok(None) => {
        kill_group(self.pid());
        if let Err(error) = self.leader.wait() {
          eprintln!("reaping the controlled command {}: {error}", self.pid());
        }
      }
      Ok(Some(_)) => {}
      Err(error) => eprintln!("reading the controlled command {}: {error}", self.pid()),
    }
  }
}

/// Sends SIGKILL to the process group `pgid`. A group that has already ended is left as it is.
fn kill_group(pgid: u32) {
  // SAFETY: `kill` takes two integers and touches no memory. A negative pid names the process group `pgid`; an ended
  // group fails with ESRCH, which is the case the doc above leaves as it is.
  let _ = unsafe { libc::kill(-(pgid as libc::pid_t), libc::SIGKILL) };
}

/// Whether the process has ended: no stat, or a zombie that its parent has not reaped.
fn has_ended(pid: u32) -> bool {
  read_pid_stat(pid).is_none_or(|stat| stat.state == "Z")
}

/// Saves a pending `--cmd` trigger whose wrapper is `pid`, with the start tick the CLI records at launch.
async fn save_timed_cmd_trigger(
  manager: &TriggerManager,
  id: &str,
  pid: u32,
  start_tick: String,
  launch_dir: &Path,
) -> PendingTrigger {
  let target = WatchTarget::LocalPid {
    pid: i64::from(pid),
    exit_file: Some(launch_dir.join("exit").display().to_string()),
    log: None,
    pid_start: Some(start_tick),
  };
  let trigger = pending_trigger(id, SESSION_ID, near_future(3600), vec![target]);
  manager.save_trigger(&trigger).await.expect("save the --cmd trigger");
  trigger
}

/// Saves a pending `--cmd` trigger whose wrapper is `group`, with the start tick the CLI records at launch.
async fn save_cmd_trigger(
  manager: &TriggerManager,
  id: &str,
  group: &CmdGroup,
  launch_dir: &Path,
) -> PendingTrigger {
  save_timed_cmd_trigger(manager, id, group.pid(), group.start_tick(), launch_dir).await
}

/// Saves a pending `--cmd` trigger whose wrapper is `pid` with no start tick, the shape of a trigger registered before
/// the tick was recorded.
async fn save_untimed_cmd_trigger(
  manager: &TriggerManager,
  id: &str,
  pid: u32,
  launch_dir: &Path,
) -> PendingTrigger {
  let target = WatchTarget::LocalPid {
    pid: i64::from(pid),
    exit_file: Some(launch_dir.join("exit").display().to_string()),
    log: None,
    pid_start: None,
  };
  let trigger = pending_trigger(id, SESSION_ID, near_future(3600), vec![target]);
  manager.save_trigger(&trigger).await.expect("save the --cmd trigger without its start tick");
  trigger
}

/// Saves a pending `--watch` trigger on a process it did not start: no exit file and no start tick.
async fn save_watch_trigger(manager: &TriggerManager, id: &str, pid: u32) -> PendingTrigger {
  let target =
    WatchTarget::LocalPid { pid: i64::from(pid), exit_file: None, log: None, pid_start: None };
  let trigger = pending_trigger(id, SESSION_ID, near_future(3600), vec![target]);
  manager.save_trigger(&trigger).await.expect("save the --watch trigger");
  trigger
}

#[tokio::test]
#[ignore = "integration"]
async fn cancel_ends_the_cmd_process_group_and_its_children() {
  let (home, features) = feature_context();
  add_session(&features, SESSION_ID);
  let manager = manager_over(&features);
  let launch_dir = home.path().join("launch-1");
  let mut group = CmdGroup::start(&launch_dir).await;
  let trigger = save_cmd_trigger(&manager, "synthetic-cmd-cancel", &group, &launch_dir).await;

  assert!(manager.cancel_trigger(SESSION_ID, &trigger.id).await.expect("cancel the --cmd trigger"));

  wait_until(|| has_ended(group.child_pid), "the background child ends with its group").await;
  let status = group.leader.wait().expect("the leader is reaped");
  assert_eq!(status.signal(), Some(9), "the group was ended by SIGKILL: {status}");
}

#[tokio::test]
#[ignore = "integration"]
async fn cancel_keeps_a_watched_process_the_trigger_did_not_start() {
  let (_home, features) = feature_context();
  add_session(&features, SESSION_ID);
  let manager = manager_over(&features);
  let mut sleeper = spawn_sleeper();
  let trigger = save_watch_trigger(&manager, "synthetic-watch-cancel", sleeper.id()).await;

  assert!(
    manager.cancel_trigger(SESSION_ID, &trigger.id).await.expect("cancel the --watch trigger")
  );

  assert!(
    read_pid_stat(sleeper.id()).is_some_and(|stat| stat.state != "Z"),
    "the watched process is still alive"
  );
  sleeper.kill().expect("kill the sleeper");
  sleeper.wait().expect("reap the sleeper");
}

#[tokio::test]
#[ignore = "integration"]
async fn cancel_after_a_restart_ends_the_cmd_group_and_keeps_the_watch() {
  let (home, features) = feature_context();
  add_session(&features, SESSION_ID);
  let before_restart = manager_over(&features);
  let launch_dir = home.path().join("launch-2");
  let group = CmdGroup::start(&launch_dir).await;
  let cmd_trigger =
    save_cmd_trigger(&before_restart, "synthetic-cmd-restart", &group, &launch_dir).await;
  let mut sleeper = spawn_sleeper();
  let watch_trigger =
    save_watch_trigger(&before_restart, "synthetic-watch-restart", sleeper.id()).await;
  drop(before_restart);

  let restarted = manager_over(&features);
  restarted.recover_pending().await.expect("recover the pending triggers after the restart");

  assert!(
    restarted.cancel_trigger(SESSION_ID, &cmd_trigger.id).await.expect("cancel the --cmd trigger")
  );
  assert!(
    restarted
      .cancel_trigger(SESSION_ID, &watch_trigger.id)
      .await
      .expect("cancel the --watch trigger")
  );
  wait_until(|| has_ended(group.child_pid), "the background child ends after the restart").await;
  assert!(
    read_pid_stat(sleeper.id()).is_some_and(|stat| stat.state != "Z"),
    "the watched process is still alive"
  );
  sleeper.kill().expect("kill the sleeper");
  sleeper.wait().expect("reap the sleeper");
}

/// A server shutdown ends only the in-process waiter. The detached `--cmd` wrapper keeps running, the next boot's
/// recovery starts a fresh waiter from the pending file, and that waiter reads the exit file when the command later
/// ends: the wake is `completed`, not `watch failed`.
#[tokio::test]
#[ignore = "integration"]
async fn restart_recovers_a_pending_cmd_watch_and_fires_when_the_command_exits() {
  let (home, features) = feature_context();
  add_task_node(&features, SESSION_ID).await;
  install_dispatcher(&features);
  let before_restart = manager_over(&features);
  let launch_dir = home.path().join("launch-restart-fire");
  let command = ControlledCmd::start(&launch_dir).await;
  let trigger = save_timed_cmd_trigger(
    &before_restart,
    "synthetic-cmd-restart-fire",
    command.pid(),
    command.start_tick(),
    &launch_dir,
  )
  .await;
  assert!(before_restart.start_task(trigger.clone(), false), "the first boot starts the waiter");

  stop_waiters(&before_restart);
  sleep(Duration::from_millis(30)).await;
  drop(before_restart);
  assert!(
    read_pid_stat(command.pid()).is_some_and(|stat| stat.state != "Z"),
    "the detached wrapper outlives the server's waiter"
  );
  assert!(scheduled_inputs(&features).is_empty(), "the shutdown itself fires nothing");
  drop(features);

  let restarted_features = charliebot_services::test_home::features_over(
    home.path(),
    Arc::new(charliebot_services::RuntimeHooks::new()),
  );
  install_dispatcher(&restarted_features);
  let restarted = manager_over(&restarted_features);
  restarted.recover_pending().await.expect("recover the pending --cmd watch");
  assert!(
    restarted.tasks.lock().expect("trigger task map is not poisoned").contains_key(&trigger.id),
    "the recovered pending file starts a fresh waiter"
  );
  sleep(Duration::from_millis(50)).await;
  assert!(scheduled_inputs(&restarted_features).is_empty(), "recovery alone fires nothing");

  command.release();
  let fired = wait_until_fired(&restarted, &trigger.id).await;
  assert_eq!(fired.fire_reason.as_deref(), Some("completed"));
  assert_eq!(std::fs::read_to_string(launch_dir.join("exit")).expect("the exit file").trim(), "0");
  let inputs = scheduled_inputs(&restarted_features);
  assert_eq!(inputs.len(), 1, "{inputs:?}");
  assert!(inputs[0].contains("[Scheduled trigger fired | completed]"), "{}", inputs[0]);
  assert!(inputs[0].contains(&format!("{}: exit 0", command.pid())), "{}", inputs[0]);
}

#[tokio::test]
#[ignore = "integration"]
async fn ending_a_task_ends_the_cmd_process_group_of_its_triggers() {
  let (home, features) = feature_context();
  add_session(&features, SESSION_ID);
  let manager = manager_over(&features);
  let launch_dir = home.path().join("launch-6");
  let mut group = CmdGroup::start(&launch_dir).await;
  let trigger = save_cmd_trigger(&manager, "synthetic-cmd-task-end", &group, &launch_dir).await;

  let outcome = manager.cancel_pending(SESSION_ID).await;

  assert_eq!(outcome.cancelled, [trigger.id]);
  assert!(
    outcome.failures.is_empty(),
    "the command ended, so nothing failed: {:?}",
    outcome.failures
  );
  wait_until(|| has_ended(group.child_pid), "the background child ends with the task").await;
  let status = group.leader.wait().expect("the leader is reaped");
  assert_eq!(status.signal(), Some(9), "the group was ended by SIGKILL: {status}");
}

#[tokio::test]
#[ignore = "integration"]
async fn cancel_of_a_command_that_has_finished_leaves_the_trigger_cancelled() {
  let (home, features) = feature_context();
  add_session(&features, SESSION_ID);
  let manager = manager_over(&features);
  let launch_dir = home.path().join("launch-3");
  let mut group = CmdGroup::start(&launch_dir).await;
  let trigger = save_cmd_trigger(&manager, "synthetic-cmd-finished", &group, &launch_dir).await;
  kill_group(group.pid());
  group.leader.wait().expect("the leader is reaped");
  wait_until(|| has_ended(group.child_pid), "the background child ends").await;

  let command = end_command_line(
    &manager.command_ends(&trigger).await.expect("the --cmd trigger names its wrapper")[0],
  );
  assert_eq!(run_probe_shell(&command).trim(), "FINISHED");
  assert!(
    manager
      .cancel_trigger(SESSION_ID, &trigger.id)
      .await
      .expect("cancel the finished --cmd trigger")
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn cancel_leaves_a_pid_whose_start_tick_is_not_the_recorded_one() {
  let (home, features) = feature_context();
  add_session(&features, SESSION_ID);
  let manager = manager_over(&features);
  let launch_dir = home.path().join("launch-4");
  let group = CmdGroup::start(&launch_dir).await;
  let target = WatchTarget::LocalPid {
    pid: i64::from(group.pid()),
    exit_file: Some(launch_dir.join("exit").display().to_string()),
    log: None,
    pid_start: Some("1".to_string()),
  };
  let trigger =
    pending_trigger("synthetic-cmd-reused", SESSION_ID, near_future(3600), vec![target]);
  manager.save_trigger(&trigger).await.expect("save the --cmd trigger with another start tick");

  assert!(
    manager.cancel_trigger(SESSION_ID, &trigger.id).await.expect("cancel the reused-pid trigger")
  );

  assert!(
    read_pid_stat(group.pid()).is_some_and(|stat| stat.state != "Z"),
    "the reused pid was not signalled"
  );
  assert!(
    read_pid_stat(group.child_pid).is_some_and(|stat| stat.state != "Z"),
    "its group was not signalled"
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn remote_end_command_line_ends_the_group_like_the_local_check() {
  let (home, features) = feature_context();
  add_session(&features, SESSION_ID);
  let manager = manager_over(&features);
  let launch_dir = home.path().join("launch-5");
  let mut group = CmdGroup::start(&launch_dir).await;
  let target = WatchTarget::RemotePid {
    host: "synthetic-host".to_string(),
    pid: i64::from(group.pid()),
    exit_file: Some(launch_dir.join("exit").display().to_string()),
    log: None,
    pid_start: Some(group.start_tick()),
  };
  let trigger =
    pending_trigger("synthetic-remote-cmd", SESSION_ID, near_future(3600), vec![target]);
  manager.save_trigger(&trigger).await.expect("save the remote --cmd trigger");

  let command = end_command_line(
    &manager.command_ends(&trigger).await.expect("the remote --cmd trigger names its wrapper")[0],
  );
  assert_eq!(run_probe_shell(&command).trim(), "KILLED");
  group.leader.wait().expect("the leader is reaped");
  wait_until(|| has_ended(group.child_pid), "the remote command's background child ends").await;
}

#[tokio::test]
#[ignore = "integration"]
async fn cancel_route_refuses_a_cmd_trigger_without_a_start_tick_while_its_wrapper_lives() {
  let (home, features) = feature_context();
  add_session(&features, SESSION_ID);
  let manager = manager_over(&features);
  let launch_dir = home.path().join("launch-untimed-live");
  let group = CmdGroup::start(&launch_dir).await;
  let trigger =
    save_untimed_cmd_trigger(&manager, "synthetic-cmd-untimed", group.pid(), &launch_dir).await;

  let path = format!("/api/internal/triggers/{SESSION_ID}/{}/cancel", trigger.id);
  let refused = post_cancel(&routes(&manager), &path, None).await;

  assert_eq!(refused.status(), StatusCode::CONFLICT);
  let detail = response_json(refused).await["detail"]
    .as_str()
    .expect("a refusal carries its reason")
    .to_string();
  assert!(detail.contains(&trigger.id) && detail.contains(&group.pid().to_string()), "{detail}");
  assert!(detail.contains("stays pending"), "{detail}");
  assert_eq!(
    manager.load_trigger(SESSION_ID, &trigger.id).await.expect("read trigger").status,
    TriggerStatus::Pending
  );
  assert!(
    read_pid_stat(group.pid()).is_some_and(|stat| stat.state != "Z"),
    "the unverified wrapper was not signalled"
  );
  assert!(
    read_pid_stat(group.child_pid).is_some_and(|stat| stat.state != "Z"),
    "its group was not signalled"
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn cancel_route_cancels_a_cmd_trigger_without_a_start_tick_once_its_wrapper_has_ended() {
  let (home, features) = feature_context();
  add_session(&features, SESSION_ID);
  let manager = manager_over(&features);
  let launch_dir = home.path().join("launch-untimed-ended");
  let mut group = CmdGroup::start(&launch_dir).await;
  let trigger =
    save_untimed_cmd_trigger(&manager, "synthetic-cmd-untimed-ended", group.pid(), &launch_dir)
      .await;
  kill_group(group.pid());
  group.leader.wait().expect("the leader is reaped");
  wait_until(|| has_ended(group.child_pid), "the background child ends").await;

  let path = format!("/api/internal/triggers/{SESSION_ID}/{}/cancel", trigger.id);
  assert_eq!(post_cancel(&routes(&manager), &path, None).await.status(), StatusCode::OK);
  assert_eq!(
    manager.load_trigger(SESSION_ID, &trigger.id).await.expect("read trigger").status,
    TriggerStatus::Cancelled
  );
}

/// The stderr of an ssh that cannot reach `synthetic-host`.
const SSH_UNREACHABLE: &str = "ssh: connect to host synthetic-host port 22: Connection refused\n";

/// Saves a pending remote `--cmd` trigger on `synthetic-host`, whose wrapper is `pid` with the start tick `pid_start`.
async fn save_remote_cmd_trigger(
  manager: &TriggerManager,
  id: &str,
  pid: i64,
  pid_start: Option<String>,
  launch_dir: &Path,
) -> PendingTrigger {
  let target = WatchTarget::RemotePid {
    host: "synthetic-host".to_string(),
    pid,
    exit_file: Some(launch_dir.join("exit").display().to_string()),
    log: None,
    pid_start,
  };
  let trigger = pending_trigger(id, SESSION_ID, near_future(3600), vec![target]);
  manager.save_trigger(&trigger).await.expect("save the remote --cmd trigger");
  trigger
}

/// A worker task of the session, with one pending trigger that watches `target` under the worker. Returns the worker's
/// id and the trigger.
async fn worker_with_watch(
  features: &Arc<FeatureContext>,
  manager: &TriggerManager,
  target: WatchTarget,
) -> (String, PendingTrigger) {
  add_task_node(features, SESSION_ID).await;
  let worker = features
    .store
    .create_task(
      CreateTask {
        request_id: "create-synthetic-cmd-worker".to_string(),
        task_parent_id: Some(SESSION_ID.to_string()),
        profile: TaskProfile::Worker,
        task: Some(TaskSpec { goal: "Synthetic cmd worker".to_string(), ..TaskSpec::default() }),
        name: Some("Synthetic cmd worker".to_string()),
        backend: Some("synthetic".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::Operator,
      Map::new(),
    )
    .await
    .expect("create worker task node");
  let trigger =
    pending_trigger("synthetic-worker-cmd", &worker.id, near_future(3600), vec![target]);
  manager.save_trigger(&trigger).await.expect("save the worker's --cmd trigger");
  (worker.id, trigger)
}

#[tokio::test]
#[ignore = "integration"]
async fn cancel_route_answers_409_when_a_remote_cmd_end_fails_and_names_the_process() {
  let (home, features) = feature_context();
  add_session(&features, SESSION_ID);
  let manager = Arc::new(fake_probe_manager(
    Arc::clone(&features),
    home.path(),
    probe_behavior("", SSH_UNREACHABLE, 255),
    probe_behavior("", "", 0),
    probe_behavior("", "", 0),
    Duration::from_secs(3600),
  ));
  let launch_dir = home.path().join("launch-remote-unreachable");
  let trigger = save_remote_cmd_trigger(
    &manager,
    "synthetic-remote-unreachable",
    4242,
    Some("1".into()),
    &launch_dir,
  )
  .await;

  let path = format!("/api/internal/triggers/{SESSION_ID}/{}/cancel", trigger.id);
  let answer = post_cancel(&routes(&manager), &path, None).await;

  assert_eq!(answer.status(), StatusCode::CONFLICT);
  let detail = response_json(answer).await["detail"]
    .as_str()
    .expect("a failed end carries its statement")
    .to_string();
  for part in [trigger.id.as_str(), "synthetic-host", "4242", "is cancelled", "may still run"] {
    assert!(detail.contains(part), "{detail}");
  }
  assert_eq!(
    manager.load_trigger(SESSION_ID, &trigger.id).await.expect("read trigger").status,
    TriggerStatus::Cancelled
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn repeat_cancel_ends_a_remote_cmd_command_whose_first_end_failed() {
  let (home, features) = feature_context();
  add_session(&features, SESSION_ID);
  let manager = Arc::new(fake_probe_manager(
    Arc::clone(&features),
    home.path(),
    probe_behavior("", SSH_UNREACHABLE, 255),
    probe_behavior("", "", 0),
    probe_behavior("", "", 0),
    Duration::from_secs(3600),
  ));
  let launch_dir = home.path().join("launch-remote-repeat");
  let mut group = CmdGroup::start(&launch_dir).await;
  let trigger = save_remote_cmd_trigger(
    &manager,
    "synthetic-remote-repeat",
    i64::from(group.pid()),
    Some(group.start_tick()),
    &launch_dir,
  )
  .await;

  let path = format!("/api/internal/triggers/{SESSION_ID}/{}/cancel", trigger.id);
  assert_eq!(post_cancel(&routes(&manager), &path, None).await.status(), StatusCode::CONFLICT);
  assert!(
    read_pid_stat(group.pid()).is_some_and(|stat| stat.state != "Z"),
    "the failed end left the command running"
  );

  // The host answers again: the fake ssh runs the remote command on this host.
  let probe_path = home.path().join("fake-bin/probe.json");
  let mut behavior: Value =
    serde_json::from_slice(&std::fs::read(&probe_path).expect("read the probe behavior"))
      .expect("the probe behavior is JSON");
  behavior["fake-ssh"] = json!({ "run_remote": true });
  std::fs::write(&probe_path, serde_json::to_vec(&behavior).expect("serialize probe behavior"))
    .expect("write probe behavior");

  assert_eq!(post_cancel(&routes(&manager), &path, None).await.status(), StatusCode::OK);
  group.leader.wait().expect("the leader is reaped");
  wait_until(|| has_ended(group.child_pid), "the remote command's background child ends").await;
}

#[tokio::test]
#[ignore = "integration"]
async fn repeat_cancel_of_a_remote_cmd_whose_command_finished_answers_already_cancelled() {
  let (home, features) = feature_context();
  add_session(&features, SESSION_ID);
  let manager = Arc::new(fake_probe_manager(
    Arc::clone(&features),
    home.path(),
    probe_behavior("FINISHED\n", "", 0),
    probe_behavior("", "", 0),
    probe_behavior("", "", 0),
    Duration::from_secs(3600),
  ));
  let launch_dir = home.path().join("launch-remote-finished");
  let mut trigger = save_remote_cmd_trigger(
    &manager,
    "synthetic-remote-finished",
    4242,
    Some("1".into()),
    &launch_dir,
  )
  .await;
  trigger.status = TriggerStatus::Cancelled;
  manager.save_trigger(&trigger).await.expect("save the cancelled trigger");

  let path = format!("/api/internal/triggers/{SESSION_ID}/{}/cancel", trigger.id);
  let answer = post_cancel(&routes(&manager), &path, None).await;

  assert_eq!(answer.status(), StatusCode::CONFLICT);
  let detail = response_json(answer).await["detail"]
    .as_str()
    .expect("a refusal carries its reason")
    .to_string();
  assert!(detail.contains("already cancelled"), "{detail}");
}

#[tokio::test]
#[ignore = "integration"]
async fn closing_a_worker_reports_a_remote_cmd_end_that_failed() {
  let (home, features) = feature_context();
  install_dispatcher(&features);
  let late = Arc::new(LateCancel(std::sync::OnceLock::new()));
  let tasks =
    charliebot_tasks::test_support::task_runtime_with_triggers(Arc::clone(&features), late.clone());
  let manager = Arc::new(fake_probe_manager(
    Arc::clone(&features),
    home.path(),
    probe_behavior("", SSH_UNREACHABLE, 255),
    probe_behavior("", "", 0),
    probe_behavior("", "", 0),
    Duration::from_secs(3600),
  ));
  assert!(late.0.set(Arc::clone(&manager)).is_ok(), "the trigger manager is set once");
  let target = WatchTarget::RemotePid {
    host: "synthetic-host".to_string(),
    pid: 4242,
    exit_file: Some(home.path().join("launch-close-remote/exit").display().to_string()),
    log: None,
    pid_start: Some("1".to_string()),
  };
  let (worker_id, trigger) = worker_with_watch(&features, &manager, target).await;

  let answer = tasks
    .completion
    .cancel_task(
      &worker_id,
      "cancel-worker-remote-end",
      "stop",
      &CallerIdentity::Operator { session_id: None },
    )
    .await
    .expect("the close answers, and names the process that may still run");

  assert_eq!(answer[CANCELLED_TRIGGERS_FIELD], json!([trigger.id]));
  let failures = answer["failures"].to_string();
  for part in ["synthetic-host", "4242", "may still run"] {
    assert!(failures.contains(part), "{failures}");
  }
  assert_eq!(
    manager.load_trigger(&worker_id, &trigger.id).await.expect("read trigger").status,
    TriggerStatus::Cancelled
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn closing_a_worker_reports_an_untimed_cmd_wrapper_that_stays_pending() {
  let (home, features) = feature_context();
  install_dispatcher(&features);
  let late = Arc::new(LateCancel(std::sync::OnceLock::new()));
  let tasks =
    charliebot_tasks::test_support::task_runtime_with_triggers(Arc::clone(&features), late.clone());
  let manager = manager_over(&features);
  assert!(late.0.set(Arc::clone(&manager)).is_ok(), "the trigger manager is set once");
  let launch_dir = home.path().join("launch-close-untimed");
  let group = CmdGroup::start(&launch_dir).await;
  let target = WatchTarget::LocalPid {
    pid: i64::from(group.pid()),
    exit_file: Some(launch_dir.join("exit").display().to_string()),
    log: None,
    pid_start: None,
  };
  let (worker_id, trigger) = worker_with_watch(&features, &manager, target).await;

  let answer = tasks
    .completion
    .cancel_task(
      &worker_id,
      "cancel-worker-untimed",
      "stop",
      &CallerIdentity::Operator { session_id: None },
    )
    .await
    .expect("the close answers, and names the wrapper that stays pending");

  assert_eq!(answer[CANCELLED_TRIGGERS_FIELD], json!([]));
  let failures = answer["failures"].to_string();
  assert!(failures.contains(&trigger.id) && failures.contains("stays pending"), "{failures}");
  assert_eq!(
    manager.load_trigger(&worker_id, &trigger.id).await.expect("read trigger").status,
    TriggerStatus::Pending
  );
  assert!(
    read_pid_stat(group.pid()).is_some_and(|stat| stat.state != "Z"),
    "the unverified wrapper was not signalled"
  );
}
