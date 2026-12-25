//! The boot backfill's read of one session: the events it needs, and the input ids that finished turns received.

use std::collections::HashSet;
use std::sync::Arc;

use charliebot_core::event_types;
use charliebot_services::FeatureContext;
use charliebot_store::{SharedChatEvent, reply_order};

use crate::thread_base::{ThreadReplyError, blocking};

/// The event types the boot backfill reads: summons (`agent_message`), backfill markers (`assistant_error`), and the
/// finished turns. An unreceived summons can sit anywhere in the log, so the whole live log is scanned.
const BACKFILL_TYPES: [&str; 6] = [
  event_types::INPUT_DELIVERED,
  event_types::AGENT_MESSAGE,
  event_types::ASSISTANT_ERROR,
  event_types::MASTER_DONE,
  event_types::RUN_FINISHED,
  event_types::CLONE_START,
];

pub(super) async fn read(
  features: &FeatureContext,
  session_id: &str,
) -> Result<(Arc<Vec<SharedChatEvent>>, HashSet<String>), ThreadReplyError> {
  let session_id = session_id.to_string();
  blocking(features, move |store| {
    let events = store.load_typed_events_sync(&session_id, &BACKFILL_TYPES)?;
    // A run without a start or claim time can need the timestamp of an input of any type.
    // Retry with the original live history so missing or malformed timestamps still fail.
    let received =
      reply_order::received_by_finished_turns(store, &session_id, &events).or_else(|_| {
        let all = store.load_chat_events_shared_sync(&session_id)?;
        reply_order::received_by_finished_turns(store, &session_id, &all)
      })?;
    Ok((events, received))
  })
  .await
}
