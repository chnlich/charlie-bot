//! The store's handles on [`crate::hold_timing`], which knows nothing of the store.

#[cfg(any(test, feature = "test-hooks"))]
use std::time::Duration;

use crate::Store;
use crate::hold_timing::{Step, StepTimer};

impl Store {
  /// Time `step` of the control-lock hold until the returned timer drops, when the caller is the holder.
  pub(crate) fn hold_step(&self, step: Step) -> Option<StepTimer<'_>> {
    self.control.hold_steps().step(step)
  }
}

#[cfg(any(test, feature = "test-hooks"))]
impl Store {
  /// Set the wait or hold above which the control lock logs, for locks taken after the call.
  pub fn set_slow_control_lock_limit_for_test(&self, limit: Duration) {
    self.control.set_slow_limit(limit);
  }

  /// Keep the node facts cache locked until the returned guard drops.
  pub fn hold_node_facts_cache_for_test(&self) -> impl Drop + '_ {
    self.node_facts_cache.lock().expect("node facts cache mutex is not poisoned")
  }
}
