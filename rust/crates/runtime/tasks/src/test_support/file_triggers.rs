//! The pending-trigger owner of a recovery stack.

use std::sync::Arc;

use charliebot_services::hooks::FeatureContext;
use charliebot_store::trigger_files;
use futures_util::future::BoxFuture;

use crate::completion::{PendingTriggerCancel, PendingTriggerCancelOutcome};

/// The trigger owner of a recovery stack: it marks each pending trigger file of the session cancelled, as the real
/// owner does to the files. No waiter runs in a test stack.
pub(super) struct FilePendingTriggers(pub(super) Arc<FeatureContext>);

impl PendingTriggerCancel for FilePendingTriggers {
  fn cancel_pending<'a>(
    &'a self,
    session_id: &'a str,
  ) -> BoxFuture<'a, PendingTriggerCancelOutcome> {
    Box::pin(async move {
      let mut outcome = PendingTriggerCancelOutcome::default();
      let session_dir = self.0.store.session_dir(session_id);
      let directory = charliebot_store::layout::triggers_dir(&session_dir);
      for mut trigger in trigger_files::read_trigger_files(directory).expect("trigger files read") {
        if trigger.status == trigger_files::TriggerStatus::Pending {
          trigger.status = trigger_files::TriggerStatus::Cancelled;
          trigger_files::write_trigger(&session_dir, &trigger)
            .expect("the trigger file is written");
          outcome.cancelled.push(trigger.id);
        }
      }
      outcome
    })
  }
}
