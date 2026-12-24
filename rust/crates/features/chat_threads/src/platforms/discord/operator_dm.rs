//! The operator's direct-message place on Discord. A Discord DM has no threads, so a place is a chain of replies: its
//! root is a top-level message of the DM, and a message belongs to the chain when it replies to a message of the chain,
//! or is a post of the place's session that no other chain holds (`assign_chains`). The place's origin is the ordinary Discord one with the fixed
//! guild word `DM_GUILD`, the DM channel as parent channel and the root message id as thread id, so its listener key is
//! `dm-<DM channel>-<root>`.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};
use charliebot_core::config::CharlieBotConfig;
use charliebot_services::FeatureContext;
use charliebot_store::listener_files;
use serde_json::{Value, json};

use crate::listener::arrival;
use crate::listener::own_post;
use crate::listener::place::split_key;
use crate::listener::post_heirs;
use crate::platforms::discord::config::{DiscordConfig, NAME};
use crate::platforms::discord::discord_client::{
  DiscordClient, Message, discord_failure, is_not_found, snowflake_key,
};
use crate::platforms::discord::metadata::DiscordOrigin;
use crate::platforms::discord::origin_keys::{GUILD_ID, PARENT_CHANNEL_ID, THREAD_ID};
use crate::platforms::discord::thread_contract::DISCORD;
use crate::thread_base::{OperatorDm, ThreadReplyError};
use crate::thread_message::ThreadMessage;

/// The word a DM origin carries in the guild position. A guild id is a number, so the two never collide.
pub(crate) const DM_GUILD: &str = "dm";

/// The key of a message's metadata that names the message it replies to.
pub(crate) const REPLIES_TO: &str = "replies_to";

/// Discord's `type` of a reply. Other types may carry a `message_reference` that is no reply (a forward, a pin notice).
const REPLY_KIND: i64 = 19;

/// The most messages one walk up a reply chain reads. A session's post ends the walk, so only a run of the operator's
/// replies to their own messages gets this long.
const MAX_CHAIN_READS: usize = 32;

/// The operator a direct message goes to: the first of `discord.allowed_users`. None when the map is empty.
pub(crate) fn operator(config: &CharlieBotConfig) -> Option<&str> {
  config.section::<DiscordConfig>(NAME).allowed_users.keys().next().map(String::as_str)
}

/// Whether an origin or address names a direct-message place.
pub(crate) fn is_dm(address: &Value) -> bool {
  address.get(GUILD_ID).and_then(Value::as_str) == Some(DM_GUILD)
}

/// The stored origin of the place whose root message is `root` in the DM channel `channel`.
pub(crate) fn origin(channel: &str, root: &str) -> Value {
  json!({(GUILD_ID): DM_GUILD, (PARENT_CHANNEL_ID): channel, (THREAD_ID): root})
}

/// The channel a stored origin posts into when it names none: a server thread is its own channel, while a DM's thread
/// id is a message of its parent channel.
pub(crate) fn default_channel<'a>(address: &Value, origin: &'a DiscordOrigin) -> &'a str {
  if is_dm(address) { &origin.parent_channel_id } else { &origin.thread_id }
}

/// The id of the message `message` replies to, or None when it is no reply.
pub(crate) fn reply_target_of(message: &Message) -> Option<&str> {
  if message.kind != Some(REPLY_KIND) {
    return None;
  }
  message.message_reference.as_ref()?.message_id.as_deref()
}

/// The roots of the listened DM places in `channel` that `session` or its elone successors hold.
fn session_roots(
  features: &FeatureContext,
  session: &str,
  channel: &str,
) -> Result<HashSet<String>> {
  let home = arrival::home_of(features)?;
  let mut places = Vec::new();
  for heir in post_heirs::heirs(features, session)? {
    places.extend(listener_files::listeners_of_session(&home, DISCORD.name, &heir)?);
  }
  Ok(
    places
      .into_iter()
      .filter_map(|(key, _)| {
        split_key(&key, 3)
          .and_then(|parts| (parts[0] == DM_GUILD && parts[1] == channel).then(|| parts[2].into()))
      })
      .collect(),
  )
}

/// The newest of `roots` that is not newer than the message `id`.
fn newest_root_at<'a>(roots: &[&'a String], id: &str) -> Option<&'a String> {
  roots
    .iter()
    .copied()
    .filter(|root| snowflake_key(root) <= snowflake_key(id))
    .max_by_key(|root| snowflake_key(root))
}

/// The chain root of each message of `messages` (oldest first) that belongs to a chain of `roots`, the places `session`
/// holds in the channel. A reply belongs to the chain of the message it replies to. A post of the session, or of a
/// source it succeeded by elone, belongs to its chain also when it replies to none, or when its replies lead up to a
/// gone message: to the one root old enough to hold it. When a gone message leaves two roots that could, the post
/// belongs to neither.
fn assign_chains(
  features: &FeatureContext,
  session: Option<&str>,
  roots: &HashSet<String>,
  messages: &[Message],
) -> Result<HashMap<String, String>> {
  let mut assigned: HashMap<String, String> =
    roots.iter().map(|root| (root.clone(), root.clone())).collect();
  let present: HashSet<&str> = messages.iter().map(|message| message.id.as_str()).collect();
  let ordered: Vec<&String> = roots.iter().collect();
  // Each message of no chain whose replies lead up to a gone message, with that message's id.
  let mut orphaned: HashMap<&str, &str> = HashMap::new();
  for message in messages {
    if roots.contains(&message.id) {
      continue;
    }
    let target = reply_target_of(message);
    let mut root = target.and_then(|target| assigned.get(target).cloned());
    let gone = match target {
      Some(target) if present.contains(target) => orphaned.get(target).copied(),
      target => target,
    };
    if root.is_none()
      && (target.is_none() || gone.is_some())
      && message.author.bot
      && let Some(session) = session
      && let Some(poster) = own_post::posted_session(features, &DISCORD, &message.id)?
      && post_heirs::is_own(features, &poster, session)?
    {
      let anchor = gone.unwrap_or(&message.id);
      let older = ordered.iter().filter(|root| snowflake_key(root) <= snowflake_key(anchor));
      if target.is_none() || older.count() == 1 {
        root = newest_root_at(&ordered, anchor).cloned();
      }
    }
    if let Some(root) = root {
      assigned.insert(message.id.clone(), root);
    } else if let Some(gone) = gone {
      orphaned.insert(&message.id, gone);
    }
  }
  Ok(assigned)
}

/// The root of the place that holds `session`'s post `post` in `channel`, or None when no place of the session does.
/// A session with one place old enough to hold the post costs no read. With several, the channel is read from the
/// oldest of them and the chains are told apart by their replies.
async fn place_root_holding(
  client: &DiscordClient,
  features: &FeatureContext,
  session: &str,
  channel: &str,
  post: &str,
) -> Result<Option<String>> {
  let roots = session_roots(features, session, channel)?;
  if roots.contains(post) {
    return Ok(Some(post.to_string()));
  }
  let mut older: Vec<&String> =
    roots.iter().filter(|root| snowflake_key(root) <= snowflake_key(post)).collect();
  older.sort_by_key(|root| snowflake_key(root));
  match older.as_slice() {
    [] => Ok(None),
    [only] => Ok(Some((*only).clone())),
    [oldest, ..] => {
      let messages = client
        .messages_after(channel, oldest)
        .await
        .context("read the Discord direct message to tell its chains apart")?;
      // The places are with the last successor, which counts every earlier poster's posts as its own.
      let holder = post_heirs::heirs(features, session)?.pop();
      Ok(assign_chains(features, holder.as_deref(), &roots, &messages)?.remove(post))
    }
  }
}

/// The root of the place `message` belongs to. The walk follows the references upward and ends at a session's post
/// that a listened place holds, else at a message that replies to nothing or to a missing message. That last message
/// heads a chain no place may hold, which the no-receiver path judges. A cycle or a walk past `MAX_CHAIN_READS` names
/// `message` itself. A failed read is an error, so it is never answered as "no session received this".
pub(crate) async fn root_of(
  client: &DiscordClient,
  features: &FeatureContext,
  channel: &str,
  message: &Message,
) -> Result<String> {
  let mut current = message.clone();
  let mut seen = HashSet::from([current.id.clone()]);
  loop {
    if current.author.bot
      && let Some(session) = own_post::posted_session(features, &DISCORD, &current.id)?
      && let Some(root) =
        place_root_holding(client, features, &session, channel, &current.id).await?
    {
      return Ok(root);
    }
    let Some(parent) = reply_target_of(&current) else {
      return Ok(current.id);
    };
    if !seen.insert(parent.to_string()) || seen.len() > MAX_CHAIN_READS {
      tracing::warn!(event = "discord_dm_chain_unresolved", channel, message = %message.id);
      return Ok(message.id.clone());
    }
    current = match client.get_message(channel, parent).await {
      Ok(parent) => parent,
      Err(error) if is_not_found(&error) => return Ok(current.id),
      Err(error) => return Err(error.context("read up a Discord direct-message reply chain")),
    };
  }
}

/// The messages of the chain whose root is `root`, oldest first. A deleted root is left out.
pub(crate) async fn chain(
  client: &DiscordClient,
  features: &FeatureContext,
  channel: &str,
  root: &str,
) -> Result<Vec<Message>> {
  let home = arrival::home_of(features)?;
  let key = format!("{DM_GUILD}-{channel}-{root}");
  let session =
    listener_files::read_listener(&home, DISCORD.name, &key)?.map(|file| file.session_id);
  let mut roots = match &session {
    Some(session) => session_roots(features, session, channel)?,
    None => HashSet::new(),
  };
  roots.insert(root.to_string());
  let mut chain = Vec::new();
  match client.get_message(channel, root).await {
    Ok(message) => chain.push(message),
    Err(error) if is_not_found(&error) => {}
    Err(error) => return Err(error),
  }
  // A chain's messages follow its root, so the read starts there; a newer chain of the session is read along.
  let messages = client.messages_after(channel, root).await?;
  let assigned = assign_chains(features, session.as_deref(), &roots, &messages)?;
  chain.extend(
    messages
      .into_iter()
      .filter(|message| assigned.get(&message.id).is_some_and(|held| held == root)),
  );
  Ok(chain)
}

/// The id a new post into the chain replies to: the newest message a person wrote in it, else its root.
pub(crate) async fn answered_in(
  client: &DiscordClient,
  features: &FeatureContext,
  channel: &str,
  root: &str,
) -> Result<String> {
  let chain = chain(client, features, channel, root).await?;
  Ok(
    chain
      .iter()
      .rev()
      .find(|message| !message.author.bot)
      .map_or_else(|| root.to_string(), |message| message.id.clone()),
  )
}

/// The operator and the direct-message channel with them. None when the config names no operator. A failed open is
/// an error carrying Discord's answer.
async fn operator_channel(
  client: &DiscordClient,
  features: &FeatureContext,
) -> Result<Option<(String, String)>, ThreadReplyError> {
  let config = features.config.get().map_err(ThreadReplyError::failure)?;
  let Some(user) = operator(&config) else {
    return Ok(None);
  };
  let channel = client.create_dm(user).await.map_err(discord_failure)?.id;
  Ok(Some((user.to_string(), channel)))
}

/// Whether `address` names the place of the operator's own DM. Only a DM address costs a call.
pub(crate) async fn is_operator_place(
  client: &DiscordClient,
  features: &FeatureContext,
  address: &Value,
) -> Result<bool, ThreadReplyError> {
  if !is_dm(address) {
    return Ok(false);
  }
  let channel = address.get(PARENT_CHANNEL_ID).and_then(Value::as_str);
  Ok(operator_channel(client, features).await?.is_some_and(|(_, dm)| Some(dm.as_str()) == channel))
}

/// Posts `text` as a new root in the operator's DM and records it as `session_id`'s post.
pub(crate) async fn open(
  client: &DiscordClient,
  features: &FeatureContext,
  text: &str,
  post_key: &str,
  session_id: &str,
) -> Result<OperatorDm, ThreadReplyError> {
  let Some((user, channel)) = operator_channel(client, features).await? else {
    return Err(ThreadReplyError::failure(
      "discord.allowed_users names no operator to direct-message",
    ));
  };
  let created = client
    .create_direct_message(&channel, text, post_key, None, &user)
    .await
    .map_err(discord_failure)?;
  let root_id = created["id"]
    .as_str()
    .ok_or_else(|| ThreadReplyError::failure("the Discord direct-message post names no id"))?
    .to_string();
  own_post::record_post(features, &DISCORD, &root_id, session_id).await?;
  Ok(OperatorDm { origin: origin(&channel, &root_id), root_id })
}

/// Posts `text` into the chain `address` names, as a reply to the message it answers, and records it as
/// `session_id`'s post.
pub(crate) async fn post(
  client: &DiscordClient,
  features: &FeatureContext,
  address: &Value,
  text: &str,
  post_key: &str,
  session_id: &str,
) -> Result<()> {
  let field = |name: &str| {
    address
      .get(name)
      .and_then(Value::as_str)
      .with_context(|| format!("the DM address names no {name}"))
  };
  let (channel, root) = (field(PARENT_CHANNEL_ID)?, field(THREAD_ID)?);
  let config = features.config.get()?;
  let user = operator(&config).context("discord.allowed_users names no operator")?;
  let answered = answered_in(client, features, channel, root).await?;
  let created =
    client.create_direct_message(channel, text, post_key, Some(&answered), user).await?;
  let posted = created["id"].as_str().context("the created Discord message names no id")?;
  own_post::record_post(features, &DISCORD, posted, session_id).await?;
  Ok(())
}

/// The messages of the thread `origin` names, oldest first: a DM place's reply chain, else the thread's listing.
pub(crate) async fn listing(
  client: &DiscordClient,
  features: &FeatureContext,
  origin: &Value,
) -> Result<Vec<Message>> {
  let field = |name: &str| {
    origin.get(name).and_then(Value::as_str).with_context(|| format!("the origin names no {name}"))
  };
  if is_dm(origin) {
    return chain(client, features, field(PARENT_CHANNEL_ID)?, field(THREAD_ID)?).await;
  }
  client.all_messages(field(THREAD_ID)?).await
}

/// The messages of `thread` among which an already made post is looked for. A DM chain holds the answers to several
/// messages, so only those replying to its newest person's message count.
pub(crate) fn candidate_posts<'a>(
  address: &Value,
  thread: &'a [ThreadMessage],
) -> impl Iterator<Item = &'a ThreadMessage> {
  let answered = is_dm(address)
    .then(|| thread.iter().rev().find(|message| message.bot_id.is_none()))
    .flatten()
    .map(|message| message.id.as_str());
  thread.iter().filter(move |message| {
    let replies_to = message.metadata.as_ref().and_then(|data| data[REPLIES_TO].as_str());
    answered.is_none() || replies_to == answered
  })
}
