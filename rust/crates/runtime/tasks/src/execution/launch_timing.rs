//! The step times of one manager start, from the launch claim to its process start. A start above
//! [`SLOW_START`] writes one `slow_manager_start` line that names each step's time, with the time the step waited for
//! the control lock and the lock's holder apart from its work. The line holds step names, times and source positions,
//! and no message text. A faster start and a launch that starts no manager process write nothing. Only the run's first
//! process is its start: a later process of the same run (an account relay, a turn-end continuation) writes nothing.

use std::fmt::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use charliebot_core::timefmt::duration_millis;
use charliebot_store::{LockWait, LockWaits};
use tokio::time::Instant;

/// A start above this writes the line.
const SLOW_START: Duration = Duration::from_secs(2);

/// The step that runs from the last launch step to the process: the session's turn queue and the backend's spawn.
const PROCESS_START: &str = "process_start";

#[derive(Clone)]
pub(super) struct LaunchTimer {
  claimed: Instant,
  last: Instant,
  done: Vec<(&'static str, Duration, LockWait)>,
  /// Set by the first process start, and shared by the clones.
  started: Arc<AtomicBool>,
}

impl LaunchTimer {
  /// Start the clock at the launch claim.
  pub(super) fn start() -> Self {
    let now = Instant::now();
    Self { claimed: now, last: now, done: Vec::new(), started: Arc::default() }
  }

  /// Run the launch with its control-lock waits counted.
  pub(super) fn scope<F: Future>(launch: F) -> impl Future<Output = F::Output> + use<F> {
    LockWaits::scope(launch)
  }

  /// End the step that `name` names: it ran since the previous step ended.
  pub(super) fn step(&mut self, name: &'static str) {
    let now = Instant::now();
    let took = now - self.last;
    self.last = now;
    self.done.push((name, took, LockWaits::take()));
  }

  /// End the last step as the run's first process starts, and write the line of a slow start.
  pub(super) fn process_started(&self, session_id: &str, run_id: &str) {
    let now = Instant::now();
    let total = now - self.claimed;
    if self.started.swap(true, Ordering::Relaxed) || total <= SLOW_START {
      return;
    }
    let mut done = self.done.clone();
    done.push((PROCESS_START, now - self.last, LockWaits::take()));
    tracing::warn!(
      target: "charliebot_tasks",
      session_id,
      run_id,
      total_ms = duration_millis(total),
      steps = %step_text(&done),
      "slow_manager_start"
    );
  }
}

/// `name=<work>ms` for each step, followed by `(+<wait>ms lock held by <file>:<line>)` for a step that waited.
fn step_text(steps: &[(&'static str, Duration, LockWait)]) -> String {
  let mut text = String::new();
  for (name, took, wait) in steps {
    if !text.is_empty() {
      text.push(' ');
    }
    let work = duration_millis(took.saturating_sub(wait.total));
    write!(text, "{name}={work}ms").expect("writing to a String does not fail");
    if duration_millis(wait.total) > 0 {
      let wait_ms = duration_millis(wait.total);
      write!(text, "(+{wait_ms}ms lock").expect("writing to a String does not fail");
      if let Some(holder) = wait.holder {
        write!(text, " held by {}:{}", holder.file(), holder.line())
          .expect("writing to a String does not fail");
      }
      text.push(')');
    }
  }
  text
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use charliebot_core::test_support::{RecordedEvents, install_events};

  use super::*;
  use crate::test_fixtures;

  #[tokio::test(start_paused = true)]
  async fn a_slow_start_names_each_step_with_its_lock_wait_apart_and_a_fast_one_writes_nothing() {
    let events = RecordedEvents::default();
    let _capture = install_events(Arc::new(events.clone()));
    let home = tempfile::tempdir().unwrap();
    let features = test_fixtures::claude_features(
      &home.path().join("home"),
      &test_fixtures::claude_config(None),
    );
    let lines = || {
      let mut lines = events.events();
      lines.retain(|line| line.get("message").is_some_and(|name| name == "slow_manager_start"));
      lines
    };

    let fast = LaunchTimer::start();
    tokio::time::advance(SLOW_START).await;
    fast.process_started("session", "fast-run");
    // A later process of the same run, long after its fast start.
    tokio::time::advance(SLOW_START).await;
    fast.clone().process_started("session", "fast-run");
    assert_eq!(lines().len(), 0);

    let mut slow = LaunchTimer::start();
    let store = Arc::clone(&features.store);
    let (guard, holder_line) = (store.control_lock().await, line!());
    let waiter = tokio::spawn({
      let store = Arc::clone(&store);
      async move {
        LaunchTimer::scope(async {
          store.control_lock().await.release().await.unwrap();
          tokio::time::sleep(Duration::from_secs(3)).await;
          slow.step("on_demand_context");
        })
        .await;
        slow
      }
    });
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(4)).await;
    drop(guard);
    let slow = waiter.await.unwrap();
    slow.process_started("session", "slow-run");

    let lines = lines();
    assert_eq!(lines.len(), 1);
    assert!(lines[0]["run_id"].contains("slow-run"));
    assert_eq!(lines[0]["total_ms"], "7000");
    let steps = &lines[0]["steps"];
    let held = format!("(+4000ms lock held by {}:{holder_line})", file!());
    assert!(steps.contains(&format!("on_demand_context=3000ms{held} ")), "{steps}");
  }
}
