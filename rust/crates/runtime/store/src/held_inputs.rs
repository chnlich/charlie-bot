//! The inputs that no round may claim for now: a listener move's, from its copy to its record.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard};

/// The inputs a move has copied and not yet recorded as moved.
#[derive(Default)]
pub(crate) struct HeldInputs(Mutex<HashSet<String>>);

impl HeldInputs {
  /// Hold `ids` until the returned hold drops.
  pub(crate) fn hold(self: &Arc<Self>, ids: Vec<String>) -> InputHold {
    self.lock().extend(ids.iter().cloned());
    InputHold { held: Arc::clone(self), ids }
  }

  pub(crate) fn contains(&self, id: &str) -> bool {
    self.lock().contains(id)
  }

  fn lock(&self) -> MutexGuard<'_, HashSet<String>> {
    self.0.lock().expect("held input mutex is not poisoned")
  }
}

/// Keeps its input ids out of every round's claim until it drops.
pub struct InputHold {
  held: Arc<HeldInputs>,
  pub ids: Vec<String>,
}

impl Drop for InputHold {
  fn drop(&mut self) {
    let mut held = self.held.lock();
    for id in &self.ids {
      held.remove(id);
    }
  }
}
