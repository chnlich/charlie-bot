//! Where a thread's wall time went: on a CPU, runnable and waiting for one, or blocked.
//!
//! Blocked time is what remains: a disk read, a page fault or a lock. The disk bytes and major faults the thread
//! caused tell the first two from the third.

use std::ops::AddAssign;
use std::time::{Duration, Instant};

use nix::sys::resource::{UsageWho, getrusage};
use nix::time::{ClockId, clock_gettime};

/// The unit of `ru_inblock`.
const BLOCK_BYTES: u64 = 512;

/// The time and IO of one or more threads over a measured section.
#[derive(Clone, Copy, Debug, Default)]
pub struct ThreadUsage {
  pub wall: Duration,
  pub cpu: Duration,
  /// Runnable and waiting for a CPU. Zero on a kernel without scheduler statistics.
  pub run_queue: Duration,
  pub disk_read_bytes: u64,
  pub major_faults: u64,
}

impl ThreadUsage {
  /// Wall time neither on a CPU nor waiting for one.
  pub fn blocked(&self) -> Duration {
    self.wall.saturating_sub(self.cpu + self.run_queue)
  }

  /// What the calling thread spends in `section`.
  pub fn of(section: impl FnOnce()) -> Self {
    let before = Self::now();
    let started = Instant::now();
    section();
    let wall = started.elapsed();
    let after = Self::now();
    Self {
      wall,
      cpu: after.cpu.saturating_sub(before.cpu),
      run_queue: after.run_queue.saturating_sub(before.run_queue),
      disk_read_bytes: after.disk_read_bytes - before.disk_read_bytes,
      major_faults: after.major_faults - before.major_faults,
    }
  }

  /// The calling thread's totals since it started, without a wall time.
  fn now() -> Self {
    let usage =
      getrusage(UsageWho::RUSAGE_THREAD).expect("getrusage accepts RUSAGE_THREAD on Linux");
    Self {
      wall: Duration::ZERO,
      cpu: clock_gettime(ClockId::CLOCK_THREAD_CPUTIME_ID)
        .expect("Linux has a thread CPU clock")
        .into(),
      run_queue: run_queue_wait().unwrap_or_default(),
      disk_read_bytes: usage.block_reads() as u64 * BLOCK_BYTES,
      major_faults: usage.major_page_faults() as u64,
    }
  }
}

impl AddAssign for ThreadUsage {
  fn add_assign(&mut self, other: Self) {
    self.wall += other.wall;
    self.cpu += other.cpu;
    self.run_queue += other.run_queue;
    self.disk_read_bytes += other.disk_read_bytes;
    self.major_faults += other.major_faults;
  }
}

/// The second field of the thread's `schedstat`: nanoseconds spent waiting on a run queue.
fn run_queue_wait() -> Option<Duration> {
  let text = std::fs::read_to_string("/proc/thread-self/schedstat").ok()?;
  text.split_whitespace().nth(1)?.parse().ok().map(Duration::from_nanos)
}
