//! The session's usage projection: backend resolver precedence, event-fold tiers, and context state.
//!
//! The vocabulary below is the one this module's comments use.
//!
//! - A *fold* is the running total of usage facts accumulated from one session's chat events.
//! - A *reading* is the context figure a fold resolves: chosen prompt tokens, a snapshot, or resolved values.
//! - The *reading kind* records which event kind last supplied a reading: `Unset`, `Claude`, `Snapshot`, or `Resolved`.
//! - A *tier* is an ordered source of readings. The backend resolver comes before the event-only kinds.
//! - A *compact boundary* is the system event whose subtype is `compact_boundary`, carrying the
//!   post-compaction token count.
//! - The *compaction line* is the context fill at which a compaction happens, reported as `context_compact_at`.
//!
//! The session usage owner: `SessionUsage` folds each session's usage and reads its context window.

#[cfg(test)]
mod tail_tests;
#[cfg(test)]
mod usage_unnamed_tests;
mod window;
#[cfg(test)]
mod window_tests;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::event_types::{self, EventFields};
use charliebot_core::hot_reload::HotReload;
use charliebot_core::text_repr;
use charliebot_core::text_repr::is_truthy;
use charliebot_services::RuntimeHooks;
use charliebot_services::backend::{UsageResolver, UsageResolverHost};
use charliebot_services::usage::{
  CLAUDE_READING_KIND, SNAPSHOT_CACHE_READ_TOKENS, SNAPSHOT_CACHE_WRITE_TOKENS,
  SNAPSHOT_INPUT_TOKENS, SNAPSHOT_LIMIT, SNAPSHOT_MODEL, SNAPSHOT_OUTPUT_TOKENS,
  SNAPSHOT_READING_KIND, SNAPSHOT_REASONING_TOKENS, SNAPSHOT_TOKENS,
};
use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
use charliebot_store::request_probe::{self, Lap};
use charliebot_store::run_records::RunKind;
use charliebot_store::{
  ChatEvent, LiveLogMark, Store, StoreError, StoreResult, UnnamedPass, is_untyped_session_marker,
};
use serde_json::{Map, Value, json};

use crate::usage::window::{declared_window, subtract_reserve, usage_option};

/// The folds kept. A fold is small, and rebuilding one reads its session's whole log, so the cap covers every long log
/// of a home.
const FACTS_MEMO_CAP: usize = 256;

/// The event types a context-state tail walk keeps: the only types that set a reading kind, carry a compaction
/// record the Claude reading needs, or stamp the last request time.
const CONTEXT_STATE_TAIL_TYPES: [&str; 4] = [
  event_types::ASSISTANT,
  event_types::RESULT,
  event_types::SYSTEM,
  event_types::CONTEXT_COMPACTED,
];

/// The reading kind a fold last read its context from.
///
/// Each reading event sets the kind it produced, and the fold resolves through that kind.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum ReadingKind {
  /// No reading event has arrived yet, so the fold reports null context values.
  #[default]
  Unset,
  /// Claude assistant usage, where a later compaction's post-token count wins.
  Claude,
  /// A context snapshot carried by a result event.
  Snapshot,
  /// A reading the backend already resolved into context fields.
  Resolved,
}

/// The session's cost, summed from its result events.
///
/// A null report makes the cost unknown, and it stays unknown through a later number: one unknown report means no
/// sum is shown.
#[derive(Clone, Copy, Default)]
enum CostTotal {
  /// No result event has reported a cost yet.
  #[default]
  Unreported,
  /// A result event reported a null cost, or a model whose cost the backend cannot price.
  Unknown,
  /// The sum of the run costs so far.
  Known(f64),
}

/// The session usage fold: the context reading and the session cost, accumulated from chat events.
///
/// The cost has one rule for every backend. A result event that names its native session carries that session's
/// running total. The run adds the increase over the session's previous reading, and its first reading counts
/// in full. A result without a native session is the run's own cost and counts in full.
#[derive(Clone, Default)]
struct UsageFold {
  chosen_prompt_tokens: i64,
  chosen_model: String,
  post_compact_tokens: Option<i64>,
  model_windows: Map<String, Value>,
  snapshot: Option<Value>,
  reading_kind: ReadingKind,
  reading: Option<Value>,
  cost_total: CostTotal,
  /// The last running total of each native session, keyed by its `session_id`.
  native_readings: HashMap<String, f64>,
  /// The first native reading that fell. The cost is not shown while it stands.
  cost_error: Option<String>,
  last_request_at: Option<UtcDateTime>,
}

impl UsageFold {
  /// Folds the events of one session log. `source` names that session. The pass counts each event type or subtype that
  /// no arm names, and logs each one once when the log ends.
  fn feed<E: EventFields>(&mut self, events: &[&E], source: &str) -> StoreResult<()> {
    let mut unnamed = UnnamedPass::new("UsageFold::feed");
    for event in events {
      let event_type = (*event).field("type").and_then(EventFields::as_str_field);
      if matches!(event_type, Some(event_types::ASSISTANT | event_types::RESULT))
        && let Some(timestamp) = event.field("timestamp").and_then(EventFields::as_str_field)
        && let Ok(parsed) = UtcDateTime::parse(timestamp)
      {
        self.last_request_at = Some(parsed);
      }
      match event_type {
        Some(event_types::ASSISTANT) => self.feed_assistant(*event)?,
        Some(event_types::SYSTEM) => self.feed_system(*event, source, &mut unnamed)?,
        Some(event_types::CONTEXT_COMPACTED) => {
          if self.reading_kind == ReadingKind::Claude {
            self.feed_compaction_metadata(*event)?;
          }
        }
        Some(event_types::RESULT) => self.feed_result(*event)?,
        // These types carry no usage figure. Each one is named, so the final arm sees only a type that no arm lists.
        Some(
          event_types::AGENT_MESSAGE
          | event_types::ASSISTANT_ERROR
          | event_types::AUTO_REPLY_HELD
          | event_types::AUTO_REPLY_SEEN
          | event_types::AUTO_REPLY_SKIPPED
          | event_types::BACKEND_OVERLAY_INACTIVE
          | event_types::BACKEND_OVERLAY_UNDECLARED
          | event_types::BACKEND_SWITCHED
          | event_types::CHILD_REPORT
          | event_types::CLONE_START
          | event_types::CONTEXT_COMPACT_FAILED
          | event_types::DRAFT_FAILED
          | event_types::DRAFT_REGISTERED
          | event_types::DRAFT_SENT
          | event_types::DRAFT_WITHDRAWN
          | event_types::DRAFT_HELD
          | event_types::ERROR
          | event_types::HANDLER_RESULT
          | event_types::INPUT_DELIVERED
          | event_types::MASTER_DONE
          | event_types::MESSAGE_SENT
          | event_types::MODEL_FALLBACK_NOTICE
          | event_types::PROMPT_CHANGED
          | event_types::QUOTA_FAILOVER
          | event_types::RATE_LIMIT_EVENT
          | event_types::RESUME_CONTEXT_DROPPED
          | event_types::RUN_DELIVERY
          | event_types::RUN_END
          | event_types::RUN_ERROR
          | event_types::RUN_FINISHED
          | event_types::RUN_HEADER
          | event_types::RUN_LAUNCH_WITHHELD
          | event_types::RUN_STOP_REQUESTED
          | event_types::SCHEDULED_RUN_SKIPPED
          | event_types::SCHEDULED_TRIGGER
          | event_types::SESSION_ATTACHED
          | event_types::SESSION_RENAMED
          | event_types::TASK_CLOSE_REQUESTED
          | event_types::TASK_CLOSED
          | event_types::TASK_CREATED
          | event_types::TASK_DELEGATED
          | event_types::TASK_IMPORTED
          | event_types::TASK_INPUT_ACKNOWLEDGED
          | event_types::TASK_REOPENED
          | event_types::TASK_REPARENTED
          | event_types::TASK_TRIGGERED
          | event_types::THINKING
          | event_types::TOOL_RESULT
          | event_types::TOOL_USE
          | event_types::TURN_HOOKS
          | event_types::USER
          | event_types::COLD_READ_CHECK
          | event_types::WEB_ASK_CHECK
          | event_types::WEB_REPLY
          | event_types::WEB_REPLY_CHECK
          | event_types::WEB_REPLY_NOTICE
          | event_types::WEB_STATUS
          | event_types::WEB_STATUS_CONFIRMED
          | event_types::WORKER_SUMMARY
          | event_types::CLAUDE_ACCOUNT_LOGIN_REQUIRED
          | event_types::COMMAND_LIFECYCLE
          | event_types::CONTINUATION_RAN
          | event_types::DISCORD_ACK
          | event_types::DISCORD_REPLY
          | event_types::FEATURE_EVENT
          | event_types::FEISHU_ACK
          | event_types::FEISHU_REPLY
          | event_types::IMPROVE_FAILED
          | event_types::IMPROVE_ITERATION_COMPLETED
          | "message"
          | event_types::POLICY_TABLE_CHANGED
          | event_types::SLACK_ACK
          | event_types::SLACK_REPLY
          | event_types::STREAM_FRAME
          | "text"
          | event_types::WEB_STATUS_SUBTREE
          | event_types::AI_TITLE
          | event_types::ATIS_LATCH
          | event_types::ATTACHMENT
          | event_types::COMMAND
          | event_types::CONTEXT
          | event_types::COST_STATE
          | event_types::FILE_HISTORY_SNAPSHOT
          | event_types::FILE_WRITE
          | event_types::IMPROVE_COMPLETED
          | event_types::IMPROVE_STOPPED
          | event_types::LAST_PROMPT
          // A listener move names a listener's place and its waiting inputs, not a usage figure.
          | event_types::LISTENER_MOVED
          | event_types::MODE
          | event_types::OBSERVATION
          | event_types::PERMISSION_MODE
          | event_types::PR_LINK
          | event_types::QUEUE_OPERATION
          | event_types::SESSION
          | event_types::THOUGHT
          | event_types::TOOL_PROGRESS,
        ) => {}
        Some(other) => unnamed.note("event type", other, Some(source)),
        // A record with no `type` that carries a `session_id` is a session-attach marker. The store's interval scan
        // reads it as a session start (`message_events::interval_scan`), and it carries no usage figure. A record with
        // neither is counted under the name `<absent>`.
        None if is_untyped_session_marker(*event) => {}
        None => unnamed.note("event type", "<absent>", Some(source)),
      }
    }
    Ok(())
  }

  fn feed_assistant<E: EventFields>(&mut self, event: &E) -> StoreResult<()> {
    if truthy_field(event.field(event_types::PARENT_TOOL_USE_ID)) {
      return Ok(());
    }
    let Some(message) = truthy_object(event.field("message"), "assistant.message")? else {
      return Ok(());
    };
    let Some(usage) = truthy_object(message.field("usage"), "assistant.message.usage")? else {
      return Ok(());
    };
    let tokens = add_int_fields(
      usage,
      &[
        event_types::USAGE_INPUT_TOKENS,
        event_types::USAGE_CACHE_CREATION_INPUT_TOKENS,
        event_types::USAGE_CACHE_READ_INPUT_TOKENS,
      ],
    )?;
    if tokens > 0 {
      self.chosen_prompt_tokens = tokens;
      self.chosen_model = message
        .field("model")
        .filter(|value| is_truthy(*value))
        .map_or_else(String::new, event_field_text);
      self.post_compact_tokens = None;
      self.reading_kind = ReadingKind::Claude;
    }
    Ok(())
  }

  fn feed_system<E: EventFields>(
    &mut self,
    event: &E,
    source: &str,
    unnamed: &mut UnnamedPass,
  ) -> StoreResult<()> {
    match event.field("subtype").and_then(EventFields::as_str_field) {
      Some(event_types::COMPACT_BOUNDARY) => {
        if self.reading_kind == ReadingKind::Claude {
          self.feed_compaction_metadata(event)?;
        }
      }
      Some(event_types::CONTEXT_READING) => {
        if let Some(reading) = event.field(event_types::CONTEXT_READING).filter(|value| is_truthy(*value)) {
          self.reading_kind = ReadingKind::Resolved;
          self.reading = Some(reading.to_owned_value());
        }
      }
      // These subtypes carry no usage figure.
      Some(
        event_types::COMMAND_PROGRESS
        | event_types::HANG_DIAGNOSTICS
        | "init"
        | "status"
        | "stderr"
        | charliebot_store::run_logs::THINKING_TOKENS_SUBTYPE
        | event_types::TASK_NOTIFICATION
        | event_types::TASK_PROGRESS
        | event_types::TASK_STARTED
        | event_types::TASK_UPDATED
        | event_types::API_RETRY
        | event_types::CODE_CHANGE_PUBLISHED
        | event_types::COMMANDS_CHANGED
        | event_types::HOOK_PROGRESS
        | event_types::HOOK_RESPONSE
        | event_types::HOOK_STARTED
        | event_types::INFORMATIONAL
        // A listener arrival names a listener's kind and count, not a usage figure.
        | event_types::LISTENER_SUBTYPE
        | event_types::MODEL_CONSENT_FALLBACK
        | event_types::MODEL_REFUSAL_FALLBACK
        | event_types::MODEL_REFUSAL_NO_FALLBACK
        | event_types::NOTIFICATION
        | event_types::PER_TURN_EFFORT_CHANGED
        | event_types::PERMISSION_DENIED
        | event_types::TUI_MENU_DISMISSED
        | event_types::TURN_DURATION
        | event_types::VCS_STATE_CHANGED,
      ) => {}
      // A system event with no subtype is a plain line, which `event_builders` writes without one.
      None => {}
      Some(other) => unnamed.note("system subtype", other, Some(source)),
    }
    Ok(())
  }

  fn feed_compaction_metadata<E: EventFields>(&mut self, event: &E) -> StoreResult<()> {
    let Some(compact) =
      truthy_object(event.field(event_types::COMPACT_METADATA), "compact_metadata")?
    else {
      return Ok(());
    };
    if let Some(tokens) = compact.field(event_types::COMPACT_POST_TOKENS).and_then(int_value) {
      self.post_compact_tokens = Some(tokens);
    }
    Ok(())
  }

  fn feed_result<E: EventFields>(&mut self, event: &E) -> StoreResult<()> {
    if let Some(model_usage) =
      truthy_object(event.field(event_types::MODEL_USAGE), "result.modelUsage")?
    {
      // One result event per run: its model-usage table converts once into an owned JSON object.
      let model_usage = model_usage.to_owned_value();
      let model_usage =
        model_usage.as_object().expect("a truthy modelUsage object reads as an object");
      for (model_name, info_value) in model_usage {
        let Some(info) = truthy_object(Some(info_value), "result.modelUsage entry")? else {
          continue;
        };
        if info.get(event_types::COST_BASIS).and_then(Value::as_str)
          == Some(event_types::COST_BASIS_UNKNOWN)
        {
          self.cost_total = CostTotal::Unknown;
        }
        if let Some(window) = info.get("contextWindow").and_then(int_value) {
          self.model_windows.insert(model_name.clone(), Value::from(window));
        }
      }
    }
    if let Some(snapshot) =
      event.field(event_types::CONTEXT_SNAPSHOT).filter(|value| value.is_object())
    {
      self.snapshot = Some(snapshot.to_owned_value());
      self.reading_kind = ReadingKind::Snapshot;
    }
    let native = event
      .field(event_types::NATIVE_SESSION_ID)
      .and_then(EventFields::as_str_field)
      .filter(|id| !id.is_empty());
    match event.field(event_types::RESULT_TOTAL_COST_USD) {
      Some(value) if value.is_null() => self.cost_total = CostTotal::Unknown,
      Some(value) => {
        let reading = number_value(&value.to_owned_value(), "result.total_cost_usd")?;
        let run_cost = match native {
          Some(native) => self.native_increase(native, reading),
          None => reading,
        };
        self.cost_total = match self.cost_total {
          CostTotal::Unreported => CostTotal::Known(run_cost),
          CostTotal::Known(total) => CostTotal::Known(total + run_cost),
          CostTotal::Unknown => CostTotal::Unknown,
        };
      }
      None => {}
    }
    Ok(())
  }

  /// The part of one native session's reading that this run adds: the increase over the session's previous reading,
  /// or the whole reading for its first one. A reading below the previous one is recorded as the cost error.
  fn native_increase(&mut self, native: &str, reading: f64) -> f64 {
    match self.native_readings.insert(native.to_string(), reading) {
      None => reading,
      Some(previous) if reading < previous => {
        self.cost_error.get_or_insert_with(|| {
          format!(
            "native session {native} total_cost_usd fell from {previous} to {reading}; \
             a cumulative reading cannot decrease"
          )
        });
        0.0
      }
      Some(previous) => reading - previous,
    }
  }

  fn cost(&self) -> Option<f64> {
    match self.cost_total {
      CostTotal::Known(total) if total > 0.0 && self.cost_error.is_none() => {
        // Rounding to four places rounds the exact binary value, as {:.4} does and scaling by 10_000 does not.
        Some(format!("{:.4}", total).parse().expect("a formatted float parses back"))
      }
      CostTotal::Unreported | CostTotal::Unknown | CostTotal::Known(_) => None,
    }
  }

  /// The session cost written into a usage object: the total, and the error when a native reading fell.
  fn attach_cost(&self, usage: &mut Map<String, Value>) {
    usage.insert(event_types::RESULT_TOTAL_COST_USD.to_string(), json!(self.cost()));
    if let Some(error) = &self.cost_error {
      usage.insert(event_types::TOTAL_COST_ERROR.to_string(), json!(error));
    }
  }

  /// The usage object this fold resolves, through the tier its reading kind selects. A session no reading has reached
  /// still resolves: its window comes from the option's own limits, and its tokens stay unknown.
  fn resolve(
    &self,
    registry: &RuntimeHooks,
    run_kind: RunKind,
    backend_option: Option<&BackendOption>,
  ) -> StoreResult<Map<String, Value>> {
    let mut usage = match self.reading_kind {
      ReadingKind::Claude => self.resolve_claude(registry, run_kind, backend_option)?,
      ReadingKind::Snapshot => self.resolve_snapshot(registry, run_kind)?,
      ReadingKind::Resolved => self.resolve_reading(),
      // No request of the run reported prompt tokens. The gateway-routed backends fill each assistant event's usage
      // from the request's stream events before the fold sees it, so only a gateway that reports no usage leaves
      // this reading. Only the option's own declared window can say how full the context is then.
      ReadingKind::Unset => {
        let (context_full, compact_at) = declared_window(registry, run_kind, backend_option);
        usage_value(None, context_full, compact_at, "")
      }
    };
    self.attach_cost(&mut usage);
    Ok(usage)
  }

  fn resolve_claude(
    &self,
    registry: &RuntimeHooks,
    run_kind: RunKind,
    backend_option: Option<&BackendOption>,
  ) -> StoreResult<Map<String, Value>> {
    let context_tokens = self.post_compact_tokens.unwrap_or(self.chosen_prompt_tokens);
    let limits = registry.reading_limits_for(CLAUDE_READING_KIND, run_kind, backend_option);
    let (context_full, compact_at) = match limits {
      Some(limits) => {
        let declared = limits.declared_window.map(|value| value as i64);
        let model_window = self.model_windows.get(&self.chosen_model).and_then(int_value);
        let full = match (model_window, declared) {
          (Some(model), Some(declared)) => Some(model.min(declared)),
          (_, declared) => declared,
        };
        (full, subtract_reserve(full, limits))
      }
      None => (None, None),
    };
    Ok(usage_value(Some(context_tokens), context_full, compact_at, &self.chosen_model))
  }

  fn resolve_snapshot(
    &self,
    registry: &RuntimeHooks,
    run_kind: RunKind,
  ) -> StoreResult<Map<String, Value>> {
    let snapshot = self.snapshot.as_ref().expect("snapshot reading kind carries a snapshot");
    let tokens = truthy_object(snapshot.get(SNAPSHOT_TOKENS), "context_snapshot.tokens")?;
    let token_sum = match tokens {
      Some(tokens) => add_int_fields(
        tokens,
        &[
          SNAPSHOT_INPUT_TOKENS,
          SNAPSHOT_OUTPUT_TOKENS,
          SNAPSHOT_REASONING_TOKENS,
          SNAPSHOT_CACHE_READ_TOKENS,
          SNAPSHOT_CACHE_WRITE_TOKENS,
        ],
      )?,
      None => 0,
    };
    let (context_full, compact_at) = match snapshot.get(SNAPSHOT_LIMIT).and_then(Value::as_object) {
      Some(limit) => {
        let input = limit.get("input").and_then(int_value);
        let output = limit.get("output").and_then(int_value);
        // Only a missing key defaults to zero.
        let output_for_input = output.or_else(|| (!limit.contains_key("output")).then_some(0));
        let context = limit.get("context").and_then(int_value);
        if let (Some(input), Some(output)) = (input, output_for_input) {
          (Some(input), snapshot_compact_at(input, output, registry, run_kind))
        } else if let (Some(context), Some(output)) = (context, output)
          && limit.contains_key("output")
        {
          (Some(context), snapshot_compact_at(context, output, registry, run_kind))
        } else {
          (None, None)
        }
      }
      None => (None, None),
    };
    let model = snapshot
      .get(SNAPSHOT_MODEL)
      .filter(|value| is_truthy(*value))
      .map_or_else(String::new, event_field_text);
    Ok(usage_value(Some(token_sum), context_full, compact_at, &model))
  }

  fn resolve_reading(&self) -> Map<String, Value> {
    let reading = self.reading.as_ref().expect("resolved reading kind carries a reading");
    let number = |key: &str| {
      reading.get(key).and_then(|value| match value {
        Value::Bool(_) => None,
        value => int_value(value),
      })
    };
    let model = reading
      .get("model")
      .filter(|value| is_truthy(*value))
      .map_or_else(String::new, event_field_text);
    usage_value(
      number(event_types::CONTEXT_TOKENS),
      number(event_types::CONTEXT_FULL),
      number(event_types::CONTEXT_COMPACT_AT),
      &model,
    )
  }
}

struct FactsMemoEntry {
  session_id: String,
  mark: LiveLogMark,
  fold: UsageFold,
}

/// One owner for backend resolver precedence, event-fold tiers, context state, and session cost.
pub struct SessionUsage {
  config: Arc<HotReload<CharlieBotConfig>>,
  store: Arc<Store>,
  registry: Arc<RuntimeHooks>,
  usage_resolvers: Mutex<HashMap<String, Option<Arc<dyn UsageResolver>>>>,
  facts_memo: Mutex<VecDeque<FactsMemoEntry>>,
  /// The sessions whose cost error this owner has logged.
  cost_errors_logged: Mutex<HashSet<String>>,
}

impl SessionUsage {
  /// An owner bound to this server's reloaded config, store, and registrations.
  pub fn new(
    config: Arc<HotReload<CharlieBotConfig>>,
    store: Arc<Store>,
    registry: Arc<RuntimeHooks>,
  ) -> SessionUsage {
    SessionUsage {
      config,
      store,
      registry,
      usage_resolvers: Mutex::new(HashMap::new()),
      facts_memo: Mutex::new(VecDeque::new()),
      cost_errors_logged: Mutex::new(HashSet::new()),
    }
  }

  /// One session's usage, resolved through its backend resolver and then the shared event-fold tiers.
  pub fn resolve_session_usage(
    &self,
    session_id: &str,
    meta: &SessionMetadata,
  ) -> StoreResult<Value> {
    self.resolve_with_facts(session_id, meta).map(|(usage, _)| usage)
  }

  /// Whether this owner holds the session's fold. With it, the fold reads the log's appended bytes
  /// alone, and without it the whole log.
  pub fn has_kept_fold(&self, session_id: &str) -> bool {
    let memo = self.facts_memo.lock().expect("usage facts memo mutex is not poisoned");
    memo.iter().any(|entry| entry.session_id == session_id)
  }

  /// The event-only tiers for an already-loaded transcript. They consult no backend resolver and no cross-call memo.
  pub fn resolve_events_usage<E: EventFields>(
    &self,
    session_id: &str,
    meta: &SessionMetadata,
    events: &[&E],
  ) -> StoreResult<Value> {
    let fold = fold_events(session_id, events)?;
    self.log_cost_error_once(session_id, &fold);
    let window_option = self.window_option(meta)?;
    Ok(Value::Object(fold.resolve(&self.registry, usage_run_kind(meta), window_option.as_ref())?))
  }

  /// The selected context-token reading and the latest assistant/result request time.
  pub fn context_state(
    &self,
    session_id: &str,
    meta: &SessionMetadata,
  ) -> StoreResult<(Option<i64>, Option<UtcDateTime>)> {
    if let Some(state) = self.context_state_from_tail(session_id, meta)? {
      return Ok(state);
    }
    let (usage, fold) = self.resolve_with_facts(session_id, meta)?;
    let context_tokens = usage.get(event_types::CONTEXT_TOKENS).and_then(int_value);
    Ok((context_tokens, fold.last_request_at))
  }

  /// The context state read from the live log's tail, or `None` when the session needs the whole fold.
  ///
  /// Both numbers come from the log's end: the last reading event and the compaction records after
  /// it fix the context tokens, and the newest timestamped assistant or result fixes the request
  /// time. The walk stops once it holds both, so a large log costs the tail's bytes, not the log's.
  /// A backend with a usage resolver reads its context from its own records, so its sessions keep
  /// the whole fold, as do sessions whose events are cached.
  fn context_state_from_tail(
    &self,
    session_id: &str,
    meta: &SessionMetadata,
  ) -> StoreResult<Option<(Option<i64>, Option<UtcDateTime>)>> {
    if self.usage_resolver(&meta.backend)?.is_some()
      || self.store.has_cached_live_events(session_id)
    {
      return Ok(None);
    }
    let mut reading_settled = false;
    let mut request_time_found = false;
    let (events, _examined) =
      self.store.live_events_from_end_sync(session_id, &CONTEXT_STATE_TAIL_TYPES, |event| {
        if !request_time_found && request_time_candidate(event) {
          request_time_found = true;
        }
        if !reading_settled && reading_candidate(event) {
          reading_settled = true;
        }
        reading_settled && request_time_found
      })?;
    let mut fold = UsageFold::default();
    let refs = events.iter().collect::<Vec<&ChatEvent>>();
    fold.feed(&refs, session_id)?;
    let window_option = self.window_option(meta)?;
    let usage = fold.resolve(&self.registry, usage_run_kind(meta), window_option.as_ref())?;
    let context_tokens = usage.get(event_types::CONTEXT_TOKENS).and_then(int_value);
    Ok(Some((context_tokens, fold.last_request_at)))
  }

  fn resolve_with_facts(
    &self,
    session_id: &str,
    meta: &SessionMetadata,
  ) -> StoreResult<(Value, UsageFold)> {
    // The window is read before the fold is kept. A bootstrap reads the window as soon as it finds
    // a kept fold, and a pool session's first read walks its run records.
    let window_option =
      request_probe::timed(|p| &mut p.live_usage_window, || self.window_option(meta))?;
    let fold = request_probe::timed(|p| &mut p.live_usage_fold, || self.fold_cached(session_id))?;
    self.log_cost_error_once(session_id, &fold);
    if let Some(resolver) = self.usage_resolver(&meta.backend)? {
      let _lap = Lap::start(|p| &mut p.live_usage_resolver);
      if let Some(mut usage) = resolver
        .resolve(session_id, meta)
        .map_err(|error| StoreError::new(format!("usage resolver failed: {error:#}")))?
      {
        // The resolver reads the context. The session cost is the fold's, whatever the backend.
        fold.attach_cost(&mut usage);
        return Ok((Value::Object(usage), fold));
      }
    }
    let usage = fold.resolve(&self.registry, usage_run_kind(meta), window_option.as_ref())?;
    Ok((Value::Object(usage), fold))
  }

  /// The backend option whose declared window the session's usage reads.
  fn window_option(&self, meta: &SessionMetadata) -> StoreResult<Option<BackendOption>> {
    let config = self.config.get().map_err(|error| StoreError::new(error.to_string()))?;
    usage_option(&config, &self.store, meta)
  }

  /// The log of a session's cost error, written the first time this owner folds it. A memo rebuild folds the same
  /// events again, so the memo entry cannot record that the log was written.
  fn log_cost_error_once(&self, session_id: &str, fold: &UsageFold) {
    let Some(error) = fold.cost_error.as_deref() else {
      return;
    };
    let first = self
      .cost_errors_logged
      .lock()
      .expect("the cost-error log set mutex is not poisoned")
      .insert(session_id.to_string());
    if first {
      tracing::warn!(target: "charliebot_usage", session_id, error, "session_cost_reading_fell");
    }
  }

  fn usage_resolver(&self, backend_id: &str) -> StoreResult<Option<Arc<dyn UsageResolver>>> {
    let config = self.config.get().map_err(|error| StoreError::new(error.to_string()))?;
    let backend_type = config
      .get_backend_option(backend_id)
      .map(|option| option.backend_type.clone())
      .or_else(|| self.registry.type_for_family_prefix(backend_id).map(str::to_string));
    let Some(backend_type) = backend_type else {
      return Ok(None);
    };

    let mut resolvers =
      self.usage_resolvers.lock().expect("usage-resolver cache mutex is not poisoned");
    if let Some(resolver) = resolvers.get(&backend_type) {
      return Ok(resolver.clone());
    }
    let resolver = self.registry.usage_resolver_for(&backend_type).map(|constructor| {
      constructor(&UsageResolverHost {
        config: Arc::clone(&self.config),
        store: Arc::clone(&self.store),
      })
    });
    resolvers.insert(backend_type, resolver.clone());
    Ok(resolver)
  }

  /// The session's whole live log folded. The memo keeps each fold with the log boundary it reached, so a later call
  /// reads the appended bytes alone, whether or not the parsed events are still cached.
  fn fold_cached(&self, session_id: &str) -> StoreResult<UsageFold> {
    let cached = {
      let mut memo = self.facts_memo.lock().expect("usage facts memo mutex is not poisoned");
      let index = memo.iter().position(|entry| entry.session_id == session_id);
      index.map(|index| {
        let entry = memo.remove(index).expect("memo index points at an entry");
        let cached = (entry.mark.clone(), entry.fold.clone());
        memo.push_back(entry);
        cached
      })
    };
    let mut read =
      self.store.read_live_log_since(session_id, cached.as_ref().map(|entry| &entry.0))?;
    // A fold of a log that no longer holds its boundary must not seed this one.
    let mut fold = match cached {
      Some((_, fold)) if read.resumed => fold,
      Some(_) | None => UsageFold::default(),
    };
    while let Some(events) = read.next_batch()? {
      fold.feed(&events.iter().collect::<Vec<&ChatEvent>>(), session_id)?;
    }
    if let Some(mark) = read.mark()? {
      let memo_entry =
        FactsMemoEntry { session_id: session_id.to_string(), mark, fold: fold.clone() };
      let mut memo = self.facts_memo.lock().expect("usage facts memo mutex is not poisoned");
      if let Some(index) = memo.iter().position(|entry| entry.session_id == session_id) {
        memo.remove(index);
      }
      memo.push_back(memo_entry);
      if memo.len() > FACTS_MEMO_CAP {
        memo.pop_front();
      }
    }
    if let Some(last) = read.unterminated() {
      fold.feed(&[&last], session_id)?;
    }
    Ok(fold)
  }
}

/// The session events folded through the source tiers, without a registered backend usage resolver. The owner folds
/// through [`SessionUsage::resolve_events_usage`]. The tests fold through this shorthand.
#[cfg(test)]
pub fn fold_usage<E: EventFields>(
  events: &[&E],
  run_kind: RunKind,
  registry: &RuntimeHooks,
  backend_option: Option<&BackendOption>,
) -> StoreResult<Value> {
  Ok(Value::Object(fold_events("fold_usage", events)?.resolve(
    registry,
    run_kind,
    backend_option,
  )?))
}

/// The fold of an event slice, before any reading is resolved from it.
fn fold_events<E: EventFields>(source: &str, events: &[&E]) -> StoreResult<UsageFold> {
  let mut fold = UsageFold::default();
  fold.feed(events, source)?;
  Ok(fold)
}

/// The run kind the session usage view assigns to a node profile.
pub fn usage_run_kind(meta: &SessionMetadata) -> RunKind {
  if meta.profile == TaskProfile::Manager { RunKind::ManagerTurn } else { RunKind::Work }
}

/// The compaction line of a snapshot reading: `full` minus the registered reserve, bounded by the output cap.
fn snapshot_compact_at(
  full: i64,
  output: i64,
  registry: &RuntimeHooks,
  run_kind: RunKind,
) -> Option<i64> {
  // The backend option selects only the claude limits.
  let reserve = registry
    .reading_limits_for(SNAPSHOT_READING_KIND, run_kind, None)
    .and_then(|limits| limits.compact_reserve);
  reserve
    .map(|reserve| full - i64::try_from(reserve).expect("compact reserve fits i64").min(output))
}

/// The context fields of a usage object. The cost fields are attached by [`UsageFold::attach_cost`].
fn usage_value(
  context_tokens: Option<i64>,
  context_full: Option<i64>,
  context_compact_at: Option<i64>,
  model: &str,
) -> Map<String, Value> {
  Map::from_iter([
    (event_types::CONTEXT_TOKENS.to_string(), json!(context_tokens)),
    (event_types::CONTEXT_FULL.to_string(), json!(context_full)),
    (event_types::CONTEXT_COMPACT_AT.to_string(), json!(context_compact_at)),
    ("model".to_string(), json!(model)),
  ])
}

/// Whether the event stamps the last request time: an assistant or result whose timestamp parses, the same test
/// the fold's timestamp arm applies.
fn request_time_candidate(event: &ChatEvent) -> bool {
  let event_type = event.field("type").and_then(EventFields::as_str_field);
  if !matches!(event_type, Some(event_types::ASSISTANT | event_types::RESULT)) {
    return false;
  }
  event
    .field("timestamp")
    .and_then(EventFields::as_str_field)
    .is_some_and(|timestamp| UtcDateTime::parse(timestamp).is_ok())
}

/// Whether the event is a reading event: feeding it alone flips a fresh fold's reading kind off `Unset`, the same
/// arms the full fold applies. The walk sees events newest first, so the first one it meets is the log's last.
fn reading_candidate(event: &ChatEvent) -> bool {
  let event_type = event.field("type").and_then(EventFields::as_str_field);
  match event_type {
    Some(event_types::RESULT) => {
      event.field(event_types::CONTEXT_SNAPSHOT).is_some_and(|snapshot| snapshot.is_object())
    }
    Some(event_types::SYSTEM) => {
      event.field("subtype").and_then(EventFields::as_str_field)
        == Some(event_types::CONTEXT_READING)
        && event.field(event_types::CONTEXT_READING).is_some_and(is_truthy)
    }
    Some(event_types::ASSISTANT) => {
      // The assistant arm's token sum and object guards are the fold's own; a malformed field fails the probe the
      // same way it fails the collected fold.
      let mut fold = UsageFold::default();
      fold
        .feed(std::slice::from_ref(&event), "context_state tail")
        .is_ok_and(|()| fold.reading_kind == ReadingKind::Claude)
    }
    _ => false,
  }
}

/// Truthiness of one borrowed event field, with `None` false.
fn truthy_field<E: EventFields>(value: Option<&E>) -> bool {
  value.is_some_and(is_truthy)
}

fn truthy_object<'a, E: EventFields>(
  value: Option<&'a E>,
  field: &str,
) -> StoreResult<Option<&'a E>> {
  let Some(value) = value else { return Ok(None) };
  if !is_truthy(value) {
    return Ok(None);
  }
  if !value.is_object() {
    return Err(StoreError::new(format!("{field} must be an object")));
  }
  Ok(Some(value))
}

fn int_value<E: EventFields>(value: &E) -> Option<i64> {
  value
    .as_bool_field()
    .map(i64::from)
    .or_else(|| value.as_i64_field())
    .or_else(|| value.as_u64_field().and_then(|value| i64::try_from(value).ok()))
}

fn add_int_fields<E: EventFields>(object: &E, fields: &[&str]) -> StoreResult<i64> {
  fields.iter().try_fold(0_i64, |sum, field| match object.field(field) {
    None => Ok(sum),
    Some(value) => int_value(value)
      .map(|value| sum + value)
      .ok_or_else(|| StoreError::new(format!("usage field {field} is not an integer"))),
  })
}

fn number_value(value: &Value, field: &str) -> StoreResult<f64> {
  match value {
    Value::Bool(value) => Ok(f64::from(u8::from(*value))),
    Value::Number(value) => {
      value.as_f64().ok_or_else(|| StoreError::new(format!("usage field {field} is not numeric")))
    }
    _ => Err(StoreError::new(format!("usage field {field} is not numeric"))),
  }
}

/// A compact event field's text form, read through the owner in [`text_repr::field_text`].
fn event_field_text<E: EventFields>(value: &E) -> String {
  if let Some(text) = value.as_str_field() {
    return text.to_string();
  }
  text_repr::field_text(Some(&value.to_owned_value()))
}

#[cfg(test)]
pub(crate) mod tests;
