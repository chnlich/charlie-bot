//! The Discord intake of listened places: the gateway messages that reach a listened channel or thread, the `@` that a
//! listened place takes, and the catch-up of a channel's listener on connect and on reopen. The decision, the store, the
//! batch wake and the read points are the chat-threads listener's; this module reads Discord's messages and channels.
//!
//! A message's place is its channel. A message in a thread belongs to the thread's listener, else to its parent
//! channel's; a top-level message of a channel is keyed by its own id, which is the id of the thread a reply to it would
//! start. A thread's id is the id of the message that started it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use anyhow::Context;
use charliebot_chat_threads::listener::arrival;
use charliebot_chat_threads::listener::backfill::{self, BACKFILL_WINDOW_MILLIS};
use charliebot_chat_threads::listener::mention;
use charliebot_chat_threads::listener::place::split_key;
use charliebot_chat_threads::thread_base::{ThreadAdapter, ThreadReplyError, archived_for_follow};
use charliebot_chat_threads::thread_entry::{IdOrdering, ThreadMessage};
use charliebot_registry::FeatureContext;
use charliebot_store::listener_files::{self, ListenerFile};
use charliebot_store::metadata::UtcDateTime;
use serde_json::{Value, json};

use crate::config::DiscordConfig;
use crate::discord_client::{DiscordClient, Message, is_thread_kind};
use crate::thread_contract::DISCORD;

/// The message types a listened place takes: a default message and a reply (Discord's `type` 0 and 19).
const NEW_MESSAGE_KINDS: [i64; 2] = [0, 19];

/// Whether a message counts for the thread: a human's plain message or reply, from an account in `allowed_users`
/// (`eligible_message`). The listener intake and the readback apply the same rule.
pub fn eligible_message(message: &Message, allowed_users: &BTreeMap<String, String>) -> bool {
  !message.author.bot
    && message.webhook_id.is_none()
    && matches!(message.kind, Some(0 | 19))
    && allowed_users.contains_key(&message.author.id)
}

/// The message as the listener reads it: its id, its author, its text, and the bot or webhook marker a bot post carries.
/// `eligible` is the roster's view of the author. A channel message's read is the same shape as a gateway message's.
pub fn thread_message(message: &Message, eligible: bool) -> ThreadMessage {
  ThreadMessage {
    id: message.id.clone(),
    user: Some(message.author.id.clone()),
    text: message.content.clone().unwrap_or_default(),
    created_at: Some(message.timestamp.clone()),
    metadata: None,
    bot_id: (message.author.bot || message.webhook_id.is_some()).then(|| message.author.id.clone()),
    eligible,
  }
}

/// Whether a message carries one of the types a listened place takes.
fn is_new_message(message: &Message) -> bool {
  message.kind.is_some_and(|kind| NEW_MESSAGE_KINDS.contains(&kind))
}

/// The origin of a message's place and whether the message is a reply in a thread. A thread's message belongs to the
/// thread; a channel's message is a top-level post, keyed by its own id.
async fn origin_of_message(
  client: &DiscordClient,
  guild_id: &str,
  channel_id: &str,
  message_id: &str,
) -> anyhow::Result<(Value, bool)> {
  let channel = client.get_channel(channel_id).await?;
  if is_thread_kind(channel.kind) {
    let parent = channel.parent_id.context("a Discord thread names no parent channel")?;
    let origin = json!({
      "guild_id": guild_id,
      "parent_channel_id": parent,
      "thread_id": channel_id,
      "channel_id": channel_id,
    });
    return Ok((origin, true));
  }
  let origin = json!({
    "guild_id": guild_id,
    "parent_channel_id": channel_id,
    "thread_id": message_id,
    "channel_id": channel_id,
  });
  Ok((origin, false))
}

/// The message of a gateway `MESSAGE_CREATE` payload as the listener reads it. The payload's nonce, when the post carried
/// one, is kept under `metadata.nonce`: it is the key a reply's own-post record is found by (`own_post_session`).
fn gateway_message(value: &Value, eligible: bool) -> anyhow::Result<ThreadMessage> {
  let message: Message = serde_json::from_value(value.clone()).context("the gateway message does not parse")?;
  let mut thread = thread_message(&message, eligible);
  if let Some(nonce) = value.get("nonce").and_then(Value::as_str) {
    thread.metadata = Some(json!({"nonce": nonce}));
  }
  Ok(thread)
}

/// Whether a gateway message reaches a listened place: the listened place takes it, or an `@` in it is taken as a
/// mention. Returns the session that took the message, or None when no listened place takes it, so the summon path may.
/// A message in a channel or thread nobody listens to costs no read: the check stops at the listener files.
pub async fn accept_gateway_message(
  adapter: &Arc<dyn ThreadAdapter>,
  features: &Arc<FeatureContext>,
  client: &DiscordClient,
  value: &Value,
  guild_id: &str,
  mentioned: bool,
) -> anyhow::Result<Option<String>> {
  let home = arrival::home_of(features)?;
  if listener_files::list_listeners(&home, DISCORD.name)?.is_empty() {
    return Ok(None);
  }
  let message: Message = serde_json::from_value(value.clone()).context("the gateway message does not parse")?;
  if !is_new_message(&message) {
    return Ok(None);
  }
  let channel_id = value.get("channel_id").and_then(Value::as_str).context("the gateway message names no channel")?;
  let (origin, is_reply) = origin_of_message(client, guild_id, channel_id, &message.id).await?;
  let config = features.config.get()?;
  let allowed_users = &config.section::<DiscordConfig>("discord").allowed_users;
  let eligible = eligible_message(&message, allowed_users);
  let thread = gateway_message(value, eligible)?;
  if !mentioned {
    return Ok(backfill::accept_arrival(adapter, features, &origin, is_reply, &thread).await?);
  }
  let Some(target) = arrival::resolve(features, &DISCORD, &origin, is_reply)? else {
    return Ok(None);
  };
  let gated = backfill::gated_target(features, &DISCORD, &target, &origin).await?;
  if gated && !eligible {
    return Ok(None);
  }
  mention::take_mention(adapter, features, &target, &origin, &thread, eligible).await?;
  Ok(Some(target.session_id))
}

/// Connect-time catch-up of every listened place of Discord: the thread listeners through `backfill`, then each channel
/// listener through its history. Returns the count of places that landed messages. `adapter` reads through `client`.
pub async fn backfill_on_connect(
  adapter: &Arc<dyn ThreadAdapter>,
  features: &Arc<FeatureContext>,
  client: &DiscordClient,
) -> Result<usize, ThreadReplyError> {
  let mut places = backfill::catch_up_listened_threads(adapter, features).await?;
  let home = arrival::home_of(features)?;
  for (key, file) in listener_files::list_listeners(&home, DISCORD.name)? {
    if (DISCORD.listener.origin_of_key)(&key).is_some() {
      continue;
    }
    if catch_up_channel(client, adapter, features, &key, &file).await? > 0 {
      places += 1;
    }
  }
  Ok(places)
}

/// The catch-up of one reopened session's listened Discord place, thread or channel. A session that listens to no
/// Discord place does nothing. `adapter` reads through `client`.
pub async fn catch_up_session(
  adapter: &Arc<dyn ThreadAdapter>,
  client: &DiscordClient,
  features: &Arc<FeatureContext>,
  session_id: &str,
) -> anyhow::Result<()> {
  let home = arrival::home_of(features)?;
  let Some((key, file)) = listener_files::listener_of_session(&home, DISCORD.name, session_id)? else {
    return Ok(());
  };
  if (DISCORD.listener.origin_of_key)(&key).is_some() {
    backfill::catch_up_reopened_thread(adapter, features, session_id).await?;
    return Ok(());
  }
  catch_up_channel(client, adapter, features, &key, &file).await?;
  Ok(())
}

/// The catch-up of one channel listener. The channel's top-level posts after its read point land, and every thread the
/// window covers catches up from its own read point. The window is the last 7 days, widened to the read point when that
/// is older. A thread counts when its newest message is in the window (the starter message's `thread.last_message_id`).
/// Returns the count of messages landed.
async fn catch_up_channel(
  client: &DiscordClient,
  adapter: &Arc<dyn ThreadAdapter>,
  features: &Arc<FeatureContext>,
  key: &str,
  file: &ListenerFile,
) -> Result<usize, ThreadReplyError> {
  let Some(meta) = features.store.get_session(&file.session_id).await? else {
    return Ok(0);
  };
  if archived_for_follow(features, &meta).await? {
    tracing::info!(event = "discord_follow_skipped_archived", session = %file.session_id, place = key);
    return Ok(0);
  }
  let parts = split_key(key, 2)
    .ok_or_else(|| ThreadReplyError::failure(format!("the Discord channel listener key {key} names no channel")))?;
  let (guild_id, channel_id) = (parts[0], parts[1]);
  let config = features.config.get().map_err(ThreadReplyError::failure)?;
  let allowed_users = &config.section::<DiscordConfig>("discord").allowed_users;
  let now_millis = (UtcDateTime::now().into_inner().unix_timestamp_nanos() / 1_000_000) as i64;
  let window_start = now_millis - BACKFILL_WINDOW_MILLIS;
  let top_point = file.read_points.get("").cloned();
  let floor_millis = top_point
    .as_deref()
    .and_then(|point| DISCORD.id_key.epoch_millis(point))
    .map_or(window_start, |point| point.min(window_start));
  let history = client
    .messages_after(channel_id, &IdOrdering::snowflake_at(floor_millis))
    .await
    .map_err(ThreadReplyError::failure)?;
  let mut landed = 0;
  let mut threads = BTreeSet::new();
  for post in &history {
    if top_point.as_deref().is_none_or(|point| arrival::id_after(&DISCORD, &post.id, point)) && is_new_message(post) {
      let origin = json!({
        "guild_id": guild_id,
        "parent_channel_id": channel_id,
        "thread_id": post.id,
        "channel_id": channel_id,
      });
      let eligible = eligible_message(post, allowed_users);
      if backfill::accept_arrival(adapter, features, &origin, false, &thread_message(post, eligible)).await?.is_some() {
        landed += 1;
      }
    }
    if let Some(started) = &post.thread {
      let newest = started.last_message_id.as_deref().and_then(|id| DISCORD.id_key.epoch_millis(id));
      if newest.is_some_and(|newest| newest >= window_start) {
        threads.insert(started.id.clone());
      }
    }
  }
  threads.extend(file.read_points.keys().filter(|point| !point.is_empty()).cloned());
  for thread in threads {
    let origin = json!({
      "guild_id": guild_id,
      "parent_channel_id": channel_id,
      "thread_id": thread,
      "channel_id": thread,
    });
    // A thread with its own listener is that listener's to catch up; only the channel's own threads catch up here.
    let Some(target) = arrival::resolve(features, &DISCORD, &origin, true)? else {
      continue;
    };
    if target.key != key {
      continue;
    }
    landed += backfill::catch_up_target(adapter, features, &target, &origin).await?;
  }
  Ok(landed)
}
