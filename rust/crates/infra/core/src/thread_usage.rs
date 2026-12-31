//! Where a thread's wall time went: on a CPU, runnable and waiting for one, or blocked.
//!
//! Blocked time is what remains: a disk read, a major page fault or a lock. The disk bytes and major faults the thread
//! caused tell the first two from the third.
//!
//! Processor time includes the thread's time in the kernel. A thread that touches new memory can make the kernel
//! reclaim pages, or compact them into a 2 MB block, first. That work counts as processor time, in `system`, and only
//! its waits count as blocked. `minor_faults` counts the touches, not their cost: one can take hundreds of
//! milliseconds.

use std::fs::File;
use std::ops::AddAssign;
use std::os::unix::fs::FileExt;
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

use nix::sys::resource::{Usage, UsageWho, getrusage};
use nix::sys::time::TimeValLike;
use nix::time::{ClockId, clock_gettime};

/// The unit of `ru_inblock`.
const BLOCK_BYTES: u64 = 512;

/// The time and IO of one or more threads over a measured section.
#[derive(Clone, Copy, Debug, Default)]
pub struct ThreadUsage {
  pub wall: Duration,
  pub cpu: Duration,
  /// The part of `cpu` spent in the kernel. The kernel samples it at its timer tick, so a section of a few
  /// milliseconds can show none.
  pub system: Duration,
  /// Runnable and waiting for a CPU. Zero on a kernel without scheduler statistics.
  pub run_queue: Duration,
  pub disk_read_bytes: u64,
  pub major_faults: u64,
  /// Page faults that read no disk: the first touch of a page of new memory, or of a cached page of a mapped file.
  pub minor_faults: u64,
}

impl ThreadUsage {
  /// Wall time neither on a CPU nor waiting for one.
  pub fn blocked(&self) -> Duration {
    self.wall.saturating_sub(self.cpu + self.run_queue)
  }

  /// What the calling thread spends in `section`.
  pub fn of(section: impl FnOnce()) -> Self {
    let mark = ThreadMark::new();
    section();
    mark.usage().expect("the section returns on the thread that called it")
  }

  /// The calling thread's totals since it started, without a wall time.
  fn now() -> Self {
    let usage = thread_rusage();
    Self {
      wall: Duration::ZERO,
      cpu: thread_cpu_time(),
      system: Duration::from_micros(usage.system_time().num_microseconds() as u64),
      run_queue: run_queue_wait().unwrap_or_default(),
      disk_read_bytes: usage.block_reads() as u64 * BLOCK_BYTES,
      major_faults: usage.major_page_faults() as u64,
      minor_faults: usage.minor_page_faults() as u64,
    }
  }
}

/// A thread's totals at one moment, for a section that does not fit a closure.
#[derive(Clone, Copy, Debug)]
pub struct ThreadMark {
  thread: ThreadId,
  started: Instant,
  before: ThreadUsage,
}

impl ThreadMark {
  /// The calling thread's totals now.
  #[expect(
    clippy::new_without_default,
    reason = "a mark is a reading of this moment, not a default value"
  )]
  pub fn new() -> Self {
    let thread = thread::current().id();
    let before = ThreadUsage::now();
    Self { thread, started: Instant::now(), before }
  }

  /// What the thread spent since the mark. `None` on another thread, whose totals do not compare with the mark's.
  pub fn usage(&self) -> Option<ThreadUsage> {
    if thread::current().id() != self.thread {
      return None;
    }
    let wall = self.started.elapsed();
    let after = ThreadUsage::now();
    Some(ThreadUsage {
      wall,
      cpu: after.cpu.saturating_sub(self.before.cpu),
      system: after.system.saturating_sub(self.before.system),
      run_queue: after.run_queue.saturating_sub(self.before.run_queue),
      disk_read_bytes: after.disk_read_bytes - self.before.disk_read_bytes,
      major_faults: after.major_faults - self.before.major_faults,
      minor_faults: after.minor_faults - self.before.minor_faults,
    })
  }
}

impl AddAssign for ThreadUsage {
  fn add_assign(&mut self, other: Self) {
    self.wall += other.wall;
    self.cpu += other.cpu;
    self.system += other.system;
    self.run_queue += other.run_queue;
    self.disk_read_bytes += other.disk_read_bytes;
    self.major_faults += other.major_faults;
    self.minor_faults += other.minor_faults;
  }
}

/// The processor time the calling thread has used, for a caller that needs no other total of [`ThreadUsage`].
pub fn thread_cpu_time() -> Duration {
  clock_gettime(ClockId::CLOCK_THREAD_CPUTIME_ID).expect("Linux has a thread CPU clock").into()
}

/// The major page faults the calling thread has taken, for a caller that needs no other total of [`ThreadUsage`].
pub fn thread_major_faults() -> u64 {
  thread_rusage().major_page_faults() as u64
}

fn thread_rusage() -> Usage {
  getrusage(UsageWho::RUSAGE_THREAD).expect("getrusage accepts RUSAGE_THREAD on Linux")
}

thread_local! {
  /// The thread's own `schedstat`, kept open so that a reading costs one read and no path walk.
  static SCHEDSTAT: Option<File> = File::open("/proc/thread-self/schedstat").ok();
}

/// The second field of the thread's `schedstat`: nanoseconds spent waiting on a run queue.
fn run_queue_wait() -> Option<Duration> {
  SCHEDSTAT.with(|file| {
    // Three numbers of at most 20 digits each.
    let mut text = [0; 64];
    let len = file.as_ref()?.read_at(&mut text, 0).ok()?;
    let text = std::str::from_utf8(&text[..len]).ok()?;
    text.split_whitespace().nth(1)?.parse().ok().map(Duration::from_nanos)
  })
}

#[cfg(test)]
mod tests {
  use memmap2::MmapMut;

  use super::*;

  #[test]
  fn a_thread_that_touches_new_pages_has_minor_faults() {
    let mut fresh = MmapMut::map_anon(1 << 20).unwrap();
    let usage = ThreadUsage::of(|| fresh.fill(1));
    assert!(usage.minor_faults > 0, "{usage:?}");
  }
}
