//! Each session's run-record generation, the key of that session's activity verdict.
//!
//! A run-record write bumps the writing session's generation and no other session's, so a write to one session leaves
//! the other sessions' verdicts in the activity memo. The values come from one counter shared by all sessions, so a
//! value is never handed out twice: a session that is invalidated and bumped again takes a value no verdict holds.

use std::collections::HashMap;
use std::sync::Mutex as StdMutex;

/// The run-record generation of each session, zero until the session is first bumped.
#[derive(Default)]
pub(crate) struct SessionRecordsGen {
  state: StdMutex<GenState>,
}

#[derive(Default)]
struct GenState {
  values: HashMap<String, u64>,
  next: u64,
}

impl SessionRecordsGen {
  /// The session's generation, or 0 when no run record of the session has been written since the store opened.
  pub(crate) fn get(&self, session_id: &str) -> u64 {
    let state = self.state.lock().expect("session records generation mutex is not poisoned");
    state.values.get(session_id).copied().unwrap_or(0)
  }

  /// Give the session a generation that no verdict has held, so every verdict keyed on its old generation misses.
  pub(crate) fn bump(&self, session_id: &str) {
    let mut state = self.state.lock().expect("session records generation mutex is not poisoned");
    state.next += 1;
    let value = state.next;
    state.values.insert(session_id.to_string(), value);
  }
}
