//! One search's run over the chat files: when it stops, how many threads it reads with, and what it has read.
//!
//! A search stops when its caller has gone or its time is up. The work runs on a blocking thread that nothing can
//! interrupt, so every chat file's `stat`, open and chunk read asks the run first.

use std::fs::File;
use std::io::{self, ErrorKind, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use charliebot_core::timefmt::duration_millis;

use crate::api::FIND_CHAT_SEARCH_LIMIT;

/// The threads a sidebar search reads chat files with.
///
/// A sparse needle's first query scans nearly every active session's chat file. On the 7,160-session mock home
/// that is 5.5 GB, which one thread spends about 0.6 s on. The scans read different files and do not depend on
/// each other.
const SIDEBAR_WORKERS: usize = 16;
/// The threads a `session find` search reads chat files with. Few, so that other requests still get the disk.
///
/// On a synthetic store of 14,457 sessions and 10.9 GiB with no page cache, one thread covered 5,811 sessions within
/// the time limit, two covered 11,460, and four read it all at about twice the disk reads a second of two. The
/// sidebar's sixteen take three to six times those of two.
const FIND_WORKERS: usize = 2;
/// How long past its time limit a search may still read the text lines of the rows it found.
const LINE_GRACE: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StopReason {
  CallerGone,
  TimeLimit,
}

pub(crate) struct SearchRun {
  started: Instant,
  deadline: Option<Instant>,
  workers: usize,
  caller_gone: AtomicBool,
  /// Why the run refused its first read. Unset while it has refused none.
  stopped: OnceLock<StopReason>,
  files_read: AtomicUsize,
  bytes_read: AtomicU64,
}

/// Held by the request's future. Dropping it, which the server does when the caller's connection ends, stops the run.
pub(crate) struct CallerGuard(Arc<SearchRun>);

impl Drop for CallerGuard {
  fn drop(&mut self) {
    self.0.caller_gone.store(true, Ordering::Release);
  }
}

impl SearchRun {
  /// The browser's sidebar search: it ends only with its caller.
  pub(crate) fn sidebar() -> Arc<Self> {
    Self::new(SIDEBAR_WORKERS, None)
  }

  /// A `session find` search.
  pub(crate) fn find() -> Arc<Self> {
    Self::new(FIND_WORKERS, Some(FIND_CHAT_SEARCH_LIMIT))
  }

  pub(super) fn new(workers: usize, limit: Option<Duration>) -> Arc<Self> {
    let started = Instant::now();
    Arc::new(Self {
      started,
      deadline: limit.map(|limit| started + limit),
      workers,
      caller_gone: AtomicBool::new(false),
      stopped: OnceLock::new(),
      files_read: AtomicUsize::new(0),
      bytes_read: AtomicU64::new(0),
    })
  }

  pub(crate) fn caller_guard(self: &Arc<Self>) -> CallerGuard {
    CallerGuard(Arc::clone(self))
  }

  /// The threads of this machine the run may read with.
  pub(super) fn workers(&self) -> usize {
    std::thread::available_parallelism().map_or(1, |count| count.get()).min(self.workers)
  }

  /// The weight a file of `size` bytes balances the workers' shares by.
  ///
  /// A run with a time limit weighs every file the same, so each worker takes its files in the sweep's newest-first
  /// order and a stopped run has covered the newest sessions. A run without one balances bytes, to end soonest.
  pub(super) fn share_weight(&self, size: u64) -> u64 {
    if self.deadline.is_some() { 1 } else { size }
  }

  /// `read` of every index in `selection`, on this run's own threads and in the selection's order, when the run has
  /// a time limit. `None` when it has none, so its batch goes to the signature pool.
  ///
  /// A limited run splits a batch into few large chunks. On the shared pool, another search's chunk queued on the
  /// same worker would wait for the whole of one.
  pub(super) fn read_on_own_threads<T: Send>(
    &self,
    selection: &[usize],
    read: impl Fn(usize) -> T + Sync,
  ) -> Option<Vec<T>> {
    self.deadline?;
    let chunk = selection.len().div_ceil(self.workers()).max(1);
    let read = &read;
    Some(std::thread::scope(|scope| {
      let handles: Vec<_> = selection
        .chunks(chunk)
        .map(|part| scope.spawn(move || part.iter().map(|index| read(*index)).collect::<Vec<_>>()))
        .collect();
      handles
        .into_iter()
        .flat_map(|handle| handle.join().expect("a signature thread finishes without panic"))
        .collect()
    }))
  }

  /// Whether the run has refused a read.
  pub(crate) fn has_stopped(&self) -> bool {
    self.stopped.get().is_some()
  }

  /// An [`ErrorKind::Interrupted`] error once the run has to stop.
  pub(super) fn check(&self) -> io::Result<()> {
    self.check_with_grace(Duration::ZERO)
  }

  fn check_with_grace(&self, grace: Duration) -> io::Result<()> {
    let reason = if self.caller_gone.load(Ordering::Acquire) {
      StopReason::CallerGone
    } else if self.deadline.is_some_and(|deadline| Instant::now() >= deadline + grace) {
      StopReason::TimeLimit
    } else {
      return Ok(());
    };
    self.stopped.get_or_init(|| reason);
    Err(io::Error::new(ErrorKind::Interrupted, "the search stopped"))
  }

  pub(super) fn open(&self, path: &Path) -> io::Result<File> {
    self.check()?;
    let file = File::open(path)?;
    self.files_read.fetch_add(1, Ordering::Relaxed);
    Ok(file)
  }

  pub(super) fn read(&self, file: &mut File, buffer: &mut [u8]) -> io::Result<usize> {
    self.check()?;
    let count = file.read(buffer)?;
    self.bytes_read.fetch_add(count as u64, Ordering::Relaxed);
    Ok(count)
  }

  /// Check before opening each match, including matches found before a cancellation.
  pub(crate) fn line_reader(self: &Arc<Self>, path: &Path) -> io::Result<impl Read + use<>> {
    self.check_with_grace(LINE_GRACE)?;
    let file = File::open(path)?;
    self.files_read.fetch_add(1, Ordering::Relaxed);
    Ok(LineReader { file, run: Arc::clone(self) })
  }

  /// Write the log line of a run that stopped early. It holds no search text, which can hold private words.
  pub(crate) fn log_if_stopped(&self) {
    let Some(reason) = self.stopped.get() else { return };
    tracing::info!(
      reason = match reason {
        StopReason::CallerGone => "caller_gone",
        StopReason::TimeLimit => "time_limit",
      },
      files_read = self.files_read.load(Ordering::Relaxed),
      bytes_read = self.bytes_read.load(Ordering::Relaxed),
      elapsed_ms = duration_millis(self.started.elapsed()),
      "chat_search_stopped"
    );
  }
}

struct LineReader {
  file: File,
  run: Arc<SearchRun>,
}

impl Read for LineReader {
  fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
    // BufRead retries Interrupted, so use a terminal error even in the middle of a long line.
    self.run.check_with_grace(LINE_GRACE).map_err(io::Error::other)?;
    let count = self.file.read(buffer)?;
    self.run.bytes_read.fetch_add(count as u64, Ordering::Relaxed);
    Ok(count)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// `session find` documents a five-second chat-text search; the run's deadline is that limit.
  #[test]
  fn a_find_run_ends_its_search_at_five_seconds() {
    let run = SearchRun::find();
    let limit = run.deadline.expect("a find search has a deadline") - run.started;
    assert_eq!(limit, Duration::from_secs(5));
  }

  #[test]
  fn cancellation_stops_snippet_reads_and_later_opens() {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), b"long line").unwrap();
    let run = SearchRun::find();
    let caller = run.caller_guard();
    let mut reader = run.line_reader(file.path()).unwrap();
    let mut byte = [0];
    reader.read_exact(&mut byte).unwrap();
    drop(caller);
    assert!(reader.read_exact(&mut byte).is_err());
    assert!(run.line_reader(file.path()).is_err());
    assert_eq!(run.files_read.load(Ordering::Relaxed), 1);
    assert_eq!(run.bytes_read.load(Ordering::Relaxed), 1);
  }
}
