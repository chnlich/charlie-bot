//! A limit on the disk reads of the switch's prewarm, which shares its volume with the old server. [`start`] names the
//! volume and the rate; [`wait`] then holds a caller that has read from the disk while the volume is over the rate and
//! the process's own reads are over a quarter of it. So a caller served from the page cache is never held, and a volume
//! that others keep over the rate still leaves the prewarm that quarter. The volume's count is the kernel's
//! (`/proc/diskstats`), so it covers each inode, directory and content read, and the reads of other processes. The
//! process's own reads are estimated from the blocks each thread had read. Off until [`start`].
//!
//! [`run_until`] bounds the time of a piece of work: a thread of it that reaches [`wait`] after the deadline stops
//! there.

use std::cell::Cell;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// How long the reads of one burst take at the rate: the most that unused time, or a wait, carries over.
const BURST_S: f64 = 0.1;
/// How old a sample of the volume's count may be before [`wait`] reads it again.
const SAMPLE_EVERY: Duration = Duration::from_millis(5);
/// The share of the rate that the process's own reads keep while others hold the volume over it.
const OWN_SHARE: f64 = 0.25;
/// The 512-byte blocks that count as one read of the process: 128 KiB, the usual most that one read ahead brings in.
const BLOCKS_PER_READ: u64 = 256;

static ON: AtomicBool = AtomicBool::new(false);
static PACE: Mutex<Option<Pace>> = Mutex::new(None);

thread_local! {
  /// The blocks this thread had read from the disk at its last [`wait`].
  static BLOCKS: Cell<u64> = const { Cell::new(0) };
  static DEADLINE: Cell<Option<Instant>> = const { Cell::new(None) };
}

#[derive(Clone, Copy)]
struct Pace {
  device: (u32, u32),
  per_s: f64,
  /// The volume's count of reads that the rate allows by `sampled`.
  limit: f64,
  reads: u64,
  /// The process's own reads beyond what its share of the rate allows by `sampled`, within one burst either way.
  own_over: f64,
  sampled: Instant,
}

impl Pace {
  fn new(device: (u32, u32), per_s: f64, reads: u64, now: Instant) -> Self {
    Self { device, per_s, limit: reads as f64, reads, own_over: 0.0, sampled: now }
  }

  fn add_own(&mut self, reads: u64) {
    let burst = self.per_s * OWN_SHARE * BURST_S;
    self.own_over = (self.own_over + reads as f64).min(burst);
  }

  /// Whether the last sample is recent and within the rate, so the caller need not read the volume's count.
  fn within(&self, now: Instant) -> bool {
    now.duration_since(self.sampled) < SAMPLE_EVERY && self.reads as f64 <= self.limit
  }

  /// Take the volume's count at `now`. The time the caller has to sleep before it looks again, or `None` to go on.
  fn sample(&mut self, now: Instant, reads: u64) -> Option<Duration> {
    let elapsed = now.duration_since(self.sampled).as_secs_f64();
    let burst = self.per_s * BURST_S;
    let own_rate = self.per_s * OWN_SHARE;
    self.limit =
      (self.limit + elapsed * self.per_s).clamp(reads as f64 - burst, reads as f64 + burst);
    self.own_over = (self.own_over - elapsed * own_rate).max(-own_rate * BURST_S);
    self.reads = reads;
    self.sampled = now;
    let volume_s = (reads as f64 - self.limit) / self.per_s;
    let own_s = self.own_over / own_rate;
    let wait_s = volume_s.min(own_s);
    // A wait under a microsecond is rounding, and a simulated clock would not move past it.
    (wait_s > 1e-6).then(|| Duration::from_secs_f64(wait_s))
  }
}

/// Hold the reads of the volume that holds `path` to about `per_s` a second. An error when the kernel counts no reads
/// for that volume, as for a file system in memory.
pub fn start(path: &Path, per_s: u32) -> io::Result<()> {
  let dev = fs::metadata(path)?.dev();
  let device = (libc::major(dev), libc::minor(dev));
  let reads = volume_reads(device)?;
  let pace = Pace::new(device, f64::from(per_s), reads, Instant::now());
  BLOCKS.set(thread_blocks());
  *PACE.lock().unwrap_or_else(PoisonError::into_inner) = Some(pace);
  ON.store(true, Ordering::Release);
  Ok(())
}

/// The reads the paced volume has completed since it came up, or `None` before [`start`].
pub fn reads() -> Option<u64> {
  let device = PACE.lock().unwrap_or_else(PoisonError::into_inner).as_ref()?.device;
  volume_reads(device).ok()
}

/// Return when the caller may read on. A caller past its deadline ([`run_until`]) never returns.
pub fn wait() {
  stop_past_deadline();
  if !ON.load(Ordering::Acquire) {
    return;
  }
  let blocks = thread_blocks();
  let own = blocks.saturating_sub(BLOCKS.replace(blocks)).div_ceil(BLOCKS_PER_READ);
  hold(&PACE, own, volume_reads, Instant::now, |wait| {
    thread::sleep(wait);
    DEADLINE.get().is_none_or(|deadline| Instant::now() < deadline)
  });
  stop_past_deadline();
}

/// Hold a caller that has made `own` disk reads since its last call, until the pace lets it go on or `sleep` answers
/// false. A caller with none passes at once. The other callers that read wait behind this one.
fn hold(
  pace: &Mutex<Option<Pace>>,
  own: u64,
  volume: impl Fn((u32, u32)) -> io::Result<u64>,
  now: impl Fn() -> Instant,
  mut sleep: impl FnMut(Duration) -> bool,
) {
  if own == 0 {
    return;
  }
  let mut guard = pace.lock().unwrap_or_else(PoisonError::into_inner);
  let Some(pace) = guard.as_mut() else { return };
  pace.add_own(own);
  if pace.within(now()) {
    return;
  }
  // A count that can no longer be read leaves the rest of the prewarm unpaced for this caller only.
  while let Ok(reads) = volume(pace.device) {
    let Some(wait) = pace.sample(now(), reads) else { return };
    if !sleep(wait) {
      return;
    }
  }
}

/// The blocks of 512 bytes that this thread has had read from the disk.
fn thread_blocks() -> u64 {
  // SAFETY: `rusage` is plain integers, so all zeros is a value of it, and the call only writes into it.
  let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
  // SAFETY: the pointer is to a live `rusage`.
  if unsafe { libc::getrusage(libc::RUSAGE_THREAD, &mut usage) } != 0 {
    return 0;
  }
  u64::try_from(usage.ru_inblock).unwrap_or(0)
}

fn stop_past_deadline() {
  if DEADLINE.get().is_some_and(|deadline| Instant::now() >= deadline) {
    loop {
      thread::park();
    }
  }
}

/// The deadline of the calling thread's work, for a thread that takes a share of it ([`set_deadline`]).
pub fn deadline() -> Option<Instant> {
  DEADLINE.get()
}

/// Give the calling thread the deadline of the work it takes a share of.
pub fn set_deadline(deadline: Option<Instant>) {
  DEADLINE.set(deadline);
}

/// What `work` returns, or `None` when it has not ended by `deadline`. It runs on its own thread, which the deadline
/// follows into the walks it starts ([`crate::parallel_walk`]). After the deadline each of them stops at its next
/// [`wait`] and stays stopped, with whatever it holds, so later work must not share locks or a store with it. The
/// process's end takes them.
pub fn run_until<T: Send + 'static>(
  deadline: Instant,
  work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
  let (done, result) = mpsc::channel();
  let worker = thread::spawn(move || {
    set_deadline(Some(deadline));
    stop_past_deadline();
    // The receiver is gone only when the deadline has passed.
    let _ = done.send(work());
  });
  match result.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
    Ok(value) => Some(value),
    Err(RecvTimeoutError::Timeout) => None,
    Err(RecvTimeoutError::Disconnected) => {
      std::panic::resume_unwind(worker.join().expect_err("a worker that sent nothing panicked"))
    }
  }
}

fn volume_reads(device: (u32, u32)) -> io::Result<u64> {
  let stats = fs::read_to_string("/proc/diskstats")?;
  reads_of(&stats, device).ok_or_else(|| {
    io::Error::other(format!("/proc/diskstats has no volume {}:{}", device.0, device.1))
  })
}

/// The completed reads of `device` in the text of `/proc/diskstats`: the fourth field of its line.
fn reads_of(stats: &str, device: (u32, u32)) -> Option<u64> {
  stats.lines().find_map(|line| {
    let mut fields = line.split_whitespace();
    let major: u32 = fields.next()?.parse().ok()?;
    let minor: u32 = fields.next()?.parse().ok()?;
    if (major, minor) != device {
      return None;
    }
    fields.nth(1)?.parse().ok()
  })
}

#[cfg(test)]
#[path = "read_pace_tests.rs"]
mod tests;
