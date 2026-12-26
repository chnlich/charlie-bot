//! Run records read on several threads at once.
//!
//! A listing reads one metadata file per run, and a long-lived node has thousands. With the files out of the page cache
//! each read waits for the disk, so one thread pays the latencies one after another.

use std::thread;

use crate::run_record::RunRecord;
use crate::{Store, StoreResult};

/// The reader threads of one listing. They wait on the disk, not the processor.
const READERS: usize = 16;

/// The fewest runs that take the reader threads: a shorter listing costs less than starting them.
const MIN_PARALLEL_RUNS: usize = 64;

impl Store {
  /// The records of the runs `run_ids`, in no particular order. A run without a metadata file has none.
  pub(crate) fn read_run_records(
    &self,
    session_id: &str,
    run_ids: &[String],
  ) -> StoreResult<Vec<RunRecord>> {
    let read = |ids: &[String]| -> StoreResult<Vec<RunRecord>> {
      ids.iter().filter_map(|id| self.read_run_sync(session_id, id).transpose()).collect()
    };
    if !self.use_parallel_run_scan || run_ids.len() < MIN_PARALLEL_RUNS {
      return read(run_ids);
    }
    thread::scope(|scope| {
      let readers: Vec<_> = run_ids
        .chunks(run_ids.len().div_ceil(READERS))
        .map(|ids| scope.spawn(move || read(ids)))
        .collect();
      let mut records = Vec::with_capacity(run_ids.len());
      for reader in readers {
        records.append(&mut reader.join().expect("a run record reader does not panic")?);
      }
      Ok(records)
    })
  }
}
