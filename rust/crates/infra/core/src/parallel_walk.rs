//! The parallel map that the startup walks split their per-session reads across.
//!
//! A startup walk reads every session directory of the home (stats, metadata, trigger files, event logs), and each read
//! touches only its own session's files. The walk maps those reads across threads and applies the results in the
//! items' order, so its verdicts and its first error are the ones a sequential walk gives.

use crate::{io_ledger, read_pace};
use std::cmp::Reverse;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex};

/// The most threads one walk splits across. On the 7,160-session mock home sixteen threads left the absence-proof scan
/// at about the walk's fixed per-session cost, so more threads gained nothing.
pub const WORKERS: usize = 16;

/// The batch size below which a walk runs on the calling thread. Starting a thread costs more than a handful of small
/// reads, so only a production-sized batch takes the parallel path.
pub const MIN_ITEMS: usize = 64;

/// `job` applied to each item, in the items' order.
///
/// The items split across the available cores when the batch holds [`MIN_ITEMS`] or more. Each worker takes the next
/// unclaimed item, so one large session's read never holds back a run of others behind it. A worker checks
/// `should_stop` before each item and stops when it answers true; the result is then `None`.
pub fn map_until<T: Sync, R: Send>(
  items: &[T],
  should_stop: &(dyn Fn() -> bool + Sync),
  job: impl Fn(&T) -> R + Sync,
) -> Option<Vec<R>> {
  claim_until(workers(), items, (0..items.len()).collect(), should_stop, &|work| work(), job)
}

/// [`map_until`] with `around` run once on each thread that takes items, around that thread's whole share. It calls
/// the work it is given, so it can measure what a thread spends.
pub fn map_until_around<T: Sync, R: Send>(
  items: &[T],
  should_stop: &(dyn Fn() -> bool + Sync),
  around: &(dyn Fn(&mut dyn FnMut()) + Sync),
  job: impl Fn(&T) -> R + Sync,
) -> Option<Vec<R>> {
  claim_until(workers(), items, (0..items.len()).collect(), should_stop, around, job)
}

/// [`map_until`] with the items claimed in descending `costs` order, each cost the item's expected work.
///
/// The batch ends when its last item ends, so the costliest items start first and the cheap ones fill the threads
/// around them.
pub fn map_until_costliest_first<T: Sync, R: Send>(
  items: &[T],
  costs: &[u64],
  should_stop: &(dyn Fn() -> bool + Sync),
  job: impl Fn(&T) -> R + Sync,
) -> Option<Vec<R>> {
  assert_eq!(items.len(), costs.len(), "every walk item has its cost");
  let mut claim_order: Vec<usize> = (0..items.len()).collect();
  claim_order.sort_by_key(|&index| Reverse(costs[index]));
  claim_until(workers(), items, claim_order, should_stop, &|work| work(), job)
}

/// Like [`map`] for repeated requests that can reuse the process's initial worker count.
/// On Linux, querying available parallelism can read every ancestor cgroup's CPU limit.
pub fn map_repeated<T: Sync, R: Send>(items: &[T], job: impl Fn(&T) -> R + Sync) -> Vec<R> {
  static COUNT: LazyLock<usize> = LazyLock::new(workers);
  claim_until(*COUNT, items, (0..items.len()).collect(), &|| false, &|work| work(), job)
    .expect("a walk without a stop request maps every item")
}

/// [`map_until_around`] on a thread count the caller fixes, for a walk whose limit is its disk, with no stop request.
pub fn map_on<T: Sync, R: Send>(
  workers: usize,
  items: &[T],
  around: &(dyn Fn(&mut dyn FnMut()) + Sync),
  job: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
  claim_until(workers, items, (0..items.len()).collect(), &|| false, around, job)
    .expect("a walk without a stop request maps every item")
}

/// The threads a parallel walk splits across: the available cores, at most [`WORKERS`].
fn workers() -> usize {
  std::thread::available_parallelism().map_or(1, |count| count.get()).min(WORKERS)
}

/// `job` applied to each item, claimed in `claim_order` and returned in the items' order.
fn claim_until<T: Sync, R: Send>(
  workers: usize,
  items: &[T],
  claim_order: Vec<usize>,
  should_stop: &(dyn Fn() -> bool + Sync),
  around: &(dyn Fn(&mut dyn FnMut()) + Sync),
  job: impl Fn(&T) -> R + Sync,
) -> Option<Vec<R>> {
  if items.len() < MIN_ITEMS || workers < 2 {
    let mut results = Vec::with_capacity(items.len());
    around(&mut || {
      for item in items {
        if should_stop() {
          return;
        }
        results.push(job(item));
      }
    });
    return (results.len() == items.len()).then_some(results);
  }
  let next = AtomicUsize::new(0);
  let slots: Vec<Mutex<Option<R>>> = items.iter().map(|_| Mutex::new(None)).collect();
  let category = io_ledger::current();
  let deadline = read_pace::deadline();
  std::thread::scope(|scope| {
    for _ in 0..workers {
      scope.spawn(|| {
        read_pace::set_deadline(deadline);
        io_ledger::inherit(category, || {
          around(&mut || {
            loop {
              let claim = next.fetch_add(1, Ordering::Relaxed);
              if claim >= items.len() || should_stop() {
                return;
              }
              let index = claim_order[claim];
              let result = job(&items[index]);
              *slots[index].lock().expect("walk slot mutex is not poisoned") = Some(result);
            }
          });
        });
      });
    }
  });
  slots
    .into_iter()
    .map(|slot| slot.into_inner().expect("walk slot mutex is not poisoned"))
    .collect()
}

/// [`map_until`] for a walk that no stop request ends.
pub fn map<T: Sync, R: Send>(items: &[T], job: impl Fn(&T) -> R + Sync) -> Vec<R> {
  map_until(items, &|| false, job).expect("a walk without a stop request maps every item")
}

#[cfg(test)]
mod tests {
  use std::sync::Barrier;
  use std::sync::atomic::{AtomicUsize, Ordering};

  use super::*;

  /// A batch past the floor whose costs reverse the claim order. The first `workers()` jobs wait on a barrier, so each
  /// worker holds one of them at once: the in-flight peak is the worker count, with no sleep. The results come back in
  /// the items' order.
  #[test]
  fn every_worker_holds_a_job_at_once_and_the_results_keep_the_items_order() {
    let items: Vec<u64> = (0..2 * MIN_ITEMS as u64).collect();
    let costs: Vec<u64> = items.iter().map(|item| items.len() as u64 - item).collect();
    let workers = workers();
    let barrier = Barrier::new(workers);
    let claimed = AtomicUsize::new(0);
    let in_flight = AtomicUsize::new(0);
    let peak = AtomicUsize::new(0);

    let results = map_until_costliest_first(&items, &costs, &|| false, |item| {
      let rank = claimed.fetch_add(1, Ordering::AcqRel);
      let now = in_flight.fetch_add(1, Ordering::AcqRel) + 1;
      peak.fetch_max(now, Ordering::AcqRel);
      if rank < workers {
        barrier.wait();
      }
      in_flight.fetch_sub(1, Ordering::AcqRel);
      item * 2
    })
    .expect("a walk without a stop request maps every item");

    assert_eq!(results, items.iter().map(|item| item * 2).collect::<Vec<_>>());
    assert_eq!(peak.load(Ordering::Acquire), workers, "every worker runs, none beyond the bound");
  }
}
