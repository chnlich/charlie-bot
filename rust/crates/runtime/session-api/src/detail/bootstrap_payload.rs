//! The bootstrap payload that the session page and the bootstrap route serve: the payload's build, its trim to the
//! first-screen budget, and the inputs its memos key on.

use std::fmt::Display;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;

use charliebot_agents::model_pool::MISSING_BACKEND_OPTION;
use charliebot_compat::compression::gzip_level_one;
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types;
use charliebot_core::timefmt;
use charliebot_services::RuntimeHooks;
use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
use charliebot_store::projection::{EVENT_COUNT_FIELD, PENDING_DRAFT_FIELD};
use charliebot_store::{
  ChatEvent, CompactValue, SharedChatEvent, Store, StoreError, StoreResult, TaskTreeActivity,
  path_error,
};
use serde_json::{Map, Value};

use super::live_state::LiveState;
use super::operator_names;
use crate::model_switch::{MODEL_SWITCH_FIELD, model_switch_in_force};
use crate::{api, listener_overlay, listing, worker_transcript};

pub(super) const BOOTSTRAP_MESSAGE_LIMIT: usize = 40;

/// The bootstrap field of the For-you rows before the first screen, oldest first. Every session carries it; a worker
/// or thread session carries an empty array.
pub const OLDER_FOR_YOU_FIELD: &str = "older_for_you";

/// The bootstrap field of the session's plan registry: the `/plans` answer, so the page draws its
/// plan cards in the first row's frame. A session whose plans file loads carries it while the
/// registry's gzip bytes are within [`PLAN_REGISTRY_WIRE_CAP_BYTES`]. A session without plans carries
/// empty lists; a registry over the cap, or a plans file that does not load, omits it. The first
/// screen's wire budget counts the field.
pub(super) const PLAN_REGISTRY_FIELD: &str = "plan_registry";

/// The bootstrap field of the "new since your last visit" marker's exact count: how many rows after the
/// session's stored `last_seen_seq` the marker counts — the events whose render is one of the rows the
/// unread dot counts. The field is absent without a stored position, so a first visit draws no marker.
pub const NEW_SINCE_SEEN_COUNT_FIELD: &str = "new_since_seen_count";

/// The gzip bytes above which the bootstrap answer leaves out the plan registry: `gzip_level_one` of
/// the registry's JSON, the measure the first-screen budget uses. The page then reads the registry
/// from `/plans`, the path it takes when the field is missing. The cap is applied before the
/// first-screen trim, so the trim measures the answer that is served.
pub(super) const PLAN_REGISTRY_WIRE_CAP_BYTES: usize = 2 * 1024;

/// The wire budget of the bootstrap's first screen. The payload trims its message tail until its
/// gzip, plan registry included, fits the budget, so a switch's own transfer sets its time on a
/// slow link. The messages the budget drops reach the page through the scroll-up paging the tail's
/// cursor already feeds.
pub(super) const FIRST_SCREEN_WIRE_BUDGET_BYTES: usize = 10 * 1024;

/// The bootstrap payload of one build, with the wire bytes the payload takes without the first
/// screen's trim.
pub struct BootstrapPayload {
  pub value: Value,
  /// The gzip bytes the untrimmed payload takes: what the trim saved, and the size a realistic
  /// switch target's content has to reach (`BOOTSTRAP_UNTRIMMED_BYTES_HEADER`).
  pub untrimmed_wire_bytes: usize,
}

/// The bootstrap payload for a session, shared with the future index-page owner.
///
/// The payload renders the session's message tail trimmed to [`FIRST_SCREEN_WIRE_BUDGET_BYTES`] on
/// the wire, with the plan registry counted in that wire, so the switch's own transfer sets its time
/// on a slow link. The trim drops the tail's oldest whole turns and moves the paging cursor onto the
/// first kept one. The dropped history still reaches the page through scroll-up paging. The tail's
/// newest visible row always renders on the first screen. When the turn holding it (the running turn,
/// or the last finished one while nothing runs) is over the budget alone, the cut lands inside that
/// turn, keeping its newest events that fit, and the payload may then exceed the budget by that row.
pub fn build_bootstrap_payload(
  store: &Store,
  hooks: &RuntimeHooks,
  cfg: &CharlieBotConfig,
  meta: &SessionMetadata,
) -> StoreResult<BootstrapPayload> {
  let response_meta = response_metadata(store, meta)?;
  let mut worker_summary = None;
  // The tail the payload renders, oldest first, with the ordinal of its first slot in the space
  // the session's older pages read. That ordinal is a message ordinal in a worker's transcript
  // projection, and an event index for every other session, whose events fold to messages one to
  // many. The events branch keeps the fold of the whole tail, which is the payload's first trim step.
  // `new_since_seen_count` is the marker's exact count in the same index space, `None` without a
  // stored `last_seen_seq`.
  enum Tail {
    Slots { messages: Vec<Value>, start: usize },
    Events { events: Vec<ChatEvent>, start: usize, messages: Vec<Value> },
  }
  let (tail, pending_draft, event_count, newest, new_since_seen_count) =
    if meta.profile == TaskProfile::Worker {
      let transcript = worker_transcript::load_worker_transcript(store, &meta.id)?;
      let (messages, oldest, _has_more) = transcript.projection.tail(BOOTSTRAP_MESSAGE_LIMIT);
      worker_summary = Some(transcript.summary.clone());
      let pending_draft = transcript.projection.pending_draft().cloned();
      let event_count = transcript.projection.event_count();
      // The transcript's events are unstamped, so a message's `event_index` is its position here, and
      // the stored position compares against positions the same way.
      let new_since_seen_count = meta.last_seen_seq.map(|last_seen| {
        transcript
          .events
          .iter()
          .enumerate()
          .filter(|&(index, event)| (index as u64) > last_seen && counts_as_new_since(event))
          .count() as u64
      });
      let separators: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, message)| message["role"] == event_types::SEPARATOR_ROLE)
        .map(|(index, _)| index)
        .collect();
      let rows = messages
        .iter()
        .enumerate()
        .filter(|(_, message)| message["role"] != event_types::SEPARATOR_ROLE)
        .map(|(index, _)| index);
      let newest = NewestTurn::of(messages.len(), &separators, rows, |separator| {
        worker_turn_start_after(&messages, separator)
      });
      (
        Tail::Slots { messages, start: oldest },
        pending_draft,
        event_count,
        newest,
        new_since_seen_count,
      )
    } else {
      let archive_offset = usize::try_from(meta.archive_offset.max(0))
        .expect("non-negative archive offset fits usize");
      // A turn's events fold to more than one message, so a read of the message budget's count of events can fold to
      // fewer messages than the page shows. The read that ends the loop keeps its fold: the payload's first trim step
      // takes that same tail, and a longer tail only adds whole turns the trim drops. The next read therefore holds
      // the events this session's own ratio needs, never the next doubling of the last.
      // The read covers the log's last `read` lines, and a line that does not parse is no event. The cursor counts
      // the lines the tail covers, not the events they parse to, so a malformed line never advances it.
      let mut read = BOOTSTRAP_MESSAGE_LIMIT;
      let (events, total_count, oldest, messages, pending_draft) = loop {
        let (tail, total_count, _has_more) = store.load_chat_events_tail(&meta.id, read)?;
        let complete = total_count <= read;
        let tail_oldest = archive_offset + total_count.saturating_sub(read.min(total_count));
        let end = archive_offset + total_count;
        let oldest = store.receipt_safe_window_start(&meta.id, tail_oldest, end)?;
        let events = if oldest == tail_oldest {
          tail
        } else {
          store.load_chat_events_range_indexed(&meta.id, oldest, end)?.0
        };
        let (messages, pending_draft) = store.events_to_view_at(&events, oldest)?;
        if messages.len() >= BOOTSTRAP_MESSAGE_LIMIT || complete {
          break (events, total_count, oldest, messages, pending_draft);
        }
        read = next_bootstrap_read(read, messages.len(), total_count);
      };
      let separators: Vec<usize> = events
        .iter()
        .enumerate()
        .filter(|(_, event)| {
          matches!(
            event["type"].as_str(),
            Some(event_types::MASTER_DONE) | Some(event_types::RUN_END)
          )
        })
        .map(|(index, _)| index)
        .collect();
      // The trim's units are the tail vec's positions, so a row's unit is its event's position in
      // `events`. The message's `event_index` is the event's global index, which a blank or malformed
      // line spaces away from the positions, so the stamps map it back.
      let stamps: Vec<usize> = events.iter().map(event_index_of).collect();
      let rows = messages
        .iter()
        .filter(|message| message["role"] != event_types::SEPARATOR_ROLE)
        .filter_map(|message| message[event_types::EVENT_INDEX].as_u64())
        .filter_map(|index| {
          let index = index as usize;
          let at = stamps.partition_point(|stamp| *stamp < index);
          (stamps.get(at) == Some(&index)).then_some(at)
        });
      let newest = NewestTurn::of(events.len(), &separators, rows, |separator| {
        events_turn_start_after(&events, separator)
      });
      // The count reads the whole index space after the stored position, archived lines included, so an
      // open's marker never depends on which page of history its window happens to hold.
      let new_since_seen_count = match meta.last_seen_seq {
        Some(last_seen) => {
          Some(new_since_seen_count(store, &meta.id, last_seen, archive_offset + total_count)?)
        }
        None => None,
      };
      (
        Tail::Events { events, start: oldest, messages },
        pending_draft,
        archive_offset + total_count,
        newest,
        new_since_seen_count,
      )
    };

  // The payload's fields that no trim step changes, built once: the session's fields and the plan
  // registry. Each step clones them and inserts the tail it keeps, so a trim of the largest tail
  // costs its turns' serializations alone.
  let mut base = Map::new();
  let mut session = listing::metadata_value(store, &response_meta)?;
  listener_overlay::insert_session_listeners(
    session.as_object_mut().expect("session metadata serializes to an object"),
    hooks,
    &store.config().charliebot_home,
    &meta.id,
  )?;
  base.insert("session".to_string(), session);
  base.insert(PENDING_DRAFT_FIELD.to_string(), pending_draft.unwrap_or(Value::Null));
  base.insert(EVENT_COUNT_FIELD.to_string(), Value::from(event_count));
  if let Some(count) = new_since_seen_count {
    base.insert(NEW_SINCE_SEEN_COUNT_FIELD.to_string(), Value::from(count));
  }
  if let Some(summary) = worker_summary {
    base.insert(event_types::WORKER_SUMMARY.to_string(), summary);
  }
  base.extend(active_backend_payload(store, &response_meta, cfg)?);
  if let Some(names) = operator_names::operator_mention_names(hooks, cfg)? {
    base.insert(operator_names::OPERATOR_MENTION_NAMES_FIELD.to_string(), names);
  }
  // The plan registry is part of the first screen's answer, so every trim step carries it and the
  // budget counts it.
  if let Some(plan_registry) = plan_answer(hooks, store, meta)? {
    base.insert(PLAN_REGISTRY_FIELD.to_string(), plan_registry);
  }

  // The payload of one trim step: the tail kept from slot `drop` on, its paging cursor moved onto
  // the first kept slot, and `has_more` true whenever older history remains.
  let mut build = |drop: usize| -> StoreResult<Value> {
    let (messages, start) = match &tail {
      Tail::Slots { messages, start, .. } => (messages[drop..].to_vec(), start + drop),
      Tail::Events { events, start, messages } => {
        if drop == 0 {
          (messages.clone(), *start)
        } else {
          // The paging cursor is the first kept event's own index: `start + drop` counts vec
          // positions, and a blank or malformed line gives the positions and the global indices
          // different steps, so the sum would leave trimmed events between the cursor and the kept
          // window that no page reaches.
          let ordinal = event_index_of(&events[drop]);
          let (messages, _) = store.events_to_view_at(&events[drop..], ordinal)?;
          (messages, ordinal)
        }
      }
    };
    let mut payload = base.clone();
    payload.insert("messages".to_string(), Value::Array(messages));
    payload.insert(api::OLDEST_MESSAGE_ORDINAL_FIELD.to_string(), Value::from(start));
    payload.insert(api::HAS_MORE_FIELD.to_string(), Value::Bool(start > 0));
    Ok(Value::Object(payload))
  };
  // The next turn start a trim step may drop to, in the tail's own indexes (the `drop` a `build` step takes). The
  // trim accepts a step only up to the start of the turn holding the newest visible row, so every older turn is dropped
  // whole. A worker's step reads the separator messages of its tail, and every other session reads the events behind
  // the fold's turn separators (master_done, run_end).
  let next_drop = |drop: usize| -> Option<usize> {
    match &tail {
      Tail::Slots { messages, .. } => messages
        .iter()
        .enumerate()
        .skip(drop)
        .find(|(_, message)| message["role"] == event_types::SEPARATOR_ROLE)
        .map(|(index, _)| worker_turn_start_after(messages, index)),
      Tail::Events { events, .. } => events
        .iter()
        .enumerate()
        .skip(drop)
        .find(|(_, event)| {
          matches!(
            event["type"].as_str(),
            Some(event_types::MASTER_DONE) | Some(event_types::RUN_END)
          )
        })
        .map(|(index, _)| events_turn_start_after(events, index)),
    }
  };
  let (mut value, untrimmed_wire_bytes) = fit_first_screen_payload(&mut build, &next_drop, newest)?;
  // The older rows stay outside the first screen's wire budget: they are the For-you catch-up the page shows before
  // its older pages land, so a trim never drops a turn to make room for them.
  let oldest = value[api::OLDEST_MESSAGE_ORDINAL_FIELD]
    .as_u64()
    .expect("the payload names its oldest ordinal");
  // The execution role decides the manager path; the session's own events decide which rows exist.
  let older_for_you = if meta.profile == TaskProfile::Manager {
    store.for_you_rows_before(&meta.id, usize::try_from(oldest).expect("an ordinal fits usize"))?
  } else {
    Vec::new()
  };
  let object = value.as_object_mut().expect("the bootstrap payload is an object");
  object.insert(OLDER_FOR_YOU_FIELD.to_string(), Value::Array(older_for_you));
  store.insert_mention_names(&meta.id, &mut value, &["messages", OLDER_FOR_YOU_FIELD])?;
  store.insert_pickups(&meta.id, &mut value, &["messages", OLDER_FOR_YOU_FIELD])?;
  Ok(BootstrapPayload { value, untrimmed_wire_bytes })
}

/// The session's `/plans` answer, read by the reader the artifacts feature registers. A plans file
/// that does not load leaves the answer out of the bootstrap: the read error, which names the file,
/// is logged at warning level, and the cards fall back to the `/plans` path. A registry over the
/// wire cap is left out the same way. A missing reader is a registration defect and fails the
/// bootstrap.
fn plan_answer(
  hooks: &RuntimeHooks,
  store: &Store,
  meta: &SessionMetadata,
) -> StoreResult<Option<Value>> {
  let answer = hooks.plan_answer_reader().map_err(plan_failure)?;
  match (answer.read)(&store.session_dir(&meta.id), &meta.id) {
    Ok(plan_registry) => Ok(within_plan_registry_cap(plan_registry)),
    Err(error) => {
      tracing::warn!(session_id = %meta.id, error = %format!("{error:#}"), "plan_registry_omitted");
      Ok(None)
    }
  }
}

/// The registry when its gzip bytes are within [`PLAN_REGISTRY_WIRE_CAP_BYTES`], and `None` above it.
fn within_plan_registry_cap(plan_registry: Value) -> Option<Value> {
  let wire_bytes = gzip_level_one(&charliebot_compat::json::fast_json_bytes(&plan_registry)).len();
  (wire_bytes <= PLAN_REGISTRY_WIRE_CAP_BYTES).then_some(plan_registry)
}

/// The identity of each file the plan answer reads, in the session directory; `None` if absent.
fn plan_file_identities(
  store: &Store,
  hooks: &RuntimeHooks,
  session_id: &str,
) -> StoreResult<Vec<Option<EventLogIdentity>>> {
  let answer = hooks.plan_answer_reader().map_err(plan_failure)?;
  let session_dir = store.session_dir(session_id);
  answer.files.iter().map(|file| file_identity(&session_dir.join(file))).collect()
}

fn plan_failure(error: impl Display) -> StoreError {
  StoreError::Failure(format!("{error:#}"))
}

/// The "new since your last visit" marker's count over the event-index range `(last_seen, extent)`:
/// the events whose render is one of the rows the unread dot counts. The range read stamps every
/// event with its index and covers the archived lines as well as the live log, so the count is exact
/// whatever page of history the bootstrap's message window holds.
fn new_since_seen_count(
  store: &Store,
  session_id: &str,
  last_seen: u64,
  extent: usize,
) -> StoreResult<u64> {
  let start = usize::try_from(last_seen.saturating_add(1)).unwrap_or(usize::MAX);
  if start >= extent {
    return Ok(0);
  }
  let shared = store.load_chat_events_shared_range_sync(session_id, start, extent)?;
  Ok(shared.events[shared.range.clone()].iter().filter(|&event| counts_as_new_since(event)).count()
    as u64)
}

/// Whether an event renders one of the rows the marker counts: a web reply, a reply notice, or an
/// error row — one rendered row per event, the same set the page's `isNewRow` and the unread dot name.
fn counts_as_new_since(event: &SharedChatEvent) -> bool {
  matches!(
    event.get("type").and_then(CompactValue::as_str),
    Some(
      event_types::WEB_REPLY
        | event_types::WEB_REPLY_NOTICE
        | event_types::ERROR
        | event_types::ASSISTANT_ERROR
        | event_types::RUN_ERROR
    )
  )
}

/// The next tail read after one that folded `read` events to `messages` messages. It holds the events the message
/// budget needs at that ratio, bounded to eight times the last read and to the log's own line count.
///
/// The read grows by at least half, so a fold that missed the budget by a few messages still ends the loop at the
/// next read.
pub(super) fn next_bootstrap_read(read: usize, messages: usize, total: usize) -> usize {
  let wanted = read.saturating_mul(BOOTSTRAP_MESSAGE_LIMIT) / messages.max(1);
  let grown = read.saturating_add((read / 2).max(1));
  grown.max(wanted.min(read.saturating_mul(8))).min(total)
}

/// The newest visible row of a tail and the turn that holds it, in the tail's own indexes: the trim's two stages both
/// stay inside that turn.
#[derive(Clone, Copy)]
pub(super) struct NewestTurn {
  /// The first unit of the turn holding the newest visible row. A turn-boundary step never moves past it, so every
  /// older turn is dropped whole before that turn is cut.
  pub(super) start: usize,
  /// The unit of the tail's newest visible row. A cut inside the turn never passes it.
  pub(super) last_row: usize,
}

impl NewestTurn {
  /// The turn holding the newest visible row of a tail of `len` units. `separators` lists the units holding a turn
  /// separator in order, `rows` the units of the tail's visible rows, and `turn_start_after` the first unit of the turn
  /// after a separator.
  ///
  /// The row is the tail's last one, so a running turn holds it once that turn has a visible row, and the last finished
  /// turn holds it while the running turn has none. A run's `run_delivery` or `run_finished` follows its separator and
  /// belongs to the turn before it, so the next turn's start is past it.
  fn of(
    len: usize,
    separators: &[usize],
    rows: impl Iterator<Item = usize>,
    turn_start_after: impl Fn(usize) -> usize,
  ) -> NewestTurn {
    let last_row = rows.max().unwrap_or(len.saturating_sub(1));
    let start = separators
      .iter()
      .map(|separator| turn_start_after(*separator))
      .filter(|start| *start <= last_row)
      .max()
      .unwrap_or(0);
    NewestTurn { start, last_row }
  }
}

/// The global index a tail event's stamp names. Every tail and range read stamps its events, so a
/// missing stamp is a defect the trim must not paper over.
fn event_index_of(event: &ChatEvent) -> usize {
  event[event_types::EVENT_INDEX].as_u64().expect("a tail event carries its index") as usize
}

/// The first event of the turn after the separator at `index`. The run's `run_finished` closes the run behind its
/// separator and folds to no message, so the turn starts past it.
fn events_turn_start_after(events: &[ChatEvent], index: usize) -> usize {
  let mut next = index + 1;
  while events.get(next).is_some_and(|event| event["type"] == event_types::RUN_FINISHED) {
    next += 1;
  }
  next
}

/// The first message of the run after the separator at `index`. A worker's run closes with its `run_delivery` row right
/// after the separator, so the next run starts past that row.
pub(super) fn worker_turn_start_after(messages: &[Value], index: usize) -> usize {
  index
    + 1
    + messages[index + 1..]
      .iter()
      .take_while(|message| message["role"] == event_types::RUN_DELIVERY)
      .count()
}

/// The payload with the tail kept from unit `drop` on, for the trim's smallest cut whose messages fit
/// `BOOTSTRAP_MESSAGE_LIMIT` and whose gzip fits [`FIRST_SCREEN_WIRE_BUDGET_BYTES`]. Returns the payload and the wire
/// bytes the untrimmed payload takes.
///
/// The trim runs in two stages. It first drops whole older turns, one turn-boundary step at a time, and never past the
/// start of the turn holding the newest visible row. When that turn alone is still over the budget, the trim searches
/// the cuts inside it for the smallest that fits, which keeps its newest events that fit, and it never cuts past that
/// row. A payload still over the budget at that row keeps the row, so the served size exceeds the budget by one row. Each
/// step serializes and gzips one payload, well under a millisecond of a level-one gzip at these sizes.
pub(super) fn fit_first_screen_payload(
  build: &mut dyn FnMut(usize) -> StoreResult<Value>,
  next_drop: &dyn Fn(usize) -> Option<usize>,
  newest: NewestTurn,
) -> StoreResult<(Value, usize)> {
  let wire_of =
    |payload: &Value| gzip_level_one(&charliebot_compat::json::fast_json_bytes(payload)).len();
  let messages_of = |payload: &Value| payload["messages"].as_array().map_or(0, Vec::len);
  let over_budget = |payload: &Value| {
    wire_of(payload) > FIRST_SCREEN_WIRE_BUDGET_BYTES
      || messages_of(payload) > BOOTSTRAP_MESSAGE_LIMIT
  };
  let mut payload = build(0)?;
  let untrimmed_wire = wire_of(&payload);
  let mut drop = 0;
  while over_budget(&payload) {
    let Some(next) = next_drop(drop).filter(|next| *next <= newest.start) else { break };
    drop = next;
    payload = build(drop)?;
  }
  if !over_budget(&payload) || newest.last_row <= drop {
    return Ok((payload, untrimmed_wire));
  }
  // `low` is over the budget, and `high` is the largest cut the newest turn keeps its last row at. The smallest cut
  // in (low, high] that fits is the answer, when one fits at all.
  let mut low = drop;
  let mut high = newest.last_row;
  let mut fitting = build(high)?;
  if over_budget(&fitting) {
    return Ok((fitting, untrimmed_wire));
  }
  while high - low > 1 {
    let middle = low + (high - low) / 2;
    let candidate = build(middle)?;
    if over_budget(&candidate) {
      low = middle;
    } else {
      high = middle;
      fitting = candidate;
    }
  }
  Ok((fitting, untrimmed_wire))
}

/// The identity of a session's live event log: its modification time in nanoseconds and its size.
pub(super) type EventLogIdentity = (i128, u64);

/// The inputs [`build_bootstrap_payload`] reads for a session whose events it reads from the live log.
///
/// The tail the payload renders is the log's last events, so the log's identity names that tail: an appended event
/// moves it. The metadata compares by content, because the store hands a caller its own copy of the row. Everything
/// else compares by value, except the config, which compares by pointer because a reload builds a new one. The live
/// state the payload carries compares by value too. The identities of the plan answer's files
/// compare by value, so a plan change moves the key.
pub(super) struct PageBootstrapKey {
  session_id: String,
  meta: SessionMetadata,
  run_backend: Option<String>,
  thinking_since: Option<UtcDateTime>,
  activity: TaskTreeActivity,
  backend: Map<String, Value>,
  listeners: Option<Value>,
  config: Arc<CharlieBotConfig>,
  events: EventLogIdentity,
  plan_files: Vec<Option<EventLogIdentity>>,
  live: LiveState,
}

/// One request's payload inputs, borrowed from the row the request read, so a memo hit compares them without
/// copying the row or building the key it already holds.
pub(super) struct PageBootstrapInputs<'a> {
  session_id: &'a str,
  meta: &'a SessionMetadata,
  run_backend: Option<String>,
  thinking_since: Option<UtcDateTime>,
  activity: TaskTreeActivity,
  backend: Map<String, Value>,
  listeners: Option<Value>,
  config: &'a Arc<CharlieBotConfig>,
  events: EventLogIdentity,
  plan_files: Vec<Option<EventLogIdentity>>,
  live: &'a LiveState,
}

impl PageBootstrapKey {
  /// The key of one request's inputs, for a memo that holds no entry matching them.
  pub(super) fn from_inputs(inputs: &PageBootstrapInputs<'_>) -> PageBootstrapKey {
    PageBootstrapKey {
      session_id: inputs.session_id.to_string(),
      meta: inputs.meta.clone(),
      run_backend: inputs.run_backend.clone(),
      thinking_since: inputs.thinking_since,
      activity: inputs.activity.clone(),
      backend: inputs.backend.clone(),
      listeners: inputs.listeners.clone(),
      config: Arc::clone(inputs.config),
      events: inputs.events,
      plan_files: inputs.plan_files.clone(),
      live: inputs.live.clone(),
    }
  }

  /// Whether this key's inputs still hold these values.
  pub(super) fn matches(&self, inputs: &PageBootstrapInputs<'_>) -> bool {
    self.session_id == inputs.session_id
      && self.meta == *inputs.meta
      && self.run_backend == inputs.run_backend
      && self.thinking_since == inputs.thinking_since
      && self.activity == inputs.activity
      && self.backend == inputs.backend
      && self.listeners == inputs.listeners
      && Arc::ptr_eq(&self.config, inputs.config)
      && self.events == inputs.events
      && self.plan_files == inputs.plan_files
      && self.live == *inputs.live
  }
}

/// The payload inputs of `meta`, or `None` when the payload reads state the memo key cannot name.
///
/// A worker session's transcript and an archived session's event file are read fresh for every payload, so neither
/// session kind is memoized.
pub(super) fn page_bootstrap_inputs<'a>(
  store: &Store,
  hooks: &RuntimeHooks,
  cfg: &'a Arc<CharlieBotConfig>,
  meta: &'a SessionMetadata,
  live: &'a LiveState,
) -> StoreResult<Option<PageBootstrapInputs<'a>>> {
  if meta.profile == TaskProfile::Worker || meta.archive_offset != 0 {
    return Ok(None);
  }
  let Some(events) = live_event_log_identity(store, &meta.id)? else { return Ok(None) };
  // The payload renders the displayed backend from the row's own backend, its profile and its bound picker entries,
  // so the row itself carries every input this payload reads.
  let backend = active_backend_payload(store, meta, cfg)?;
  let listeners =
    listener_overlay::session_listeners(hooks, &store.config().charliebot_home, &meta.id)?;
  Ok(Some(PageBootstrapInputs {
    session_id: &meta.id,
    meta,
    run_backend: listing::run_backend(store, meta)?,
    thinking_since: store.busy_since(&meta.id),
    activity: store.task_tree_activity(&meta.id)?,
    backend,
    listeners,
    config: cfg,
    events,
    plan_files: plan_file_identities(store, hooks, &meta.id)?,
    live,
  }))
}

/// The identity of a session's live event log: the modification time in nanoseconds and the size.
///
/// A payload that reads the log's tail holds this pair. An appended event moves the pair, so the memo no
/// longer serves the body it built before the append.
pub(super) fn live_event_log_identity(
  store: &Store,
  session_id: &str,
) -> StoreResult<Option<EventLogIdentity>> {
  file_identity(&store.chat_events_path(session_id))
}

/// The identity of one file: its modification time in nanoseconds and its size, or `None` when it
/// is absent.
fn file_identity(path: &Path) -> StoreResult<Option<EventLogIdentity>> {
  match fs::metadata(path) {
    Ok(metadata) => {
      Ok(Some((timefmt::file_time_ns(metadata.mtime(), metadata.mtime_nsec()), metadata.len())))
    }
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(error) => Err(path_error(path, error)),
  }
}

/// The payload key holding the backend id the session page shows.
pub const ACTIVE_BACKEND_FIELD: &str = "active_backend";

/// The payload key holding that backend's configured type, empty when no configured option matches it.
pub const ACTIVE_BACKEND_TYPE_FIELD: &str = "active_backend_type";

pub(super) fn active_backend_payload(
  store: &Store,
  meta: &SessionMetadata,
  cfg: &CharlieBotConfig,
) -> StoreResult<Map<String, Value>> {
  let live_run_backend =
    (meta.profile == TaskProfile::Worker).then(|| store.run_backend(&meta.id)).flatten();
  let active_backend = match displayed_backend_id(meta, live_run_backend.as_deref()) {
    Some(backend) => backend,
    None => cfg
      .backends
      .new_session_backend()
      .ok_or_else(|| StoreError::invalid(MISSING_BACKEND_OPTION))?,
  };
  let active_option = cfg.get_backend_option(&active_backend);
  let known_active = cfg.backends.pool(&active_backend).is_some() || active_option.is_some();
  // A session whose backend names no configured id keeps that id first, marked "(not in config)" by the page.
  // The picker then shows the current value and lists the configured choices after it.
  let mut switchable: Vec<String> =
    if known_active { Vec::new() } else { vec![active_backend.clone()] };
  switchable.extend(cfg.backends.options.iter().map(|option| option.id.clone()));
  switchable.extend(cfg.backends.pools.iter().map(|pool| pool.id.clone()));
  // The pickers list only the config's visible entries. The session's own active entry stays exempt, so the
  // header menu still shows it as the current value.
  let switchable: Vec<String> = switchable
    .into_iter()
    .filter(|id| id == &active_backend || cfg.backends.picker_visible(id))
    .collect();
  let mut payload = Map::new();
  payload.insert(ACTIVE_BACKEND_FIELD.to_string(), Value::String(active_backend.clone()));
  payload.insert(
    ACTIVE_BACKEND_TYPE_FIELD.to_string(),
    Value::String(active_option.map_or_else(String::new, |option| option.backend_type.clone())),
  );
  payload.insert(
    "switchable_backends".to_string(),
    Value::Array(switchable.into_iter().map(Value::String).collect()),
  );
  payload.insert(MODEL_SWITCH_FIELD.to_string(), model_switch_in_force(store, meta, cfg)?);
  Ok(payload)
}

/// The displayed backend: only a worker's in-memory run backend overrides its metadata backend.
pub(super) fn displayed_backend_id(
  meta: &SessionMetadata,
  run_backend: Option<&str>,
) -> Option<String> {
  let active_backend = if meta.profile == TaskProfile::Worker {
    run_backend
      .filter(|backend| !backend.is_empty())
      .or_else(|| (!meta.backend.is_empty()).then_some(meta.backend.as_str()))
  } else {
    (!meta.backend.is_empty()).then_some(meta.backend.as_str())
  };
  active_backend.map(str::to_string)
}

pub(crate) fn response_metadata(
  store: &Store,
  meta: &SessionMetadata,
) -> StoreResult<SessionMetadata> {
  let mut response_meta = meta.clone();
  response_meta.run_backend = listing::run_backend(store, meta)?;
  response_meta.thinking_since = store.busy_since(&meta.id);
  // The stored record carries no activity: the verdict the status answer reads is its live value.
  let activity = store.task_tree_activity(&meta.id)?;
  response_meta.has_running_tasks = activity.has_running_tasks;
  response_meta.work_state = Some(activity.work_state);
  Ok(response_meta)
}
