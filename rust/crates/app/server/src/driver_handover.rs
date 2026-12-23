//! The driver handover: one OS thread that puts an empty task into the runtime every [`INTERVAL`], so that a free
//! worker takes over the I/O and time driver while another worker is blocked.
//!
//! One parked worker holds the driver. In tokio 1.54.1 (`runtime/scheduler/multi_thread/worker.rs`,
//! `transition_from_parked`), a worker that the driver wakes with one task runs it and wakes no other worker. Until
//! that poll returns nothing polls the driver, so one blocking call stops every socket and timer of the server. The
//! empty task wakes an idle worker from outside the runtime; after running it, that worker parks on the free driver.
//!
//! The thread does not reach a task that waits in the blocked worker's LIFO slot, which no other worker can steal: a
//! task that the blocking task woke in the same poll still waits for the block to end.
//!
//! tokio's `Builder::enable_eager_driver_handoff` replaces this module once it is stable; today it needs
//! `--cfg tokio_unstable`.

use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use tokio::runtime::Handle;

/// The gap between two empty tasks: the longest time the driver goes unpolled behind one blocked worker.
pub const INTERVAL: Duration = Duration::from_millis(100);

/// Starts the thread. It ends when the runtime of `runtime` drops its tasks. Nothing needs to join it: it holds no
/// lock of this process between two tasks, and process exit ends it.
pub fn start(runtime: &Handle, interval: Duration) -> JoinHandle<()> {
  // Nothing is ever sent. The task below owns the sender until the runtime drops it, which disconnects the channel.
  let (runtime_alive, runtime_gone) = mpsc::channel::<()>();
  runtime.spawn(async move {
    let _runtime_alive = runtime_alive;
    std::future::pending::<()>().await;
  });
  let runtime = runtime.clone();
  thread::Builder::new()
    .name("driver-handover".to_owned())
    .spawn(move || {
      while runtime_gone.recv_timeout(interval) == Err(RecvTimeoutError::Timeout) {
        runtime.spawn(async {});
      }
    })
    .expect("the driver handover thread starts")
}

#[cfg(test)]
mod tests {
  use std::time::Instant;

  use tokio::runtime::{Builder, Runtime};

  use super::*;

  /// The server's runtime, with a fixed worker count so that a one-core host also has free workers.
  fn server_runtime() -> Runtime {
    Builder::new_multi_thread()
      .worker_threads(8)
      .enable_all()
      .build()
      .expect("the tokio runtime builds")
  }

  /// Waits until every worker is parked. A worker that is still awake when the blocking task starts takes over the
  /// driver by itself when it parks, which hides the defect.
  fn wait_until_all_workers_are_parked(runtime: &Runtime) {
    let metrics = runtime.metrics();
    let deadline = Instant::now() + Duration::from_secs(1);
    // A worker's park and unpark count is odd while it is parked.
    while (0..metrics.num_workers())
      .any(|worker| metrics.worker_park_unpark_count(worker).is_multiple_of(2))
    {
      assert!(Instant::now() < deadline, "the idle runtime's workers park");
      std::thread::sleep(Duration::from_millis(1));
    }
  }

  /// How late a 10 ms timer fires when, 5 ms in, a timer wakes one other task that then blocks its worker for 30 ms.
  /// Short, because a unit test runs under 0.1 s.
  fn lateness_behind_a_blocked_worker(handover_interval: Option<Duration>) -> Duration {
    const BLOCK_AT: Duration = Duration::from_millis(5);
    const BLOCK: Duration = Duration::from_millis(30);
    const DUE: Duration = Duration::from_millis(10);
    let runtime = server_runtime();
    if let Some(interval) = handover_interval {
      start(runtime.handle(), interval);
    }
    wait_until_all_workers_are_parked(&runtime);
    runtime.block_on(async {
      let blocker = tokio::spawn(async {
        tokio::time::sleep(BLOCK_AT).await;
        std::thread::sleep(BLOCK);
      });
      let timer = tokio::spawn(async {
        let asked = Instant::now();
        tokio::time::sleep(DUE).await;
        asked.elapsed().saturating_sub(DUE)
      });
      blocker.await.expect("the blocking task ends");
      timer.await.expect("the timer task ends")
    })
  }

  #[test]
  fn a_blocked_worker_does_not_delay_another_tasks_timer() {
    // A worker that a loaded host is slow to park again takes over the driver by itself, so the defect gets 5 tries.
    let without = (0..5)
      .map(|_| lateness_behind_a_blocked_worker(None))
      .find(|late| *late >= Duration::from_millis(20))
      .expect("without the thread the timer waits for the block");
    let with = lateness_behind_a_blocked_worker(Some(Duration::from_millis(5)));
    println!(
      "lateness without {:.1} ms, with {:.1} ms",
      without.as_secs_f64() * 1e3,
      with.as_secs_f64() * 1e3
    );
    // The block ends 25 ms after the timer is due.
    assert!(
      with < Duration::from_millis(15),
      "with the thread the timer fires during the block, got {with:?}"
    );
  }

  #[test]
  fn the_thread_ends_when_the_runtime_is_dropped() {
    let runtime = server_runtime();
    let thread = start(runtime.handle(), Duration::from_millis(5));
    drop(runtime);
    let deadline = Instant::now() + Duration::from_secs(1);
    while !thread.is_finished() {
      assert!(Instant::now() < deadline, "the thread ends after its runtime");
      std::thread::sleep(Duration::from_millis(1));
    }
  }
}
