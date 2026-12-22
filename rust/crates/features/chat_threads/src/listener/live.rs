//! One live message without an `@` in a listened place, on every platform.

use std::sync::Arc;

use charliebot_session_api::Handles;
use serde_json::Value;

use crate::listener::{arrival, backfill, operator_dm};
use crate::thread_base::{ThreadAdapter, ThreadReplyError};
use crate::thread_message::ThreadMessage;

/// Land one live message without an `@` in the listener of its place. The operator's message reopens an archived session
/// where `operator_dm::takes_reopen` says so; every other message takes `backfill::accept_arrival`, which the reconnect
/// catch-up also runs and which skips an archived session. Returns the session that took the message.
pub(crate) async fn accept_live(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  origin: &Value,
  message: &ThreadMessage,
) -> Result<Option<String>, ThreadReplyError> {
  let features = &handles.features;
  let Some(target) = arrival::resolve(features, adapter.platform(), origin)? else {
    return Ok(None);
  };
  if operator_dm::takes_reopen(adapter, features, &target, origin, message).await? {
    return operator_dm::land_reopened(adapter, handles, &target, origin, message).await;
  }
  backfill::accept_arrival(adapter, handles, origin, message, None).await
}
