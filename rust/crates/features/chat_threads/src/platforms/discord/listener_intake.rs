//! The Discord intake of listened places: the gateway messages that reach a listened channel or thread, the `@` that a
//! listened place takes, and the catch-up of a channel's listener on connect and on reopen. The decision, the store, the
//! batch wake and the read points are the chat-threads listener's; this module reads Discord's messages and channels.
//!
//! A message's place is its channel. A message in a thread belongs to the thread's listener, else to its parent
//! channel's; a top-level message of a channel is keyed by its own id, which is the id of the thread a reply to it would
//! start. A thread's id is the id of the message that started it.

use std::collections::BTreeSet;
use std::sync::Arc;

use crate::listener::arrival;
use crate::listener::backfill;
use crate::listener::catch_up;
use crate::listener::catch_up_retry::{self, CatchUpRetry};
use crate::listener::clock;
use crate::listener::live;
use crate::listener::mention;
use crate::listener::operator_dm as dm_flow;
use crate::listener::operator_dm_unreceived::answer_unreceived;
use crate::listener::own_thread;
use crate::listener::place::split_key;
use crate::listener::reopen;
use crate::listener::session_place::{HeldPlace, places_of};
use crate::listener::skip_log::{self, Refusal};
use crate::thread_base::{ThreadAdapter, ThreadReplyError};
use crate::thread_entry::{IdOrdering, ThreadMessage};
use anyhow::Context;
use charliebot_services::FeatureContext;
use charliebot_session_api::Handles;
use charliebot_store::listener_files::{self, ListenerFile};
use serde_json::{Value, json};

use crate::platforms::discord::discord_client::{DiscordClient, Message, User, is_thread_kind};
use crate::platforms::discord::operator_dm::{self, REPLIES_TO};
use crate::platforms::discord::origin_keys::{CHANNEL_ID, GUILD_ID, PARENT_CHANNEL_ID, THREAD_ID};
use crate::platforms::discord::thread_contract::DISCORD;

/// The message types a listened place takes: a default message and a reply (Discord's `type` 0 and 19).
const NEW_MESSAGE_KINDS: [i64; 2] = [0, 19];

/// The message as the listener reads it: its id, its author, its text, and the bot or webhook marker a bot post carries.
/// A channel message's read is the same shape as a gateway message's.
pub fn thread_message(message: &Message) -> ThreadMessage {
  ThreadMessage {
    author_name: Some(display_name(&message.author)),
    id: message.id.clone(),
    user: Some(message.author.id.clone()),
    text: message.content.clone().unwrap_or_default(),
    created_at: Some(message.timestamp.clone()),
    metadata: operator_dm::reply_target_of(message).map(|target| json!({REPLIES_TO: target})),
    bot_id: (message.author.bot || message.webhook_id.is_some()).then(|| message.author.id.clone()),
  }
}

/// The name a Discord user goes by: its display name (`global_name`), else its username.
pub fn display_name(user: &User) -> String {
  user.global_name.clone().filter(|name| !name.is_empty()).unwrap_or_else(|| user.username.clone())
}

/// Whether a message carries one of the types a listened place takes.
pub(crate) fn is_new_message(message: &Message) -> bool {
  message.kind.is_some_and(|kind| NEW_MESSAGE_KINDS.contains(&kind))
}

/// The origin of a message's place. A thread's message belongs to the thread; a channel's message is a top-level post,
/// which starts the thread its own id names.
async fn origin_of_message(
  client: &DiscordClient,
  guild_id: &str,
  channel_id: &str,
  message_id: &str,
) -> anyhow::Result<Value> {
  let channel = client.get_channel(channel_id).await?;
  if is_thread_kind(channel.kind) {
    let parent = channel.parent_id.context("a Discord thread names no parent channel")?;
    let origin = json!({
      (GUILD_ID): guild_id,
      (PARENT_CHANNEL_ID): parent,
      (THREAD_ID): channel_id,
      (CHANNEL_ID): channel_id,
    });
    return Ok(origin);
  }
  let origin = json!({
    (GUILD_ID): guild_id,
    (PARENT_CHANNEL_ID): channel_id,
    (THREAD_ID): message_id,
    (CHANNEL_ID): channel_id,
  });
  Ok(origin)
}

/// The message of a gateway `MESSAGE_CREATE` payload as the listener reads it. The payload's nonce, when the post carried
/// one, is kept under `metadata.nonce`: it is the key a reply's own-post record is found by (`own_post_session`).
fn gateway_message(value: &Value) -> anyhow::Result<ThreadMessage> {
  let message: Message =
    serde_json::from_value(value.clone()).context("the gateway message does not parse")?;
  let mut thread = thread_message(&message);
  if let Some(nonce) = value.get("nonce").and_then(Value::as_str) {
    thread.metadata.get_or_insert_with(|| json!({}))["nonce"] = json!(nonce);
  }
  Ok(thread)
}

/// Whether a gateway message reaches a listened place: the listened place takes it, or an `@` in it is taken as a
/// mention. Returns the session that took the message, or None when no listened place takes it, so the summon path may.
/// A message in a channel or thread nobody listens to costs no read: the check stops at the listener files.
pub async fn accept_gateway_message(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  client: &DiscordClient,
  value: &Value,
  guild_id: &str,
  mentioned: bool,
) -> anyhow::Result<Option<String>> {
  let features = &handles.features;
  let home = arrival::home_of(features)?;
  if listener_files::list_listeners(&home, DISCORD.name)?.is_empty() {
    return Ok(None);
  }
  let message: Message =
    serde_json::from_value(value.clone()).context("the gateway message does not parse")?;
  let channel_id = value
    .get(CHANNEL_ID)
    .and_then(Value::as_str)
    .context("the gateway message names no channel")?;
  if !is_new_message(&message) {
    log_not_new_message(features, channel_id, &message.id)?;
    return Ok(None);
  }
  let origin = origin_of_message(client, guild_id, channel_id, &message.id).await?;
  let thread = gateway_message(value)?;
  if !mentioned {
    return Ok(live::accept_live(adapter, handles, &origin, &thread).await?);
  }
  let Some(target) = own_thread::resolve_mention(adapter, features, &origin, &thread).await? else {
    return Ok(None);
  };
  let taken = mention::take_mention(adapter, handles, &target, &origin, &thread).await?;
  Ok(Some(taken.map_or(target.session_id, |(session_id, _)| session_id)))
}

/// Takes one of the operator's messages in the operator DM: it lands in the session whose place its chain is,
/// reopening an archived one, and otherwise takes the shared no-receiver path. None when the message is from another
/// direct-message channel; else the session that took it.
pub(crate) async fn accept_dm(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  client: &DiscordClient,
  value: &Value,
) -> anyhow::Result<Option<Option<String>>> {
  let field = |name: &str| {
    value
      .get(name)
      .and_then(Value::as_str)
      .with_context(|| format!("the gateway message has no {name}"))
  };
  let channel = field(CHANNEL_ID)?;
  if !adapter.is_operator_dm(&operator_dm::origin(channel, field("id")?)).await? {
    return Ok(None);
  }
  let message: Message =
    serde_json::from_value(value.clone()).context("the gateway message does not parse")?;
  let thread = gateway_message(value)?;
  let features = &handles.features;
  let root = operator_dm::root_of(client, features, channel, &message)
    .await
    .context("resolve the place of a Discord direct message")?;
  let origin = operator_dm::origin(channel, &root);
  let Some(target) = arrival::resolve(features, &DISCORD, &origin)? else {
    return Ok(Some(answer_unreceived(adapter, handles, &origin, &thread).await?));
  };
  if dm_flow::takes_reopen(adapter, features, &target, &origin, &thread).await? {
    return Ok(Some(dm_flow::land_reopened(adapter, handles, &target, &origin, &thread).await?));
  }
  Ok(Some(backfill::accept_arrival(adapter, handles, &origin, &thread, None).await?))
}

/// Log the refusal of a gateway message that is not a new message, at the listened place its channel names: the
/// channel, or the thread the channel is. A place nobody listens to logs nothing.
fn log_not_new_message(
  features: &FeatureContext,
  channel_id: &str,
  message_id: &str,
) -> anyhow::Result<()> {
  let home = arrival::home_of(features)?;
  if let Some((place, file)) = skip_log::listened_place_naming(&home, &DISCORD, channel_id)? {
    skip_log::log(&DISCORD, &file.session_id, &place, message_id, Refusal::NotNewMessage);
  }
  Ok(())
}

/// Connect-time catch-up of every listened place of Discord: the thread listeners through `backfill`, then each channel
/// listener through its history. Returns the count of places that landed messages. `adapter` reads through `client`.
pub async fn backfill_on_connect(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  client: &DiscordClient,
  retry: &mut CatchUpRetry,
) -> Result<usize, ThreadReplyError> {
  let features = &handles.features;
  let mut places = backfill::thread_places(adapter, handles)?;
  let (client, adapter, shared) = (client.clone(), Arc::clone(adapter), Arc::clone(handles));
  places.extend(catch_up_retry::channel_places(
    features,
    &DISCORD,
    catch_up::channel_listeners(features, &DISCORD)?,
    move |key, file| {
      let (client, adapter, handles) = (client.clone(), Arc::clone(&adapter), Arc::clone(&shared));
      Box::pin(
        async move { catch_up_channel(&client, &adapter, &handles, &key, &file, None).await },
      )
    },
  )?);
  retry.walk(features, &DISCORD, places).await
}

/// The Discord places a session listens to; empty when it listens to none. A reopen reads them before it builds a
/// client, so a session with no place needs no bot token.
pub fn session_places(
  features: &FeatureContext,
  session_id: &str,
) -> anyhow::Result<Vec<HeldPlace>> {
  let home = arrival::home_of(features)?;
  places_of(&home, &DISCORD, session_id)
}

/// The catch-up of one reopened session's listened Discord places, threads and channels, as `session_places` found them.
/// `adapter` reads through `client`. A place whose read fails is logged and the others still catch up. `request_id` is
/// the request the reopen ran under: a mention's names the message that mentioned the bot, which the catch-up then
/// stores as the mention it is.
pub async fn catch_up_session(
  adapter: &Arc<dyn ThreadAdapter>,
  client: &DiscordClient,
  handles: &Arc<Handles>,
  session_id: &str,
  request_id: &str,
  places: Vec<HeldPlace>,
) -> anyhow::Result<()> {
  let mention_id = reopen::mention_request_message(DISCORD.name, request_id);
  for place in places {
    let caught = if place.origin.is_some() {
      backfill::catch_up_reopened_place(adapter, handles, session_id, &place, mention_id).await
    } else {
      catch_up_channel(client, adapter, handles, &place.key, &place.file, mention_id).await
    };
    if let Err(error) = caught {
      backfill::log_reopen_failure(&DISCORD, session_id, &place.key, &error);
    }
  }
  Ok(())
}

/// The catch-up of one channel listener. The channel's top-level posts after its read point land, and every thread the
/// window covers catches up from its own read point (`catch_up::catch_up_threads`). `mention_id` is the id of the
/// message a reopen's mention request names. Returns the count of messages landed.
async fn catch_up_channel(
  client: &DiscordClient,
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  key: &str,
  file: &ListenerFile,
  mention_id: Option<&str>,
) -> Result<usize, ThreadReplyError> {
  let features = &handles.features;
  if !catch_up::takes_catch_up(features, &DISCORD, key, file).await? {
    return Ok(0);
  }
  let parts = split_key(key, 2).ok_or_else(|| {
    ThreadReplyError::failure(format!("the Discord channel listener key {key} names no channel"))
  })?;
  let (guild_id, channel_id) = (parts[0], parts[1]);
  let window_start = catch_up::window_start(clock::now_millis());
  let top_point = file.read_points.get("").cloned();
  let floor_millis = catch_up::floor_millis(&DISCORD, file, window_start);
  let history = client
    .messages_after(channel_id, &IdOrdering::snowflake_at(floor_millis))
    .await
    .map_err(ThreadReplyError::failure)?;
  let mut landed = 0;
  let mut threads = BTreeSet::new();
  for post in &history {
    if top_point.as_deref().is_none_or(|point| arrival::id_after(&DISCORD, &post.id, point))
      && is_new_message(post)
    {
      let origin = json!({
        (GUILD_ID): guild_id,
        (PARENT_CHANNEL_ID): channel_id,
        (THREAD_ID): post.id,
        (CHANNEL_ID): channel_id,
      });
      if backfill::accept_arrival(adapter, handles, &origin, &thread_message(post), mention_id)
        .await?
        .is_some()
      {
        landed += 1;
      }
    }
    if let Some(started) = &post.thread {
      let newest =
        started.last_message_id.as_deref().and_then(|id| DISCORD.id_key.epoch_millis(id));
      if newest.is_some_and(|newest| newest >= window_start) {
        threads.insert(started.id.clone());
      }
    }
  }
  let threads_landed = catch_up::catch_up_threads(
    adapter,
    handles,
    key,
    file,
    threads,
    |thread| {
      json!({
        (GUILD_ID): guild_id,
        (PARENT_CHANNEL_ID): channel_id,
        (THREAD_ID): thread,
        (CHANNEL_ID): thread,
      })
    },
    mention_id,
  )
  .await?;
  Ok(landed + threads_landed)
}

#[cfg(test)]
mod tests {
  use serde_json::{Value, json};

  use super::{is_new_message, thread_message};
  use crate::platforms::discord::discord_client::Message;

  fn message_by(author: Value) -> Message {
    serde_json::from_value(json!({
      "id": "900000000000000003",
      "author": author,
      "timestamp": "2026-12-11T00:00:00Z",
      "type": 0,
    }))
    .unwrap()
  }

  #[test]
  fn a_discord_author_is_named_by_its_display_name_else_its_username() {
    let named = message_by(json!({
      "id": "700000000000000002", "username": "synthetic_user", "global_name": "Synthetic Person",
    }));
    let unset = message_by(json!({"id": "700000000000000002", "username": "synthetic_user"}));
    let empty = message_by(json!({
      "id": "700000000000000002", "username": "synthetic_user", "global_name": "",
    }));
    let names = [&named, &unset, &empty].map(|message| thread_message(message).author_name);
    assert_eq!(
      names,
      [
        Some("Synthetic Person".to_string()),
        Some("synthetic_user".to_string()),
        Some("synthetic_user".to_string()),
      ]
    );
  }

  #[test]
  fn a_discord_bot_post_is_named_by_its_username_and_marked_with_its_bot_id() {
    let bot =
      message_by(json!({"id": "700000000000000003", "username": "build_hook", "bot": true}));
    let message = thread_message(&bot);
    assert_eq!(message.author_name.as_deref(), Some("build_hook"));
    assert_eq!(message.bot_id.as_deref(), Some("700000000000000003"));
  }

  #[test]
  fn a_listened_thread_takes_only_default_messages_and_replies() {
    for kind in [0, 19] {
      let message: Message = serde_json::from_value(json!({
        "id": "900000000000000001",
        "author": {"id": "700000000000000001", "username": "tester"},
        "timestamp": "2026-12-11T00:00:00Z",
        "type": kind,
      }))
      .unwrap();
      assert!(is_new_message(&message), "message type {kind}");
    }

    let message: Message = serde_json::from_value(json!({
      "id": "900000000000000002",
      "author": {"id": "700000000000000001", "username": "tester"},
      "timestamp": "2026-12-11T00:00:00Z",
      "type": 7,
    }))
    .unwrap();
    assert!(!is_new_message(&message));
  }
}
