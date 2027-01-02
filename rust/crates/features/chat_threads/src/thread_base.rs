//! The leaf definitions the thread entries and the listener module both read: the platform description, the adapter
//! surface, the refusal type, and the follow-trigger arm and archive checks. Nothing here reads the thread entries or
//! the listener module, so both may depend on this module without a cycle.

use crate::listener::catch_up_hold;
use std::fmt::{Display, Formatter};
use std::path::PathBuf;
use std::sync::Arc;

use axum::http::StatusCode;
use charliebot_core::config::CharlieBotConfig;
use charliebot_services::FeatureContext;
use charliebot_services::listener::ListenerPlace;
use charliebot_session_api::Handles;
use charliebot_store::metadata::{SessionMetadata, SessionStatus, UtcDateTime};
use charliebot_store::trigger_files::{PendingTrigger, TriggerStatus};
use charliebot_store::{SharedChatEvent, Store, StoreError, StoreResult};
use charliebot_triggers::triggers::{TriggerCreateError, list_session_triggers};
use futures_util::future::BoxFuture;
use serde_json::Value;
use time::{Duration, OffsetDateTime};

use crate::session_line::LinkForm;
use crate::thread_message::{IdOrdering, ThreadMessage};

/// The page-delivery sentence every platform's contract line carries: the reply path posts the text as written and
/// refuses a file-server link unless the platform's reply rules allow it (`LINKED_PAGES_LINE`).
pub const LINKED_PAGES_LINE: &str = concat!(
  "Linked pages: publish each page with `charliebot publish <path>` and write the URL it prints into the reply. ",
  "Where the host's publish skill documents audience options, give them after `--` to name who can open the page, ",
  "and make a page that serves the operator alone private. ",
  "A CharlieBot file-server link refuses the reply unless the platform's reply rules allow it."
);
/// The ids one thread ack covers: the persisted ack event and every platform's ack request carry them under this name.
pub const MESSAGE_IDS: &str = "message_ids";
pub(crate) use charliebot_services::listener::FOLLOW_QUIET_SECONDS;
/// A follow chain never runs past this cap from its first message.
const FOLLOW_CHAIN_CAP_SECONDS: i64 = 300;

/// One platform's facts the shared helpers and the entries agree on (`ThreadPlatform`). `name` is the summon
/// event-block key and the prefix of every persisted marker. `id_key` orders the platform's message ids.
#[derive(Clone, Copy, Debug)]
pub struct ThreadPlatform {
  /// The summon event-block key and the marker prefix (`slack`, `discord`).
  pub name: &'static str,
  /// The name the platform's text shows (`Slack`, `Discord`).
  pub display_name: &'static str,
  /// The platform's reply event type.
  pub reply_event_type: &'static str,
  /// The event type of the platform's persisted ack audit record.
  pub ack_event_type: &'static str,
  /// The command the reply-format contract names for posting a reply.
  pub reply_command: &'static str,
  /// The platform's per-message character limit (`max_post_chars`).
  pub max_post_chars: usize,
  /// How the platform writes the session line of a direct message (`session_line`).
  pub link_form: LinkForm,
  /// The platform's scope doc name under `prompts/`: what personal information may enter the platform's threads. The
  /// host's `prompts/` may hold a file of this name that replaces the repo's.
  pub scope_doc: &'static str,
  /// The label prefix of the session's armed thread-follow record.
  pub follow_trigger_prefix: &'static str,
  /// The ordering of the platform's message ids.
  pub id_key: IdOrdering,
  /// Whether a failed post is looked up again before the retry. True where a failed write can land without a key the
  /// platform enforces (Slack). False where the post carries one (Discord's nonce, Feishu's reply uuid).
  pub recheck_after_failed_post: bool,
  /// The thread origin field in the platform's metadata slot.
  pub origin_field: &'static str,
  /// The key naming a message id in readbacks and refusals (`ts` for Slack, `id` for Discord).
  pub id_label: &'static str,
  /// The summon-block key of the mention message. A block without it carries no ack to clear.
  pub mention_key: &'static str,
  /// The form that mentions a user by id in the platform's text (Slack `<@U1>`, Feishu `<at user_id="ou_1"></at>`).
  pub mention_form: fn(&str) -> String,
  /// The keys of a summon block in their stored order: a failed turn copies them to its recovery nudge, and the block of
  /// an operator's direct-message answer holds them.
  pub block_keys: &'static [&'static str],
  /// The content a summon stores when its message carries no text: one fixed line naming the platform and the event.
  pub summon_line: &'static str,
  /// The platform's listener place functions: the listener file key of a thread, its read-point key, and the reverse.
  pub listener: ListenerPlace,
}

impl ThreadPlatform {
  /// Event payload key of the thread's no-reply notice marker (`notice_key`).
  pub fn notice_key(&self) -> String {
    format!("{}_notice", self.name)
  }

  /// Request id of the reply gate's refusal record for a reply to the summon `summon_id`, which names that summon the way
  /// the notice and nudge records do (`refused_reply`).
  pub fn refusal_request_id(&self, summon_id: &str) -> String {
    format!("{}-refusal:{summon_id}", self.name)
  }

  /// Event payload key of the lost-summon backfill marker (`backfill_key`).
  pub fn backfill_key(&self) -> String {
    format!("{}_backfill", self.name)
  }

  /// The key naming the thread's newest consumed message id in the read and ack readbacks (`read_point_key`).
  pub fn read_point_key(&self) -> String {
    format!("read_point_{}", self.id_label)
  }

  /// The platform line every platform's contract part opens with (`platform_line`).
  pub fn platform_line(&self) -> String {
    format!(
      "Platform: {}. Reply command: `{} --file <path>`. Per-message limit: {} characters. {LINKED_PAGES_LINE}",
      self.display_name, self.reply_command, self.max_post_chars
    )
  }
}

/// The platform face the entries work through (`ThreadAdapter`): one implementation per platform over its client.
/// The adapter carries its platform description, so each helper reads the platform from the adapter it was handed.
pub trait ThreadAdapter: Send + Sync {
  /// The platform this adapter speaks for (the ABC's `platform` attribute).
  fn platform(&self) -> &ThreadPlatform;

  /// Post one keyed text message into the thread `address` names, marked with the session that posts it.
  fn post<'a>(
    &'a self,
    address: &'a Value,
    text: &'a str,
    post_key: &'a str,
    session_id: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<()>>;

  /// The session that posted `message`, when the platform's post carries that mark: the mark the platform's post carries
  /// (Slack's message metadata), or the post record a reply wrote for it (`listener::own_post`). A message without the
  /// mark is another person's or another bot's post. A failed read of the record fails.
  fn own_post_session(&self, message: &ThreadMessage) -> Result<Option<String>, ThreadReplyError>;

  /// The text of `message` that the reply-language check reads. A platform whose `text` holds more than what was
  /// written, such as rendered mention names or a message's raw JSON, overrides this.
  fn language_text<'a>(&self, message: &'a ThreadMessage) -> &'a str {
    &message.text
  }

  /// Whether `message` is a post of the bot itself, by the bot's user or bot id. This identifies a post that predates the
  /// session record `own_post_session` reads. A platform that cannot tell its bot's posts by identity answers false.
  fn is_bot_post<'a>(
    &'a self,
    _message: &'a ThreadMessage,
  ) -> BoxFuture<'a, Result<bool, ThreadReplyError>> {
    Box::pin(async { Ok(false) })
  }

  /// The label that names the person or bot that wrote `message`, as a listener arrival carries it: the display name the
  /// message carries (`author_name`), else its user id, else its bot id. A platform whose message carries no name
  /// overrides this with its lookup.
  fn sender_label<'a>(
    &'a self,
    message: &'a ThreadMessage,
  ) -> BoxFuture<'a, Result<String, ThreadReplyError>> {
    Box::pin(async move {
      message
        .author_name
        .clone()
        .or_else(|| message.user.clone())
        .or_else(|| message.bot_id.clone())
        .ok_or_else(|| {
          ThreadReplyError::failure(format!("the {} message names no sender", self.platform().name))
        })
    })
  }

  /// The sender labels of `messages` as a summon backlog shows them, one per message in order. The default is each
  /// message's user id — or "unknown" without one — the label every platform's backlog has always shown; a platform
  /// whose backlog names people resolves them here, once for the whole backlog.
  fn backlog_labels<'a>(
    &'a self,
    messages: &'a [ThreadMessage],
  ) -> BoxFuture<'a, Result<Vec<String>, ThreadReplyError>> {
    Box::pin(async move {
      Ok(
        messages
          .iter()
          .map(|message| message.user.clone().unwrap_or_else(|| "unknown".to_string()))
          .collect(),
      )
    })
  }

  /// The bot's own display name on the platform, when the platform knows it: an arriving message carries it in its
  /// platform block as `bot_name`, so a turn knows `@<bot_name>` addresses the bot itself. None when unknown.
  fn bot_name<'a>(&'a self) -> BoxFuture<'a, Result<Option<String>, ThreadReplyError>> {
    Box::pin(async { Ok(None) })
  }

  /// Find this bot's message for `post_key`, using its content and lower timestamp bound when the platform needs them.
  fn find_own_post_by_key<'a>(
    &'a self,
    address: &'a Value,
    post_key: &'a str,
    text: &'a str,
    created_after: &'a str,
    messages: Option<&'a [ThreadMessage]>,
  ) -> BoxFuture<'a, anyhow::Result<bool>>;

  /// Light the summon ack the summon block carries.
  fn add_ack<'a>(&'a self, block: &'a Value) -> BoxFuture<'a, anyhow::Result<()>>;

  /// Clear the summon ack the summon block carries.
  fn remove_ack<'a>(&'a self, block: &'a Value) -> BoxFuture<'a, anyhow::Result<()>>;

  /// The thread `origin` names: every message, in platform order.
  fn read_thread<'a>(
    &'a self,
    origin: &'a Value,
    config: &'a CharlieBotConfig,
  ) -> BoxFuture<'a, anyhow::Result<Vec<ThreadMessage>>>;

  /// The thread a reply's gate judges: `read_thread`, plus each message the gate needs that the platform's thread
  /// listing leaves out. The default is the listing.
  fn read_for_reply<'a>(
    &'a self,
    origin: &'a Value,
    config: &'a CharlieBotConfig,
  ) -> BoxFuture<'a, anyhow::Result<Vec<ThreadMessage>>> {
    self.read_thread(origin, config)
  }

  /// Whether the operator is present in the place `address` names (the platform's full address of the thread or channel,
  /// from `address_of`): the operator can see the place under the platform's scope contract. A failed platform read is
  /// an error, so the caller refuses by name instead of taking absence for presence.
  fn operator_present<'a>(
    &'a self,
    address: &'a Value,
  ) -> BoxFuture<'a, Result<bool, ThreadReplyError>>;

  /// Who can read the file-server links a reply posts into the place `address` names (`LinkAudience`). An adapter that
  /// does not read the place's members answers `Unverified`, so the reply refuses the link.
  fn link_audience<'a>(
    &'a self,
    _address: &'a Value,
  ) -> BoxFuture<'a, Result<LinkAudience, ThreadReplyError>> {
    Box::pin(async {
      Ok(LinkAudience::Unverified("this adapter does not read the members".to_string()))
    })
  }

  /// Open the operator's one-to-one direct-message place with the bot and post `text` as a new top-level message of
  /// it, returning the place the message started (`OpenedPlace`). None when the platform has no operator
  /// direct-message place. A failed open or post is an error. Every step that can fail runs before the post, and a
  /// failure after the post names the message.
  fn open_operator_dm<'a>(
    &'a self,
    _text: &'a str,
    _post_key: &'a str,
    _session_id: &'a str,
  ) -> BoxFuture<'a, Result<Option<OpenedPlace>, ThreadReplyError>> {
    Box::pin(async { Ok(None) })
  }

  /// The address of the main chat of the group `chat`, as the link check reads it before a new group message posts. A
  /// platform whose replies open no group message refuses.
  fn group_address(&self, _chat: &str) -> Result<Value, ThreadReplyError> {
    Err(no_group_message(self.platform()))
  }

  /// Post `text` as a new message in the main chat of the group `chat`, sent by the bot, returning the place its thread
  /// starts (`OpenedPlace`). Every step that can fail runs before the post, and a failure after the post names the
  /// message. A platform whose replies open no group message refuses.
  fn open_group_message<'a>(
    &'a self,
    _chat: &'a str,
    _text: &'a str,
    _post_key: &'a str,
    _session_id: &'a str,
  ) -> BoxFuture<'a, Result<OpenedPlace, ThreadReplyError>> {
    Box::pin(async { Err(no_group_message(self.platform())) })
  }

  /// The session that takes an operator's answer in the direct-message thread `origin` when no session listens to it.
  /// The id is the thread's own, so every answer in the thread names one session. A platform with no operator
  /// direct-message place fails.
  fn dm_session_id(&self, _origin: &Value) -> Result<String, ThreadReplyError> {
    let name = self.platform().name;
    Err(ThreadReplyError::failure(format!("{name} has no operator direct-message place")))
  }

  /// Whether `address` names the operator's one-to-one direct-message place with the bot. A failed read is an error,
  /// never answered as presence.
  fn is_operator_dm<'a>(
    &'a self,
    _address: &'a Value,
  ) -> BoxFuture<'a, Result<bool, ThreadReplyError>> {
    Box::pin(async { Ok(false) })
  }

  /// Upload the pictures a reply attaches, in order, and return one id per picture for `share_pictures`. A platform
  /// whose replies take no pictures refuses.
  fn upload_pictures<'a>(
    &'a self,
    _pictures: &'a [PathBuf],
  ) -> BoxFuture<'a, Result<Vec<String>, ThreadReplyError>> {
    Box::pin(async {
      Err(ThreadReplyError::refused(
        StatusCode::UNPROCESSABLE_ENTITY,
        "this platform's replies take no pictures",
      ))
    })
  }

  /// Delete the messages this session posted under `post_key` from the thread `address` names, so the thread holds none
  /// of them. Ok when no such message is left. A platform whose posts cannot be deleted refuses.
  fn retract_post<'a>(
    &'a self,
    _address: &'a Value,
    _post_key: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async {
      Err(anyhow::anyhow!("this platform's posts cannot be deleted, so they cannot be taken back"))
    })
  }

  /// Share the uploaded pictures into the thread `address` names, after the reply text is posted, and return each
  /// picture's permalink. A refusal makes the caller take the reply's posts back (`pictures::share`). A platform whose
  /// replies take no pictures refuses.
  fn share_pictures<'a>(
    &'a self,
    _address: &'a Value,
    _file_ids: &'a [String],
  ) -> BoxFuture<'a, Result<Vec<String>, ThreadReplyError>> {
    Box::pin(async {
      Err(ThreadReplyError::refused(
        StatusCode::UNPROCESSABLE_ENTITY,
        "this platform's replies take no pictures",
      ))
    })
  }

  /// The address object `post` accepts for the thread `origin` names.
  fn address_of(&self, origin: &Value) -> Value;

  /// The log fields naming the thread `address` points at, as one JSON object.
  fn log_fields(&self, address: &Value) -> Value;
}

/// The refusal of a new group message on a platform whose replies open none.
fn no_group_message(platform: &ThreadPlatform) -> ThreadReplyError {
  ThreadReplyError::refused(
    StatusCode::UNPROCESSABLE_ENTITY,
    format!("{} replies open no group message", platform.display_name),
  )
}

/// The place a reply opened with a new top-level message: the operator's direct message
/// (`ThreadAdapter::open_operator_dm`) or a group's main chat (`ThreadAdapter::open_group_message`). It holds the stored
/// origin of the thread the root message started, the root message's platform id, which the place's read point starts
/// at, and the label its listener file and attach event carry.
#[derive(Clone, Debug)]
pub struct OpenedPlace {
  /// The stored origin of the thread the root message started.
  pub origin: Value,
  /// The root message's platform id.
  pub root_id: String,
  /// The label of the place's listener file.
  pub label: String,
}

impl OpenedPlace {
  /// The operator's direct-message place of `platform`, labelled as every such place is (`dm_label`).
  pub fn operator_dm(platform: &ThreadPlatform, origin: Value, root_id: String) -> Self {
    Self { origin, root_id, label: dm_label(platform.display_name) }
  }
}

/// The label of an operator's direct-message place, and of the session an answer there starts.
pub(crate) fn dm_label(display_name: &str) -> String {
  format!("{display_name} DM with operator")
}

/// Who can read a file-server link a reply posts (`ThreadAdapter::link_audience`). `OperatorAndBot`: the place's members
/// are the operator and the bot itself. `Unverified`: the audience is not known to be that, and the string is the reason
/// the refusal names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkAudience {
  OperatorAndBot,
  Unverified(String),
}

/// The detail of a refusal: a plain text, or the structured 412 payload of `ThreadReplyError`.
#[derive(Clone, Debug, PartialEq)]
pub enum ThreadDetail {
  Text(String),
  Structured(Value),
}

/// A refusal of a thread entry: the HTTP status it maps to and its detail (`ThreadReplyError`).
#[derive(Clone, Debug, PartialEq)]
pub struct ThreadReplyError {
  pub status: StatusCode,
  pub detail: ThreadDetail,
}

impl Display for ThreadReplyError {
  fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
    match &self.detail {
      ThreadDetail::Text(text) => f.write_str(text),
      ThreadDetail::Structured(value) => write!(f, "{value}"),
    }
  }
}

impl ThreadReplyError {
  /// A refusal with a plain text detail.
  pub fn refused(status: StatusCode, detail: impl Into<String>) -> Self {
    Self { status, detail: ThreadDetail::Text(detail.into()) }
  }

  /// An unplanned failure of a store or runtime call. It is logged here and answered as an unhandled failure
  /// is: 500 with the text "Internal Server Error".
  pub fn failure(error: impl Display) -> Self {
    // A connect-time catch-up try keeps the cause and logs it itself, as an error only when its last try fails.
    if !catch_up_hold::keep_cause(&error) {
      tracing::error!(error = %error, "thread_entry_failed");
    }
    Self::refused(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error")
  }
}

impl std::error::Error for ThreadReplyError {}

impl From<StoreError> for ThreadReplyError {
  fn from(error: StoreError) -> Self {
    Self::failure(error)
  }
}

impl From<anyhow::Error> for ThreadReplyError {
  fn from(error: anyhow::Error) -> Self {
    Self::failure(error)
  }
}

/// The armed follow trigger's label: the platform's prefix. The trigger only wakes the session; the messages it batches
/// are stored as inputs already (`follow_wake_label`).
pub fn follow_wake_label(platform: &ThreadPlatform) -> String {
  platform.follow_trigger_prefix.to_string()
}

/// Run one blocking store read on a worker thread.
pub(crate) async fn blocking<T, F>(
  features: &FeatureContext,
  read: F,
) -> Result<T, ThreadReplyError>
where
  T: Send + 'static,
  F: FnOnce(&Store) -> StoreResult<T> + Send + 'static,
{
  let store = Arc::clone(&features.store);
  let joined = tokio::task::spawn_blocking(move || read(&store)).await;
  Ok(joined.map_err(ThreadReplyError::failure)??)
}

/// The session's chat events in log order, read on a worker thread as one shared snapshot.
pub async fn load_chat_events(
  features: &FeatureContext,
  session_id: &str,
) -> Result<Arc<Vec<SharedChatEvent>>, ThreadReplyError> {
  let session_id = session_id.to_string();
  blocking(features, move |store| store.load_chat_events_shared_sync(&session_id)).await
}

/// Whether a session is archived, by its own status or by an archived task ancestor. What reopens one is decided in
/// `listener::own_thread` and `listener::operator_dm::reopen_for_operator`.
pub async fn archived_for_follow(
  features: &FeatureContext,
  meta: &SessionMetadata,
) -> Result<bool, ThreadReplyError> {
  if meta.status == SessionStatus::Archived {
    return Ok(true);
  }
  let session_id = meta.id.clone();
  blocking(features, move |store| store.archived_of(&session_id)).await
}

/// The session's pending thread-follow trigger records, at most one by construction (`armed_follow_triggers`).
pub async fn armed_follow_triggers(
  platform: &ThreadPlatform,
  features: &FeatureContext,
  session_id: &str,
) -> Result<Vec<PendingTrigger>, ThreadReplyError> {
  armed_batch_triggers(platform.follow_trigger_prefix, features, session_id).await
}

/// The session's pending batch wakes whose label starts with `prefix`.
pub async fn armed_batch_triggers(
  prefix: &str,
  features: &FeatureContext,
  session_id: &str,
) -> Result<Vec<PendingTrigger>, ThreadReplyError> {
  Ok(
    list_session_triggers(features, session_id)
      .await?
      .into_iter()
      .filter(|trigger| {
        trigger.status == TriggerStatus::Pending && trigger.message.starts_with(prefix)
      })
      .collect(),
  )
}

/// Cancel every armed thread-follow trigger of the session. Returns how many (`cancel_armed_follow_triggers`).
pub async fn cancel_armed_follow_triggers(
  platform: &ThreadPlatform,
  handles: &Arc<Handles>,
  session_id: &str,
) -> Result<usize, ThreadReplyError> {
  let armed = armed_follow_triggers(platform, &handles.features, session_id).await?;
  for trigger in &armed {
    handles.triggers.cancel_trigger(session_id, &trigger.id).await?;
  }
  Ok(armed.len())
}

/// Cancel-then-create the session's one persisted follow trigger: the wake of the batch that the session's stored
/// inputs form. Returns the fresh record (`arm_follow_trigger`).
///
/// The replaced record's `created_at` is read before the cancel: the new record keeps that `created_at` as the batch's
/// start, so a steady trickle still flushes at `chain_start + FOLLOW_CHAIN_CAP_SECONDS`. The wake fires
/// `FOLLOW_QUIET_SECONDS` after the newest message, or at the cap, whichever comes first (`batch_fire_at`). An archived
/// session arms nothing and logs `<name>_follow_trigger_not_armed_archived`. The re-arm is never rejected by the
/// pending-trigger limit.
pub async fn arm_follow_trigger(
  platform: &ThreadPlatform,
  handles: &Arc<Handles>,
  session_id: &str,
  log_fields: &Value,
) -> Result<Option<PendingTrigger>, ThreadReplyError> {
  arm_batch_trigger(platform.name, &follow_wake_label(platform), handles, session_id, log_fields)
    .await
}

/// [`arm_follow_trigger`] for any platform's batch wake: `name` prefixes its log events and `label` is the wake's
/// label.
pub async fn arm_batch_trigger(
  name: &str,
  label: &str,
  handles: &Arc<Handles>,
  session_id: &str,
  log_fields: &Value,
) -> Result<Option<PendingTrigger>, ThreadReplyError> {
  let mut chain_start: Option<UtcDateTime> = None;
  for old in armed_batch_triggers(label, &handles.features, session_id).await? {
    if chain_start.is_none() {
      chain_start = Some(old.created_at);
    }
    handles.triggers.cancel_trigger(session_id, &old.id).await?;
  }
  let now = crate::listener::clock::now();
  let start = chain_start.unwrap_or(now);
  let delay = batch_delay_seconds(now.into_inner(), start.into_inner());
  match handles
    .triggers
    .create_trigger(session_id, delay, label, None, None, Some(start), false)
    .await
  {
    Ok(trigger) => {
      let event = format!("{name}_follow_trigger_armed");
      tracing::info!(
        %event,
        session = session_id,
        thread = %log_fields,
        fire_at = %trigger.fire_at.to_isoformat_text(),
        chain_start = %start.to_isoformat_text(),
      );
      Ok(Some(trigger))
    }
    Err(TriggerCreateError::Archived(error)) => {
      let event = format!("{name}_follow_trigger_not_armed_archived");
      tracing::info!(%event, session = session_id, thread = %log_fields, error = %error);
      Ok(None)
    }
    Err(error) => Err(ThreadReplyError::failure(error)),
  }
}

/// The seconds from `now` until a batch whose first message arrived at `chain_start` fires: the quiet delay after
/// `now`, capped at `FOLLOW_CHAIN_CAP_SECONDS` from `chain_start` (`batch_fire_at`).
pub fn batch_delay_seconds(now: OffsetDateTime, chain_start: OffsetDateTime) -> i64 {
  let fire_at = (now + Duration::seconds(FOLLOW_QUIET_SECONDS))
    .min(chain_start + Duration::seconds(FOLLOW_CHAIN_CAP_SECONDS));
  (fire_at - now).whole_seconds().max(0)
}
