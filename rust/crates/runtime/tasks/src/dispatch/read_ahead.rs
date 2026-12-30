//! The reads of an admission that run before the control lock.

use super::{AdmitFields, Dispatcher};

impl Dispatcher {
  /// Read, before the control lock, what the locked admission reads from files, so that each of those reads finds its
  /// file in memory. Nothing here decides: the locked part reads again, and it reports a read that fails.
  pub(super) async fn read_ahead_admission(
    &self,
    session_id: &str,
    event_type: &str,
    relay_from: Option<&str>,
    fields: &AdmitFields,
  ) {
    let _ = self.store.load_task_meta(session_id).await;
    let Ok(task_state) = self.store.task_state(session_id) else { return };
    let reopen = self
      .reopen_for_input(session_id, &task_state, event_type, relay_from, &fields.extra_fields)
      .await;
    if matches!(reopen, Ok(Some(_))) {
      let _ = crate::restore_chain::read_ahead(&self.store, session_id).await;
    }
  }
}
