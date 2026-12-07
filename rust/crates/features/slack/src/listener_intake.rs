//! The Slack intake of listened places: the socket's messages and mentions that reach a listened place, and the
//! catch-up of a channel's listener on connect and on reopen. Threads and the shared landing are the chat-threads
//! listener's; this module reads Slack's events and its channel history.

use std::collections::BTreeSet;
use std::sync::Arc;

use charliebot_chat_threads::listener::arrival;
use charliebot_chat_threads::listener::backfill::{self, BACKFILL_WINDOW_MILLIS};
use charliebot_chat_threads::listener::mention;
use charliebot_chat_threads::listener::place::split_key;
use charliebot_chat_threads::listener::policy::is_new_message_subtype;
use charliebot_chat_threads::thread_base::{ThreadAdapter, ThreadReplyError, archived_for_follow, arm_follow_trigger};
use charliebot_chat_threads::thread_entry::ThreadMessage;
use charliebot_registry::FeatureContext;
use charliebot_store::listener_files::{self, ListenerFile};
use charliebot_store::metadata::UtcDateTime;
use http::StatusCode;
use serde_json::{Value, json};

use crate::colleague::{colleague_admitted, notify_handler_failure, sent_by};
use crate::config::SlackConfig;
use crate::metadata::STORED_THREAD_TS;
use crate::slack_client::{CHANNEL, SlackClient, TEXT, THREAD_TS, USER};
use crate::thread_adapter::SlackThreadAdapter;
use crate::thread_contract::SLACK;

/// The directory name of Slack's listener files: the platform's name.
const PLATFORM: &str = SLACK.name;
/// The owner DM's name for a message event whose handler failed.
const THREAD_MESSAGE_CHECK: &str = "thread message handler";

/// Whether a message event is a new message that a listened place takes (fork 5: `is_new_message_subtype`).
pub(crate) fn is_new_message(event: &Value) -> bool {
  is_new_message_subtype(event.get("subtype").and_then(Value::as_str))
}

/// The message as the listener sees it: its id is its ts, and `eligible` is the roster's view of its sender.
fn thread_message(event: &Value, eligible: bool) -> Result<ThreadMessage, ThreadReplyError> {
  Ok(ThreadMessage {
    id: required_text(event, "ts")?.to_string(),
    user: event.get(USER).and_then(Value::as_str).map(str::to_string),
    text: event.get(TEXT).and_then(Value::as_str).unwrap_or_default().to_string(),
    created_at: None,
    metadata: event.get("metadata").cloned(),
    bot_id: event.get("bot_id").and_then(Value::as_str).map(str::to_string),
    eligible,
  })
}

/// The thread origin of a Slack message: its thread's root ts, which is its own ts for a top-level post.
fn message_origin(event: &Value, team_id: &str) -> Result<Value, ThreadReplyError> {
  let channel_id = required_text(event, CHANNEL)?;
  let ts = required_text(event, "ts")?;
  let thread = truthy_text(event.get(THREAD_TS)).unwrap_or(ts);
  Ok(json!({"team_id": team_id, "channel_id": channel_id, (STORED_THREAD_TS): thread}))
}

/// The workspace id of an event: the envelope's top-level `team_id`, which Slack documents as the workspace each event
/// occurred in. A message or mention inner event may carry no team field, so the inner event is never read for it.
pub(crate) fn required_team_id(team_id: Option<&str>) -> Result<&str, ThreadReplyError> {
  team_id
    .ok_or_else(|| ThreadReplyError::refused(StatusCode::INTERNAL_SERVER_ERROR, "Slack event envelope has no team_id"))
}

/// The acceptance of one message event that reached a listened place, and the owner's DM when it fails. `team_id` is
/// the envelope's top-level `team_id`.
pub(crate) async fn handle_message(
  event: &Value,
  team_id: Option<&str>,
  features: &Arc<FeatureContext>,
  client: Arc<SlackClient>,
) -> Result<Option<String>, ThreadReplyError> {
  let result = accept_message(event, team_id, features, client).await;
  if let Err(error) = &result {
    let sender = event.get(USER).and_then(Value::as_str).unwrap_or("unavailable");
    notify_handler_failure(features, THREAD_MESSAGE_CHECK, event, sender, error).await;
  }
  result
}

/// The place a message event lands in. The place resolves from the message's thread, then its channel; a roster-gated
/// thread admits the roster's messages only, and an admitted colleague's message passes the colleague admission check.
/// Returns the session the message landed in, or None when no listened place takes it. When the envelope has no team id,
/// the listener files are checked by channel and thread first: an unlistened message ends here, while a listened message
/// fails on its missing workspace id and follows the owner's DM path.
async fn accept_message(
  event: &Value,
  team_id: Option<&str>,
  features: &Arc<FeatureContext>,
  client: Arc<SlackClient>,
) -> Result<Option<String>, ThreadReplyError> {
  if !is_new_message(event) {
    return Ok(None);
  }
  let team_id = match team_id {
    Some(team_id) => team_id,
    None if !place_is_listened_without_team(features, event)? => return Ok(None),
    None => required_team_id(team_id)?,
  };
  let origin = message_origin(event, team_id)?;
  let Some(target) = arrival::resolve(features, &SLACK, &origin)? else {
    return Ok(None);
  };
  let config = features.config.get().map_err(ThreadReplyError::failure)?;
  let slack_config = config.section::<SlackConfig>("slack");
  let eligible = sent_by(event, &slack_config.allowed_user_ids) || sent_by(event, &slack_config.colleague_user_ids);
  let gated = backfill::gated_target(features, &SLACK, &target, &origin).await?;
  if gated {
    if !eligible {
      return Ok(None);
    }
    let sender = required_text(event, USER)?;
    if slack_config.colleague_user_ids.iter().any(|id| id == sender) {
      let channel = required_text(event, CHANNEL)?;
      let thread = required_text(&origin, STORED_THREAD_TS)?;
      if !colleague_admitted(features, &client, slack_config, channel, thread, sender, Some(&target.session_id)).await {
        return Ok(None);
      }
    }
  }
  let message = thread_message(event, eligible)?;
  let adapter: Arc<dyn ThreadAdapter> = Arc::new(SlackThreadAdapter::with_client(Arc::clone(features), client));
  let landed = backfill::land_taken(&adapter, features, &target, &origin, &message, gated).await?;
  if landed.is_none() {
    return Ok(None);
  }
  let log_fields = adapter.log_fields(&adapter.address_of(&origin));
  arm_follow_trigger(&SLACK, features, &target.session_id, &log_fields).await?;
  Ok(Some(target.session_id))
}

/// Whether a Slack message's channel or exact thread has a listener, without needing the workspace id.
fn place_is_listened_without_team(features: &FeatureContext, event: &Value) -> Result<bool, ThreadReplyError> {
  let channel_id = required_text(event, CHANNEL)?;
  let ts = required_text(event, "ts")?;
  let thread_ts = truthy_text(event.get(THREAD_TS)).unwrap_or(ts);
  let home = arrival::home_of(features)?;
  for (key, _) in listener_files::list_listeners(&home, PLATFORM)? {
    if let Some(origin) = (SLACK.listener.origin_of_key)(&key) {
      if truthy_text(origin.get("channel_id")) == Some(channel_id)
        && truthy_text(origin.get(STORED_THREAD_TS)) == Some(thread_ts)
      {
        return Ok(true);
      }
    } else if split_key(&key, 2).is_some_and(|parts| parts[1] == channel_id) {
      return Ok(true);
    }
  }
  Ok(false)
}

/// The acceptance of one `@` in a listened place: the mention lands in the listening session, and a roster member's
/// mention starts its round at once (`mention::take_mention`); any other sender's joins the batch. Returns the session,
/// or None when no listened place names the mention's thread or channel, so the summon path takes it.
pub(crate) async fn handle_mention(
  event: &Value,
  team_id: &str,
  features: &Arc<FeatureContext>,
  client: Arc<SlackClient>,
  slack_config: &SlackConfig,
  sender: &str,
) -> Result<Option<String>, ThreadReplyError> {
  let origin = message_origin(event, team_id)?;
  let Some(target) = arrival::resolve(features, &SLACK, &origin)? else {
    return Ok(None);
  };
  let gated = backfill::gated_target(features, &SLACK, &target, &origin).await?;
  let roster_sender = if slack_config.allowed_user_ids.iter().any(|id| id == sender) {
    true
  } else if slack_config.colleague_user_ids.iter().any(|id| id == sender) {
    let channel = required_text(event, CHANNEL)?;
    let thread = required_text(&origin, STORED_THREAD_TS)?;
    colleague_admitted(features, &client, slack_config, channel, thread, sender, Some(&target.session_id)).await
  } else {
    false
  };
  if gated && !roster_sender {
    return Ok(None);
  }
  let message = thread_message(event, roster_sender)?;
  let adapter: Arc<dyn ThreadAdapter> = Arc::new(SlackThreadAdapter::with_client(Arc::clone(features), client));
  mention::take_mention(&adapter, features, &target, &origin, &message, roster_sender).await?;
  Ok(Some(target.session_id))
}

/// Connect-time catch-up of every listened place of Slack: the thread listeners through `backfill`, then each channel
/// listener through its history. An archived session is skipped. Returns the count of places that landed messages.
pub async fn backfill_on_connect(
  features: &Arc<FeatureContext>,
  client: Arc<SlackClient>,
) -> Result<usize, ThreadReplyError> {
  let adapter: Arc<dyn ThreadAdapter> =
    Arc::new(SlackThreadAdapter::with_client(Arc::clone(features), Arc::clone(&client)));
  let mut places = backfill::catch_up_listened_threads(&adapter, features).await?;
  let home = arrival::home_of(features)?;
  for (key, file) in listener_files::list_listeners(&home, PLATFORM)? {
    if (SLACK.listener.origin_of_key)(&key).is_some() {
      continue;
    }
    if catch_up_channel(&client, &adapter, features, &key, &file).await? > 0 {
      places += 1;
    }
  }
  Ok(places)
}

/// The catch-up of one reopened session's listened place, thread or channel. A session that listens to no Slack place
/// does nothing.
pub async fn catch_up_session(features: &Arc<FeatureContext>, session_id: &str) -> anyhow::Result<()> {
  let home = arrival::home_of(features)?;
  let Some((key, file)) = listener_files::listener_of_session(&home, PLATFORM, session_id)? else {
    return Ok(());
  };
  let adapter: Arc<dyn ThreadAdapter> = Arc::new(SlackThreadAdapter::lazy(Arc::clone(features)));
  if (SLACK.listener.origin_of_key)(&key).is_some() {
    backfill::catch_up_reopened_thread(&adapter, features, session_id).await?;
    return Ok(());
  }
  let client = SlackClient::from_features(features)?;
  catch_up_channel(&client, &adapter, features, &key, &file).await?;
  Ok(())
}

/// The catch-up of one channel listener. Its top-level posts after the read point land, and every thread the window
/// covers catches up from its own read point (`catch_up_target`). The window is the last 7 days, widened to the read
/// point when that is older. Returns the count of messages landed.
async fn catch_up_channel(
  client: &SlackClient,
  adapter: &Arc<dyn ThreadAdapter>,
  features: &Arc<FeatureContext>,
  key: &str,
  file: &ListenerFile,
) -> Result<usize, ThreadReplyError> {
  let Some(meta) = features.store.get_session(&file.session_id).await? else {
    return Ok(0);
  };
  if archived_for_follow(features, &meta).await? {
    tracing::info!(event = "slack_follow_skipped_archived", session = %file.session_id, place = key);
    return Ok(0);
  }
  let parts = split_key(key, 2)
    .ok_or_else(|| ThreadReplyError::failure(format!("the Slack channel listener key {key} names no channel")))?;
  let (team_id, channel_id) = (parts[0], parts[1]);
  let now_millis = (UtcDateTime::now().into_inner().unix_timestamp_nanos() / 1_000_000) as i64;
  let window_start = now_millis - BACKFILL_WINDOW_MILLIS;
  let top_point = file.read_points.get("").cloned();
  let oldest_millis = top_point
    .as_deref()
    .and_then(|point| SLACK.id_key.epoch_millis(point))
    .map_or(window_start, |point| point.min(window_start));
  let oldest = format!("{}.000000", oldest_millis / 1000);
  let mut history = client.get_channel_history(channel_id, &oldest).await.map_err(ThreadReplyError::failure)?;
  history.sort_by(|a, b| {
    let a = a.get("ts").and_then(Value::as_str).unwrap_or_default();
    let b = b.get("ts").and_then(Value::as_str).unwrap_or_default();
    SLACK.id_key.key(a).cmp(&SLACK.id_key.key(b))
  });
  let mut landed = 0;
  let mut threads = BTreeSet::new();
  for post in &history {
    let ts = required_text(post, "ts")?;
    if top_point.as_deref().is_none_or(|point| arrival::id_after(&SLACK, ts, point)) && is_new_message(post) {
      let origin = json!({"team_id": team_id, "channel_id": channel_id, (STORED_THREAD_TS): ts});
      if backfill::accept_arrival(adapter, features, &origin, &thread_message(post, false)?).await?.is_some() {
        landed += 1;
      }
    }
    let newest_reply =
      post.get("latest_reply").and_then(Value::as_str).and_then(|reply| SLACK.id_key.epoch_millis(reply));
    let replied = post.get("reply_count").and_then(Value::as_u64).unwrap_or(0) > 0;
    if replied && newest_reply.is_some_and(|reply| reply >= window_start) {
      threads.insert(ts.to_string());
    }
  }
  threads.extend(arrival::threads_with_taken_replies(file));
  for thread in threads {
    let origin = json!({"team_id": team_id, "channel_id": channel_id, (STORED_THREAD_TS): thread});
    // A thread with its own listener is that listener's to catch up; only the channel's own threads catch up here.
    let Some(target) = arrival::resolve(features, &SLACK, &origin)? else {
      continue;
    };
    if target.key != key {
      continue;
    }
    landed += backfill::catch_up_target(adapter, features, &target, &origin).await?;
  }
  Ok(landed)
}

fn required_text<'a>(event: &'a Value, field: &str) -> Result<&'a str, ThreadReplyError> {
  event
    .get(field)
    .and_then(Value::as_str)
    .ok_or_else(|| ThreadReplyError::failure(format!("Slack event has no string {field}")))
}

fn truthy_text(value: Option<&Value>) -> Option<&str> {
  value.and_then(Value::as_str).filter(|text| !text.is_empty())
}
