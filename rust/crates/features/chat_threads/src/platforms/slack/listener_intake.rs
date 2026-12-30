//! The Slack intake of listened places: the socket's messages and mentions that reach a listened place, and the
//! catch-up of a channel's listener on connect and on reopen. Threads and the shared landing are the chat-threads
//! listener's; this module reads Slack's events and its channel history.

use std::collections::BTreeSet;
use std::sync::Arc;

use crate::listener::arrival;
use crate::listener::arrival::Target;
use crate::listener::backfill;
use crate::listener::catch_up;
use crate::listener::catch_up_retry::{self, CatchUpRetry};
use crate::listener::clock;
use crate::listener::live;
use crate::listener::mention;
use crate::listener::operator_dm_unreceived::answer_unreceived;
use crate::listener::own_thread;
use crate::listener::place::split_key;
use crate::listener::policy::is_new_message_subtype;
use crate::listener::reopen;
use crate::listener::session_place::places_of;
use crate::listener::skip_log::{self, Refusal};
use crate::thread_base::{ThreadAdapter, ThreadReplyError};
use crate::thread_entry::ThreadMessage;
use charliebot_services::FeatureContext;
use charliebot_session_api::Handles;
use charliebot_store::listener_files::ListenerFile;
use http::StatusCode;
use serde_json::{Value, json};

use crate::platforms::slack::colleague::notify_handler_failure;
use crate::platforms::slack::dm_label;
use crate::platforms::slack::listener_platform::operator_ids;
use crate::platforms::slack::metadata::STORED_THREAD_TS;
use crate::platforms::slack::slack_client::{
  CHANNEL, SlackClient, TEXT, THREAD_TS, USER, bot_marker, bot_name,
};
use crate::platforms::slack::thread_adapter::SlackThreadAdapter;
use crate::platforms::slack::thread_contract::SLACK;

/// The directory name of Slack's listener files: the platform's name.
const PLATFORM: &str = SLACK.name;
/// The owner DM's name for a message event whose handler failed.
const THREAD_MESSAGE_CHECK: &str = "thread message handler";

/// Whether a message event is a new message that a listened place takes (fork 5: `is_new_message_subtype`).
pub(crate) fn is_new_message(event: &Value) -> bool {
  is_new_message_subtype(event.get("subtype").and_then(Value::as_str))
}

/// The message as the listener sees it: its id is its ts.
fn thread_message(event: &Value, handles: &Handles) -> Result<ThreadMessage, ThreadReplyError> {
  let operators = operator_ids(&handles.features).map_err(ThreadReplyError::failure)?;
  Ok(ThreadMessage {
    author_name: bot_name(event),
    id: required_text(event, "ts")?.to_string(),
    user: event.get(USER).and_then(Value::as_str).map(str::to_string),
    text: event.get(TEXT).and_then(Value::as_str).unwrap_or_default().to_string(),
    created_at: None,
    metadata: event.get("metadata").cloned(),
    bot_id: bot_marker(event, &operators),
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
  team_id.ok_or_else(|| {
    ThreadReplyError::refused(
      StatusCode::INTERNAL_SERVER_ERROR,
      "Slack event envelope has no team_id",
    )
  })
}

/// The acceptance of one message event that reached a listened place, and the owner's DM when it fails. `team_id` is
/// the envelope's top-level `team_id`.
pub(crate) async fn handle_message(
  event: &Value,
  team_id: Option<&str>,
  handles: &Arc<Handles>,
  client: Arc<SlackClient>,
) -> Result<Option<String>, ThreadReplyError> {
  let features = &handles.features;
  let result = accept_message(event, team_id, handles, client).await;
  if let Err(error) = &result {
    let sender = event.get(USER).and_then(Value::as_str).unwrap_or("unavailable");
    notify_handler_failure(features, THREAD_MESSAGE_CHECK, event, sender, error).await;
  }
  result
}

/// The place a message event lands in. The place resolves from the message's thread, then its channel. A person's `@` of
/// the bot takes the mention path (`accept_mention_message`). Returns the session the message landed in, or None when no
/// listened place takes it. When the envelope has no team id, the listener files are checked by channel and thread
/// first: an unlistened message ends here, while a listened message fails on its missing workspace id and follows the
/// owner's DM path.
async fn accept_message(
  event: &Value,
  team_id: Option<&str>,
  handles: &Arc<Handles>,
  client: Arc<SlackClient>,
) -> Result<Option<String>, ThreadReplyError> {
  let features = &handles.features;
  if !is_new_message(event) {
    log_not_new_message(features, event)?;
    return Ok(None);
  }
  let team_id = match team_id {
    Some(team_id) => team_id,
    None if !place_is_listened_without_team(features, event)? => return Ok(None),
    None => required_team_id(team_id)?,
  };
  let origin = message_origin(event, team_id)?;
  let message = thread_message(event, handles)?;
  let adapter: Arc<dyn ThreadAdapter> =
    Arc::new(SlackThreadAdapter::with_client(Arc::clone(features), Arc::clone(&client)));
  let Some(target) = arrival::resolve(features, &SLACK, &origin)? else {
    // An operator message in the operator's direct-message place that resolves to no place takes the no-receiver path.
    if let Some(session_id) = answer_unreceived(&adapter, handles, &origin, &message).await? {
      return Ok(Some(session_id));
    }
    log_workspace_mismatch(features, event)?;
    return Ok(None);
  };
  if message.bot_id.is_none() && names_bot(&message.text, &bot_user_id(&client).await?) {
    return accept_mention_message(&adapter, handles, &target, &origin, &message).await;
  }
  live::accept_live(&adapter, handles, &origin, &message).await
}

/// The message event of a person's `@` in a listened place. Slack sends that `@` as a `message` and as an `app_mention`,
/// in no fixed order, and both carry the same text and ts. This event takes the mention path (`mention::take_mention`),
/// as the `app_mention` does, so whichever arrives first stores the mention and starts the round. The second event finds
/// the mention stored and takes nothing. Returns the session that took the mention, or None when it took nothing.
async fn accept_mention_message(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  target: &Target,
  origin: &Value,
  message: &ThreadMessage,
) -> Result<Option<String>, ThreadReplyError> {
  if !backfill::takes(adapter.as_ref(), &handles.features, &target.session_id, message).await?
    || !own_thread::takes_mention(adapter, &handles.features, target, origin, message).await?
  {
    return Ok(None);
  }
  let taken = mention::take_mention(adapter, handles, target, origin, message).await?;
  Ok(taken.map(|(session_id, _)| session_id))
}

/// Whether a message's text names the bot by its user id, in Slack's mention form `<@U...>` or its labelled form
/// `<@U...|label>`.
fn names_bot(text: &str, user_id: &str) -> bool {
  text.contains(&format!("<@{user_id}>")) || text.contains(&format!("<@{user_id}|"))
}

/// The bot's user id, from the `auth.test` identity that the client reads once for its life.
async fn bot_user_id(client: &SlackClient) -> Result<String, ThreadReplyError> {
  let identity = client.bot_identity().await.map_err(ThreadReplyError::failure)?;
  Ok(required_text(identity, "user_id")?.to_string())
}

/// The thread a message event belongs to: its `thread_ts`, or its own ts for a top-level post.
fn thread_of_event(event: &Value) -> Result<&str, ThreadReplyError> {
  let ts = required_text(event, "ts")?;
  Ok(truthy_text(event.get(THREAD_TS)).unwrap_or(ts))
}

/// Whether a Slack message's channel or exact thread has a listener, without needing the workspace id.
fn place_is_listened_without_team(
  features: &FeatureContext,
  event: &Value,
) -> Result<bool, ThreadReplyError> {
  let channel_id = required_text(event, CHANNEL)?;
  let home = arrival::home_of(features)?;
  Ok(skip_log::listened_place(&home, &SLACK, channel_id, Some(thread_of_event(event)?))?.is_some())
}

/// Log the refusal of a message event that is not a new message (an edit, a deletion or another subtype), at the place
/// that listens to its channel and thread. An edit names its original message in a nested `message`, whose `thread_ts`
/// names the thread of an edited reply. Without a `thread_ts` the place is the channel id, and any listener file of the
/// channel answers. A place nobody listens to logs nothing.
fn log_not_new_message(features: &FeatureContext, event: &Value) -> Result<(), ThreadReplyError> {
  let channel_id = required_text(event, CHANNEL)?;
  let nested = event.get("message");
  let message_id = nested
    .and_then(|message| message.get("ts"))
    .or_else(|| event.get("ts"))
    .and_then(Value::as_str)
    .ok_or_else(|| ThreadReplyError::failure("Slack event has no string ts"))?;
  let thread = truthy_text(nested.and_then(|message| message.get(THREAD_TS)))
    .or(truthy_text(event.get(THREAD_TS)));
  let home = arrival::home_of(features)?;
  if let Some((place, file)) = skip_log::listened_place(&home, &SLACK, channel_id, thread)? {
    let place = if thread.is_some() { place } else { channel_id.to_string() };
    skip_log::log(&SLACK, &file.session_id, &place, message_id, Refusal::NotNewMessage);
  }
  Ok(())
}

/// Log the refusal of a message whose channel and thread a listener names but whose workspace the listener does not:
/// the place is the listened one (`listened_place`), and the event carries the other workspace's id.
fn log_workspace_mismatch(
  features: &FeatureContext,
  event: &Value,
) -> Result<(), ThreadReplyError> {
  let channel_id = required_text(event, CHANNEL)?;
  let message_id = required_text(event, "ts")?;
  let home = arrival::home_of(features)?;
  if let Some((place, file)) =
    skip_log::listened_place(&home, &SLACK, channel_id, Some(thread_of_event(event)?))?
  {
    skip_log::log(&SLACK, &file.session_id, &place, message_id, Refusal::WorkspaceMismatch);
  }
  Ok(())
}

/// The acceptance of one `@` in a listened place: the mention lands in the listening session, and a person's mention
/// starts its round at once (`mention::take_mention`); a bot's joins the batch. Returns the session, or None when no
/// listened place takes the mention (`own_thread::takes_mention`), so the summon path takes it.
pub(crate) async fn handle_mention(
  event: &Value,
  team_id: &str,
  handles: &Arc<Handles>,
  client: Arc<SlackClient>,
) -> Result<Option<String>, ThreadReplyError> {
  let features = &handles.features;
  let origin = message_origin(event, team_id)?;
  let message = thread_message(event, handles)?;
  let adapter: Arc<dyn ThreadAdapter> =
    Arc::new(SlackThreadAdapter::with_client(Arc::clone(features), Arc::clone(&client)));
  let Some(target) = own_thread::resolve_mention(&adapter, features, &origin, &message).await?
  else {
    return Ok(None);
  };
  let taken = mention::take_mention(&adapter, handles, &target, &origin, &message).await?;
  Ok(Some(taken.map_or(target.session_id, |(session_id, _)| session_id)))
}

/// Connect-time catch-up of every listened place of Slack: the thread listeners through `backfill`, then each channel
/// listener through its history. An archived session is skipped. Returns the count of places that landed messages.
pub async fn backfill_on_connect(
  handles: &Arc<Handles>,
  client: Arc<SlackClient>,
  retry: &mut CatchUpRetry,
) -> Result<usize, ThreadReplyError> {
  let features = &handles.features;
  let adapter: Arc<dyn ThreadAdapter> =
    Arc::new(SlackThreadAdapter::with_client(Arc::clone(&handles.features), Arc::clone(&client)));
  dm_label::repair(handles, &client).await?;
  let mut places = backfill::thread_places(&adapter, handles)?;
  let shared = Arc::clone(handles);
  places.extend(catch_up_retry::channel_places(
    features,
    &SLACK,
    catch_up::channel_listeners(features, &SLACK)?,
    move |key, file| {
      let (client, adapter, handles) =
        (Arc::clone(&client), Arc::clone(&adapter), Arc::clone(&shared));
      Box::pin(
        async move { catch_up_channel(&client, &adapter, &handles, &key, &file, None).await },
      )
    },
  )?);
  retry.walk(features, &SLACK, places).await
}

/// The catch-up of one reopened session's listened places, threads and channels. A session that listens to no Slack
/// place does nothing. A place whose read fails is logged and the others still catch up. `request_id` is the request the
/// reopen ran under: a mention's names the message that mentioned the bot, which the catch-up then stores as the mention
/// it is.
pub async fn catch_up_session(
  handles: &Arc<Handles>,
  session_id: &str,
  request_id: &str,
) -> anyhow::Result<()> {
  let features = &handles.features;
  let home = arrival::home_of(features)?;
  let places = places_of(&home, &SLACK, session_id)?;
  if places.is_empty() {
    return Ok(());
  }
  let adapter: Arc<dyn ThreadAdapter> =
    Arc::new(SlackThreadAdapter::lazy(Arc::clone(&handles.features)));
  let mention_id = reopen::mention_request_message(PLATFORM, request_id);
  for place in places {
    let caught = if place.origin.is_some() {
      backfill::catch_up_reopened_place(&adapter, handles, session_id, &place, mention_id).await
    } else {
      match SlackClient::from_features(features) {
        Ok(client) => {
          catch_up_channel(&client, &adapter, handles, &place.key, &place.file, mention_id).await
        }
        Err(error) => Err(error.into()),
      }
    };
    if let Err(error) = caught {
      backfill::log_reopen_failure(&SLACK, session_id, &place.key, &error);
    }
  }
  Ok(())
}

/// The catch-up of one channel listener. Its top-level posts after the read point land, and every thread the window
/// covers catches up from its own read point (`catch_up::catch_up_threads`). `mention_id` is the id of the message a
/// reopen's mention request names. Returns the count of messages landed.
async fn catch_up_channel(
  client: &SlackClient,
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  key: &str,
  file: &ListenerFile,
  mention_id: Option<&str>,
) -> Result<usize, ThreadReplyError> {
  let features = &handles.features;
  if !catch_up::takes_catch_up(features, &SLACK, key, file).await? {
    return Ok(0);
  }
  let parts = split_key(key, 2).ok_or_else(|| {
    ThreadReplyError::failure(format!("the Slack channel listener key {key} names no channel"))
  })?;
  let (team_id, channel_id) = (parts[0], parts[1]);
  let window_start = catch_up::window_start(clock::now_millis());
  let top_point = file.read_points.get("").cloned();
  let oldest = format!("{}.000000", catch_up::floor_millis(&SLACK, file, window_start) / 1000);
  let mut history =
    client.get_channel_history(channel_id, &oldest).await.map_err(ThreadReplyError::failure)?;
  history.sort_by(|a, b| {
    let a = a.get("ts").and_then(Value::as_str).unwrap_or_default();
    let b = b.get("ts").and_then(Value::as_str).unwrap_or_default();
    SLACK.id_key.key(a).cmp(&SLACK.id_key.key(b))
  });
  let mut landed = 0;
  let mut threads = BTreeSet::new();
  for post in &history {
    let ts = required_text(post, "ts")?;
    if top_point.as_deref().is_none_or(|point| arrival::id_after(&SLACK, ts, point))
      && is_new_message(post)
    {
      let origin = json!({"team_id": team_id, "channel_id": channel_id, (STORED_THREAD_TS): ts});
      if backfill::accept_arrival(
        adapter,
        handles,
        &origin,
        &thread_message(post, handles)?,
        mention_id,
      )
      .await?
      .is_some()
      {
        landed += 1;
      }
    }
    let newest_reply = post
      .get("latest_reply")
      .and_then(Value::as_str)
      .and_then(|reply| SLACK.id_key.epoch_millis(reply));
    let replied = post.get("reply_count").and_then(Value::as_u64).unwrap_or(0) > 0;
    if replied && newest_reply.is_some_and(|reply| reply >= window_start) {
      threads.insert(ts.to_string());
    }
  }
  let threads_landed = catch_up::catch_up_threads(
    adapter,
    handles,
    key,
    file,
    threads,
    |thread| json!({"team_id": team_id, "channel_id": channel_id, (STORED_THREAD_TS): thread}),
    mention_id,
  )
  .await?;
  Ok(landed + threads_landed)
}

pub(super) fn required_text<'a>(
  event: &'a Value,
  field: &str,
) -> Result<&'a str, ThreadReplyError> {
  event
    .get(field)
    .and_then(Value::as_str)
    .ok_or_else(|| ThreadReplyError::failure(format!("Slack event has no string {field}")))
}

pub(super) fn truthy_text(value: Option<&Value>) -> Option<&str> {
  value.and_then(Value::as_str).filter(|text| !text.is_empty())
}
