//! The shared thread core: the platform description, the adapter surface,
//! the reply contract, and the entries the Slack and Discord listeners call. A listener builds one `ThreadPlatform`
//! from its constants, implements `ThreadAdapter` over its client, and calls these entries with the adapter.
//!
//! Public API:
//! - `ThreadPlatform`: the per-platform facts. `notice_key` and `backfill_key` derive the marker keys from `name`,
//!   and `platform_line` opens every platform's contract part.
//! - `IdOrdering` (`ThreadPlatform::id_key`): text order for Slack ts strings, integer order for Discord snowflakes,
//!   and millisecond-then-id order for Feishu's `<create_time ms>-<message id>` composites.
//! - `ThreadMessage` and `ThreadAdapter`: the message the round side reads, and the
//!   platform face of the entries.
//! - `ThreadReplyError` with `ThreadDetail`: a refusal with its HTTP status and detail. An
//!   unplanned failure answers 500 "Internal Server Error".
//! - `MESSAGE_IDS`: the field the ids one thread ack covers sit in, in the ack event and in each platform's ack request.
//! - `load_prompt_doc`, `thread_reply_contract`, `thread_reply_segments`: the reply contract (`LINKED_PAGES_LINE` joins
//!   it for every platform). The scope doc is `<charliebot_home>/prompts/<scope_doc>` when the host has that file,
//!   else the repo's `prompts/<scope_doc>`. The red line and the reply format always come from the repo.
//! - Pure helpers: `follow_wake_label`, `chunk_text`, `event_by_id`, `summon_of`, `newest_thread_input`,
//!   `replied`, `noticed`, `lost_summons`, `unread_after`.
//! - Round side: `load_chat_events`, `pending_summon_mention_ids`, `post_with_retry`, `ack_clear`,
//!   `assert_thread_fresh` (the reply gate), `post_reply_to_thread`, `ack_messages` (`thread_entry/ack.rs`),
//!   `check_thread_reply`, `show_turn_notice`, `backfill_lost_summons`.
//! - Summon and follow side: `Summon` (the arguments of `accept_summon`), `accept_summon`, `consume_mention`,
//!   `ensure_group`, `armed_follow_triggers`, `cancel_armed_follow_triggers`, `arm_follow_trigger`,
//!   `archived_for_follow`.
//! - Link checks (`thread_entry/file_links.rs`): `assert_no_file_server_links`, `assert_linked_pages_read`,
//!   `application_route_links`.
//!   The readback's reply receipt and `operator_only_note` live in `reply_event` (`crate::reply_event`).
//!
//! Runtime handles come from `FeatureContext`: the store (sessions, chat events, slots, task creation), the
//! `Arc<TriggerManager>`, and the master queue's busy state. The round wake is
//! `charliebot_tasks::master_trigger::trigger_master`. Background work (the round wake, the ack, the nudge)
//! runs as `spawn_logged` tasks, which log a failure as `background_task_failed`.

use std::borrow::Borrow;
use std::collections::HashSet;
use std::fmt::Display;
use std::future::Future;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Instant;

use anyhow::Context;
use axum::http::StatusCode;
use charliebot_agents::backend_pool::{self, BackendRoute, RouteTarget, RoutedRequest};
use charliebot_compat::file_urls::ScanContext;
use charliebot_core::RepoRoot;
use charliebot_core::config::{CallClass, CallTarget, CharlieBotConfig};
use charliebot_core::event_types;
use charliebot_core::paths;
use charliebot_core::reply::{OVER_BUDGET_FIELD, REPLY_BUDGET_CHARS, is_over_budget};
use charliebot_core::str_methods;
use charliebot_services::FeatureContext;
use charliebot_services::turn::{DELIVERY_FULL, PromptSource, RuleSegment, SCOPE_BASE};
use charliebot_store::ChatEvent;
use charliebot_store::message_utils::SESSION_NOT_FOUND_DETAIL;
use charliebot_store::metadata::{SessionMetadata, SessionStatus, TaskProfile, UtcDateTime};
use charliebot_store::reply_order::{self, Receipt};
use charliebot_store::{CompactValue, CreateTask, Store, StoreError, StoreResult, TaskCaller};
use charliebot_tasks::cold_read_advice;
use charliebot_tasks::master_queue;
use charliebot_tasks::master_trigger::{self, TriggerMasterRequest};
use charliebot_tasks::prompts::{PROMPTS_DIR_NAME, prompt_doc_path};
use charliebot_tasks::spawner_prompt::{TextReadError, read_text};
use chrono::Utc;
use chrono_tz::Tz;
use regex::Regex;
use serde_json::{Map, Value, json};
use tokio::task::JoinHandle;

use crate::archive_policy;
use crate::summon_backlog::{unread_before_mention, with_backlog};
use charliebot_session_api::Handles;

use crate::listener::arrival;
use crate::listener::operator_dm::{self, StartedDm};
use crate::listener::reopen;
use crate::listener::reply;
use crate::listener::sender_role::{SENDER_ROLE, SenderRole};
use crate::listener::session_place::listens_to_place;
use crate::listener::thread_choice::{Holder, answers_by_default, choose_thread};
use crate::posted_text;
use crate::reply_event::reply_receipt;
use crate::session_line::LinkForm;
use crate::thread_base::blocking;
pub use crate::thread_base::{
  LINKED_PAGES_LINE, MESSAGE_IDS, ThreadAdapter, ThreadDetail, ThreadPlatform, ThreadReplyError,
  archived_for_follow, arm_follow_trigger, armed_follow_triggers, cancel_armed_follow_triggers,
  follow_wake_label, load_chat_events,
};
use crate::thread_event::REPLY_THREAD;
pub use crate::thread_message::{IdKey, IdOrdering, ThreadMessage, unread_after};

mod ack;
mod backfill_read;
pub use ack::ack_messages;
mod file_links;
pub use crate::reply_event::operator_only_note;
pub use crate::session_lock::session_lock_for;
pub use file_links::{application_route_links, assert_no_file_server_links};
mod turn_end;
pub use turn_end::clear_turn_acks;
mod thread_reply;
pub(crate) use thread_reply::{check_reply_to_thread, recorded_findings_for, target_key};
mod delivery;
use delivery::Outgoing;
pub use delivery::post_with_retry;
#[cfg(feature = "test-support")]
pub(crate) use delivery::{clear_keyed_post_retry_delays, install_keyed_post_retry_delays};
mod pictures;
mod quiet_round;
pub(crate) mod repeat_key;
pub(crate) mod reply_check;
mod session_root;
pub(crate) mod step_times;
use step_times::StepTimes;

/// The red-line doc every platform's contract carries.
const REDLINE_DOC: &str = "thread_reply_redline.md";
/// The reply-format doc every platform's contract carries.
const REPLY_FORMAT_DOC: &str = "thread_reply_format.md";
/// How much of an unread message's text the 412 refusal carries.
/// The house timezone of session display names.
/// The instance zone as a chrono zone: the zone the thread dates print in.
fn house_timezone() -> Tz {
  charliebot_core::instance_zone::current()
    .parse()
    .expect("the instance zone is an IANA zone that chrono-tz loads")
}
/// The notice a lost summon's thread receives.
const LOST_SUMMON_NOTICE: &str = "The last summon was lost when the server restarted and was not handled. Mention me \
  again if you still need an answer.";
/// The notice a thread receives when neither its round nor its nudge round replied, unless the summon is from another
/// person and the round ended cleanly (`quiet_round::ends_quietly`). The check cannot tell
/// whether an answer is still in flight, so the text hedges: it asks for a re-mention only when no answer comes.
/// It does not point to the session log, which a thread reader may be unable to open.
pub const NO_REPLY_NOTICE: &str = "No reply was posted for this mention. If an answer is still being prepared, it \
  will be posted in this thread; otherwise mention me again for a thread answer.";
static PARAGRAPH_SEPARATOR_RE: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r"\n{2,}").expect("valid pattern"));
pub use crate::thread_event::ThreadEventData;

/// Read one prompts doc fresh from disk, with universal newlines and both-sided whitespace trimmed.
/// A missing or unreadable doc fails with its name, its path and the likely cause.
pub fn load_prompt_doc(repo: &RepoRoot, name: &str, likely_cause: &str) -> anyhow::Result<String> {
  let path = repo.served_root(PROMPTS_DIR_NAME).join(PROMPTS_DIR_NAME).join(name);
  let text = read_text(&path)
    .map_err(|error| error.into_error(&path))
    .with_context(|| format!("{name} prompt not found at {} — {likely_cause}", path.display()))?;
  Ok(str_methods::strip(&text).to_string())
}

/// The platform's scope doc and the path it was read from (`load_scope_doc`). The path is the host file's absolute
/// path, or the repo's `prompts/<scope_doc>`.
fn load_scope_doc(
  repo: &RepoRoot,
  charliebot_home: &Path,
  platform: &ThreadPlatform,
) -> anyhow::Result<(String, String)> {
  let host_path = charliebot_home.join(PROMPTS_DIR_NAME).join(platform.scope_doc);
  match read_text(&host_path) {
    Ok(text) => Ok((str_methods::strip(&text).to_string(), host_path.display().to_string())),
    // Only an absent host file falls back to the repo default. The same absence `host_supplement` treats as no file.
    Err(TextReadError::Io(error))
      if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
    {
      let doc = load_prompt_doc(
        repo,
        platform.scope_doc,
        &format!(
          "the repo checkout most likely predates the {} addition commit",
          platform.scope_doc
        ),
      )?;
      Ok((doc, prompt_doc_path(platform.scope_doc)))
    }
    Err(TextReadError::Io(error)) => {
      let what = format!("host scope doc is unreadable: {}", host_path.display());
      Err(anyhow::Error::new(error).context(what))
    }
    Err(error) => Err(error.into_error(&host_path)),
  }
}

/// The thread reply contract's texts and the source of its scope doc (`thread_reply_contract`).
#[derive(Debug)]
pub struct ThreadReplyContract {
  /// The platform's part and its scope doc.
  platform_text: String,
  /// The red line and the reply format, the same for every platform.
  shared_text: String,
  scope_source: String,
}

/// The thread reply contract: `platform_part`, a blank line and the platform's scope doc; then the red line and the reply
/// format, one per line, which every platform shares. The scope doc is the host file
/// `<charliebot_home>/prompts/<scope_doc>` when it exists, else the repo's. The red line and the reply format always come
/// from the repo. Each doc is read on every call.
pub fn thread_reply_contract(
  repo: &RepoRoot,
  charliebot_home: &Path,
  platform: &ThreadPlatform,
  platform_part: &str,
) -> anyhow::Result<ThreadReplyContract> {
  let (scope_doc, scope_source) = load_scope_doc(repo, charliebot_home, platform)?;
  Ok(ThreadReplyContract {
    platform_text: format!("{platform_part}\n\n{scope_doc}"),
    shared_text: shared_text(repo)?,
    scope_source,
  })
}

/// The rule segments of a listener with no thread of its own: its part, the repo doc `part_doc`, then the shared one.
pub fn listener_segments(repo: &RepoRoot, part_doc: &str) -> anyhow::Result<Vec<RuleSegment>> {
  Ok(thread_reply_segments(ThreadReplyContract {
    platform_text: load_prompt_doc(repo, part_doc, "the repo checkout most likely predates it")?,
    shared_text: shared_text(repo)?,
    scope_source: prompt_doc_path(part_doc),
  }))
}

fn shared_text(repo: &RepoRoot) -> anyhow::Result<String> {
  let red_line = load_prompt_doc(
    repo,
    REDLINE_DOC,
    "the repo checkout most likely predates the thread-reply-redline rename commit",
  )?;
  let reply_format = load_prompt_doc(
    repo,
    REPLY_FORMAT_DOC,
    "the repo checkout most likely predates the thread-reply-format rename commit",
  )?;
  Ok(format!("{red_line}\n{reply_format}"))
}

/// The contract as two full rule segments: the platform's, then the shared one. Prompt assembly keeps identical text
/// once, so a session on two platforms reads the shared text once. The sources name the scope doc file actually read and
/// the two repo docs, so the prompt-source audit reaches each file (`thread_reply_segments`).
pub fn thread_reply_segments(contract: ThreadReplyContract) -> Vec<RuleSegment> {
  let segment = |text: String, refs: Vec<String>| RuleSegment {
    text,
    sources: refs
      .into_iter()
      .map(|source_ref| PromptSource {
        scope: SCOPE_BASE.to_string(),
        source_ref,
        source_session_id: None,
      })
      .collect(),
    delivery: DELIVERY_FULL.to_string(),
  };
  vec![
    segment(contract.platform_text, vec![contract.scope_source]),
    segment(
      contract.shared_text,
      vec![prompt_doc_path(REDLINE_DOC), prompt_doc_path(REPLY_FORMAT_DOC)],
    ),
  ]
}

/// Split `text` into chunks of at most `limit` characters for sequential posting.
///
/// Greedy packing over paragraph units (a paragraph plus its trailing blank-line separator). A unit longer than
/// `limit` falls to line units, and a line longer than `limit` is hard-cut. Lengths count characters, as code
/// points. A whitespace-only chunk is dropped at return unless every chunk is whitespace.
pub fn chunk_text(text: &str, limit: usize) -> Vec<String> {
  chunk(text, limit, false)
}

/// `chunk_text` for a platform whose posts take Slack's `<...>` links: a hard cut of an over-limit line keeps each
/// token whole, so no post ends or starts inside a link.
pub fn chunk_posted(text: &str, limit: usize) -> Vec<String> {
  chunk(&posted_text::slack_form(text, limit), limit, true)
}

fn chunk(text: &str, limit: usize, keep_tokens: bool) -> Vec<String> {
  if text.chars().count() <= limit {
    return vec![text.to_string()];
  }
  let mut pieces: Vec<String> = Vec::new();
  for unit in paragraph_units(text) {
    if unit.chars().count() <= limit {
      pieces.push(unit.to_string());
      continue;
    }
    for line in unit.split_inclusive('\n') {
      if line.chars().count() <= limit {
        pieces.push(line.to_string());
      } else {
        pieces.extend(posted_text::hard_cuts(line, limit, keep_tokens));
      }
    }
  }
  let mut chunks: Vec<String> = Vec::new();
  let mut current = String::new();
  let mut current_len = 0;
  for piece in pieces {
    let piece_len = piece.chars().count();
    if piece_len > 0 && current_len + piece_len > limit {
      chunks.push(std::mem::take(&mut current));
      current_len = 0;
    }
    current.push_str(&piece);
    current_len += piece_len;
  }
  if !current.is_empty() {
    chunks.push(current);
  }
  let nonblank: Vec<String> =
    chunks.iter().filter(|chunk| !str_methods::strip(chunk).is_empty()).cloned().collect();
  if nonblank.is_empty() { chunks } else { nonblank }
}

/// The paragraph units of `text` (`re.split(r"(\n{2,})")` joined pairwise): each unit is the text before one run of two
/// or more newlines, followed by that run. The last unit has no run after it.
fn paragraph_units(text: &str) -> Vec<&str> {
  let mut units = Vec::new();
  let mut unit_start = 0;
  for separator in PARAGRAPH_SEPARATOR_RE.find_iter(text) {
    units.push(&text[unit_start..separator.end()]);
    unit_start = separator.end();
  }
  units.push(&text[unit_start..]);
  units
}

/// The event with this id, or None (`event_by_id`).
pub fn event_by_id<E: ThreadEventData>(events: &[E], event_id: &str) -> Option<Value> {
  events
    .iter()
    .find(|event| event.text_field("id") == Some(event_id))
    .map(ThreadEventData::event_value)
}

/// The summon a round with this summon block answers: the block's `nudge_of` for a nudge, else the event itself
/// (`summon_of`).
pub fn summon_of(block: &Value, event_id: &str) -> String {
  block
    .get(event_types::NUDGE_OF)
    .and_then(Value::as_str)
    .filter(|nudge| !nudge.is_empty())
    .unwrap_or(event_id)
    .to_string()
}

/// `(event id, summon block)` of the newest summon-bearing input among `event_ids`, or None (`newest_thread_input`).
/// An input binds only when it carries a block under the platform's key. The newest in log order wins.
pub fn newest_thread_input<E: ThreadEventData>(
  platform: &ThreadPlatform,
  events: &[E],
  event_ids: &[String],
) -> Option<(String, Value)> {
  let mut bound = None;
  for event in events {
    if let Some(id) = event.text_field("id")
      && event_ids.iter().any(|wanted| wanted.as_str() == id)
      && let Some(block) = event.field_value(platform.name).filter(Value::is_object)
    {
      bound = Some((id.to_string(), block));
    }
  }
  bound
}

/// Whether the log holds a reply in the thread of the summons `block` later than `receipt`: the order rule's answer test
/// for a received summon (`replied`). A reply event that records no thread was posted before events did, and answers any.
pub fn replied<E: ThreadEventData>(
  platform: &ThreadPlatform,
  receipt: &Receipt,
  block: &Value,
  events: &[E],
) -> Result<bool, StoreError> {
  let thread = (platform.listener.thread_of)(block);
  let events: Vec<ChatEvent> = events
    .iter()
    .filter(|event| event.text_field("type") == Some(platform.reply_event_type))
    .filter(|event| {
      let reply = event.field_value(platform.reply_event_type);
      let posted = reply.as_ref().and_then(|reply| reply.get(REPLY_THREAD)).and_then(Value::as_str);
      posted.is_none() || posted == thread.as_deref()
    })
    .map(|event| ChatEvent::from_value(&event.event_value()))
    .collect();
  reply_order::answered(receipt, &events, platform.reply_event_type)
}

/// Whether the log holds the thread's no-reply notice marker for `summon_id` (`noticed`).
pub fn noticed<E: ThreadEventData>(
  platform: &ThreadPlatform,
  events: &[E],
  summon_id: &str,
) -> bool {
  let notice_key = platform.notice_key();
  events.iter().any(|event| {
    event
      .field_value(&notice_key)
      .as_ref()
      .and_then(|notice| notice.get(event_types::INPUT_EVENT_ID))
      .and_then(Value::as_str)
      == Some(summon_id)
  })
}

/// The summon injections in one session's log that no finished turn received (`lost_summons`). A summon or a nudge is
/// lost when no finished turn received it and no earlier backfill marked it. `received` holds the input ids of every
/// finished turn: the union of their `master_done` input ids and their runs' receipts. The marker is the
/// `<name>_backfill` payload, never a synthetic `master_done`.
pub fn lost_summons<E: ThreadEventData>(
  platform: &ThreadPlatform,
  events: &[E],
  received: &HashSet<String>,
) -> Vec<Value> {
  let backfill_key = platform.backfill_key();
  let marked: HashSet<String> = events
    .iter()
    .filter_map(|event| {
      event
        .field_value(&backfill_key)?
        .get(event_types::INPUT_EVENT_ID)?
        .as_str()
        .map(str::to_string)
    })
    .collect();
  events
    .iter()
    .filter(|event| {
      event.text_field("type") == Some(event_types::AGENT_MESSAGE)
        && event.field_value(platform.name).is_some()
    })
    .filter(|event| {
      let id = event.text_field("id").expect("a chat event carries a string id");
      !received.contains(id) && !marked.contains(id)
    })
    .map(ThreadEventData::event_value)
    .collect()
}

/// The mention ids of the session's pending summons for `platform`. A summon is pending while its event carries the
/// platform's block without `nudge_of`, no finished turn received its id, no lost-summon backfill marker names it, and
/// it has a mention. `read_mention` reads one platform's mention value as its id.
pub fn pending_summon_mention_ids<E: Borrow<ChatEvent>>(
  platform: &ThreadPlatform,
  store: &Store,
  session_id: &str,
  events: &[E],
  read_mention: impl Fn(&CompactValue) -> anyhow::Result<String>,
) -> anyhow::Result<HashSet<String>> {
  let backfill_key = platform.backfill_key();
  let received = reply_order::received_by_finished_turns(store, session_id, events)?;
  let mut marked: HashSet<String> = HashSet::new();
  for event in events {
    let event: &ChatEvent = event.borrow();
    if let Some(marker) = event.get(&backfill_key) {
      marked.extend(
        marker.get(event_types::INPUT_EVENT_ID).and_then(CompactValue::as_str).map(str::to_string),
      );
    }
  }
  let mut pending = HashSet::new();
  for event in events {
    let event: &ChatEvent = event.borrow();
    let Some(block) = event.get(platform.name).filter(|block| block.is_object()) else {
      continue;
    };
    if event.get("type").and_then(CompactValue::as_str) != Some(event_types::AGENT_MESSAGE) {
      continue;
    }
    let id = event["id"].as_str().expect("a chat event carries a string id");
    if block.get(event_types::NUDGE_OF).is_some() || received.contains(id) || marked.contains(id) {
      continue;
    }
    if let Some(mention) = block.get(platform.mention_key).filter(|mention| !mention.is_null()) {
      pending.insert(read_mention(mention)?);
    }
  }
  Ok(pending)
}

/// Clear the summon ack once its question is closed (`ack_clear`). The remove runs as its own logged task, and a block
/// without the platform's mention key has no ack to clear.
pub fn ack_clear(adapter: &Arc<dyn ThreadAdapter>, block: &Value, session_id: &str) {
  let platform = adapter.platform();
  if block.get(platform.mention_key).is_none_or(Value::is_null) {
    return;
  }
  let adapter = Arc::clone(adapter);
  let block = block.clone();
  spawn_logged(format!("{}-ack-clear-{session_id}", platform.name), async move {
    adapter.remove_ack(&block).await
  });
}

/// A session with its thread origin, as the reply path reads it (`require_thread_session`).
pub struct ThreadSession {
  pub meta: SessionMetadata,
  pub origin: Value,
}

/// The session's thread origin, or None when the slot holds none or null.
fn origin_of<'a>(meta: &'a SessionMetadata, platform: &ThreadPlatform) -> Option<&'a Value> {
  meta.extra(platform.origin_field).filter(|origin| !origin.is_null())
}

/// Load the session and the thread origin a read goes to (`thread_read_session`): `thread_choice` picks the place, so a
/// session with several places names one with `thread`. A session with no listener reads the thread it was summoned from,
/// whether or not another session listens to that thread now. Refusals: 404 unknown session, 409 when the session has no
/// thread of the platform, and the refusals of `thread_choice::choose_thread`.
pub async fn thread_read_session(
  platform: &ThreadPlatform,
  features: &FeatureContext,
  session_id: &str,
  thread: Option<&str>,
) -> Result<ThreadSession, ThreadReplyError> {
  chosen_session(platform, features, session_id, thread, Holder::Read).await
}

/// Load the session and its thread origin for a reply-path entry (`require_thread_session`). As `thread_read_session`,
/// plus 409 when the summons thread of a session with no place of its own has another listener now.
pub async fn require_thread_session(
  platform: &ThreadPlatform,
  features: &FeatureContext,
  session_id: &str,
  thread: Option<&str>,
) -> Result<ThreadSession, ThreadReplyError> {
  chosen_session(platform, features, session_id, thread, Holder::Refuse).await
}

async fn chosen_session(
  platform: &ThreadPlatform,
  features: &FeatureContext,
  session_id: &str,
  thread: Option<&str>,
  holder: Holder,
) -> Result<ThreadSession, ThreadReplyError> {
  let chosen = choose_thread(features, platform, session_id, thread, holder).await?;
  let meta = features
    .store
    .get_session(session_id)
    .await?
    .ok_or_else(|| ThreadReplyError::refused(StatusCode::NOT_FOUND, SESSION_NOT_FOUND_DETAIL))?;
  if chosen.origin.is_null() {
    return Err(ThreadReplyError::refused(
      StatusCode::CONFLICT,
      format!("Session has no {} thread", platform.display_name),
    ));
  }
  Ok(ThreadSession { meta, origin: chosen.origin })
}

/// Post `text` as written to the session's reply target, the thread that `thread` and the session's places choose
/// (`reply::reply_target`), and return the readback the CLI prints. A session with no place opens the operator's
/// direct-message place when the platform has one. The reply passes the freshness gate of its thread first. Its
/// `pictures` upload before the text posts, and share into the thread after the text posts and before the reply is
/// recorded. A refused share takes the reply's posts back.
///
/// Refusals: 404 unknown session, 409 no platform thread, 422 blank text, 422 a file-server link the place's members
/// can read (`assert_no_file_server_links`), and the gate's refusals of `reply::judge_reply`: 412 unread messages in
/// the thread, 403 `operator_absent`, 409 `answered_message_missing`, 502 `thread_read_failed`. Each gate refusal is
/// recorded on the session and posts nothing. 502 also when a chunk exhausted its retries or a picture did not share
/// (nothing is persisted then, and a reply with pictures takes its posts back).
#[allow(clippy::too_many_arguments)]
pub async fn post_reply_to_thread(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  session_id: &str,
  text: &str,
  thread: Option<&str>,
  request_id: Option<&str>,
  run_started_at: Option<&str>,
  pictures: &[PathBuf],
  agent_session: Option<&str>,
) -> Result<Value, ThreadReplyError> {
  let entered = Instant::now();
  let _session_guard = session_lock_for(session_id).lock_owned().await;
  let lock_ms = entered.elapsed().as_millis();
  let mut started = None;
  send_reply(
    adapter,
    handles,
    session_id,
    text,
    thread,
    request_id,
    run_started_at,
    pictures,
    agent_session,
    &mut started,
    lock_ms,
  )
  .await
  .map_err(|error| match &started {
    Some(dm) => dm.name_in(adapter.platform(), error),
    None => error,
  })
}

/// The body of `post_reply_to_thread`, under its session lock. `started` receives the direct message this call started.
#[allow(clippy::too_many_arguments)]
async fn send_reply(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  session_id: &str,
  text: &str,
  thread: Option<&str>,
  request_id: Option<&str>,
  run_started_at: Option<&str>,
  pictures: &[PathBuf],
  agent_session: Option<&str>,
  started: &mut Option<StartedDm>,
  lock_ms: u128,
) -> Result<Value, ThreadReplyError> {
  let locked = Instant::now();
  let mut steps = StepTimes::start();
  let features = &handles.features;
  let findings = features.unglossed_findings(&[text]).map_err(ThreadReplyError::failure)?;
  if let Some(reason) = cold_read_advice::refusal_of(&findings) {
    return Err(ThreadReplyError::refused(StatusCode::UNPROCESSABLE_ENTITY, reason));
  }
  let platform = adapter.platform();
  let config = features.config.get().map_err(ThreadReplyError::failure)?;
  let mut reply_target = reply::reply_target(features, platform, session_id, thread).await?;
  if str_methods::strip(text).is_empty() {
    return Err(ThreadReplyError::refused(StatusCode::UNPROCESSABLE_ENTITY, "Reply text is empty"));
  }
  let post_request_id = request_id.map(str::to_string).unwrap_or_else(|| {
    format!("operator-reply:{}", charliebot_store::control_events::new_request_id())
  });
  let created_after =
    run_started_at.map(str::to_string).unwrap_or_else(|| UtcDateTime::now().to_isoformat_text());
  let operator_only_links = application_route_links(text, config.server.port);
  let scan_context = ScanContext {
    server_port: config.server.port,
    charliebot_home: config.charliebot_home.clone(),
    session_dir: features.store.session_dir(session_id),
    user_home: PathBuf::from(paths::expanduser("~")),
  };
  // A session with no place opens the operator's direct-message place, whose root is the first body. The link check
  // and the picture uploads run first, so a refused reply leaves nothing in the direct message. The bodies post the
  // platform's link form of the text; the checks and the stored event keep the session's own.
  let opens_dm = reply_target.origin.is_null();
  let split = match platform.link_form {
    LinkForm::Slack => chunk_posted,
    LinkForm::Plain => chunk_text,
  };
  let dm_text = file_links::stamp_pages(text, config.server.public_url.as_deref(), session_id);
  let dm_bodies =
    session_root::bodies(features, platform, &config, session_id, &dm_text, split).await?;
  steps.mark("target");
  let address = if opens_dm { Value::Null } else { adapter.address_of(&reply_target.origin) };
  assert_no_file_server_links(adapter.as_ref(), &address, text, Some(&scan_context)).await?;
  file_links::assert_linked_pages_read(features, session_id, text, &scan_context).await?;
  let mut early_picture_ids = None;
  if opens_dm {
    early_picture_ids = Some(pictures::upload(adapter, pictures).await?);
    if let Some(request_id) = request_id
      && let Some(existing) =
        repeat_key::stored_reply_in_any_thread(features, platform, session_id, request_id, text)?
    {
      return Ok(reply_receipt(&existing, &operator_only_links, platform));
    }
    if agent_session.is_some_and(|agent| agent != session_id) {
      return Err(ThreadReplyError::refused(
        StatusCode::FORBIDDEN,
        "an agent may open a direct message only for its own session",
      ));
    }
    let first_key = format!("{post_request_id}#1");
    let (target, dm) =
      operator_dm::start_place(adapter, handles, session_id, &dm_bodies[0], &first_key).await?;
    reply_target = target;
    *started = Some(dm);
  }
  let address = adapter.address_of(&reply_target.origin);
  steps.mark("links");

  let chat_events = load_chat_events(features, session_id).await?;
  steps.mark("load_log");
  // The running turn's receipts name the inputs it received. The newest one carrying this platform's block binds the
  // reply's ack, and a receipt of a nudge resolves to the summon the nudge was posted for.
  let receipt_ids: Vec<String> =
    reply_order::running_receipts(&features.store, session_id, &chat_events)?
      .into_iter()
      .map(|receipt| receipt.input_event_id)
      .collect();
  steps.mark("receipts");
  // A reply answers only the summons of its own thread.
  let posted_thread = thread_id_of_origin(platform, &reply_target.origin)?;
  let own_receipts: Vec<String> = receipt_ids
    .into_iter()
    .filter(|id| {
      event_by_id(chat_events.as_slice(), id)
        .and_then(|event| event.get(platform.name).cloned())
        .is_none_or(|block| {
          (platform.listener.thread_of)(&block).is_none_or(|thread| thread == posted_thread)
        })
    })
    .collect();
  let bound = newest_thread_input(platform, &chat_events, &own_receipts);
  let summon = bound.as_ref().map(|(id, block)| summon_of(block, id));
  let ack_block = bound.as_ref().map(|(_, block)| (*block).clone());
  let event_id =
    request_id.map(|request_id| repeat_key::event_id(session_id, request_id, &posted_thread));
  if let Some(request_id) = request_id
    && let Some(existing) =
      repeat_key::stored_reply(features, platform, session_id, request_id, &posted_thread, text)?
  {
    return Ok(reply_receipt(&existing, &operator_only_links, platform));
  }
  steps.mark("stored_reply");
  // A direct message this call just opened has had no read: it holds no message from another person.
  let thread_reply_findings = if opens_dm {
    Vec::new()
  } else {
    let target = target_key(platform, &reply_target.origin)?;
    recorded_findings_for(features, session_id, text, &target)?
  };
  steps.mark("findings");

  // A direct message this call just opened holds only its own root: there is nothing to have read first, and an
  // operator answer that already arrived is the session's next turn.
  let thread_messages = if opens_dm {
    Vec::new()
  } else {
    reply::judge_reply(
      adapter,
      handles,
      session_id,
      &reply_target,
      summon.as_deref(),
      &config,
      &mut steps,
    )
    .await?
  };
  steps.mark("judge");
  let root_posted = opens_dm
    || session_root::retries_opening(
      adapter.as_ref(),
      &address,
      &chat_events,
      &thread_messages,
      &posted_thread,
      request_id,
      &dm_bodies[0],
    )
    .await?;
  let bodies = if root_posted {
    dm_bodies
  } else if dm_text != text && adapter.is_operator_dm(&address).await? {
    split(&dm_text, platform.max_post_chars)
  } else {
    split(text, platform.max_post_chars)
  };
  // Where the platform itself drops a repeated key, across threads too, the key names the thread.
  let key_base = if platform.recheck_after_failed_post {
    post_request_id.clone()
  } else {
    repeat_key::in_thread(&post_request_id, &posted_thread)
  };
  let mut post_keys: Vec<String> =
    (1..=bodies.len()).map(|number| format!("{key_base}#{number}")).collect();
  // The root of a direct message posts before its thread exists, so its key holds no thread.
  if root_posted {
    post_keys[0] = format!("{post_request_id}#1");
  }
  let picture_ids = match early_picture_ids {
    Some(ids) => ids,
    None => pictures::upload(adapter, pictures).await?,
  };
  let outgoing = Outgoing {
    address: &address,
    session_id,
    bodies: &bodies,
    post_keys: &post_keys,
    root_posted,
    created_after: &created_after,
    thread_messages: &thread_messages,
    picture_ids: &picture_ids,
  };
  steps.mark("bodies_pictures");
  let checks_ms = locked.elapsed().as_millis();
  let posting = Instant::now();
  let picture_links = delivery::deliver(adapter, handles, started, &outgoing).await?;
  let post_ms = posting.elapsed().as_millis();

  let chars = text.chars().count();
  drop(bound);
  // The store appends to its cached event list in place. Release the Arc before the same write.
  drop(chat_events);
  let mut payload = json!({"chars": chars, "chunks": bodies.len(), (REPLY_THREAD): posted_thread});
  if !thread_reply_findings.is_empty() {
    payload["findings"] = json!(thread_reply_findings);
  }
  let _event = if let (Some(request_id), Some(event_id)) = (request_id, event_id.as_deref()) {
    let event = json!({
      "id": event_id,
      (event_types::REQUEST_ID): request_id,
      "type": platform.reply_event_type,
      "content": text,
      (platform.reply_event_type): payload,
    });
    let epoch = features.store.prime_aggregator(session_id).await?;
    let event = {
      let (guard, stored) = features
        .store
        .lock_with_stored_event(session_id, Some(event_id), || async {
          Ok(features.store.control_lock().await)
        })
        .await?;
      if let Some(existing) = charliebot_store::control_events::replay_request_event(
        stored.iter(),
        event_id,
        request_id,
        platform.reply_event_type,
        text,
        None,
      )? {
        guard.release().await?;
        return Ok(reply_receipt(&existing, &operator_only_links, platform));
      }
      let event = features.store.append_chat_event_locked(&guard, session_id, event)?;
      guard.release().await?;
      event
    };
    features.store.announce_appended_event(session_id, &event, epoch).await?;
    event
  } else {
    features
      .store
      .persist_and_broadcast(
        session_id,
        json!({
          "type": platform.reply_event_type,
          "content": text,
          (platform.reply_event_type): payload,
        }),
      )
      .await?
  };
  if let Some(block) = &ack_block {
    ack_clear(adapter, block, session_id);
  }
  let over_budget = is_over_budget(chars);
  let event = format!("{}_reply_posted", platform.name);
  let thread = adapter.log_fields(&address);
  tracing::info!(
    %event,
    session = session_id,
    thread = %thread,
    chars,
    chunks = bodies.len(),
    over_budget,
    budget = REPLY_BUDGET_CHARS,
    lock_ms,
    checks_ms,
    post_ms,
    steps_ms = steps.line(),
  );
  let note = operator_only_note(&operator_only_links);
  let mut readback = json!({
    "posted": true,
    "text": text,
    "operator_only_note": note,
    "chars": chars,
    "chunks": bodies.len(),
    (OVER_BUDGET_FIELD): over_budget,
  });
  pictures::add_links(&mut readback, &picture_links);
  Ok(readback)
}

/// The thread id of a reply target's origin.
fn thread_id_of_origin(
  platform: &ThreadPlatform,
  origin: &Value,
) -> Result<String, ThreadReplyError> {
  (platform.listener.thread_of)(origin).ok_or_else(|| {
    ThreadReplyError::failure(format!("the {} origin carries no thread id", platform.name))
  })
}

async fn persist_request_event(
  features: &FeatureContext,
  session_id: &str,
  request_id: &str,
  event_type: &str,
  content: &str,
  fields: Map<String, Value>,
) -> Result<ChatEvent, ThreadReplyError> {
  let event_id = charliebot_store::control_events::stable_request_event_id(session_id, request_id);
  let epoch = features.store.prime_aggregator(session_id).await?;
  let event = {
    let (guard, stored) = features
      .store
      .lock_with_stored_event(session_id, Some(&event_id), || async {
        Ok(features.store.control_lock().await)
      })
      .await?;
    let request_fields = Value::Object(fields.clone());
    if let Some(existing) = charliebot_store::control_events::replay_request_event(
      stored.iter(),
      &event_id,
      request_id,
      event_type,
      content,
      Some(&request_fields),
    )? {
      guard.release().await?;
      return Ok(existing.into());
    }
    let mut event = json!({"id": event_id, (event_types::REQUEST_ID): request_id, "type": event_type, "content": content});
    for (key, value) in fields {
      event[key] = value;
    }
    let event = features.store.append_chat_event_locked(&guard, session_id, event)?;
    guard.release().await?;
    event
  };
  features.store.announce_appended_event(session_id, &event, epoch).await?;
  Ok(event)
}

/// One notice a thread path posts and records: the text the thread receives, the content the session log records for
/// it, and the platform block field under which the log names the summon the notice answers.
struct ThreadNotice<'a> {
  text: &'a str,
  content: String,
  field_key: String,
}

/// Posts one notice into the thread at `block` and records it on `session_id`: the keyed post, then one
/// `assistant_error` event whose content is `content` under `field_key`, then the summon's ack cleared. `request_id`
/// names both writes, so a replay finds the event it already wrote. Returns whether the platform accepted the post; a
/// refused post records nothing.
#[allow(clippy::too_many_arguments)] // Each value the notice writes is named at its call site, so the list stays long.
async fn post_notice(
  adapter: &Arc<dyn ThreadAdapter>,
  features: &Arc<FeatureContext>,
  session_id: &str,
  block: &Value,
  summon_id: &str,
  request_id: &str,
  created_after: &str,
  notice: ThreadNotice<'_>,
) -> Result<bool, ThreadReplyError> {
  if !post_with_retry(
    adapter.as_ref(),
    block,
    notice.text,
    session_id,
    &format!("{request_id}#1"),
    created_after,
    None,
  )
  .await?
  {
    return Ok(false);
  }
  let mut fields = Map::new();
  fields.insert(notice.field_key, json!({event_types::INPUT_EVENT_ID: summon_id}));
  persist_request_event(
    features,
    session_id,
    request_id,
    event_types::ASSISTANT_ERROR,
    &notice.content,
    fields,
  )
  .await?;
  ack_clear(adapter, block, session_id);
  Ok(true)
}

/// The content the session log records after a thread was told that a mention got no reply from its round or the
/// nudge round.
fn no_reply_record(platform: &ThreadPlatform) -> String {
  format!(
    "This {} mention got no reply from its round or the nudge round; the thread was told so.",
    platform.display_name
  )
}

/// Whether the log holds the nudge sent after a failed turn for summon_id.
pub fn nudged<E: ThreadEventData>(
  platform: &ThreadPlatform,
  events: &[E],
  summon_id: &str,
) -> bool {
  events.iter().any(|event| {
    event.text_field("type") == Some(event_types::AGENT_MESSAGE)
      && event
        .field_value(platform.name)
        .as_ref()
        .and_then(|block| block.get(event_types::NUDGE_OF))
        .and_then(Value::as_str)
        == Some(summon_id)
  })
}

/// The guidance a thread turn that ended without a reply leaves behind: the nudge it hands its master, and the reason
/// the `thread-reply` check blocks the round.
fn failed_turn_guidance(platform: &ThreadPlatform, unanswered: Option<&str>) -> String {
  let named = unanswered
    .map(|threads| format!(" The unanswered thread(s): --thread {threads}."))
    .unwrap_or_default();
  format!(
    "{} thread: the round answering this mention ended without posting a reply. Decide now:\n\
     when the thread should hear something, post a reply; when the message calls for none (Summons and replies\n\
     in `thread_reply_format.md`), end this round. The thread then gets a one-line notice,\n\
     unless a reply this round sent was refused (that refusal's error is in this session's log), or the summon is from\n\
     another person and this round ends cleanly; in those cases the thread gets none.{named}",
    platform.display_name
  )
}

/// Preserves the thread's existing nudge and notice path for a run that ended on a member failure or quota handoff.
pub async fn audit_failed_turn(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  session_id: &str,
  done: &Value,
) -> Result<bool, ThreadReplyError> {
  let features = &handles.features;
  let platform = adapter.platform();
  let Some(meta) = features.store.get_session(session_id).await? else {
    return Ok(false);
  };
  if origin_of(&meta, platform).is_none() {
    return Ok(false);
  }
  let chat_events = load_chat_events(features, session_id).await?;
  let receipts = reply_order::turn_receipts(&features.store, session_id, done, &chat_events)
    .map_err(ThreadReplyError::failure)?;
  if receipts.is_empty() {
    return Ok(false);
  }
  let summons = summons_by_thread(platform, &chat_events, receipts);
  let several = summons.len() > 1;
  let mut acted = false;
  for (receipt, target) in summons {
    let summon_id = summon_of(&target, &receipt.input_event_id);
    if !event_by_id(&chat_events, &summon_id)
      .is_some_and(|summon| summon_carries_mention(platform, &summon))
    {
      continue;
    }
    if replied(platform, &receipt, &target, &chat_events)? {
      continue;
    }

    if target.get(event_types::NUDGE_OF).is_none() {
      if nudged(platform, &chat_events, &summon_id) {
        continue;
      }
      let mut unanswered = (platform.listener.thread_of)(&target);
      if !several
        && let Some(thread) = &unanswered
        && answers_by_default(platform, features, session_id, thread).await?
      {
        unanswered = None;
      }
      let text = failed_turn_guidance(platform, unanswered.as_deref());
      let mut block = Map::new();
      // The sender role lets the nudge round's check end quietly for another person's summon (`quiet_round`).
      for key in platform.block_keys.iter().copied().chain([SENDER_ROLE]) {
        if let Some(value) = target.get(key) {
          block.insert(key.to_string(), value.clone());
        }
      }
      block.insert(event_types::NUDGE_OF.to_string(), json!(summon_id));
      let dispatcher = &handles.tasks.dispatch;
      let stored = dispatcher
        .admit_input(
          session_id,
          event_types::AGENT_MESSAGE,
          &text,
          charliebot_store::control_events::ACTOR_AGENT,
          json!({
            (event_types::REQUEST_ID): format!("{}-nudge:{summon_id}", platform.name),
            (event_types::FROM_SESSION): session_id,
            (event_types::FROM_SESSION_NAME): platform.display_name,
            "fields": {(platform.name): Value::Object(block)},
          }),
        )
        .await?;
      let nudge_id =
        stored.get("id").and_then(ChatEvent::as_str).expect("a persisted event carries its id");
      spawn_master_wake(
        handles,
        format!("{}-nudge-{session_id}", platform.name),
        session_id,
        &text,
        nudge_id,
        platform.display_name,
      );
      acted = true;
      continue;
    }

    if noticed(platform, &chat_events, &summon_id)
      || reply::refused_reply(platform, &chat_events, &summon_id)
    {
      continue;
    }
    let summon_event = event_by_id(&chat_events, &summon_id)
      .context("a nudge references its original summon event")?;
    let created_after = summon_event
      .get("timestamp")
      .and_then(Value::as_str)
      .context("a summon event has a timestamp")?;
    let request_id = format!("{}-notice:{summon_id}", platform.name);
    let notice = ThreadNotice {
      text: NO_REPLY_NOTICE,
      content: no_reply_record(platform),
      field_key: platform.notice_key(),
    };
    if post_notice(
      adapter,
      features,
      session_id,
      &target,
      &summon_id,
      &request_id,
      created_after,
      notice,
    )
    .await?
    {
      acted = true;
    }
  }
  Ok(acted)
}
/// Whether a turn of `meta`'s session is a thread turn of `platform`: the session is bound to a thread of the
/// platform, by its stored origin or by a listener file that names a place of it.
pub fn thread_applies_to_turn(
  features: &FeatureContext,
  meta: &SessionMetadata,
  platform: &ThreadPlatform,
) -> anyhow::Result<bool> {
  if origin_of(meta, platform).is_some() {
    return Ok(true);
  }
  let config = features.config.get()?;
  listens_to_place(&config.charliebot_home, platform.name, &meta.id)
}

/// The content a summon event stores: the inbound message's text, or the platform's summon line when the message carries
/// no text (an attachment alone). The text is what a delegation quotes, so it is the message as the thread wrote it.
pub fn summon_content(platform: &ThreadPlatform, text: Option<&str>) -> String {
  match text {
    Some(text) if !text.trim().is_empty() => text.to_string(),
    _ => platform.summon_line.to_string(),
  }
}

/// Whether a summon event carries the platform's mention block, which every thread summon writes with its message id.
/// The thread checks read a summon's identity through this one test, so a summon's text never decides it.
pub fn summon_carries_mention(platform: &ThreadPlatform, summon: &Value) -> bool {
  summon
    .get(platform.name)
    .and_then(|block| block.get(platform.mention_key))
    .is_some_and(|mention| !mention.is_null())
}

/// The newest summons of each thread that the turn's `receipts` name, with its receipt, in log order. A thread's other
/// messages carry the block too, so only an input with the mention key is a summons.
fn summons_by_thread<E: ThreadEventData>(
  platform: &ThreadPlatform,
  events: &[E],
  receipts: Vec<Receipt>,
) -> Vec<(Receipt, Value)> {
  let mut newest: Vec<(Option<String>, Receipt, Value)> = Vec::new();
  for event in events {
    let Some(id) = event.text_field("id") else { continue };
    let Some(receipt) = receipts.iter().find(|receipt| receipt.input_event_id == id) else {
      continue;
    };
    let event = event.event_value();
    if !summon_carries_mention(platform, &event) {
      continue;
    }
    let block = event.get(platform.name).expect("a summons carries its block").clone();
    let thread = (platform.listener.thread_of)(&block);
    newest.retain(|(held, ..)| *held != thread);
    newest.push((thread, receipt.clone(), block));
  }
  newest.into_iter().map(|(_, receipt, block)| (receipt, block)).collect()
}

/// Boot pass over every thread-bound session. Returns how many lost-summon notices it posted (`backfill_lost_summons`).
/// A session with a turn running or waiting is left alone: its summons belong to that turn's end. An idle session
/// reports each summon that no finished turn received. A second pass finds nothing, because the predicate reads the
/// log.
pub async fn backfill_lost_summons(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
) -> Result<usize, ThreadReplyError> {
  let features = &handles.features;
  let platform = adapter.platform();
  // Archived sessions are included: a thread can be summoned again.
  let sessions = blocking(features, |store| store.load_session_metas(None)).await?;
  let mut reported = 0;
  for meta in sessions {
    if origin_of(&meta, platform).is_none() {
      continue;
    }
    if master_queue::session_is_busy(&handles.tasks.queue, &meta.id) {
      continue;
    }
    {
      let _session_guard = session_lock_for(&meta.id).lock_owned().await;
      let (chat_events, received) = backfill_read::read(features, &meta.id).await?;
      let lost = lost_summons(platform, &chat_events, &received);
      for event in &lost {
        let summon_id = event_id(event).to_string();
        let block = event.get(platform.name).expect("lost summons carry their block");
        let request_id = format!("{}-lost:{summon_id}", platform.name);
        let created_after = event
          .get("timestamp")
          .and_then(Value::as_str)
          .expect("a lost summon event has a timestamp");
        let content = format!(
          "This {} summon was still queued when the server restarted, and no round answered it; the thread has the \
           details.",
          platform.display_name
        );
        let notice =
          ThreadNotice { text: LOST_SUMMON_NOTICE, content, field_key: platform.backfill_key() };
        if !post_notice(
          adapter,
          features,
          &meta.id,
          block,
          &summon_id,
          &request_id,
          created_after,
          notice,
        )
        .await?
        {
          continue;
        }
        reported += 1;
        let log_event = format!("{}_backfill_lost_summon", platform.name);
        let thread = adapter.log_fields(block);
        tracing::info!(event = %log_event, session = %meta.id, thread = %thread, input_event_id = %summon_id);
      }
    }
  }
  Ok(reported)
}

/// The mention round claims its thread for the session and cancels the armed follows (`consume_mention`).
pub async fn consume_mention(
  platform: &ThreadPlatform,
  handles: &Arc<Handles>,
  session_id: &str,
  origin: &Value,
  label: &str,
  mention_id: &str,
) -> Result<(), ThreadReplyError> {
  let features = &handles.features;
  arrival::claim_thread_for_mention(platform, features, session_id, origin, label, mention_id)
    .await?;
  let cancelled = cancel_armed_follow_triggers(platform, handles, session_id).await?;
  if cancelled > 0 {
    let event = format!("{}_follow_trigger_cancelled_for_mention", platform.name);
    tracing::info!(%event, session = session_id, cancelled);
  }
  Ok(())
}

/// Group a summon session under `label` unless it already has a group (`ensure_group`). It is best effort: a failure
/// logs `<name>_group_assignment_failed` and nothing else changes.
pub async fn ensure_group(
  platform: &ThreadPlatform,
  features: &FeatureContext,
  session_id: &str,
  label: &str,
) {
  if let Err(error) = assign_group(platform, features, session_id, label).await {
    let event = format!("{}_group_assignment_failed", platform.name);
    tracing::warn!(%event, session = session_id, label, error = %error);
  }
}

async fn assign_group(
  platform: &ThreadPlatform,
  features: &FeatureContext,
  session_id: &str,
  label: &str,
) -> StoreResult<()> {
  let Some(meta) = features.store.get_session(session_id).await? else {
    return Ok(());
  };
  if origin_of(&meta, platform).is_none()
    || meta.group.as_deref().is_some_and(|group| !group.is_empty())
  {
    return Ok(());
  }
  features.store.set_group(session_id, Some(label)).await?;
  Ok(())
}

/// The arguments of `accept_summon`: the resolved session, the label naming the session and its group, the thread
/// origin, the summon block (the platform's persisted marker payload), the summon line, the mentioning user, and the
/// sender's role as intake decided it.
pub struct Summon<'a> {
  pub session_id: &'a str,
  pub label: &'a str,
  pub origin: &'a Value,
  pub block: &'a Value,
  pub content: &'a str,
  pub user: Option<&'a str>,
  /// The name the thread's sender goes by (`ThreadAdapter::sender_label`): the name the message's input carries.
  pub sender: &'a str,
  pub role: SenderRole,
}

/// Route a new thread session: the router answers from the whole thread, and an answer that is not routed, or a router
/// failure, leaves the session on the unrouted backend (`unrouted_backend`). The route the session keeps says why
/// (`thread not routed`, `router failed: …`).
async fn route_thread_session(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Handles,
  session_id: &str,
  origin: &Value,
) -> Result<(Option<String>, Option<BackendRoute>), ThreadReplyError> {
  let features = &handles.features;
  let cfg = features.config.get().map_err(ThreadReplyError::failure)?;
  if cfg.backends.routing.is_none() {
    return Ok((unrouted_backend(&cfg), None));
  }

  let messages = adapter.read_thread(origin, &cfg).await.map_err(ThreadReplyError::failure)?;
  let text = messages
    .iter()
    .map(|message| match message.user.as_deref() {
      Some(user) => format!("{user}: {}", message.text),
      None => message.text.clone(),
    })
    .collect::<Vec<_>>()
    .join("\n");
  let candidates = cfg
    .backends
    .options
    .iter()
    .map(|option| option.id.clone())
    .chain(cfg.backends.pools.iter().map(|pool| pool.id.clone()))
    .collect::<Vec<_>>();
  let pool = &handles.tasks.pool;
  let decided = match pool.route(&cfg, CallClass::Thread.key(), &text, &candidates, None).await {
    Ok(answer) => {
      pool.decide(&cfg, CallClass::Thread.key(), answer).map_err(ThreadReplyError::failure)?
    }
    Err(error) => {
      tracing::warn!(event = "thread_route_failed", session = session_id, error = %error);
      RoutedRequest::failed(&error)
    }
  };
  let backend = match decided.target {
    RouteTarget::NotRouted | RouteTarget::Cooling(_) => unrouted_backend(&cfg),
    RouteTarget::Backend(backend_id) => Some(backend_id),
  };
  Ok((backend, Some(decided.route)))
}

/// The backend a thread session takes when the router does not route it: the `backends.calls.thread` target, else the
/// `backends.calls.new_session` target, else `None`, which the session's create refuses.
fn unrouted_backend(cfg: &CharlieBotConfig) -> Option<String> {
  match cfg
    .backends
    .calls
    .get(CallClass::Thread)
    .or_else(|| cfg.backends.calls.get(CallClass::NewSession))
  {
    None => None,
    Some(CallTarget::Backend(backend_id)) => Some(backend_id.clone()),
    Some(CallTarget::Session) => {
      unreachable!("the config loader refuses session on backends.calls.thread and new_session")
    }
  }
}

/// Read thread messages after the session's own read point and before `mention_id`, oldest first.
async fn summon_backlog(
  adapter: &dyn ThreadAdapter,
  features: &FeatureContext,
  session_id: &str,
  origin: &Value,
  mention_id: &str,
) -> Result<Vec<ThreadMessage>, ThreadReplyError> {
  let platform = adapter.platform();
  features.store.get_session(session_id).await?.ok_or_else(|| {
    ThreadReplyError::failure(format!("the summon path resolves session {session_id} first"))
  })?;
  let config = features.config.get().map_err(ThreadReplyError::failure)?;
  let messages = adapter.read_thread(origin, &config).await.map_err(ThreadReplyError::failure)?;
  // Another session's read point, an archived channel listener's included, says nothing about what this one has read.
  let read_point = arrival::holding_file(features, platform, origin)?
    .filter(|(_, file)| file.session_id == session_id)
    .and_then(|(target, file)| file.read_points.get(&target.read_key).cloned());
  Ok(unread_before_mention(&messages, read_point.as_deref(), mention_id, platform.id_key))
}

/// Accept one summon: resolve the session, persist the summon, fire the round, and light the ack (`accept_summon`).
/// The session is created as a manager root named `<label> <local time>` and born with the origin, or reused. A
/// session archived by the operator is unarchived and its task-tree change broadcast, and an archived task chain is
/// reopened before the mention's input is admitted. The input carries the thread's unread human messages posted before
/// the mention, and the read point moves to the mention once that input is admitted. Returns the session id.
pub async fn accept_summon(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  summon: Summon<'_>,
) -> Result<String, ThreadReplyError> {
  let features = &handles.features;
  let platform = adapter.platform();
  let mut fields = match adapter.log_fields(summon.block) {
    Value::Object(fields) => fields,
    other => {
      return Err(ThreadReplyError::failure(format!("log fields are not an object: {other}")));
    }
  };
  fields.insert(format!("{}_user", platform.name), json!(summon.user));
  let thread = Value::Object(fields);
  let session_id = summon.session_id;
  // The block the input stores, the replay's comparison included: a replay must match what the first admission stored.
  let admitted_block = arrival::summon_block(summon.block, summon.user, summon.role);
  let mention_id =
    summon.block.get(platform.mention_key).and_then(Value::as_str).ok_or_else(|| {
      ThreadReplyError::failure(format!("the summon block carries no {}", platform.mention_key))
    })?;
  let request_id = reopen::mention_request_id(platform.name, mention_id);
  let answer_thread = (platform.listener.thread_of)(summon.origin).ok_or_else(|| {
    ThreadReplyError::failure(format!("the {} origin carries no thread id", platform.name))
  })?;
  let reply_place = arrival::reply_place(summon.label, &answer_thread);
  let _session_guard = session_lock_for(session_id).lock_owned().await;
  let existing_session = features.store.get_session(session_id).await?;
  if existing_session.is_some() {
    let events = features.store.load_all_facts_view_sync(session_id)?;
    let event_id =
      charliebot_store::control_events::stable_request_event_id(session_id, &request_id);
    let mut fields = Map::new();
    fields.insert(platform.name.to_string(), admitted_block.clone());
    // The replay compares every stored field. The stored place line is taken as it is: a summons stored before the line
    // existed has none, and a renamed place does not turn a replay into a conflict.
    let stored_place = events
      .iter()
      .map(ChatEvent::to_value)
      .find(|event| event["id"].as_str() == Some(event_id.as_str()))
      .and_then(|event| event.get(arrival::REPLY_PLACE).cloned());
    if let Some(place) = stored_place {
      fields.insert(arrival::REPLY_PLACE.to_string(), place);
    }
    let extra_fields = Value::Object(fields);
    if charliebot_store::control_events::replay_request_event(
      events.iter(),
      &event_id,
      &request_id,
      event_types::AGENT_MESSAGE,
      summon.content,
      Some(&extra_fields),
    )?
    .is_some()
    {
      return Ok(session_id.to_string());
    }
  }

  match existing_session {
    None => {
      let name = format!("{} {}", summon.label, local_time());
      let (backend, route) =
        route_thread_session(adapter, handles, session_id, summon.origin).await?;
      features
        .store
        .create_task(
          CreateTask {
            request_id: format!("{}-summon-{session_id}", platform.name),
            task_parent_id: None,
            profile: TaskProfile::Manager,
            task: None,
            name: Some(name),
            backend,
            group: None,
            session_id: Some(session_id.to_string()),
          },
          TaskCaller::System,
          archive_policy::creation_slot_values(
            features,
            platform.origin_field,
            summon.origin.clone(),
          )?,
        )
        .await?;
      if let Some(route) = route {
        features
          .store
          .update_slot_fields(
            session_id,
            backend_pool::METADATA_OWNER,
            Map::from_iter([("route".to_string(), json!(route))]),
          )
          .await?;
      }
      let event = format!("{}_mention_session_created", platform.name);
      tracing::info!(%event, thread = %thread, session = session_id);
    }
    Some(meta) if meta.status == SessionStatus::Archived => {
      features.store.unarchive_session(session_id).await?;
      archive_policy::write_binding_policy(features, session_id).await?;
      let event = format!("{}_mention_session_unarchived", platform.name);
      tracing::info!(%event, thread = %thread, session = session_id);
      // The unarchive write alone notifies nobody: an open sidebar refetches only on a task-tree notification.
      features.store.broadcast_task_tree_changed(session_id).await?;
    }
    Some(_) => {
      archive_policy::write_binding_policy(features, session_id).await?;
      let event = format!("{}_mention_session_existing", platform.name);
      tracing::info!(%event, thread = %thread, session = session_id);
    }
  }

  let dispatcher = &handles.tasks.dispatch;
  // A mention reopens an archived chain, an archived ancestor's included, before its input is admitted. A non-mention
  // message never reaches this path, so an archived session takes no input from one (`backfill::land_taken`).
  // The backlog is read before the read point moves. The round input carries it, and the mention consumes the read point
  // only once that input is admitted.
  let backlog =
    summon_backlog(adapter.as_ref(), features, session_id, summon.origin, mention_id).await?;
  let labels = adapter.backlog_labels(&backlog).await?;
  let content = with_backlog(summon.content, &backlog, &labels);
  dispatcher
    .reopen_chain_for_input(session_id, &request_id, &format!("{} mention", platform.name))
    .await?;
  ensure_group(platform, features, session_id, summon.label).await;
  let stored = dispatcher
    .admit_input(
      session_id,
      event_types::AGENT_MESSAGE,
      &content,
      charliebot_store::control_events::ACTOR_AGENT,
      json!({
        (event_types::REQUEST_ID): request_id,
        (event_types::FROM_SESSION): session_id,
        (event_types::FROM_SESSION_NAME): summon.sender,
        "fields": {(platform.name): admitted_block, (arrival::REPLY_PLACE): reply_place},
      }),
    )
    .await?;
  consume_mention(platform, handles, session_id, summon.origin, summon.label, mention_id).await?;
  let round_event_id = stored
    .get("id")
    .and_then(ChatEvent::as_str)
    .expect("a persisted event carries its id")
    .to_string();
  let event = format!("{}_mention_round_started", platform.name);
  tracing::info!(%event, thread = %thread, session = session_id, user_event_id = %round_event_id);

  spawn_master_wake(
    handles,
    format!("{}-round-{session_id}", platform.name),
    session_id,
    &content,
    &round_event_id,
    platform.display_name,
  );
  let adapter_for_ack = Arc::clone(adapter);
  let block = summon.block.clone();
  spawn_logged(format!("{}-ack-{session_id}", platform.name), async move {
    adapter_for_ack.add_ack(&block).await
  });
  Ok(session_id.to_string())
}

/// Run `future` as its own task. A failure logs `background_task_failed`.
pub(crate) fn spawn_logged<E, F>(name: String, future: F) -> JoinHandle<()>
where
  E: Display,
  F: Future<Output = Result<(), E>> + Send + 'static,
{
  tokio::spawn(async move {
    if let Err(error) = future.await {
      tracing::error!(task_name = %name, error = %error, "{}", event_types::BACKGROUND_TASK_FAILED_EVENT);
    }
  })
}

/// Wake the session's manager on one input, as a logged task (the round wake and the nudge wake).
pub(crate) fn spawn_master_wake(
  handles: &Arc<Handles>,
  task_name: String,
  session_id: &str,
  content: &str,
  input_id: &str,
  from_session_name: &str,
) {
  let handles = Arc::clone(handles);
  let session_id = session_id.to_string();
  let content = content.to_string();
  let input_id = input_id.to_string();
  let from_session_name = from_session_name.to_string();
  spawn_logged(task_name, async move {
    master_trigger::trigger_master(
      &handles.features,
      &handles.tasks.dispatch,
      TriggerMasterRequest {
        session_id: &session_id,
        summary: &content,
        input_id: Some(&input_id),
        event_type: event_types::AGENT_MESSAGE,
        actor: charliebot_store::control_events::ACTOR_AGENT,
        from_session: Some(&session_id),
        from_session_name: Some(&from_session_name),
        pull_back: true,
      },
    )
    .await
  });
}

/// The session's chat-event `type`.
/// The chat event's `id`. The store stamps every event with one, so a missing id is a broken log.
fn event_id(event: &Value) -> &str {
  event.get("id").and_then(Value::as_str).expect("a chat event carries a string id")
}

/// The house-timezone wall clock of a session name: `YYYY-MM-DD HH:MM`.
fn local_time() -> String {
  Utc::now().with_timezone(&house_timezone()).format("%Y-%m-%d %H:%M").to_string()
}

#[cfg(test)]
mod tests;
