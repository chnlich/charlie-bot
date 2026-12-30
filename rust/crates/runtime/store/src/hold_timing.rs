//! Where the time of one control-lock hold went, step by step, for the `slow_control_lock` line.
//!
//! One hold runs at a time, so one set of counters serves a store. A step counts only on the holder's tokio task (its
//! thread, outside a task), so reads that other tasks make during the hold stay out. A step's time excludes the steps
//! that ran inside it. Time in no step is `rest`. A step takes no lock and makes no allocation.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher, Hash};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LockResult, Mutex, MutexGuard, TryLockError};
use std::thread;
use std::time::{Duration, Instant};
#[derive(Clone, Copy)]
pub(crate) enum Step {
  EventAppend,
  EventLookup,
  /// A read, fold or copy of a session's facts.
  FactsFold,
  FactsCacheMutexWait,
}

const STEP_NAMES: [&str; 4] =
  ["event_append", "event_lookup", "facts_fold", "facts_cache_mutex_wait"];

/// The counters of the current hold. All are written by the holder alone.
#[derive(Default)]
pub(crate) struct HoldSteps {
  /// The [`key`] of the holder's task, or zero while no hold runs.
  owner: AtomicU64,
  /// The [`key`] of the thread that took the lock.
  thread: AtomicU64,
  /// A step ran on another thread than the one that took the lock.
  thread_changed: AtomicBool,
  nanos: [AtomicU64; STEP_NAMES.len()],
}

/// A non-zero number for a task or thread id.
fn key(id: impl Hash) -> u64 {
  BuildHasherDefault::<DefaultHasher>::default().hash_one(id) | 1
}

fn executor_key() -> u64 {
  // Tokio tasks and plain threads number their IDs independently. Reserve odd keys for threads.
  tokio::task::try_id().map_or_else(|| key(thread::current().id()), |id| key(id) << 1)
}

impl HoldSteps {
  /// Start the counters of the hold that the caller's task just took.
  pub(crate) fn begin(&self) {
    for nanos in &self.nanos {
      nanos.store(0, Ordering::Relaxed);
    }
    self.thread.store(key(thread::current().id()), Ordering::Relaxed);
    self.thread_changed.store(false, Ordering::Relaxed);
    self.owner.store(executor_key(), Ordering::Relaxed);
  }

  /// Stop counting. The caller still holds the lock.
  pub(crate) fn end(&self) {
    self.owner.store(0, Ordering::Relaxed);
  }

  /// Whether a step saw the holder on another thread.
  pub(crate) fn thread_changed(&self) -> bool {
    self.thread_changed.load(Ordering::Relaxed)
  }

  /// The steps of the hold that lasted `hold`, slowest first, as `<name>=<milliseconds>` joined by commas.
  pub(crate) fn slowest(&self, hold: Duration) -> String {
    let mut steps = STEP_NAMES
      .iter()
      .zip(&self.nanos)
      .map(|(name, nanos)| (*name, Duration::from_nanos(nanos.load(Ordering::Relaxed))))
      .filter(|(_, time)| !time.is_zero())
      .collect::<Vec<_>>();
    steps.push(("rest", hold.saturating_sub(steps.iter().map(|(_, time)| *time).sum())));
    steps.sort_by_key(|(_, time)| Reverse(*time));
    steps
      .iter()
      .map(|(name, time)| format!("{name}={}", time.as_millis()))
      .collect::<Vec<_>>()
      .join(",")
  }

  /// Time `step` until the returned timer drops, when the caller is the holder.
  pub(crate) fn step(&self, step: Step) -> Option<StepTimer<'_>> {
    let owner = self.owner.load(Ordering::Relaxed);
    if owner == 0 || owner != executor_key() {
      return None;
    }
    self.note_thread();
    Some(StepTimer { steps: self, step, counted_before: self.counted(), started: Instant::now() })
  }

  fn note_thread(&self) {
    if self.thread.load(Ordering::Relaxed) != key(thread::current().id()) {
      self.thread_changed.store(true, Ordering::Relaxed);
    }
  }

  fn counted(&self) -> u64 {
    self.nanos.iter().map(|nanos| nanos.load(Ordering::Relaxed)).sum()
  }
}

pub(crate) struct StepTimer<'a> {
  steps: &'a HoldSteps,
  step: Step,
  counted_before: u64,
  started: Instant,
}

impl Drop for StepTimer<'_> {
  fn drop(&mut self) {
    let elapsed = self.started.elapsed().as_nanos() as u64;
    let inner = self.steps.counted().saturating_sub(self.counted_before);
    self.steps.nanos[self.step as usize]
      .fetch_add(elapsed.saturating_sub(inner), Ordering::Relaxed);
    self.steps.note_thread();
  }
}

/// A facts cache's mutex, whose contended waits count as a step of the hold. An uncontended lock is timed by nothing.
pub(crate) struct FactsMutex<T> {
  mutex: Mutex<T>,
  steps: Arc<HoldSteps>,
}

impl<T> FactsMutex<T> {
  pub(crate) fn new(value: T, steps: &Arc<HoldSteps>) -> Self {
    Self { mutex: Mutex::new(value), steps: Arc::clone(steps) }
  }

  /// [`Mutex::lock`].
  pub(crate) fn lock(&self) -> LockResult<MutexGuard<'_, T>> {
    match self.mutex.try_lock() {
      Ok(guard) => Ok(guard),
      Err(TryLockError::Poisoned(poisoned)) => Err(poisoned),
      Err(TryLockError::WouldBlock) => {
        let _step = self.steps.step(Step::FactsCacheMutexWait);
        self.mutex.lock()
      }
    }
  }

  /// [`crate::lock::lock`], which frees the runtime's worker for the wait.
  pub(crate) fn lock_off_worker(&self, what: &str) -> MutexGuard<'_, T> {
    match self.mutex.try_lock() {
      Ok(guard) => guard,
      Err(_) => {
        let _step = self.steps.step(Step::FactsCacheMutexWait);
        crate::lock::lock(&self.mutex, what)
      }
    }
  }
}

impl<V> FactsMutex<HashMap<String, V>> {
  pub(crate) fn len(&self, what: &str) -> usize {
    self.lock_off_worker(what).len()
  }
}
