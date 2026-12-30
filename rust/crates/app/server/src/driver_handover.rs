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
  use std::fs;
  use std::future::{Future, poll_fn};
  use std::io::Write;
  use std::os::unix::net::UnixStream;
  use std::path::{Path, PathBuf};
  use std::pin::pin;
  use std::sync::mpsc::Sender;
  use std::sync::{Arc, Mutex};
  use std::time::Instant;

  use tokio::runtime::{Builder, Runtime};

  use super::*;

  /// The server's runtime, with a fixed worker count so that a one-core host also has free workers, and the `/proc`
  /// directory of each worker thread.
  fn server_runtime() -> (Runtime, Arc<Mutex<Vec<PathBuf>>>) {
    let workers = Arc::new(Mutex::new(Vec::new()));
    let started = Arc::clone(&workers);
    let runtime = Builder::new_multi_thread()
      .worker_threads(8)
      .enable_all()
      .on_thread_start(move || {
        let thread = fs::read_link("/proc/thread-self").expect("the thread's /proc directory");
        started.lock().expect("the worker list").push(Path::new("/proc").join(thread));
      })
      .build()
      .expect("the tokio runtime builds");
    (runtime, workers)
  }

  /// Whether the thread sleeps: the state letter follows the parenthesized thread name in its `stat` line.
  fn sleeps(thread: &Path) -> bool {
    let stat = fs::read_to_string(thread.join("stat")).expect("a worker's stat");
    stat.rsplit_once(") ").expect("a stat line names the thread").1.starts_with('S')
  }

  /// Waits until every worker is parked and its thread sleeps. A worker that is still awake when the blocking task
  /// starts takes over the driver by itself when it parks, which hides the defect. tokio counts a park before the
  /// thread sleeps, so the count alone lets a preempted worker through. The wait has no limit: how soon a thread starts
  /// and parks is the host's doing, and a loaded one took over a second.
  fn wait_until_all_workers_are_parked(runtime: &Runtime, workers: &Mutex<Vec<PathBuf>>) {
    let metrics = runtime.metrics();
    let parked = || {
      let workers = workers.lock().expect("the worker list");
      // A worker's park and unpark count is odd while it is parked.
      workers.len() == metrics.num_workers()
        && (0..metrics.num_workers())
          .all(|worker| !metrics.worker_park_unpark_count(worker).is_multiple_of(2))
        && workers.iter().all(|thread| sleeps(thread))
    };
    while !parked() {
      std::thread::sleep(Duration::from_millis(1));
    }
  }

  /// Runs `future`, and sends on `armed` after its first poll, when its waker is registered with the driver.
  async fn armed<F: Future>(future: F, armed: Sender<()>) -> F::Output {
    let mut future = pin!(future);
    let mut armed = Some(armed);
    poll_fn(|context| {
      let poll = future.as_mut().poll(context);
      if let Some(armed) = armed.take() {
        armed.send(()).expect("the test waits for the first poll");
      }
      poll
    })
    .await
  }

  /// How late a timer fires while a socket event holds the driver worker in a blocking receive.
  fn timer_lateness(handover_interval: Option<Duration>) -> Duration {
    // Longer than an idle host takes to park the workers and wake the blocking task. A loaded host takes longer, so
    // the time doubles until the block starts before the timer is due.
    let mut due_in = Duration::from_millis(15);
    loop {
      if let Some(late) = blocked_timer_lateness(handover_interval, due_in) {
        return late;
      }
      due_in *= 2;
    }
  }

  /// One sample of [`timer_lateness`] with the timer due after `due_in`, or `None` when the block starts later than
  /// that.
  fn blocked_timer_lateness(
    handover_interval: Option<Duration>,
    due_in: Duration,
  ) -> Option<Duration> {
    let (runtime, workers) = server_runtime();
    if let Some(interval) = handover_interval {
      start(runtime.handle(), interval);
    }
    let (mut waker, woken) = UnixStream::pair().expect("a socket pair");
    woken.set_nonblocking(true).expect("a nonblocking socket");
    let woken = {
      let _runtime = runtime.enter();
      tokio::net::UnixStream::from_std(woken).expect("the runtime's driver takes the socket")
    };
    let (blocker_armed, armed_tasks) = mpsc::channel();
    let timer_armed = blocker_armed.clone();
    let (deadline, due) = mpsc::channel();
    let (fired, timer_fired) = mpsc::channel();
    runtime.spawn(armed(
      async move {
        let target = Instant::now() + due_in;
        deadline.send(target).expect("the blocker waits for the deadline");
        tokio::time::sleep_until(target.into()).await;
        // The blocking task drops the receiver when it gives up.
        let _ = fired.send(Instant::now());
      },
      timer_armed,
    ));
    let blocker = runtime.spawn(armed(
      async move {
        woken.readable().await.expect("the socket wakes the task");
        let target = due.recv().expect("the timer sets its deadline before the socket wakes");
        if Instant::now() >= target {
          return None;
        }
        let limit = target + Duration::from_millis(20);
        let fired_at = timer_fired.recv_timeout(limit.saturating_duration_since(Instant::now()));
        Some(fired_at.unwrap_or(limit).saturating_duration_since(target))
      },
      blocker_armed,
    ));
    for _ in 0..2 {
      armed_tasks.recv().expect("both tasks are polled");
    }
    wait_until_all_workers_are_parked(&runtime, &workers);
    waker.write_all(b"x").expect("the socket takes a byte");
    runtime.block_on(blocker).expect("the blocking task ends")
  }

  #[test]
  fn a_blocked_worker_does_not_delay_another_tasks_timer() {
    // A spurious wakeup lets another worker take over the driver by itself, so the defect gets 5 tries.
    assert!(
      (0..5).map(|_| timer_lateness(None)).any(|late| late >= Duration::from_millis(20)),
      "without the thread the timer waits for the block"
    );
    // A loaded host can delay the handover thread itself. Require a timely sample within five tries.
    assert!(
      (0..5)
        .map(|_| timer_lateness(Some(Duration::from_millis(5))))
        .any(|late| late < Duration::from_millis(15)),
      "with the thread the timer fires less than 15 ms late"
    );
  }

  #[test]
  fn the_thread_ends_when_the_runtime_is_dropped() {
    let (runtime, _) = server_runtime();
    let thread = start(runtime.handle(), Duration::from_millis(5));
    drop(runtime);
    let deadline = Instant::now() + Duration::from_secs(1);
    while !thread.is_finished() {
      assert!(Instant::now() < deadline, "the thread ends after its runtime");
      std::thread::sleep(Duration::from_millis(1));
    }
  }
}
