//! The session logs that one operation touched, which bound the fsyncs its control-lock releases wait for.
//!
//! A release waits for every pending fsync unless the task runs inside `Store::narrowed`. Inside it, the store notes each
//! session log it names, stats or holds in the event cache, from the start of the operation on, so a fact read before
//! the lock counts as much as one read or appended under it. A new way to reach a log, or a new cache that answers from
//! another session's lines, notes it here. A read on another thread is not noted: an operation that decides on one
//! stays outside `Store::narrowed`.
//!
//! The read set also holds the losses (rollbacks and refused jobs) of the moment it began, before its first read. Its
//! releases compare with them, so a line that was read before the lock and lost before the take fails the operation
//! too.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};

use crate::commit_count::Since;
use crate::lock::lock;

#[derive(Clone)]
struct Reads {
  /// What was lost when the operation began, or `None` once it has ended.
  since_start: Option<Since>,
  /// The logs noted so far. The empty path stands for every log.
  logs: HashSet<PathBuf>,
}

/// The task's read set, or `None` outside `Store::narrowed`.
type ReadSet = Option<Arc<StdMutex<Reads>>>;

tokio::task_local! {
  static READS: ReadSet;
}

fn current() -> ReadSet {
  READS.try_with(Clone::clone).ok().flatten()
}

/// Run `work` in the task's read set, which begins here at the losses `since` when the task has none
/// (`Store::narrowed`).
pub(crate) fn scope<F: Future>(since: Since, work: F) -> impl Future<Output = F::Output> + use<F> {
  let reads = current().unwrap_or_else(|| {
    Arc::new(StdMutex::new(Reads { since_start: Some(since), logs: HashSet::new() }))
  });
  READS.scope(Some(reads), work)
}

/// `work` for a task of its own, which starts from a copy of what the spawning task noted: a launch rests on what its
/// dispatch decided. Spawned outside `Store::narrowed`, it waits for every log.
pub fn inherit<F: Future>(work: F) -> impl Future<Output = F::Output> {
  let copy = current().map(|reads| Arc::new(StdMutex::new(lock(&reads, "read set").clone())));
  READS.scope(copy, work)
}

/// The operation of this task is over, as when its agent has started: its later releases wait for every log and count
/// losses from the moment the lock is taken.
pub fn end() {
  if let Some(reads) = current() {
    let mut reads = lock(&reads, "read set");
    reads.since_start = None;
    reads.logs.insert(PathBuf::new());
  }
}

/// Make this task's later releases wait for every log.
pub(crate) fn widen() {
  note(Path::new(""));
}

/// Run `work` without noting its reads. It serves the upkeep of a shared index, which reads every session to answer
/// no question of this operation; the index's readers note what they consult.
pub(crate) fn untracked<T>(work: impl FnOnce() -> T) -> T {
  READS.sync_scope(None, work)
}

pub(crate) fn note(log: &Path) {
  if let Some(reads) = current() {
    let mut reads = lock(&reads, "read set");
    if !reads.logs.contains(log) {
      reads.logs.insert(log.to_path_buf());
    }
  }
}

/// The logs a release waits for, or `None` for every log.
pub(crate) fn touched() -> Option<HashSet<PathBuf>> {
  let reads = current()?;
  let reads = lock(&reads, "read set");
  (!reads.logs.contains(Path::new(""))).then(|| reads.logs.clone())
}

pub(crate) fn since_start() -> Option<Since> {
  current().and_then(|reads| lock(&reads, "read set").since_start)
}
