//! The wait points one request's blocking thread records, for the server's slow-request line.
//!
//! [`collect`] arms a record on the calling thread and returns it with the work's result. The sites that wait or
//! compute add to it through [`Lap`] and [`note`], which do nothing on a thread with no armed record. Work another
//! thread does for the request is not recorded.

use std::cell::RefCell;
use std::time::{Duration, Instant};

/// One request's wait points. `None` and zero mean the request did not reach the site.
#[derive(Clone, Copy, Debug, Default)]
pub struct RequestProbe {
  /// Waiting for another thread's task-tree index build or patch merge.
  pub tree_flight_wait: Option<Duration>,
  /// Reading marked sessions and applying them to the task-tree index.
  pub tree_patch_merge: Option<Duration>,
  /// Waiting for the page lock of the tree parent.
  pub tree_rows_lock_wait: Option<Duration>,
  /// Computing a tree page's rows.
  pub page_compute: Option<Duration>,
  pub held_run_reasons: Option<Duration>,
  /// The sessions a tree-page computation visited.
  pub sessions_visited: Option<usize>,
  /// The reads of session history files: fact walks, appended tails, whole-log and archive loads, and fact scans.
  pub history_reads: u64,
  pub tree_page_memo_hit: Option<bool>,
  pub live_count_memo_hit: Option<bool>,
  pub corpus_memo_hit: Option<bool>,
  pub rows_memo_hit: Option<bool>,
  pub listing_body_memo_hit: Option<bool>,
}

thread_local! {
  static ACTIVE: RefCell<Option<RequestProbe>> = const { RefCell::new(None) };
}

/// Run `work` with a record armed on this thread. A `work` that panics leaves the record armed until the thread's
/// next `collect` replaces it.
pub fn collect<T>(work: impl FnOnce() -> T) -> (T, RequestProbe) {
  ACTIVE.set(Some(RequestProbe::default()));
  let result = work();
  (result, ACTIVE.take().unwrap_or_default())
}

/// Apply `note` to this thread's armed record.
pub fn note(note: impl FnOnce(&mut RequestProbe)) {
  ACTIVE.with_borrow_mut(|active| {
    if let Some(probe) = active {
      note(probe);
    }
  });
}

/// Adds the time it lives to one duration field of this thread's armed record.
pub struct Lap {
  field: fn(&mut RequestProbe) -> &mut Option<Duration>,
  started: Instant,
}

impl Lap {
  pub fn start(field: fn(&mut RequestProbe) -> &mut Option<Duration>) -> Self {
    Lap { field, started: Instant::now() }
  }
}

impl Drop for Lap {
  fn drop(&mut self) {
    let elapsed = self.started.elapsed();
    note(|probe| *(self.field)(probe).get_or_insert_default() += elapsed);
  }
}
