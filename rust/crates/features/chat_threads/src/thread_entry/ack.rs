//! The thread ack: the session's read of the messages it names. An ack releases the 412 that listed them, so the session
//! resends its reply in the same round. The ids an ack accepts are the ids the 412 judgment (`reply_list::judge`) lists.

use std::collections::HashSet;
use std::sync::Arc;

use axum::http::StatusCode;
use charliebot_services::FeatureContext;
use charliebot_session_api::Handles;
use charliebot_store::listener_files;
use serde_json::{Value, json};

use super::{MESSAGE_IDS, ThreadSession, thread_read_session};
use crate::listener::arrival::{self, Target};
use crate::listener::reply_list::{self, ACK_THREAD};
use crate::thread_base::{ThreadAdapter, ThreadPlatform, ThreadReplyError};

/// The thread `session` answers for an ack. A session that listens to a whole channel names its thread (`thread`); any
/// other session answers its own thread, and a named thread that differs from it is refused (409).
fn ack_origin(
  platform: &ThreadPlatform,
  features: &FeatureContext,
  session: &ThreadSession,
  session_id: &str,
  thread: Option<&str>,
) -> Result<Value, ThreadReplyError> {
  let home = arrival::home_of(features)?;
  match listener_files::listener_of_session(&home, platform.name, session_id)? {
    Some((key, _)) if (platform.listener.origin_of_key)(&key).is_none() => {
      let named = thread.ok_or_else(|| {
        ThreadReplyError::refused(
          StatusCode::UNPROCESSABLE_ENTITY,
          format!(
            "this session listens to a whole {} channel: name the message to acknowledge with --thread",
            platform.display_name
          ),
        )
      })?;
      (platform.listener.thread_origin_in_channel)(&key, named).ok_or_else(|| {
        ThreadReplyError::failure(format!("the {} listener key names no channel", platform.name))
      })
    }
    _ => {
      let answered = (platform.listener.thread_of)(&session.origin).ok_or_else(|| {
        ThreadReplyError::failure(format!("the {} origin carries no thread id", platform.name))
      })?;
      match thread {
        Some(named) if named != answered => Err(ThreadReplyError::refused(
          StatusCode::CONFLICT,
          format!("this session does not answer the {} thread {named}", platform.display_name),
        )),
        _ => Ok(session.origin.clone()),
      }
    }
  }
}

/// Advance the session's read point over `message_ids` of the thread `thread` names (or the session's own thread), and
/// return the readback. Refusals: 404 unknown session, 409 no thread or a thread the session does not answer, 422 an
/// empty set, 422 an id the judgment does not know, 422 a listed id at or below the newest id that the set leaves out.
/// A refusal persists nothing. An id the session has already acked changes nothing; an ack persists one event when it
/// moves the read point or names an id no ack named before. A thread another session listens to is left as it is:
/// the readback reports that session's read point and the ack acks nothing.
pub async fn ack_messages(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  session_id: &str,
  thread: Option<&str>,
  message_ids: &[String],
) -> Result<Value, ThreadReplyError> {
  let features = &handles.features;
  let platform = adapter.platform();
  let session = thread_read_session(platform, features, session_id).await?;
  let origin = ack_origin(platform, features, &session, session_id, thread)?;
  let thread_id = (platform.listener.thread_of)(&origin).ok_or_else(|| {
    ThreadReplyError::failure(format!("the {} origin carries no thread id", platform.name))
  })?;
  let holder = arrival::holding_file(features, platform, &origin)?;
  let listener: Option<Target> = match holder {
    Some((_, file)) if file.session_id != session_id => {
      return Ok(
        json!({"acked": 0, (platform.read_point_key()): file.read_points.get(&thread_id)}),
      );
    }
    Some((target, _)) => Some(target),
    None => None,
  };
  let mut ids: Vec<String> =
    message_ids.iter().cloned().collect::<HashSet<_>>().into_iter().collect();
  ids.sort_by(|a, b| platform.id_key.key(a).cmp(&platform.id_key.key(b)));
  let Some(ceiling) = ids.last().cloned() else {
    return Err(ThreadReplyError::refused(
      StatusCode::UNPROCESSABLE_ENTITY,
      "message_ids is empty",
    ));
  };
  let config = features.config.get().map_err(ThreadReplyError::failure)?;
  let messages = adapter.read_thread(&origin, &config).await.map_err(ThreadReplyError::failure)?;
  let judgment =
    reply_list::judge(adapter, handles, &session.meta, &origin, listener.as_ref(), &messages)
      .await?;
  if let Some(unknown) = ids.iter().find(|id| !judgment.known.contains(*id)) {
    return Err(ThreadReplyError::refused(
      StatusCode::UNPROCESSABLE_ENTITY,
      format!("Unknown or ineligible message id: {unknown}"),
    ));
  }
  let ceiling_key = platform.id_key.key(&ceiling);
  let skipped = judgment
    .listed
    .iter()
    .map(|(id, _)| id)
    .filter(|id| platform.id_key.key(id) <= ceiling_key && !ids.contains(id))
    .min_by(|a, b| platform.id_key.key(a).cmp(&platform.id_key.key(b)));
  if let Some(skipped) = skipped {
    return Err(ThreadReplyError::refused(
      StatusCode::UNPROCESSABLE_ENTITY,
      format!("Skipped listed message id at or below {ceiling}: {skipped}"),
    ));
  }
  let acked = reply_list::acked_ids(features, platform, session_id)?;
  let new_ids = ids.iter().any(|id| !acked.contains(id));
  let moves =
    judgment.bound.as_deref().is_none_or(|bound| platform.id_key.key(bound) < ceiling_key);
  // The listener file moved away between the judgment and the lock: the ack acks nothing, as for another session's thread.
  if moves
    && listener.is_some()
    && !arrival::advance_read_point(features, platform, &origin, session_id, &ceiling).await?
  {
    return Ok(json!({"acked": 0, (platform.read_point_key()): judgment.bound}));
  }
  let read_point = if moves { Some(ceiling.clone()) } else { judgment.bound };
  if moves || new_ids {
    features
      .store
      .persist_and_broadcast(
        session_id,
        json!({
          "type": platform.ack_event_type,
          "content": format!("{} thread ack: {} message(s) read through {ceiling}", platform.display_name, ids.len()),
          (platform.ack_event_type): {
            (MESSAGE_IDS): ids,
            (platform.read_point_key()): read_point,
            (ACK_THREAD): thread_id,
          },
        }),
      )
      .await?;
    let event = format!("{}_thread_acked", platform.name);
    tracing::info!(%event, session = session_id, acked = ids.len(), read_point = ?read_point);
  }
  Ok(json!({"acked": ids.len(), (platform.read_point_key()): read_point}))
}
