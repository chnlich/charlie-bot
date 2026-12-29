//! The wait points one request's blocking thread records, for the server's slow-request line.
//!
//! [`collect`] arms a record on the calling thread and returns it with the work's result. The sites that wait or
//! compute add to it through [`Lap`] and [`note`], which do nothing on a thread with no armed record. Work another
//! thread does for the request is not recorded, except the metadata reads of a session list check.

use std::cell::RefCell;
use std::time::{Duration, Instant};

/// One request's wait points. `None` and zero mean the request did not reach the site.
#[derive(Clone, Debug, Default)]
pub struct RequestProbe {
  /// Waiting for another thread's task-tree index build or patch merge.
  pub tree_flight_wait: Option<Duration>,
  /// Reading marked sessions and applying them to the task-tree index.
  pub tree_patch_merge: Option<Duration>,
  /// Waiting for the page lock of the tree parent.
  pub tree_rows_lock_wait: Option<Duration>,
  /// Computing a tree page's rows.
  pub page_compute: Option<Duration>,
  /// Stat calls on history files: their total time, file count and longest single stat.
  pub history_stat_ms: Option<Duration>,
  pub history_stat_files: Option<usize>,
  pub history_stat_max_ms: Option<Duration>,
  /// Reading run records inside a tree page computation.
  pub page_run_records_ms: Option<Duration>,
  /// Reading history file contents inside a tree page computation.
  pub page_history_ms: Option<Duration>,
  /// Computing a tree page's row verdicts inside its computation, the itemized reads included. The
  /// slow-request line reports it less those reads as the state time.
  pub page_verdict_ms: Option<Duration>,
  /// Whether this thread's armed record sits inside a tree page computation. [`page_timed`] counts
  /// only there, so the `page_*` fields stay parts of `page_compute`.
  pub page_compute_open: bool,
  pub held_run_reasons: Option<Duration>,
  /// Waiting for a session's event-cache lock in a status read, which another reader or an append held.
  pub status_lock_wait: Option<Duration>,
  // The parts of one session's live state.
  /// Reading a worker's transcript.
  pub live_transcript: Option<Duration>,
  /// Folding the session's event log, or extending a kept fold by the appended bytes.
  pub live_usage_fold: Option<Duration>,
  /// The backend's own usage resolver, the event load it reads included.
  pub live_usage_resolver: Option<Duration>,
  /// Finding the backend option whose declared window the usage reads.
  pub live_usage_window: Option<Duration>,
  /// Listing the session's trigger files that have not ended.
  pub live_triggers: Option<Duration>,
  // The phases of the session list and the live count. No two of them cover the same time, so their sum is
  // comparable with the request's total.
  /// Reading the session metadata snapshot.
  pub metas_snapshot: Option<Duration>,
  // The parts of a metadata snapshot read, inside `metas_snapshot`. The directory listing and the stats run on the
  // request only during the first build after start (or in a store that runs its check inline).
  /// Assembling the rows from memory, the reads and lock waits below included.
  pub metas_assembly: Option<Duration>,
  /// Listing the sessions directory.
  pub metas_dir_list: Option<Duration>,
  /// Stat calls on metadata files. This and the two fields below are sums over the threads of a session list check,
  /// so they can exceed the wall time around them.
  pub metas_stat: Option<Duration>,
  /// Reading metadata files.
  pub metas_read: Option<Duration>,
  /// Waiting for the metadata cache's lock.
  pub metas_cache_lock_wait: Option<Duration>,
  /// Whether the snapshot came from the memo.
  pub metas_memo_hit: Option<bool>,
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
  /// Bytes of history the probes read on their own threads.
  pub sidebar_history_bytes: Option<u64>,
  /// The slowest probed row's session.
  pub sidebar_probe_session: Option<String>,
  /// The slowest probed row's flight outcome: `true` when its caller led the probe's flight, `false`
  /// when it waited on another's.
  pub sidebar_probe_led: Option<bool>,
  /// The slowest row's wait on another caller's probe flight.
  pub sidebar_probe_flight_wait: Option<Duration>,
  /// The slowest row's `probe_session` steps, when its caller ran the probe.
  pub sidebar_probe_triggers: Option<Duration>,
  pub sidebar_probe_contributions: Option<Duration>,
  pub sidebar_probe_task_tree: Option<Duration>,
  /// The slowest row's probing thread CPU time, beside `sidebar_probe_max`'s wall time.
  pub sidebar_probe_cpu: Option<Duration>,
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
  /// A tree page served by a computation another request ran, apart from the page memo's hit.
  pub tree_page_shared_hit: Option<bool>,
  pub live_count_memo_hit: Option<bool>,
  pub corpus_memo_hit: Option<bool>,
  pub rows_memo_hit: Option<bool>,
  pub listing_body_memo_hit: Option<bool>,
}

thread_local! {
  static ACTIVE: RefCell<Option<RequestProbe>> = const { RefCell::new(None) };
}

/// Run `work` with a fresh record armed on this thread, then re-arm the record it held before. A `work` that panics
/// leaves the fresh record armed until the thread's next `collect` replaces it.
pub fn collect<T>(work: impl FnOnce() -> T) -> (T, RequestProbe) {
  let outer = ACTIVE.replace(Some(RequestProbe::default()));
  let result = work();
  (result, ACTIVE.replace(outer).unwrap_or_default())
}

impl RequestProbe {
  /// Add the metadata stat, read and cache lock wait times that `part` recorded.
  pub(crate) fn add_metadata_reads(&mut self, part: &RequestProbe) {
    for (own, added) in [
      (&mut self.metas_stat, part.metas_stat),
      (&mut self.metas_read, part.metas_read),
      (&mut self.metas_cache_lock_wait, part.metas_cache_lock_wait),
    ] {
      if let Some(added) = added {
        *own.get_or_insert_default() += added;
      }
    }
  }
}

/// Whether this thread holds an armed record.
fn armed() -> bool {
  ACTIVE.with(|active| active.borrow().is_some())
}

/// Whether this thread's armed record marks a tree page computation.
fn in_page_compute() -> bool {
  ACTIVE.with(|active| active.borrow().as_ref().is_some_and(|probe| probe.page_compute_open))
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

/// Record how a tree page was served: from the page memo, from another request's computation, or
/// by neither.
pub fn page_served(memo_hit: bool, shared_hit: bool) {
  note(|probe| {
    probe.tree_page_memo_hit = Some(memo_hit);
    probe.tree_page_shared_hit = Some(shared_hit);
  });
}

/// Run `work`, a stat on a history file, adding its wall time, this file's count and its share of
/// the longest stat to the armed record's history-stat fields. With no armed record the clock is
/// not read.
pub fn history_stat<T>(work: impl FnOnce() -> T) -> T {
  if !armed() {
    return work();
  }
  let started = Instant::now();
  let result = work();
  let elapsed = started.elapsed();
  note(|probe| {
    *probe.history_stat_ms.get_or_insert_default() += elapsed;
    *probe.history_stat_files.get_or_insert_default() += 1;
    let longest = probe.history_stat_max_ms.get_or_insert_default();
    if elapsed > *longest {
      *longest = elapsed;
    }
  });
  result
}

/// Run `work`, adding its wall time to `field` while the armed record marks a tree page
/// computation. Outside one the time is not kept: the field names a part of `page_compute`.
pub fn page_timed<T>(
  field: fn(&mut RequestProbe) -> &mut Option<Duration>,
  work: impl FnOnce() -> T,
) -> T {
  if in_page_compute() { timed(field, work) } else { work() }
}

/// Marks this thread's armed record as inside a tree page computation until the guard drops, so
/// [`page_timed`] sites count their time as parts of `page_compute`.
pub struct PageCompute {
  was_open: bool,
}

impl PageCompute {
  pub fn enter() -> Self {
    let was_open = in_page_compute();
    note(|probe| probe.page_compute_open = true);
    Self { was_open }
  }
}

impl Drop for PageCompute {
  fn drop(&mut self) {
    note(|probe| probe.page_compute_open = self.was_open);
  }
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
