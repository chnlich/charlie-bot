//! What the queue keeps about each session's conversation: the one a running turn works in, and where the latest model
//! request ran.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use crate::master_state::{LiveConversation, RequestIdentity};

#[derive(Default)]
struct Records {
  live: HashMap<String, LiveConversation>,
  /// Where each session's latest model request ran. It outlives the turn; a restart empties it.
  last_requests: HashMap<String, RequestIdentity>,
}

#[derive(Default)]
pub struct SessionConversations(Mutex<Records>);

impl SessionConversations {
  /// The conversation of the session's running turn.
  pub fn live(&self, session_id: &str) -> Option<LiveConversation> {
    self.records().live.get(session_id).cloned()
  }

  /// Where the session's latest model request ran, when a turn of this server process recorded it.
  pub fn last_request(&self, session_id: &str) -> Option<RequestIdentity> {
    self.records().last_requests.get(session_id).cloned()
  }

  pub(crate) fn record_live(&self, session_id: &str, conversation: LiveConversation) {
    self.records().live.insert(session_id.to_string(), conversation);
  }

  pub(crate) fn end_turn(&self, session_id: &str) {
    self.records().live.remove(session_id);
  }

  pub(crate) fn record_request(&self, session_id: &str, identity: RequestIdentity) {
    self.records().last_requests.insert(session_id.to_string(), identity);
  }

  fn records(&self) -> MutexGuard<'_, Records> {
    self.0.lock().expect("the session conversations mutex is not poisoned")
  }
}
