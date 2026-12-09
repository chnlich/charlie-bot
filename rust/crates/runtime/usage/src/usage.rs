//! The session usage owner. The crate root states the vocabulary this module's comments use.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::event_types::{self, EventFields, is_truthy};
use charliebot_core::hot_reload::HotReload;
use charliebot_core::text_repr;
use charliebot_registry::backend::{UsageResolver, UsageResolverHost};
use charliebot_registry::usage::{
  CLAUDE_READING_KIND, SNAPSHOT_CACHE_READ_TOKENS, SNAPSHOT_CACHE_WRITE_TOKENS, SNAPSHOT_INPUT_TOKENS, SNAPSHOT_LIMIT,
  SNAPSHOT_MODEL, SNAPSHOT_OUTPUT_TOKENS, SNAPSHOT_READING_KIND, SNAPSHOT_REASONING_TOKENS, SNAPSHOT_TOKENS,
};
use charliebot_registry::{FeatureContext, Registry, RegistryError};
use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
use charliebot_store::run_records::RunKind;
use charliebot_store::{ChatEvent, Store, StoreError, StoreResult, UnnamedPass, is_untyped_session_marker};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};

use crate::window::{declared_window, subtract_reserve, usage_option};

const FACTS_MEMO_CAP: usize = 8;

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
          | event_types::BACKEND_OVERLAY_INACTIVE
          | event_types::BACKEND_OVERLAY_UNDECLARED
          | event_types::BACKEND_SWITCHED
          | event_types::CHILD_REPORT
          | event_types::CLONE_START
          | event_types::CONTEXT_COMPACT_FAILED
          | event_types::DRAFT_FAILED
          | event_types::DRAFT_REGISTERED
          | event_types::DRAFT_SENT
          | event_types::ERROR
          | event_types::HANDLER_RESULT
          | event_types::INPUT_DELIVERED
          | event_types::MASTER_DONE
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
    let Some(message) = truthy_object(event.field("message"), "assistant.message")? else { return Ok(()) };
    let Some(usage) = truthy_object(message.field("usage"), "assistant.message.usage")? else { return Ok(()) };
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
      self.chosen_model =
        message.field("model").filter(|value| is_truthy(*value)).map_or_else(String::new, event_field_text);
      self.post_compact_tokens = None;
      self.reading_kind = ReadingKind::Claude;
    }
    Ok(())
  }

  fn feed_system<E: EventFields>(&mut self, event: &E, source: &str, unnamed: &mut UnnamedPass) -> StoreResult<()> {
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
    let Some(compact) = truthy_object(event.field(event_types::COMPACT_METADATA), "compact_metadata")? else {
      return Ok(());
    };
    if let Some(tokens) = compact.field(event_types::COMPACT_POST_TOKENS).and_then(int_value) {
      self.post_compact_tokens = Some(tokens);
    }
    Ok(())
  }

  fn feed_result<E: EventFields>(&mut self, event: &E) -> StoreResult<()> {
    if let Some(model_usage) = truthy_object(event.field(event_types::MODEL_USAGE), "result.modelUsage")? {
      // One result event per run: its model-usage table converts once into an owned JSON object.
      let model_usage = model_usage.to_owned_value();
      let model_usage = model_usage.as_object().expect("a truthy modelUsage object reads as an object");
      for (model_name, info_value) in model_usage {
        let Some(info) = truthy_object(Some(info_value), "result.modelUsage entry")? else { continue };
        if info.get(event_types::COST_BASIS).and_then(Value::as_str) == Some(event_types::COST_BASIS_UNKNOWN) {
          self.cost_total = CostTotal::Unknown;
        }
        if let Some(window) = info.get("contextWindow").and_then(int_value) {
          self.model_windows.insert(model_name.clone(), Value::from(window));
        }
      }
    }
    if let Some(snapshot) = event.field(event_types::CONTEXT_SNAPSHOT).filter(|value| value.is_object()) {
      self.snapshot = Some(snapshot.to_owned_value());
      self.reading_kind = ReadingKind::Snapshot;
    }
    let native =
      event.field(event_types::NATIVE_SESSION_ID).and_then(EventFields::as_str_field).filter(|id| !id.is_empty());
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
    registry: &Registry,
    run_kind: RunKind,
    backend_option: Option<&BackendOption>,
  ) -> StoreResult<Map<String, Value>> {
    let mut usage = match self.reading_kind {
      ReadingKind::Claude => self.resolve_claude(registry, run_kind, backend_option)?,
      ReadingKind::Snapshot => self.resolve_snapshot(registry, run_kind)?,
      ReadingKind::Resolved => self.resolve_reading(),
      // The gateway-routed backends report zero usage on every assistant message, so their runs leave no reading.
      // Only the option's own declared window can say how full the context is then; the tokens stay unknown.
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
    registry: &Registry,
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

  fn resolve_snapshot(&self, registry: &Registry, run_kind: RunKind) -> StoreResult<Map<String, Value>> {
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
    let model =
      snapshot.get(SNAPSHOT_MODEL).filter(|value| is_truthy(*value)).map_or_else(String::new, event_field_text);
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
    let model = reading.get("model").filter(|value| is_truthy(*value)).map_or_else(String::new, event_field_text);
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
  generation: u64,
  covered: usize,
  fold: UsageFold,
}

/// One owner for backend resolver precedence, event-fold tiers, context state, and session cost.
pub struct SessionUsage {
  config: Arc<HotReload<CharlieBotConfig>>,
  store: Arc<Store>,
  registry: Arc<Registry>,
  usage_resolvers: Mutex<HashMap<String, Option<Arc<dyn UsageResolver>>>>,
  facts_memo: Mutex<VecDeque<FactsMemoEntry>>,
  /// The sessions whose cost error this owner has logged.
  cost_errors_logged: Mutex<HashSet<String>>,
}

impl SessionUsage {
  /// An owner bound to this server's reloaded config, store, and registrations.
  pub fn new(config: Arc<HotReload<CharlieBotConfig>>, store: Arc<Store>, registry: Arc<Registry>) -> SessionUsage {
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
  pub fn resolve_session_usage(&self, session_id: &str, meta: &SessionMetadata) -> StoreResult<Value> {
    self.resolve_with_facts(session_id, meta).map(|(usage, _)| usage)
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
    let (usage, fold) = self.resolve_with_facts(session_id, meta)?;
    let context_tokens = usage.get(event_types::CONTEXT_TOKENS).and_then(int_value);
    Ok((context_tokens, fold.last_request_at))
  }

  fn resolve_with_facts(&self, session_id: &str, meta: &SessionMetadata) -> StoreResult<(Value, UsageFold)> {
    let fold = self.fold_cached(session_id)?;
    self.log_cost_error_once(session_id, &fold);
    if let Some(resolver) = self.usage_resolver(&meta.backend)? {
      let events = self.store.load_chat_events_shared_sync(session_id)?;
      if let Some(mut usage) = resolver
        .resolve(session_id, meta, events.as_slice())
        .map_err(|error| StoreError::new(format!("usage resolver failed: {error:#}")))?
      {
        // The resolver reads the context. The session cost is the fold's, whatever the backend.
        fold.attach_cost(&mut usage);
        return Ok((Value::Object(usage), fold));
      }
    }
    let window_option = self.window_option(meta)?;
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

    let mut resolvers = self.usage_resolvers.lock().expect("usage-resolver cache mutex is not poisoned");
    if let Some(resolver) = resolvers.get(&backend_type) {
      return Ok(resolver.clone());
    }
    let resolver = self.registry.usage_resolver_for(&backend_type).map(|constructor| {
      constructor(&UsageResolverHost { config: Arc::clone(&self.config), store: Arc::clone(&self.store) })
    });
    resolvers.insert(backend_type, resolver.clone());
    Ok(resolver)
  }

  fn fold_cached(&self, session_id: &str) -> StoreResult<UsageFold> {
    let cached = {
      let mut memo = self.facts_memo.lock().expect("usage facts memo mutex is not poisoned");
      let index = memo.iter().position(|entry| entry.session_id == session_id);
      index.map(|index| {
        let entry = memo.remove(index).expect("memo index points at an entry");
        let cached = (entry.generation, entry.covered, entry.fold.clone());
        memo.push_back(entry);
        cached
      })
    };
    let delta = self.store.load_chat_events_delta_sync(
      session_id,
      cached.as_ref().map(|entry| entry.0),
      cached.as_ref().map_or(0, |entry| entry.1),
    )?;
    // A stale entry must not seed the fold, because its generation or covered index no longer matches the events.
    let mut fold = match cached {
      Some((generation, covered, fold)) if generation == delta.generation && covered == delta.start_index => fold,
      Some(_) | None => UsageFold::default(),
    };
    let refs = delta.events[delta.start_index..].iter().map(Arc::as_ref).collect::<Vec<&ChatEvent>>();
    fold.feed(&refs, session_id)?;
    let memo_entry = FactsMemoEntry {
      session_id: session_id.to_string(),
      generation: delta.generation,
      covered: delta.event_count,
      fold: fold.clone(),
    };
    let mut memo = self.facts_memo.lock().expect("usage facts memo mutex is not poisoned");
    if let Some(index) = memo.iter().position(|entry| entry.session_id == session_id) {
      memo.remove(index);
    }
    memo.push_back(memo_entry);
    if memo.len() > FACTS_MEMO_CAP {
      memo.pop_front();
    }
    Ok(fold)
  }
}

/// The runtime registration of the one server-wide session usage owner.
pub fn register(registry: &mut Registry) -> Result<(), RegistryError> {
  registry.pre_recovery_step("session_usage", initialize)
}

fn initialize(features: Arc<FeatureContext>) -> BoxFuture<'static, anyhow::Result<()>> {
  Box::pin(async move {
    features.startup.insert(SessionUsage::new(
      Arc::clone(&features.config),
      Arc::clone(&features.store),
      Arc::clone(&features.registry),
    ))?;
    Ok(())
  })
}

/// The session events folded through the source tiers, without a registered backend usage resolver. The owner folds
/// through [`SessionUsage::resolve_events_usage`]. The tests fold through this shorthand.
#[cfg(test)]
pub fn fold_usage<E: EventFields>(
  events: &[&E],
  run_kind: RunKind,
  registry: &Registry,
  backend_option: Option<&BackendOption>,
) -> StoreResult<Value> {
  Ok(Value::Object(fold_events("fold_usage", events)?.resolve(registry, run_kind, backend_option)?))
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
fn snapshot_compact_at(full: i64, output: i64, registry: &Registry, run_kind: RunKind) -> Option<i64> {
  // The backend option selects only the claude limits.
  let reserve =
    registry.reading_limits_for(SNAPSHOT_READING_KIND, run_kind, None).and_then(|limits| limits.compact_reserve);
  reserve.map(|reserve| full - i64::try_from(reserve).expect("compact reserve fits i64").min(output))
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

/// Truthiness of one borrowed event field, with `None` false.
fn truthy_field<E: EventFields>(value: Option<&E>) -> bool {
  value.is_some_and(is_truthy)
}

fn truthy_object<'a, E: EventFields>(value: Option<&'a E>, field: &str) -> StoreResult<Option<&'a E>> {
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
pub(crate) mod tests {
  /// The fold input over a test's owned events, matching the shared slices the routes fold.
  pub(crate) fn event_refs(events: &[Value]) -> Vec<&Value> {
    events.iter().collect()
  }

  use std::path::Path;
  use std::sync::OnceLock;

  use charliebot_core::test_support::LogCapture;

  use charliebot_backends::drivers::anthropic_compatible;
  use charliebot_backends::drivers::claude_code;
  use charliebot_backends::drivers::codex;
  use charliebot_backends::drivers::codex::CodexHost;
  use charliebot_core::hot_reload::HotReload;
  use charliebot_registry::backend::{ContextLimits, Env};
  use charliebot_registry::{RegisterFn, store_hooks};
  use charliebot_store::Store;
  use charliebot_store::metadata::TaskProfile;

  use super::*;

  const GOLDEN_FIXTURE: &str = include_str!("../tests/fixtures/usage_golden.json");

  fn registry() -> Registry {
    Registry::default()
  }

  fn synthetic_codex_home() -> &'static Path {
    static HOME: OnceLock<tempfile::TempDir> = OnceLock::new();
    HOME.get_or_init(|| tempfile::tempdir().unwrap()).path()
  }

  fn register_codex(registry: &mut Registry) -> Result<(), RegistryError> {
    codex::register_with_host(
      registry,
      &CodexHost { path: "/synthetic/bin".to_string(), home: synthetic_codex_home().to_path_buf() },
    )
  }

  pub(crate) fn register_anthropic_compatible(registry: &mut Registry) -> Result<(), RegistryError> {
    anthropic_compatible::register(registry)
  }

  fn golden_usage_reference(profile: &str, events: &[Value], backend_option: Option<Value>) -> Value {
    let mut request = json!({"profile": profile, "events": events});
    if let Some(backend_option) = backend_option {
      request["backend_option"] = backend_option;
    }
    let fixture: Value = serde_json::from_str(GOLDEN_FIXTURE).unwrap();
    assert_eq!(fixture["base_commit"], "a572e7ca71858d9ba52f0abc2726fa44213210ac");
    for case in fixture["cases"].as_array().unwrap() {
      let mut recorded_request = case["request"].clone();
      replace_fixture_hosts(&mut recorded_request);
      if recorded_request == request {
        return case["expected"].clone();
      }
    }
    panic!("no recorded Python usage result matches request {request}");
  }

  fn replace_fixture_hosts(value: &mut Value) {
    match value {
      Value::String(text) => {
        *text = text.replace("api.$HOST", "api.synthetic.example").replace("$HOST", "synthetic.example");
      }
      Value::Array(values) => values.iter_mut().for_each(replace_fixture_hosts),
      Value::Object(fields) => fields.values_mut().for_each(replace_fixture_hosts),
      Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
  }

  pub(crate) fn owner_over(home: &Path, registry: Arc<Registry>) -> (SessionUsage, Arc<Store>) {
    let config = registry.load_config(home).unwrap();
    let config_file = config.config_file();
    let reload_value = config.clone();
    let hot_config = Arc::new(HotReload::new(
      config_file,
      "session_usage_test_config_reload_failed",
      Box::new(move || Ok(reload_value.clone())),
    ));
    let store =
      Arc::new(Store::new(config, registry.metadata_slots(), store_hooks::store_hooks(Arc::clone(&registry))).unwrap());
    (SessionUsage::new(hot_config, Arc::clone(&store), registry), store)
  }

  pub(crate) fn write_events(store: &Store, session_id: &str, events: &[Value]) {
    let path = store.chat_events_path(session_id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let body = events.iter().map(serde_json::to_string).collect::<Result<Vec<_>, _>>().unwrap().join("\n");
    std::fs::write(path, format!("{body}\n")).unwrap();
  }

  /// The generic fold reads compact events in place. Over one corpus, the fold over compact events answers
  /// exactly what the fold over owned JSON values answers, with no per-event conversion in between.
  #[test]
  fn the_fold_over_compact_events_answers_what_the_fold_over_owned_values_answers() {
    let events = vec![
      json!({"type": "assistant", "message": {"model": "model-a", "usage": {"input_tokens": 10, "cache_creation_input_tokens": 2, "cache_read_input_tokens": 3}}}),
      json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "synthetic body"}], "usage": {"input_tokens": 20, "output_tokens": 5}}, "timestamp": "2026-01-01T00:00:00Z"}),
      json!({"type": "result", "modelUsage": {"model-a": {"contextWindow": 100}}, "total_cost_usd": 0.25}),
      json!({"type": "system", "subtype": "compact_boundary", "compact_metadata": {"post_tokens": 12345}}),
    ];
    let compact = events.iter().map(ChatEvent::from_value).collect::<Vec<_>>();
    let value_refs = event_refs(&events);
    let compact_refs = compact.iter().collect::<Vec<_>>();
    let from_values = fold_usage(&value_refs, RunKind::Work, &registry(), None).unwrap();
    let from_compact = fold_usage(&compact_refs, RunKind::Work, &registry(), None).unwrap();
    assert_eq!(from_values, from_compact);
    // The compact boundary's post-tokens replace the chosen prompt tokens, in both forms alike.
    assert_eq!(from_compact["context_tokens"], 12345);
  }

  #[test]
  fn claude_tier_uses_assistant_event_tokens_not_result_cumulative() {
    let events = vec![
      json!({"type": "assistant", "message": {"model": "model-a", "usage": {"input_tokens": 10, "cache_creation_input_tokens": 2, "cache_read_input_tokens": 3}}}),
      json!({"type": "result", "modelUsage": {"model-a": {"contextWindow": 100}}, "total_cost_usd": 0.25}),
    ];
    let usage = fold_usage(&event_refs(&events), RunKind::Work, &registry(), None).unwrap();
    assert_eq!(usage["context_tokens"], 15);
    assert_eq!(usage["model"], "model-a");
    assert_eq!(usage["total_cost_usd"], 0.25);
  }

  #[test]
  fn anthropic_compatible_usage_uses_the_option_context_window() {
    let mut registry = Registry::new();
    registry.register_package("backends.anthropic_compatible", register_anthropic_compatible).unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
      home.path().join("config.yaml"),
      "backends:\n  options:\n    - id: anthro\n      label: Anthropic compatible\n      type: cc-anthropic-compatible\n      model: synthetic-model\n      api_base: https://api.synthetic.example\n      context_window: 409600\n",
    )
    .unwrap();
    let config = registry.load_config(home.path()).unwrap();
    let option = &config.backends.options[0];
    let events = vec![
      json!({"type": "assistant", "message": {"model": "synthetic-model", "usage": {
        "input_tokens": 1200, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0
      }}}),
      json!({"type": "result", "modelUsage": {"synthetic-model": {"contextWindow": 1_000_000}}}),
    ];

    let python = golden_usage_reference(
      "manager",
      &events,
      Some(json!({
        "id": "anthro",
        "label": "Anthropic compatible",
        "type": "cc-anthropic-compatible",
        "model": "synthetic-model",
        "api_base": "https://api.synthetic.example",
        "context_window": 409_600,
      })),
    );
    let usage = fold_usage(&event_refs(&events), RunKind::ManagerTurn, &registry, Some(option)).unwrap();

    assert_eq!(serde_json::to_value(RunKind::ManagerTurn).unwrap(), python["run_kind"]);
    assert_eq!(usage, python["usage"]);
    assert_eq!(usage["context_full"], 409_600);
    assert_eq!(usage["context_compact_at"], 376_600);
  }

  #[test]
  fn claude_tier_ignores_subagent_and_synthetic_assistant_events() {
    let events = vec![
      json!({"type": "assistant", "parent_tool_use_id": "tool-1", "message": {"model": "subagent", "usage": {"input_tokens": 100}}}),
      json!({"type": "assistant", "message": {"model": "empty", "usage": {"input_tokens": 0}}}),
      json!({"type": "assistant", "message": {"model": "main", "usage": {"input_tokens": 7}}}),
    ];
    let usage = fold_usage(&event_refs(&events), RunKind::Work, &registry(), None).unwrap();
    assert_eq!(usage["context_tokens"], 7);
    assert_eq!(usage["model"], "main");
  }

  #[test]
  fn total_cost_sums_results_and_rounds_to_four_places() {
    let events =
      vec![json!({"type": "result", "total_cost_usd": 0.12345}), json!({"type": "result", "total_cost_usd": 0.00005})];
    assert_eq!(fold_usage(&event_refs(&events), RunKind::Work, &registry(), None).unwrap()["total_cost_usd"], 0.1235);
  }

  #[test]
  fn an_event_type_or_subtype_no_arm_names_is_skipped_and_the_fold_goes_on() {
    let known = vec![json!({"type": "result", "total_cost_usd": 0.25})];
    let with_unnamed = vec![
      json!({"type": "a_type_a_newer_writer_added", "content": "x"}),
      json!({"type": "result", "total_cost_usd": 0.25}),
      json!({"type": "system", "subtype": "a_subtype_a_newer_writer_added"}),
    ];
    assert_eq!(
      fold_usage(&event_refs(&with_unnamed), RunKind::Work, &registry(), None).unwrap(),
      fold_usage(&event_refs(&known), RunKind::Work, &registry(), None).unwrap()
    );
  }

  #[test]
  fn records_with_no_type_log_once_per_pass_with_their_count() {
    let absent: Vec<Value> = (0..1000).map(|index| json!({"id": format!("r{index}"), "content": "x"})).collect();
    let log = LogCapture::default();
    let _capture = log.install();
    fold_usage(&event_refs(&absent), RunKind::Work, &registry(), None).unwrap();
    let text = log.text();
    assert_eq!(text.matches("store_fold_unnamed_type").count(), 1, "{text}");
    assert!(text.contains("count=1000") && text.contains("<absent>"), "{text}");
  }

  #[test]
  fn a_session_marker_is_skipped_but_untyped_and_malformed_types_still_log() {
    let events = vec![
      json!({"session_id": "ses_synthetic", "id": "marker", "timestamp": "2026-08-18T23:24:02Z"}),
      json!({"id": "fault", "content": "x"}),
      json!({"type": 7, "session_id": "ses_malformed", "id": "malformed", "content": "x"}),
    ];
    let log = LogCapture::default();
    let _capture = log.install();
    fold_usage(&event_refs(&events), RunKind::Work, &registry(), None).unwrap();
    let text = log.text();
    assert_eq!(text.matches("store_fold_unnamed_type").count(), 1, "{text}");
    assert!(text.contains("count=2") && text.contains("<absent>"), "{text}");
  }

  #[test]
  fn the_stored_names_the_writers_emit_log_nothing_in_the_usage_fold() {
    let types = [
      event_types::AI_TITLE,
      event_types::ATIS_LATCH,
      event_types::ATTACHMENT,
      event_types::COMMAND,
      event_types::CONTEXT,
      event_types::COST_STATE,
      event_types::FILE_HISTORY_SNAPSHOT,
      event_types::FILE_WRITE,
      event_types::IMPROVE_COMPLETED,
      event_types::IMPROVE_STOPPED,
      event_types::LAST_PROMPT,
      event_types::LISTENER_MOVED,
      event_types::MODE,
      event_types::OBSERVATION,
      event_types::PERMISSION_MODE,
      event_types::PR_LINK,
      event_types::QUEUE_OPERATION,
      event_types::SESSION,
      event_types::THOUGHT,
      event_types::TOOL_PROGRESS,
    ];
    let subtypes = [
      event_types::API_RETRY,
      event_types::CODE_CHANGE_PUBLISHED,
      event_types::COMMANDS_CHANGED,
      event_types::HOOK_PROGRESS,
      event_types::HOOK_RESPONSE,
      event_types::HOOK_STARTED,
      event_types::INFORMATIONAL,
      event_types::LISTENER_SUBTYPE,
      event_types::MODEL_CONSENT_FALLBACK,
      event_types::MODEL_REFUSAL_FALLBACK,
      event_types::PERMISSION_DENIED,
      event_types::TUI_MENU_DISMISSED,
      event_types::TURN_DURATION,
      event_types::VCS_STATE_CHANGED,
    ];
    let mut records: Vec<Value> = types.iter().map(|name| json!({"type": name, "id": name})).collect();
    records.extend(subtypes.iter().map(|name| json!({"type": "system", "subtype": name, "id": name})));
    let log = LogCapture::default();
    let _capture = log.install();
    fold_usage(&event_refs(&records), RunKind::Work, &registry(), None).unwrap();
    let text = log.text();
    assert_eq!(text.matches("store_fold_unnamed_type").count(), 0, "{text}");
  }

  #[test]
  fn usage_run_kind_and_claude_resolution_match_for_session_profiles() {
    let events = vec![
      json!({
        "type": "assistant",
        "message": {
          "model": "claude-synthetic-5",
          "usage": {"input_tokens": 120_000, "cache_creation_input_tokens": 10_000, "cache_read_input_tokens": 20_000}
        }
      }),
      json!({
        "type": "result",
        "modelUsage": {"claude-synthetic-5": {"contextWindow": 500_000}},
        "total_cost_usd": 0.125
      }),
    ];
    let mut registry = Registry::new();
    registry
      .register_package("backends.claude_code", |registry| {
        registry.reading_limits(CLAUDE_READING_KIND, |run_kind| {
          claude_code::claude_reading_limits_from(run_kind, &Env::new())
        })
      })
      .unwrap();

    for (profile_name, profile) in [("manager", TaskProfile::Manager), ("worker", TaskProfile::Worker)] {
      let meta = SessionMetadata::new("synthetic-usage", "Synthetic usage", profile);
      let run_kind = usage_run_kind(&meta);
      let python = golden_usage_reference(profile_name, &events, None);
      assert_eq!(serde_json::to_value(run_kind).unwrap(), python["run_kind"]);
      assert_eq!(fold_usage(&event_refs(&events), run_kind, &registry, None).unwrap(), python["usage"]);
    }
  }

  #[test]
  fn total_cost_is_unknown_when_all_result_reports_are_zero() {
    let events =
      vec![json!({"type": "result", "total_cost_usd": 0.0}), json!({"type": "result", "total_cost_usd": 0.0})];
    assert!(fold_usage(&event_refs(&events), RunKind::Work, &registry(), None).unwrap()["total_cost_usd"].is_null());
  }

  #[test]
  fn an_unknown_cost_stays_unknown_through_a_later_report() {
    let events =
      vec![json!({"type": "result", "total_cost_usd": null}), json!({"type": "result", "total_cost_usd": 0.2})];
    assert!(fold_usage(&event_refs(&events), RunKind::Work, &registry(), None).unwrap()["total_cost_usd"].is_null());
  }

  #[test]
  fn total_cost_sums_positive_result_reports() {
    let events =
      vec![json!({"type": "result", "total_cost_usd": 0.1}), json!({"type": "result", "total_cost_usd": 0.2})];
    assert_eq!(fold_usage(&event_refs(&events), RunKind::Work, &registry(), None).unwrap()["total_cost_usd"], 0.3);
  }

  #[test]
  fn total_cost_rounds_the_exact_binary_value() {
    // Rounding to four places gives 0.1235 for 0.12345 and 2.6789 for 2.67895.
    // Scaling by 10_000 gets the first wrong.
    for (cost, expected) in [(0.12345, 0.1235), (2.67895, 2.6789)] {
      let events = vec![json!({"type": "result", "total_cost_usd": cost})];
      assert_eq!(
        fold_usage(&event_refs(&events), RunKind::Work, &registry(), None).unwrap()["total_cost_usd"],
        expected
      );
    }
  }

  /// A result event of one native session, whose total cost is that session's running total.
  fn native_result(native: &str, total_cost_usd: f64) -> Value {
    json!({"type": "result", "session_id": native, "total_cost_usd": total_cost_usd})
  }

  fn total_cost_of(events: &[Value]) -> Value {
    fold_usage(&event_refs(events), RunKind::Work, &registry(), None).unwrap()["total_cost_usd"].clone()
  }

  #[test]
  fn cumulative_readings_of_one_native_session_add_up_to_its_last_reading() {
    let events = [native_result("native-a", 0.25), native_result("native-a", 0.5), native_result("native-a", 1.0)];
    assert_eq!(total_cost_of(&events), 1.0);
  }

  #[test]
  fn interleaved_native_sessions_each_add_their_own_increases() {
    let events = [
      native_result("native-a", 1.0),
      native_result("native-b", 2.0),
      native_result("native-a", 1.5),
      native_result("native-b", 2.5),
    ];
    // native-a adds 1.0 and 0.5. native-b adds 2.0 and 0.5.
    assert_eq!(total_cost_of(&events), 4.0);
  }

  #[test]
  fn a_native_reading_adds_its_increase_over_the_previous_reading_of_its_session() {
    // The six manager turns of one native session, after its reading from the turn before them.
    let turns = [14.765944, 14.912121, 15.113857, 15.208510, 15.299786, 15.597326];
    let before = [native_result("native-root", 14.382913)];
    let after: Vec<Value> =
      before.iter().cloned().chain(turns.iter().map(|cost| native_result("native-root", *cost))).collect();
    let added = total_cost_of(&after).as_f64().unwrap() - total_cost_of(&before).as_f64().unwrap();
    assert!((added - 1.2144).abs() < 0.0001, "the six turns add {added}");
  }

  #[test]
  fn an_unknown_cost_basis_makes_the_cost_unknown_and_other_bases_count() {
    let result = |basis: Option<&str>, total_cost_usd: f64| {
      let mut entry = json!({"contextWindow": 100});
      if let Some(basis) = basis {
        entry["costBasis"] = json!(basis);
      }
      json!({"type": "result", "modelUsage": {"model-a": entry}, "total_cost_usd": total_cost_usd})
    };
    assert_eq!(total_cost_of(&[result(None, 0.5)]), 0.5);
    assert_eq!(total_cost_of(&[result(Some("list"), 0.5)]), 0.5);
    assert!(total_cost_of(&[result(Some("unknown"), 0.5)]).is_null());
    assert!(total_cost_of(&[result(None, 0.5), result(Some("unknown"), 0.25)]).is_null());
  }

  #[test]
  fn a_native_reading_that_falls_is_named_and_leaves_the_context_reading() {
    let home = tempfile::tempdir().unwrap();
    let (usage_owner, store) = owner_over(home.path(), Arc::new(registry()));
    let session_id = "synthetic-usage-fall";
    let mut meta = SessionMetadata::new(session_id, "Usage fall", TaskProfile::Manager);
    meta.backend = "unregistered-backend".to_string();
    write_events(
      &store,
      session_id,
      &[
        json!({"type": "assistant", "message": {"model": "model-a", "usage": {"input_tokens": 20}}}),
        native_result("native-fall", 2.0),
        native_result("native-fall", 1.5),
      ],
    );

    let usage = usage_owner.resolve_session_usage(session_id, &meta).unwrap();

    assert_eq!(usage["context_tokens"], 20);
    assert!(usage["total_cost_usd"].is_null());
    let error = usage["total_cost_error"].as_str().unwrap();
    assert!(error.contains("native-fall") && error.contains("2") && error.contains("1.5"), "{error}");
  }

  #[tokio::test]
  async fn native_readings_continue_their_difference_across_memoized_requests() {
    let home = tempfile::tempdir().unwrap();
    let (usage_owner, store) = owner_over(home.path(), Arc::new(registry()));
    let session_id = "synthetic-usage-native-memo";
    let mut meta = SessionMetadata::new(session_id, "Usage native memo", TaskProfile::Manager);
    meta.backend = "unregistered-backend".to_string();
    write_events(&store, session_id, &[native_result("native-memo", 1.0)]);
    let first = usage_owner.resolve_session_usage(session_id, &meta).unwrap();
    assert_eq!(first["total_cost_usd"], 1.0);

    store.append_chat_event(session_id, native_result("native-memo", 1.25)).await.unwrap();
    let appended = usage_owner.resolve_session_usage(session_id, &meta).unwrap();
    assert_eq!(appended["total_cost_usd"], 1.25);
  }

  #[test]
  fn claude_reading_takes_the_smaller_of_model_and_declared_windows() {
    let mut registry = Registry::new();
    registry
      .register_package("backends.claude_code", |registry| {
        registry.reading_limits(CLAUDE_READING_KIND, |_run_kind| ContextLimits {
          declared_window: Some(500_000),
          compact_reserve: Some(20_000),
        })
      })
      .unwrap();
    let events = vec![
      json!({"type": "assistant", "message": {"model": "model-a", "usage": {"input_tokens": 150_000}}}),
      json!({"type": "result", "modelUsage": {"model-a": {"contextWindow": 200_000}}, "total_cost_usd": 0.5}),
    ];
    let usage = fold_usage(&event_refs(&events), RunKind::Work, &registry, None).unwrap();
    assert_eq!(usage["context_tokens"], 150_000);
    assert_eq!(usage["context_full"], 200_000);
    assert_eq!(usage["context_compact_at"], 180_000);
    assert_eq!(usage["total_cost_usd"], 0.5);

    // A model absent from modelUsage falls back to the declared window alone.
    let unlisted = vec![json!({"type": "assistant", "message": {"model": "model-b", "usage": {"input_tokens": 1}}})];
    let usage = fold_usage(&event_refs(&unlisted), RunKind::Work, &registry, None).unwrap();
    assert_eq!(usage["context_full"], 500_000);
    assert_eq!(usage["context_compact_at"], 480_000);
  }

  #[test]
  fn context_reading_tier_beats_cumulative_result_usage() {
    let events = vec![
      json!({"type": "assistant", "message": {"model": "model-a", "usage": {"input_tokens": 100}}}),
      json!({"type": "system", "subtype": "context_reading", "context_reading": {"context_tokens": 31, "context_full": 80, "context_compact_at": 70, "model": "resolved"}}),
      json!({"type": "result", "modelUsage": {"model-a": {"contextWindow": 1000}}}),
    ];
    let usage = fold_usage(&event_refs(&events), RunKind::Work, &registry(), None).unwrap();
    assert_eq!(usage["context_tokens"], 31);
    assert_eq!(usage["model"], "resolved");
  }

  #[test]
  fn snapshot_tier_beats_older_assistant_reading() {
    let events = vec![
      json!({"type": "assistant", "message": {"model": "model-a", "usage": {"input_tokens": 100}}}),
      json!({
        "type": "result",
        "context_snapshot": {
          "model": "snapshot-model",
          "tokens": {"input": 21, "output": 3, "reasoning": 2, "cache_read": 4, "cache_write": 5},
          "limit": {"input": 100, "output": 20}
        }
      }),
    ];
    let usage = fold_usage(&event_refs(&events), RunKind::Work, &registry(), None).unwrap();
    assert_eq!(usage["context_tokens"], 35);
    assert_eq!(usage["context_full"], 100);
    assert_eq!(usage["model"], "snapshot-model");
  }

  fn opencode_snapshot_limits(_run_kind: RunKind) -> ContextLimits {
    ContextLimits { declared_window: None, compact_reserve: Some(20_000) }
  }

  fn custom_snapshot_limits(_run_kind: RunKind) -> ContextLimits {
    ContextLimits { declared_window: None, compact_reserve: Some(17_000) }
  }

  fn unknown_reserve_snapshot_limits(_run_kind: RunKind) -> ContextLimits {
    ContextLimits { declared_window: None, compact_reserve: None }
  }

  fn register_opencode_snapshot_limits(registry: &mut Registry) -> Result<(), RegistryError> {
    registry.reading_limits(SNAPSHOT_READING_KIND, opencode_snapshot_limits)
  }

  fn register_custom_snapshot_limits(registry: &mut Registry) -> Result<(), RegistryError> {
    registry.reading_limits(SNAPSHOT_READING_KIND, custom_snapshot_limits)
  }

  fn register_unknown_reserve_snapshot_limits(registry: &mut Registry) -> Result<(), RegistryError> {
    registry.reading_limits(SNAPSHOT_READING_KIND, unknown_reserve_snapshot_limits)
  }

  fn registry_with_snapshot_limits(register: RegisterFn) -> Registry {
    let mut registry = Registry::new();
    registry.register_package("backends.opencode", register).unwrap();
    registry
  }

  fn snapshot_event(limit: Value) -> Value {
    json!({
      "type": "result",
      "context_snapshot": {
        "model": "snapshot-model",
        "tokens": {"input": 95_000, "output": 2_000, "reasoning": 1_000, "cache_read": 4_000, "cache_write": 131},
        "limit": limit,
      }
    })
  }

  #[test]
  fn snapshot_tier_uses_the_context_window_and_the_reserve_bounded_by_output() {
    let registry = registry_with_snapshot_limits(register_opencode_snapshot_limits);
    let cases = [
      ("large-output-cap", json!({"context": 420_000, "output": 384_000}), Some(420_000), Some(400_000)),
      ("output-above-reserve", json!({"context": 200_000, "output": 32_000}), Some(200_000), Some(180_000)),
      ("output-below-reserve", json!({"context": 200_000, "output": 8_000}), Some(200_000), Some(192_000)),
      ("missing-output", json!({"context": 200_000}), None, None),
      ("null-output", json!({"context": 200_000, "output": null}), None, None),
      ("string-output", json!({"context": 200_000, "output": "32000"}), None, None),
      ("float-output", json!({"context": 200_000, "output": 32_000.0}), None, None),
      (
        "input-takes-precedence",
        json!({"context": 420_000, "input": 300_000, "output": 384_000}),
        Some(300_000),
        Some(280_000),
      ),
      ("input-without-output", json!({"context": 420_000, "input": 300_000}), Some(300_000), Some(300_000)),
    ];
    for (case, limit, expected_full, expected_compact_at) in cases {
      let events = [snapshot_event(limit)];
      let usage = fold_usage(&event_refs(&events), RunKind::ManagerTurn, &registry, None).unwrap();
      assert_eq!(usage["context_tokens"], 102_131, "case {case}");
      assert_eq!(usage["context_full"], json!(expected_full), "case {case}");
      assert_eq!(usage["context_compact_at"], json!(expected_compact_at), "case {case}");
    }
  }

  #[test]
  fn snapshot_tier_reads_the_registered_compaction_reserve() {
    let limit = json!({"context": 420_000, "output": 384_000});
    let cases: [(&str, Option<RegisterFn>, Option<i64>); 3] = [
      ("missing-registration", None, None),
      ("unknown-reserve", Some(register_unknown_reserve_snapshot_limits), None),
      ("registered-reserve", Some(register_custom_snapshot_limits), Some(403_000)),
    ];
    for (case, register, expected_compact_at) in cases {
      let registry = match register {
        Some(register) => registry_with_snapshot_limits(register),
        None => registry(),
      };
      let events = [snapshot_event(limit.clone())];
      let usage = fold_usage(&event_refs(&events), RunKind::Work, &registry, None).unwrap();
      assert_eq!(usage["context_full"], 420_000, "case {case}");
      assert_eq!(usage["context_compact_at"], json!(expected_compact_at), "case {case}");
    }
  }

  #[test]
  fn empty_slot_keeps_context_unknown() {
    let events = vec![json!({"type": "user", "content": "hello"})];
    let usage = fold_usage(&event_refs(&events), RunKind::Work, &registry(), None).unwrap();
    assert!(usage["context_tokens"].is_null());
    assert!(usage["context_full"].is_null());
    assert!(usage["context_compact_at"].is_null());
    assert_eq!(usage["model"], "");
  }

  #[test]
  fn empty_event_list_resolves_an_unread_usage_object() {
    // A session with no events yet has no tokens and, with no configured option, no window: both say unknown.
    let usage = fold_usage::<Value>(&[], RunKind::Work, &registry(), None).unwrap();
    assert!(usage["context_tokens"].is_null());
    assert!(usage["context_full"].is_null());
    assert!(usage["context_compact_at"].is_null());
    assert_eq!(usage["model"], "");
  }

  #[test]
  fn registered_codex_resolver_precedes_the_fold_and_is_cached_once() {
    let mut registry = Registry::new();
    registry.register_package("backends.codex", register_codex).unwrap();
    let registry = Arc::new(registry);
    let home = tempfile::tempdir().unwrap();
    let (usage_owner, store) = owner_over(home.path(), Arc::clone(&registry));

    let thread_id = "12345678-1234-4234-9234-123456789abc";
    let rollout = synthetic_codex_home()
      .join(".codex/sessions/2026/10/18")
      .join(format!("rollout-2026-10-18T10-00-00-{thread_id}.jsonl"));
    std::fs::create_dir_all(rollout.parent().unwrap()).unwrap();
    let records = [
      json!({"type": "turn_context", "payload": {"model": "gpt-5.5"}}),
      json!({
        "type": "event_msg",
        "payload": {
          "type": "token_count",
          "info": {
            "last_token_usage": {"input_tokens": 321},
            "model_context_window": 12345
          }
        }
      }),
    ];
    let body = records.iter().map(serde_json::to_string).collect::<Result<Vec<_>, _>>().unwrap().join("\n");
    std::fs::write(rollout, format!("{body}\n")).unwrap();

    let mut meta = SessionMetadata::new("synthetic-codex-session", "Synthetic Codex", TaskProfile::Manager);
    meta.backend = "codex-retired-option".to_string();
    meta.cc_session_id = Some(thread_id.to_string());
    // The thread's running total is the session cost. The resolver supplies the context only.
    write_events(&store, &meta.id, &[native_result(thread_id, 0.42)]);

    let first = usage_owner.resolve_session_usage(&meta.id, &meta).unwrap();
    assert_eq!(first["context_tokens"], 321);
    assert_eq!(first["context_full"], 12345);
    assert_eq!(first["model"], "gpt-5.5");
    assert_eq!(first["total_cost_usd"], 0.42);
    let first_resolver = usage_owner.usage_resolvers.lock().unwrap()["codex"].as_ref().unwrap().clone();

    let second = usage_owner.resolve_session_usage(&meta.id, &meta).unwrap();
    assert_eq!(second, first);
    let second_resolver = usage_owner.usage_resolvers.lock().unwrap()["codex"].as_ref().unwrap().clone();
    assert!(Arc::ptr_eq(&first_resolver, &second_resolver));

    let (context_tokens, last_request_at) = usage_owner.context_state(&meta.id, &meta).unwrap();
    assert_eq!(context_tokens, Some(321));
    assert_eq!(last_request_at, None);
  }

  #[tokio::test]
  async fn facts_memo_folds_only_appended_events_and_rebuilds_after_cache_replacement() {
    let home = tempfile::tempdir().unwrap();
    let registry = Arc::new(registry());
    let (usage_owner, store) = owner_over(home.path(), registry);
    let session_id = "synthetic-usage-memo";
    let mut meta = SessionMetadata::new(session_id, "Usage memo", TaskProfile::Manager);
    meta.backend = "unregistered-backend".to_string();
    write_events(
      &store,
      session_id,
      &[
        json!({"type": "assistant", "timestamp": "2026-10-18T10:00:00Z", "message": {"model": "model-a", "usage": {"input_tokens": 20}}}),
        json!({"type": "result", "total_cost_usd": 0.1}),
      ],
    );

    let first = usage_owner.resolve_session_usage(session_id, &meta).unwrap();
    assert_eq!(first["context_tokens"], 20);
    assert_eq!(first["total_cost_usd"], 0.1);

    store.append_chat_event(session_id, json!({"type": "result", "total_cost_usd": 0.2})).await.unwrap();
    let appended = usage_owner.resolve_session_usage(session_id, &meta).unwrap();
    assert_eq!(appended["context_tokens"], 20);
    assert_eq!(appended["total_cost_usd"], 0.3);

    write_events(
      &store,
      session_id,
      &[
        json!({"type": "assistant", "message": {"model": "model-b", "usage": {"input_tokens": 5}}}),
        json!({"type": "result", "total_cost_usd": 0.4}),
      ],
    );
    store.clear_chat_events_cache(session_id);
    let replaced = usage_owner.resolve_session_usage(session_id, &meta).unwrap();
    assert_eq!(replaced["context_tokens"], 5);
    assert_eq!(replaced["total_cost_usd"], 0.4);
  }

  #[test]
  fn context_compacted_post_tokens_becomes_the_claude_reading() {
    let now = UtcDateTime::parse("2026-09-06T20:00:00Z").unwrap();
    let last_request = UtcDateTime::parse("2026-09-06T18:59:00Z").unwrap();
    let events = [
      json!({"type": "assistant", "message": {"model": "claude-fable-5-1", "usage": {"input_tokens": 281000}}}),
      json!({
        "type": "context_compacted",
        "trigger": "idle",
        "compact_metadata": {"post_tokens": 9111},
        "model": "claude-fable-5-1"
      }),
    ];
    let usage = fold_usage(&event_refs(&events), RunKind::ManagerTurn, &registry(), None).unwrap();

    assert_eq!(usage["context_tokens"], 9111);

    let home = tempfile::tempdir().unwrap();
    let mut registry = Registry::new();
    registry.register_package("backends.claude_code", claude_code::register).unwrap();
    let cfg = registry.load_config(home.path()).unwrap();
    assert!(
      !claude_code::claude_compaction::expired_cache_compaction_wanted(
        &cfg,
        Some("claude-fable-5-1"),
        usage["context_tokens"].as_i64(),
        Some(last_request),
        Some(now),
      )
      .unwrap()
    );
  }
}
