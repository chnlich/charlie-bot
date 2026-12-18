//! The read-only held-run reader that the pending-wake check reads through the feature hooks, which carry no task
//! runtime. `runtime/tasks` implements [`HeldRunsReader`] and registers it at startup. A caller reads it through the
//! `RuntimeHooks` accessors in `held_run_slots`. A registry without a registration fails at that read.
//!
//! The reader computes each reason at the read and writes nothing, so the module names no task type and no registry
//! type.

/// One held run that still waits, with the text that says why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldRunReason {
  pub session_id: String,
  pub run_id: String,
  pub held_reason: String,
}

/// The held runs that still wait, each with its `held_reason`, in the order the held-run pass starts them.
pub trait HeldRunsReader: Send + Sync {
  /// The held runs that still wait under the current disk and queue. A read that fails names the store error.
  fn held_run_reasons(&self) -> anyhow::Result<Vec<HeldRunReason>>;
}
