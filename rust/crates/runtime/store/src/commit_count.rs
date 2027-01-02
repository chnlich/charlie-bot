//! The count of the write jobs that a success rests on while the database decides, and the wait for their commit.
//!
//! Each job of the three write funnels takes a [`JobTicket`] before it is queued ([`crate::state_jobs`]) and finishes it
//! once the writer has decided the job, which is after the group's `COMMIT` returned. A ticket that drops unfinished
//! counts as refused, so a job that could not be queued, or that a dead writer dropped, fails its waiters. The writer's
//! other jobs, the settle steps and the background pass, are not counted: no operation's success rests on them. While
//! the files decide no ticket is taken and every wait returns at once.

use std::collections::BTreeSet;
use std::sync::{Arc, Condvar, Mutex as StdMutex};

use charliebot_core::control_hold::check_disk_wait;

use crate::lock::lock;

/// What had been lost when an operation began: a later loss may have taken a line that the operation read.
#[derive(Clone, Copy)]
pub(crate) struct Since {
  /// The logs rolled back after a failed fsync ([`crate::append_sync`]).
  pub(crate) rollbacks: u64,
  /// [`Commits::refusals`].
  pub(crate) refused: usize,
}

#[derive(Default)]
struct Counts {
  /// The number of the newest ticket.
  queued: u64,
  /// The tickets whose job is not decided yet.
  pending: BTreeSet<u64>,
  /// The refused jobs' tickets, in the order the refusals came.
  refused: Vec<u64>,
}

#[derive(Default)]
pub(crate) struct Commits {
  counts: StdMutex<Counts>,
  decided: Condvar,
}

impl Commits {
  pub(crate) fn ticket(self: &Arc<Self>) -> JobTicket {
    let mut counts = lock(&self.counts, "commit counts");
    counts.queued += 1;
    let number = counts.queued;
    counts.pending.insert(number);
    JobTicket { commits: Arc::clone(self), number, committed: false }
  }

  /// The tickets taken so far.
  #[cfg(test)]
  pub(crate) fn queued(&self) -> u64 {
    lock(&self.counts, "commit counts").queued
  }

  /// The refusals so far: an operation takes this as it begins, and is not blamed for them.
  pub(crate) fn refusals(&self) -> usize {
    lock(&self.counts, "commit counts").refused.len()
  }

  /// Wait until every job queued before this call is decided, and fail when one of them was refused after the caller's
  /// `since` refusals. Jobs that are committed already cost no wait.
  #[track_caller]
  pub(crate) fn wait(&self, since: usize) -> Result<(), String> {
    let mut counts = lock(&self.counts, "commit counts");
    let target = counts.queued;
    // While the files decide there is no job, and so nothing here that a holder of the control lock must not do.
    if target == 0 {
      return Ok(());
    }
    check_disk_wait();
    counts = self
      .decided
      .wait_while(counts, |counts| counts.pending.first().is_some_and(|first| *first <= target))
      .unwrap_or_else(std::sync::PoisonError::into_inner);
    if counts.refused[since..].iter().any(|number| *number <= target) {
      return Err("the state database did not commit a write of the operation".to_string());
    }
    Ok(())
  }
}

/// One job's place in the count.
pub(crate) struct JobTicket {
  commits: Arc<Commits>,
  number: u64,
  committed: bool,
}

impl JobTicket {
  /// The writer decided the job: `committed` says its work is on disk.
  pub(crate) fn finish(mut self, committed: bool) {
    self.committed = committed;
  }
}

impl Drop for JobTicket {
  fn drop(&mut self) {
    let mut counts = lock(&self.commits.counts, "commit counts");
    counts.pending.remove(&self.number);
    if !self.committed {
      // The repair of the files and memory behind a refused commit hooks in here.
      counts.refused.push(self.number);
    }
    drop(counts);
    self.commits.decided.notify_all();
  }
}
