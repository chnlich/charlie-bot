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
  // The phases of the session list and the live count. No two of them cover the same time, so their sum is
  // comparable with the request's total.
  /// Reading the session metadata snapshot.
  pub metas_snapshot: Option<Duration>,
  /// Reading the derived archive ids, which builds or patches the task-tree index and waits for another thread's build.
  pub archived_ids: Option<Duration>,
  /// Reading the sequence and view subtree roots.
  pub subtree_roots: Option<Duration>,
  /// Waiting for the response memos' locks, outside `body_compress`.
  pub memo_lock_wait: Option<Duration>,
  /// Listing, sorting, filtering and indexing the corpus rows.
  pub row_list: Option<Duration>,
  /// Resolving the sidebar overlays, probes included, and counting a memoized read's poll.
  pub sidebar_state: Option<Duration>,
  // The parts of a sidebar resolve that missed its memo, inside `sidebar_state`.
  /// Reading the candidate rows' probe signatures.
  pub sidebar_signatures: Option<Duration>,
  /// Probing the rows whose signature changed or that were marked.
  pub sidebar_probes: Option<Duration>,
  /// The slowest single row's probe.
  pub sidebar_probe_max: Option<Duration>,
  /// The rows probed.
  pub sidebar_rows_probed: Option<usize>,
  /// Bytes of live logs the process read while the rows were probed, other threads' reads included.
  pub sidebar_history_bytes: Option<u64>,
  /// The sequence controllers' row fields.
  pub sequence_fields: Option<Duration>,
  /// Reading each row's inputs and rendering the body.
  pub row_render: Option<Duration>,
  /// The body's compressed form and its tag, the wait for its memo included.
  pub body_compress: Option<Duration>,
  /// Counting the running rows.
  pub live_count_rows: Option<Duration>,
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

/// Run `work`, adding its wall time to one duration field of this thread's armed record.
pub fn timed<T>(
  field: fn(&mut RequestProbe) -> &mut Option<Duration>,
  work: impl FnOnce() -> T,
) -> T {
  let _lap = Lap::start(field);
  work()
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
