//! The posting step of a thread reply: the keyed post with its retries, the text chunks, then the uploaded pictures'
//! share. A refusal of a chunk or of the share takes the posts back as `pictures` decides, and a reply that deleted the
//! first message of the place it started (a direct message or a new group message) also removes that place.

#[cfg(feature = "test-support")]
use std::cell::Cell;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use charliebot_session_api::Handles;
use serde_json::Value;

use super::pictures::{self, Refused};
use crate::listener::operator_dm::StartedPlace;
use crate::thread_base::{ThreadAdapter, ThreadReplyError};
use crate::thread_message::ThreadMessage;

/// Waits between the retries of one platform call. Exhausting them logs an error, not a raise.
const RETRY_DELAYS: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(4)];
#[cfg(feature = "test-support")]
thread_local! {
  /// The retry delays a test installed through `test_support::keyed_post_retry_delays_for_test`. None reads
  /// RETRY_DELAYS. The value is per thread, so tests that share the process cannot clear each other's. A test that
  /// installs it posts on its own thread, as the default runtime of `#[tokio::test]` does.
  static TEST_RETRY_DELAYS: Cell<Option<[Duration; 2]>> = const { Cell::new(None) };
}
/// One reply's posts: where they go, what they say and the uploaded pictures that follow them.
pub(super) struct Outgoing<'a> {
  pub address: &'a Value,
  pub session_id: &'a str,
  pub bodies: &'a [String],
  pub post_keys: &'a [String],
  /// Whether the first chunk is already posted as the thread's root, by this call or by an earlier try.
  pub root_posted: bool,
  pub created_after: &'a str,
  pub thread_messages: &'a [ThreadMessage],
  pub picture_ids: &'a [String],
}

/// Post every chunk not yet posted and share the pictures; returns the pictures' permalinks.
pub(super) async fn deliver(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  started: &mut Option<StartedPlace>,
  outgoing: &Outgoing<'_>,
) -> Result<Vec<String>, ThreadReplyError> {
  let Outgoing { address, session_id, bodies, post_keys, picture_ids, .. } = *outgoing;
  for (index, body) in bodies.iter().enumerate().skip(usize::from(outgoing.root_posted)) {
    let refusal = match post_with_retry(
      adapter.as_ref(),
      address,
      body,
      session_id,
      &post_keys[index],
      outgoing.created_after,
      Some(outgoing.thread_messages),
    )
    .await
    {
      Ok(true) => continue,
      Ok(false) => {
        let attempts = RETRY_DELAYS.len() + 1;
        ThreadReplyError::refused(
          StatusCode::BAD_GATEWAY,
          format!(
            "{} did not accept chunk {} of {} after {attempts} attempts; nothing was persisted",
            adapter.platform().display_name,
            index + 1,
            bodies.len()
          ),
        )
      }
      Err(error) => ThreadReplyError::failure(error),
    };
    let refused =
      pictures::refuse_chunk(adapter, address, &post_keys[..=index], picture_ids, refusal).await;
    return Err(withdraw_deleted(adapter, handles, started, refused).await);
  }
  match pictures::share(adapter, address, picture_ids, post_keys).await {
    Ok(links) => Ok(links),
    Err(refused) => Err(withdraw_deleted(adapter, handles, started, refused).await),
  }
}

/// The error of a refused reply. When the reply deleted the first message of the place it started, the place
/// goes with the message.
async fn withdraw_deleted(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  started: &mut Option<StartedPlace>,
  refused: Refused,
) -> ThreadReplyError {
  if refused.first_deleted
    && let Some(dm) = started.take()
    && let Err(error) = dm.withdraw(handles, adapter.platform()).await
  {
    return ThreadReplyError::refused(
      refused.error.status,
      format!("{}; its place could not be removed: {error}", refused.error),
    );
  }
  refused.error
}

/// Post one keyed thread reply, retrying on failure. True when the platform accepted it (`post_with_retry`). Exhausting
/// the retries logs `<name>_post_gave_up` and returns false: the caller decides what a failed post means.
/// Find one keyed post before sending. Slack checks again after a failed write to recover accepted posts.
pub async fn post_with_retry(
  adapter: &dyn ThreadAdapter,
  address: &Value,
  text: &str,
  session_id: &str,
  post_key: &str,
  created_after: &str,
  messages: Option<&[ThreadMessage]>,
) -> anyhow::Result<bool> {
  let platform = adapter.platform();
  if adapter.find_own_post_by_key(address, post_key, text, created_after, messages).await? {
    return Ok(true);
  }
  let retry_delays = keyed_post_retry_delays();
  let attempts = retry_delays.len() + 1;
  for attempt in 1..=attempts {
    match adapter.post(address, text, post_key, session_id).await {
      Ok(()) => return Ok(true),
      Err(error) => {
        if platform.recheck_after_failed_post
          && adapter.find_own_post_by_key(address, post_key, text, created_after, None).await?
        {
          return Ok(true);
        }
        if attempt == attempts {
          let event = format!("{}_post_gave_up", platform.name);
          let thread = adapter.log_fields(address);
          tracing::error!(%event, session = session_id, thread = %thread, attempts, error = %error);
          return Ok(false);
        }
        let event = format!("{}_post_retry", platform.name);
        let thread = adapter.log_fields(address);
        tracing::warn!(%event, session = session_id, thread = %thread, attempt, error = %error);
        tokio::time::sleep(retry_delays[attempt - 1]).await;
      }
    }
  }
  unreachable!("the final keyed-post attempt returns")
}

/// The delays between a platform's keyed-post retries: the installed test value, else RETRY_DELAYS.
#[cfg(feature = "test-support")]
fn keyed_post_retry_delays() -> [Duration; 2] {
  TEST_RETRY_DELAYS.get().unwrap_or(RETRY_DELAYS)
}

#[cfg(not(feature = "test-support"))]
fn keyed_post_retry_delays() -> [Duration; 2] {
  RETRY_DELAYS
}

#[cfg(feature = "test-support")]
pub(crate) fn install_keyed_post_retry_delays(delays: [Duration; 2]) {
  TEST_RETRY_DELAYS.set(Some(delays));
}

#[cfg(feature = "test-support")]
pub(crate) fn clear_keyed_post_retry_delays() {
  TEST_RETRY_DELAYS.set(None);
}
