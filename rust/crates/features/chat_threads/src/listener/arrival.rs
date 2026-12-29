//! The arrival of a chat message in the session that listens to its place.
//!
//! A message lands in the listener file of its thread when one exists, else in the file of its channel (`resolve`). The
//! store takes the message under the store's control lock: it checks that the file still names the same session,
//! appends the message as an `agent_message` input, and moves the read point to it (`land`). A thread's read point
//! lives in its file, and every step here holds the place's lock, so the lookup and the store never interleave with a
//! move or a removal of the listener.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use charliebot_core::event_types::{self, SENDER_USER_ID};
use charliebot_core::text_repr::one_line_text;
use charliebot_services::FeatureContext;
use charliebot_store::CompactValue;
use charliebot_store::listener_files::{self, ListenerFile};
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::{ChatEvent, PlaceGuard, control_events};
use charliebot_tasks::session_archive;
use serde_json::{Map, Value, json};

use crate::listener::catch_up_hold;
use crate::listener::place::{ListenerPlace, listener_hook};
use crate::listener::post_heirs;
use crate::listener::sender_role::{BOT_NAME, SENDER_ROLE, SenderRole};
use crate::listener::skip_log::{self, Refusal};
use crate::thread_base::{ThreadAdapter, ThreadPlatform, ThreadReplyError};
use crate::thread_message::ThreadMessage;

/// The profile home the listener files live under.
pub fn home_of(features: &FeatureContext) -> Result<PathBuf, ThreadReplyError> {
  Ok(features.config.get().map_err(ThreadReplyError::failure)?.charliebot_home.clone())
}

/// The listener file key and the read-point key of the thread `origin` names on `platform`.
pub(crate) fn thread_place(
  platform: &ThreadPlatform,
  origin: &Value,
) -> Result<(String, String), ThreadReplyError> {
  let place: &ListenerPlace = &platform.listener;
  let key = (place.key_of)(origin).ok_or_else(|| {
    ThreadReplyError::failure(format!("the {} origin carries no thread key", platform.name))
  })?;
  let thread = (place.thread_of)(origin).ok_or_else(|| {
    ThreadReplyError::failure(format!("the {} origin carries no thread id", platform.name))
  })?;
  Ok((key, thread))
}

/// Take the locks of the two places that may hold the thread `origin` names: the thread's and its channel's.
async fn lock_thread_places(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  origin: &Value,
) -> Result<PlaceGuard, ThreadReplyError> {
  let (key, _) = thread_place(platform, origin)?;
  let channel_key = (platform.listener.channel_key_of)(origin).ok_or_else(|| {
    ThreadReplyError::failure(format!("the {} origin carries no channel key", platform.name))
  })?;
  Ok(
    features
      .store
      .place_locks([(platform.name, key.as_str()), (platform.name, &channel_key)])
      .await,
  )
}

/// Where a message lands: the listener file that receives it and the read-point key it moves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
  /// The session that listens to the place.
  pub session_id: String,
  /// The listener file key: the thread's key for a thread's own listener, the channel's key for a channel's.
  pub key: String,
  /// The read-point key the message moves: the id of the thread the message belongs to. A channel's top-level post
  /// belongs to the thread its own id starts.
  pub read_key: String,
  /// Whether the file is the thread's own listener, rather than its channel's.
  pub thread: bool,
}

/// The listener file that holds the thread `origin` names, read without the store's lock: the thread's own file first,
/// then the channel's. It returns the file with the target it reads as.
pub fn holding_file(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  origin: &Value,
) -> Result<Option<(Target, ListenerFile)>, ThreadReplyError> {
  let home = home_of(features)?;
  let (thread_key, thread) = thread_place(platform, origin)?;
  if let Some(file) = listener_files::read_listener(&home, platform.name, &thread_key)? {
    let target = Target {
      session_id: file.session_id.clone(),
      key: thread_key,
      read_key: thread,
      thread: true,
    };
    return Ok(Some((target, file)));
  }
  let channel_key = (platform.listener.channel_key_of)(origin).ok_or_else(|| {
    ThreadReplyError::failure(format!("the {} origin carries no channel key", platform.name))
  })?;
  let Some(file) = listener_files::read_listener(&home, platform.name, &channel_key)? else {
    return Ok(None);
  };
  let target = Target {
    session_id: file.session_id.clone(),
    key: channel_key,
    read_key: thread,
    thread: false,
  };
  Ok(Some((target, file)))
}

/// The listener a message reaches, read without the store's lock: the thread's file first, then the channel's. Either
/// file moves the message's thread read point, so a channel's thread and a thread's own listener share one rule.
pub fn resolve(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  origin: &Value,
) -> Result<Option<Target>, ThreadReplyError> {
  Ok(holding_file(features, platform, origin)?.map(|(target, _)| target))
}

/// Whether the place that `target` named has moved to another session since. A move changes the file before its source
/// can be archived, so a source seen archived by an elone has lost its places by the time this reads them.
pub fn has_moved(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  origin: &Value,
  target: &Target,
) -> Result<bool, ThreadReplyError> {
  Ok(resolve(features, platform, origin)?.is_some_and(|now| now.session_id != target.session_id))
}

/// The threads of a channel's listener file that hold a taken reply: a read point past the thread's own id. A channel's
/// top-level post keys its own thread at its own id, so a key that still names its root holds no reply for a catch-up
/// to read. The catch-up reads these threads on top of the channel's own window.
pub fn threads_with_taken_replies(file: &ListenerFile) -> Vec<String> {
  file
    .read_points
    .iter()
    .filter(|(thread, point)| !thread.is_empty() && point.as_str() != thread.as_str())
    .map(|(thread, _)| thread.clone())
    .collect()
}

/// The thread target of a thread's own listener file that names `session_id`, or None when that file names another
/// session or no file exists.
pub fn thread_target(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  origin: &Value,
  session_id: &str,
) -> Result<Option<Target>, ThreadReplyError> {
  let (key, thread) = thread_place(platform, origin)?;
  let file = listener_files::read_listener(&home_of(features)?, platform.name, &key)?;
  Ok(file.filter(|file| file.session_id == session_id).map(|file| Target {
    session_id: file.session_id,
    key,
    read_key: thread,
    thread: true,
  }))
}

/// The read point of the thread `origin` names: the newest message id stored into the session that listens to it.
/// None when the thread has no listener file or its read point is unset.
pub fn read_point(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  origin: &Value,
) -> Result<Option<String>, ThreadReplyError> {
  Ok(
    holding_file(features, platform, origin)?
      .and_then(|(target, file)| file.read_points.get(&target.read_key).cloned()),
  )
}

/// The read point of a listener target: its file's read point under the target's read key.
pub fn read_point_of(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  target: &Target,
) -> Result<Option<String>, ThreadReplyError> {
  let file = listener_files::read_listener(&home_of(features)?, platform.name, &target.key)?;
  Ok(file.and_then(|file| file.read_points.get(&target.read_key).cloned()))
}

/// Move the read point of the thread `origin` names to `to`, inside the listener file that holds the thread for
/// `session_id`, when `to` is newer (the ack's write). Returns whether a listener of `session_id` holds the thread. When
/// none does, nothing is written: an ack never creates a listener file, and a thread whose file another session holds
/// keeps that session's read point.
pub async fn advance_read_point(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  origin: &Value,
  session_id: &str,
  to: &str,
) -> Result<bool, ThreadReplyError> {
  let home = home_of(features)?;
  let _places = lock_thread_places(features, platform, origin).await?;
  let _ = holding_file(features, platform, origin);
  let guard = features.store.control_lock().await;
  let Some((target, mut file)) =
    holding_file(features, platform, origin)?.filter(|(_, file)| file.session_id == session_id)
  else {
    return Ok(false);
  };
  if !catch_up_hold::holds_read_points(&home, platform.name, &target.key)
    && file
      .read_points
      .get(&target.read_key)
      .is_none_or(|point| platform.id_key.key(point) < platform.id_key.key(to))
  {
    file.read_points.insert(target.read_key, to.to_string());
    listener_files::write_listener(&home, platform.name, &target.key, &file, &guard)?;
  }
  Ok(true)
}

/// The stored arrival of message `id` in the session's chat log, when the session has taken it.
pub fn stored_arrival(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  session_id: &str,
  id: &str,
) -> Result<Option<ChatEvent>, ThreadReplyError> {
  let events = features.store.load_chat_events_sync(session_id)?;
  Ok(events.into_iter().find(|event| {
    let block = event.get(platform.name);
    block.and_then(|block| block.get("message_id")).and_then(CompactValue::as_str) == Some(id)
  }))
}

/// Whether message id `id` sorts strictly after `point` under the platform's id ordering.
pub fn id_after(platform: &ThreadPlatform, id: &str, point: &str) -> bool {
  platform.id_key.key(id) > platform.id_key.key(point)
}

/// The summon's listener step, under the control lock (`consume_mention`): a thread nobody listens to starts listening
/// in `session_id` at the mention, and a listener of this session moves its read point to the mention when that is
/// newer. A thread that another session listens to keeps that listener; the mention is still answered in this session. A
/// top-level mention that another session's channel listener left to this one moves that listener's read point of the
/// thread, so its catch-up does not take the answered mention as unread.
pub async fn claim_thread_for_mention(
  platform: &ThreadPlatform,
  features: &FeatureContext,
  session_id: &str,
  origin: &Value,
  label: &str,
  mention_id: &str,
) -> Result<(), ThreadReplyError> {
  let (key, thread) = thread_place(platform, origin)?;
  let home = home_of(features)?;
  let _places = lock_thread_places(features, platform, origin).await?;
  let channel_key = (platform.listener.channel_key_of)(origin).ok_or_else(|| {
    ThreadReplyError::failure(format!("the {} origin carries no channel key", platform.name))
  })?;
  let _ = listener_files::read_listener(&home, platform.name, &key);
  let _ = listener_files::read_listener(&home, platform.name, &channel_key);
  let guard = features.store.control_lock().await;
  if platform.id_key.bare(mention_id) == thread
    && let Some(mut channel) = listener_files::read_listener(&home, platform.name, &channel_key)?
    && channel.session_id != session_id
  {
    channel.read_points.insert(thread.clone(), mention_id.to_string());
    listener_files::write_listener(&home, platform.name, &channel_key, &channel, &guard)?;
  }
  let existing = listener_files::read_listener(&home, platform.name, &key)?;
  // A removed listener can leave its place held; the hold keeps a file's read points and never stops a new listener.
  let starts_listening = existing.is_none();
  let mut file = existing.unwrap_or_else(|| ListenerFile {
    session_id: session_id.to_string(),
    label: label.to_string(),
    read_points: Default::default(),
  });
  if file.session_id != session_id {
    return Ok(());
  }
  let advanced = file
    .read_points
    .get(&thread)
    .is_none_or(|point| platform.id_key.key(point) < platform.id_key.key(mention_id));
  let holds = catch_up_hold::holds_read_points(&home, platform.name, &key);
  if starts_listening || (advanced && !holds) {
    file.read_points.insert(thread, mention_id.to_string());
    listener_files::write_listener(&home, platform.name, &key, &file, &guard)?;
  }
  Ok(())
}

/// Whether `message` is a post of `session_id` itself: the session's mark names it or a session it succeeded by elone,
/// or a post with no record that the bot's identity wrote. A post another session marked is no own post of this session.
/// The intake's take and the land read this one answer.
pub async fn is_own_post(
  adapter: &dyn ThreadAdapter,
  features: &FeatureContext,
  session_id: &str,
  message: &ThreadMessage,
) -> Result<bool, ThreadReplyError> {
  match adapter.own_post_session(message)? {
    Some(poster) => post_heirs::is_own(features, &poster, session_id),
    None => adapter.is_bot_post(message).await,
  }
}

/// The name a listener arrival carries as its sender: the name of the CharlieBot session that posted the message (its
/// id when the session is gone), else the platform's label for the person or bot that wrote it.
async fn sender_name(
  adapter: &dyn ThreadAdapter,
  features: &FeatureContext,
  message: &ThreadMessage,
) -> Result<String, ThreadReplyError> {
  match adapter.own_post_session(message)? {
    Some(session_id) => {
      Ok(features.store.get_session(&session_id).await?.map_or(session_id, |meta| meta.name))
    }
    None => adapter.sender_label(message).await,
  }
}

/// Whether the listener file `target` names still names its session and sorts `message` above its thread's read point.
/// It is read without the control lock, as `resolve` reads the file; the store checks again under the lock.
fn sorts_above_read_point(
  platform: &ThreadPlatform,
  home: &Path,
  target: &Target,
  message: &ThreadMessage,
) -> Result<bool, ThreadReplyError> {
  let file = listener_files::read_listener(home, platform.name, &target.key)?;
  Ok(file.is_some_and(|file| {
    file.session_id == target.session_id
      && file
        .read_points
        .get(&target.read_key)
        .is_none_or(|point| id_after(platform, &message.id, point))
  }))
}

/// Land one message in the listener `target` names. Under the control lock the file must still name the session and the
/// message must sort above its thread's read point; then the message is appended as an input and the read point moves
/// to it, unless its place waits for a catch-up (`catch_up_hold`). A channel's top-level post also moves the channel's
/// top-level floor, which the catch-up reads. The session's own posts move the read point but are not stored. `mention`
/// marks a message that mentions the bot. Returns the appended event, or None when nothing was stored.
pub async fn land(
  adapter: &Arc<dyn ThreadAdapter>,
  features: &Arc<FeatureContext>,
  target: &Target,
  origin: &Value,
  message: &ThreadMessage,
  mention: bool,
) -> Result<Option<ChatEvent>, ThreadReplyError> {
  let platform = adapter.platform();
  let home = home_of(features)?;
  // A session's own post is not stored, and neither is a post by the bot's identity that predates the session record.
  let own_post = is_own_post(adapter.as_ref(), features, &target.session_id, message).await?;
  // A platform's lookup of a person is a network call, so it runs before the control lock, and only for a message the
  // file sorts above its read point. A message that is not newer is never looked up.
  let (sender, bot_name) = if !own_post && sorts_above_read_point(platform, &home, target, message)?
  {
    (Some(sender_name(adapter.as_ref(), features, message).await?), adapter.bot_name().await?)
  } else {
    (None, None)
  };
  let epoch = features.store.prime_aggregator(&target.session_id).await?;
  // Read ahead of the lock what the locked part reads: the listener file and the event index.
  let _ = listener_files::read_listener(&home, platform.name, &target.key);
  let _ = features.store.warm_node_state(&target.session_id);
  let stored = {
    let _place = features.store.place_locks([(platform.name, target.key.as_str())]).await;
    let guard = features.store.control_lock().await;
    let Some(mut file) = listener_files::read_listener(&home, platform.name, &target.key)? else {
      skip_log::log(platform, &target.session_id, &target.key, &message.id, Refusal::ListenerMoved);
      return Ok(None);
    };
    if file.session_id != target.session_id {
      skip_log::log(platform, &target.session_id, &target.key, &message.id, Refusal::ListenerMoved);
      return Ok(None);
    }
    let newer = file
      .read_points
      .get(&target.read_key)
      .is_none_or(|point| id_after(platform, &message.id, point));
    if !newer {
      return Ok(None);
    }
    let stored = if own_post {
      None
    } else {
      let Some(sender) = sender.as_deref() else {
        // The pre-check found this message not newer, and the file changed before the lock: the store does not take it.
        skip_log::log(
          platform,
          &target.session_id,
          &target.key,
          &message.id,
          Refusal::ListenerMoved,
        );
        return Ok(None);
      };
      let role = sender_role(features, platform, message)?;
      let event = arrival_event(
        adapter.as_ref(),
        origin,
        target,
        message,
        &ArrivalInfo { sender, role, mention, bot_name: bot_name.as_deref(), label: &file.label },
      );
      let event_id = event.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
      if features.store.stored_event_present_sync(&target.session_id, &event_id)? {
        None
      } else {
        Some(features.store.append_chat_event_locked(&guard, &target.session_id, event)?)
      }
    };
    // The read point records the arrival, so it moves only once the arrival is on disk. The place's lock keeps the
    // file as it was read.
    guard.release().await?;
    let guard = features.store.control_lock().await;
    if !catch_up_hold::holds_read_points(&home, platform.name, &target.key) {
      file.read_points.insert(target.read_key.clone(), message.id.clone());
      let starts_thread = !target.thread && target.read_key == message.id;
      if starts_thread
        && file.read_points.get("").is_none_or(|floor| id_after(platform, &message.id, floor))
      {
        file.read_points.insert(String::new(), message.id.clone());
      }
      listener_files::write_listener(&home, platform.name, &target.key, &file, &guard)?;
    }
    guard.release().await?;
    stored
  };
  if let Some(event) = &stored {
    session_archive::checkpoint(session_archive::point::FOLLOW_STORED, &target.session_id).await;
    features.store.announce_appended_event(&target.session_id, event, epoch).await?;
  }
  Ok(stored)
}

/// Store the messages of one thread that sit above its read point into the session that listens to it, one `land` each,
/// in message order. Returns the events appended. A thread that the session does not listen to stores nothing.
pub async fn store_messages(
  adapter: &Arc<dyn ThreadAdapter>,
  features: &Arc<FeatureContext>,
  session_id: &str,
  origin: &Value,
  messages: &[ThreadMessage],
) -> Result<Vec<ChatEvent>, ThreadReplyError> {
  let Some(target) = thread_target(features, adapter.platform(), origin, session_id)? else {
    return Ok(Vec::new());
  };
  let mut appended = Vec::new();
  for message in messages {
    if let Some(event) = land(adapter, features, &target, origin, message, false).await? {
      appended.push(event);
    }
  }
  Ok(appended)
}

/// The role of `message`'s sender on `platform`: `bot` for a bot's post, `operator` for the operator's own message, and
/// `other` for any other person's message, which a message with no sender also is.
pub(crate) fn sender_role(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  message: &ThreadMessage,
) -> Result<SenderRole, ThreadReplyError> {
  if message.bot_id.is_some() {
    return Ok(SenderRole::Bot);
  }
  let Some(user) = message.user.as_deref() else {
    return Ok(SenderRole::Other);
  };
  Ok(SenderRole::of(false, listener_hook(features, platform.name)?.is_operator(user)?))
}

/// The key of a listener arrival's platform block that names how the message arrived: `mention` for a message that
/// mentions the bot, `thread` for a reply in a listened thread, and `channel` for a listened channel's post.
pub const LISTENER_ARRIVAL: &str = "listener_arrival";

/// The `listener_arrival` value of a message that mentions the bot.
pub const ARRIVAL_MENTION: &str = "mention";

/// The `listener_arrival` value of a message in a listened thread.
pub const ARRIVAL_THREAD: &str = "thread";

/// The `listener_arrival` value of a listened channel's post.
pub const ARRIVAL_CHANNEL: &str = "channel";

/// The `listener_arrival` value a message takes when it lands in `target`.
fn arrival_kind(target: &Target, mention: bool) -> &'static str {
  if mention {
    ARRIVAL_MENTION
  } else if target.thread {
    ARRIVAL_THREAD
  } else {
    ARRIVAL_CHANNEL
  }
}

pub use charliebot_core::event_types::BOT_ID;

/// The platform block of a summon input: the summon's block with the sender's id under `SENDER_USER_ID` and the
/// sender's role under `SENDER_ROLE`.
pub fn summon_block(block: &Value, user: Option<&str>, role: SenderRole) -> Value {
  let mut block = block.clone();
  if let Some(object) = block.as_object_mut() {
    if let Some(user) = user {
      object.insert(SENDER_USER_ID.to_string(), json!(user));
    }
    object.insert(SENDER_ROLE.to_string(), json!(role.as_str()));
  }
  block
}

/// The key of an input event that names the place a chat message arrived in and the `--thread` value that answers it,
/// beside the platform block. An input stored before the key carries none.
pub const REPLY_PLACE: &str = "reply_place";

/// The `REPLY_PLACE` value of a message of the place `label`, answered in `thread`.
pub fn reply_place(label: &str, thread: &str) -> Value {
  json!({"label": label, "thread": thread})
}

/// The turn prompt's line for an input's place: its label and the `--thread` value that answers it. The label is
/// platform text, so `one_line_text` keeps it to one line with no bracket.
pub fn place_line(input_event: &Value) -> Option<String> {
  let place = input_event.get(REPLY_PLACE)?;
  let label = one_line_text(place.get("label")?.as_str()?);
  let thread = place.get("thread")?.as_str()?;
  Some(format!("[Place: {label}; reply with --thread {thread}]"))
}

/// What `land` resolved about a message before storing it: the sender's display name, the sender's role on the
/// platform, whether the message mentions the bot, and the platform bot's own display name.
struct ArrivalInfo<'a> {
  sender: &'a str,
  role: SenderRole,
  mention: bool,
  bot_name: Option<&'a str>,
  label: &'a str,
}

/// The `agent_message` input a thread message stores as: its text, the sender's name the prompt frames it with, and the
/// platform block that names the place, the message, how it arrived and the sender's role. A mention (`mention`) also
/// names its mention key, and a platform that knows its bot's name carries it as `bot_name`. The event id derives from
/// the message id, so storing the message twice keeps one.
fn arrival_event(
  adapter: &dyn ThreadAdapter,
  origin: &Value,
  target: &Target,
  message: &ThreadMessage,
  arrival: &ArrivalInfo<'_>,
) -> Value {
  let platform = adapter.platform();
  let session_id = target.session_id.as_str();
  let request_id = format!("{}-arrival:{}", platform.name, message.id);
  let mut block: Map<String, Value> =
    adapter.address_of(origin).as_object().cloned().unwrap_or_default();
  block.insert(format!("message_{}", platform.id_label), json!(message.id));
  // The platform id under a fixed key: a wake of moved messages takes its floor from it.
  block.insert("message_id".to_string(), json!(message.id));
  // The place the message landed in: a channel's message names the channel, so the place's waiting messages move with
  // it.
  block.insert(event_types::LISTENER_PLACE.to_string(), json!(target.key));
  block.insert(LISTENER_ARRIVAL.to_string(), json!(arrival_kind(target, arrival.mention)));
  // A mention that lands in a listened place is a summons like a first `@`: the end-of-turn reply check reads a summons
  // through its mention key, so a follow-up `@` carries the key too.
  if arrival.mention {
    block.insert(platform.mention_key.to_string(), json!(message.id));
  }
  block.insert(SENDER_ROLE.to_string(), json!(arrival.role.as_str()));
  if let Some(name) = arrival.bot_name {
    block.insert(BOT_NAME.to_string(), json!(name));
  }
  if let Some(user) = &message.user {
    block.insert(SENDER_USER_ID.to_string(), json!(user));
  }
  if let Some(bot) = &message.bot_id {
    block.insert(BOT_ID.to_string(), json!(bot));
  }
  let event_id = control_events::stable_request_event_id(session_id, &request_id);
  // The block sits under the platform's name at the event's top level, where a summon input carries it too.
  control_events::build_control_event(
    event_types::AGENT_MESSAGE,
    control_events::ACTOR_AGENT,
    session_id,
    Some(&event_id),
    Some(UtcDateTime::now()),
    [
      ("content".to_string(), Value::String(message.text.clone())),
      (event_types::REQUEST_ID.to_string(), Value::String(request_id)),
      (event_types::FROM_SESSION_NAME.to_string(), Value::String(arrival.sender.to_string())),
      (platform.name.to_string(), Value::Object(block)),
      // The thread that keys the message's read point is the thread its reply goes to.
      (REPLY_PLACE.to_string(), reply_place(arrival.label, &target.read_key)),
    ],
  )
}
