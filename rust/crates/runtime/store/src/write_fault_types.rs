//! Fault-injection state used by the test-only write seam.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex as StdMutex};
use std::time::Duration;

use crate::lock::lock;

/// What an injected fault did to one write it matched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hit {
  /// The fault failed the write with its errno.
  Failed,
  /// The fault had already failed its `times` writes, so this one went through.
  Written,
}

/// The writes a fault matches.
pub(crate) enum Target {
  ChatAppend {
    event_type: String,
    session_ids: Vec<String>,
  },
  RunRecord {
    only_finished: bool,
  },
  /// The deferred data sync of appended lines at `path`.
  Sync {
    path: PathBuf,
  },
}

/// One write, as the installed faults see it.
pub(crate) enum Write<'a> {
  ChatAppend { session_id: &'a str, event_type: Option<&'a str> },
  RunRecord { finished: bool },
  Sync { path: &'a Path },
}

impl Target {
  fn matches(&self, write: &Write<'_>) -> bool {
    match (self, write) {
      (
        Target::ChatAppend { event_type, session_ids },
        Write::ChatAppend { session_id, event_type: written },
      ) => *written == Some(event_type.as_str()) && session_ids.iter().any(|id| id == *session_id),
      (Target::RunRecord { only_finished }, Write::RunRecord { finished }) => {
        *finished || !*only_finished
      }
      (Target::Sync { path }, Write::Sync { path: synced }) => path == synced,
      _ => false,
    }
  }
}

struct Fault {
  id: u64,
  target: Target,
  errno: i32,
  remaining: usize,
  hits: Vec<Hit>,
}

/// A gate that a data sync or a document write waits at until it opens.
#[derive(Default)]
pub(crate) struct SyncGate {
  /// Whether a waiter has reached the gate, and whether the gate is open.
  state: StdMutex<(bool, bool)>,
  opened: Condvar,
}

impl SyncGate {
  fn pass(&self) {
    let mut state = lock(&self.state, "sync gate");
    state.0 = true;
    while !state.1 {
      state = self.opened.wait(state).expect("the sync gate is not poisoned");
    }
  }

  pub(crate) fn reached(&self) -> bool {
    lock(&self.state, "sync gate").0
  }

  /// Whether the gate was opened, which a dropped hold does for good.
  #[cfg(any(test, feature = "test-hooks"))]
  pub(crate) fn is_open(&self) -> bool {
    lock(&self.state, "sync gate").1
  }

  pub(crate) fn open(&self) {
    lock(&self.state, "sync gate").1 = true;
    self.opened.notify_all();
  }
}

/// The faults installed on one store. Every fault decides each write it matches on its own. A write that any of
/// them fails carries the errno of the first one in installation order.
#[derive(Default)]
pub(crate) struct WriteFaults {
  next_id: AtomicU64,
  faults: StdMutex<Vec<Fault>>,
  /// How long every run-record write takes on top of the disk's own time.
  run_record_delay: StdMutex<Duration>,
  /// The log whose data syncs wait for their gate.
  sync_gate: StdMutex<Option<(PathBuf, Arc<SyncGate>)>>,
  /// How many of the next state database jobs are refused.
  job_refusals: AtomicUsize,
  /// The gate document writes wait at between their file and their job.
  doc_job_gate: StdMutex<Option<Arc<SyncGate>>>,
  /// The writes of a state repair left until the one it is cut after; 0 cuts none.
  repair_cut: AtomicUsize,
  repair_was_cut: AtomicBool,
}

impl WriteFaults {
  pub(crate) fn install(self: &Arc<Self>, target: Target, times: usize, errno: i32) -> WriteFault {
    let id = self.next_id.fetch_add(1, Ordering::Relaxed);
    let fault = Fault { id, target, errno, remaining: times, hits: Vec::new() };
    lock(&self.faults, "write fault list").push(fault);
    WriteFault { faults: Arc::clone(self), id }
  }

  pub(crate) fn refuse_jobs(&self, jobs: usize) {
    self.job_refusals.store(jobs, Ordering::SeqCst);
  }

  /// Whether the job being queued is one to refuse.
  pub(crate) fn take_job_refusal(&self) -> bool {
    let one_less = |left: usize| left.checked_sub(1);
    self.job_refusals.try_update(Ordering::SeqCst, Ordering::SeqCst, one_less).is_ok()
  }

  pub(crate) fn set_repair_cut(&self, step: usize) {
    self.repair_cut.store(step, Ordering::Relaxed);
  }

  /// Whether the repair is cut after the write it has just made.
  pub(crate) fn cut_repair(&self) -> bool {
    let cut =
      self.repair_cut.try_update(Ordering::Relaxed, Ordering::Relaxed, |left| left.checked_sub(1))
        == Ok(1);
    if cut {
      self.repair_was_cut.store(true, Ordering::Relaxed);
    }
    cut
  }

  pub(crate) fn repair_was_cut(&self) -> bool {
    self.repair_was_cut.load(Ordering::Relaxed)
  }

  pub(crate) fn set_run_record_delay(&self, delay: Duration) {
    *lock(&self.run_record_delay, "write fault delay") = delay;
  }

  pub(crate) fn run_record_delay(&self) -> Duration {
    *lock(&self.run_record_delay, "write fault delay")
  }

  pub(crate) fn gate_syncs(&self, path: &Path, gate: Arc<SyncGate>) {
    *lock(&self.sync_gate, "write fault gate") = Some((path.to_path_buf(), gate));
  }

  /// Wait here, on the sync's own thread, while a gate holds the syncs of `path`.
  pub(crate) fn pass_sync_gate(&self, path: &Path) {
    let gate = lock(&self.sync_gate, "write fault gate")
      .as_ref()
      .filter(|(held, _)| held == path)
      .map(|(_, gate)| Arc::clone(gate));
    if let Some(gate) = gate {
      gate.pass();
    }
  }

  /// Whether a gate holds the data syncs of `path` and has not opened: a test that installed it owns their wait.
  #[cfg(any(test, feature = "test-hooks"))]
  pub(crate) fn sync_gate_holds(&self, path: &Path) -> bool {
    lock(&self.sync_gate, "write fault gate")
      .as_ref()
      .is_some_and(|(held, gate)| held == path && !gate.is_open())
  }

  pub(crate) fn gate_doc_jobs(&self, gate: Arc<SyncGate>) {
    *lock(&self.doc_job_gate, "write fault gate") = Some(gate);
  }

  /// Wait here, on the writer's thread, while a gate holds the jobs of document writes.
  pub(crate) fn pass_doc_job_gate(&self) {
    let gate = lock(&self.doc_job_gate, "write fault gate").clone();
    if let Some(gate) = gate {
      gate.pass();
    }
  }

  /// The errno that fails `write`, if an installed fault fails it. Each matching fault logs the write.
  pub(crate) fn decide(&self, write: &Write<'_>) -> Option<i32> {
    let mut faults = lock(&self.faults, "write fault list");
    let mut failed = None;
    let matching = faults.iter_mut().filter(|fault| fault.target.matches(write));
    for fault in matching {
      if fault.remaining > 0 {
        fault.remaining -= 1;
        fault.hits.push(Hit::Failed);
        failed.get_or_insert(fault.errno);
      } else {
        fault.hits.push(Hit::Written);
      }
    }
    failed
  }
}

/// An installed write fault. Dropping the guard removes the fault.
#[must_use = "the fault is removed as soon as the guard drops"]
pub struct WriteFault {
  faults: Arc<WriteFaults>,
  id: u64,
}

impl WriteFault {
  /// One entry per write this fault matched so far, in write order.
  pub fn hits(&self) -> Vec<Hit> {
    let faults = lock(&self.faults.faults, "write fault list");
    let fault = faults
      .iter()
      .find(|fault| fault.id == self.id)
      .expect("a fault is listed until its guard drops");
    fault.hits.clone()
  }
}

impl Drop for WriteFault {
  fn drop(&mut self) {
    lock(&self.faults.faults, "write fault list").retain(|fault| fault.id != self.id);
  }
}
