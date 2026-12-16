//! The tests of the cancel that ends a `--cmd` command (`launch_end.rs`). Each test runs real processes: a wrapper
//! group shaped as the CLI launches one, a `--watch` sleeper, or a pid that another process has taken.

use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command, Stdio};

use charliebot_core::proc_identity::read_pid_stat;
use charliebot_tasks::completion::PendingTriggerCancel;

use super::*;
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
    let script =
      format!("sleep 600 & echo $! > '{}'; sleep 600; echo 0 > '{}'", child_file.display(), exit_file.display());
    let leader = Command::new("sh")
      .args(["-c", &script])
      .stdin(Stdio::null())
      .stdout(Stdio::null())
      .stderr(Stdio::null())
      .process_group(0)
      .spawn()
      .expect("the command group starts");
    wait_until(|| child_file.exists(), "the background child writes its pid").await;
    let child_pid = std::fs::read_to_string(&child_file).expect("the child pid").trim().parse().expect("a pid");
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

/// Saves a pending `--cmd` trigger whose wrapper is `group`, with the start tick the CLI records at launch.
async fn save_cmd_trigger(manager: &TriggerManager, id: &str, group: &CmdGroup, launch_dir: &Path) -> PendingTrigger {
  let target = WatchTarget::LocalPid {
    pid: i64::from(group.pid()),
    exit_file: Some(launch_dir.join("exit").display().to_string()),
    log: None,
    pid_start: Some(group.start_tick()),
  };
  let trigger = pending_trigger(id, SESSION_ID, near_future(3600), vec![target]);
  manager.save_trigger(&trigger).await.expect("save the --cmd trigger");
  trigger
}

/// Saves a pending `--cmd` trigger whose wrapper is `pid` with no start tick, the shape of a trigger registered before
/// the tick was recorded.
async fn save_untimed_cmd_trigger(manager: &TriggerManager, id: &str, pid: u32, launch_dir: &Path) -> PendingTrigger {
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
  let target = WatchTarget::LocalPid { pid: i64::from(pid), exit_file: None, log: None, pid_start: None };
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

  assert!(manager.cancel_trigger(SESSION_ID, &trigger.id).await.expect("cancel the --watch trigger"));

  assert!(read_pid_stat(sleeper.id()).is_some_and(|stat| stat.state != "Z"), "the watched process is still alive");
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
  let cmd_trigger = save_cmd_trigger(&before_restart, "synthetic-cmd-restart", &group, &launch_dir).await;
  let mut sleeper = spawn_sleeper();
  let watch_trigger = save_watch_trigger(&before_restart, "synthetic-watch-restart", sleeper.id()).await;
  drop(before_restart);

  let restarted = manager_over(&features);
  restarted.recover_pending().await.expect("recover the pending triggers after the restart");

  assert!(restarted.cancel_trigger(SESSION_ID, &cmd_trigger.id).await.expect("cancel the --cmd trigger"));
  assert!(restarted.cancel_trigger(SESSION_ID, &watch_trigger.id).await.expect("cancel the --watch trigger"));
  wait_until(|| has_ended(group.child_pid), "the background child ends after the restart").await;
  assert!(read_pid_stat(sleeper.id()).is_some_and(|stat| stat.state != "Z"), "the watched process is still alive");
  sleeper.kill().expect("kill the sleeper");
  sleeper.wait().expect("reap the sleeper");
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

  let cancelled = manager.cancel_pending(SESSION_ID).await.expect("cancel the session's pending triggers");

  assert_eq!(cancelled, [trigger.id]);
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

  let command =
    end_command_line(&manager.command_ends(&trigger).await.expect("the --cmd trigger names its wrapper")[0]);
  assert_eq!(run_probe_shell(&command).trim(), "FINISHED");
  assert!(manager.cancel_trigger(SESSION_ID, &trigger.id).await.expect("cancel the finished --cmd trigger"));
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
  let trigger = pending_trigger("synthetic-cmd-reused", SESSION_ID, near_future(3600), vec![target]);
  manager.save_trigger(&trigger).await.expect("save the --cmd trigger with another start tick");

  assert!(manager.cancel_trigger(SESSION_ID, &trigger.id).await.expect("cancel the reused-pid trigger"));

  assert!(read_pid_stat(group.pid()).is_some_and(|stat| stat.state != "Z"), "the reused pid was not signalled");
  assert!(read_pid_stat(group.child_pid).is_some_and(|stat| stat.state != "Z"), "its group was not signalled");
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
  let trigger = pending_trigger("synthetic-remote-cmd", SESSION_ID, near_future(3600), vec![target]);
  manager.save_trigger(&trigger).await.expect("save the remote --cmd trigger");

  let command =
    end_command_line(&manager.command_ends(&trigger).await.expect("the remote --cmd trigger names its wrapper")[0]);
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
  let trigger = save_untimed_cmd_trigger(&manager, "synthetic-cmd-untimed", group.pid(), &launch_dir).await;

  let path = format!("/api/internal/triggers/{SESSION_ID}/{}/cancel", trigger.id);
  let refused = post_cancel(&routes(&manager), &path, None).await;

  assert_eq!(refused.status(), StatusCode::CONFLICT);
  let detail = response_json(refused).await["detail"].as_str().expect("a refusal carries its reason").to_string();
  assert!(detail.contains(&trigger.id) && detail.contains(&group.pid().to_string()), "{detail}");
  assert!(detail.contains("stays pending"), "{detail}");
  assert_eq!(manager.load_trigger(SESSION_ID, &trigger.id).await.expect("read trigger").status, TriggerStatus::Pending);
  assert!(read_pid_stat(group.pid()).is_some_and(|stat| stat.state != "Z"), "the unverified wrapper was not signalled");
  assert!(read_pid_stat(group.child_pid).is_some_and(|stat| stat.state != "Z"), "its group was not signalled");
}

#[tokio::test]
#[ignore = "integration"]
async fn cancel_route_cancels_a_cmd_trigger_without_a_start_tick_once_its_wrapper_has_ended() {
  let (home, features) = feature_context();
  add_session(&features, SESSION_ID);
  let manager = manager_over(&features);
  let launch_dir = home.path().join("launch-untimed-ended");
  let mut group = CmdGroup::start(&launch_dir).await;
  let trigger = save_untimed_cmd_trigger(&manager, "synthetic-cmd-untimed-ended", group.pid(), &launch_dir).await;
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
