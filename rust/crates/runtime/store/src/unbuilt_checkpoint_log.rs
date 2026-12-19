//! The sessions whose unbuildable fact checkpoint has been logged. A scan that fails to build a session's checkpoint
//! fails the same way on every read, so the reason is logged once per session. The type stands apart from
//! [`crate::Store`] so that the store and the checkpoint writer can both hold it without a module cycle.

use std::collections::HashSet;
use std::sync::Mutex;

use crate::lock::lock;

/// The sessions whose unbuildable checkpoint has been logged.
#[derive(Default)]
pub(crate) struct UnbuiltCheckpointLog(Mutex<HashSet<String>>);

impl UnbuiltCheckpointLog {
  /// Record `session_id`, and report whether it was new, so the caller logs only the session's first failure.
  pub(crate) fn first_failure(&self, session_id: &str) -> bool {
    lock(&self.0, "unbuilt checkpoint log mutex").insert(session_id.to_string())
  }
}
