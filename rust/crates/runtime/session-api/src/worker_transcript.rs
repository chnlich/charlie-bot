//! Read-only worker transcript projection over task-run event logs.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::fs::Metadata;
use std::io::ErrorKind;
use std::num::NonZeroUsize;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};

use charliebot_core::config::{BackendsConfig, LabelStyle};
use charliebot_core::event_types;
use charliebot_core::text_repr;
use charliebot_core::timefmt;
use charliebot_store::ChatEvent;
use charliebot_store::CompactValue;
use charliebot_store::aggregator;
use charliebot_store::metadata::{TASK_STATE, UtcDateTime};
use charliebot_store::projection::MessageProjection;
use charliebot_store::run_logs;
use charliebot_store::run_records::LAUNCH_TEXT_FILENAME;
use charliebot_store::run_records::{
  ENDED_AT_FIELD, HostBoot, OBSERVATION_BASE_BRANCH, OBSERVATION_BRANCH_NAME,
  OBSERVATION_EVENTS_REF, OBSERVATION_RAW_LOG_REF, OBSERVATION_REPO_PATH, OBSERVATION_RESULT_REF,
  RUN_EVENTS_NAME, RUN_METADATA_NAME, RunDisplayState, RunKind, RunOutcomeKind, RunRecord,
  STARTED_AT_FIELD,
};
use charliebot_store::{SharedChatEvent, Store, StoreError, StoreResult, path_error};
use charliebot_tasks::completion::LANDING_REF_PREFIX;
use lru::LruCache;
use serde_json::{Value, json};

mod placed_facts;
use placed_facts::PlacedFacts;
#[cfg(test)]
mod placed_facts_tests;

const WORKER_PROJECTION_MEMO_LIMIT: usize = 32;

/// The display states whose run carries a failure cause worth showing.
fn failed_state(state: RunDisplayState) -> bool {
  matches!(
    state,
    RunDisplayState::Failed | RunDisplayState::Interrupted | RunDisplayState::Attention
  )
}

type Signature = Vec<Value>;
type TranscriptMemo = Mutex<LruCache<String, (Signature, Arc<TranscriptEntry>)>>;

static WORKER_MEMO: LazyLock<TranscriptMemo> = LazyLock::new(|| {
  Mutex::new(LruCache::new(
    NonZeroUsize::new(WORKER_PROJECTION_MEMO_LIMIT)
      .expect("the worker transcript memo limit is nonzero"),
  ))
});

/// The synthesized worker history and the values shared by transcript readers.
pub struct TranscriptEntry {
  pub revision: String,
  rebuild_key: String,
  pub events: Arc<Vec<SharedChatEvent>>,
  pub projection: Arc<MessageProjection>,
  pub summary: Value,
  pub active_run_id: Option<String>,
  states: BTreeMap<String, RunDisplayState>,
}

/// The memoized worker transcript, rebuilt after a run-file signature or task-state change.
pub fn load_worker_transcript(
  store: &Store,
  session_id: &str,
) -> StoreResult<Arc<TranscriptEntry>> {
  let signature = worker_signature(store, session_id)?;
  let task_state = store.task_state(session_id)?;
  {
    let mut memo = WORKER_MEMO.lock().expect("worker transcript memo mutex is not poisoned");
    if let Some((cached_signature, cached)) = memo.pop(session_id) {
      // An entry whose run files changed stays memoized: only the rebuild below replaces it.
      memo.put(session_id.to_string(), (cached_signature, Arc::clone(&cached)));
      if cached.rebuild_key == revision(&signature, &cached.states, &task_state)? {
        return Ok(cached);
      }
    }
  }
  let entry = Arc::new(build_worker_transcript(store, session_id, signature)?);
  let mut memo = WORKER_MEMO.lock().expect("worker transcript memo mutex is not poisoned");
  memo.put(session_id.to_string(), (worker_signature(store, session_id)?, Arc::clone(&entry)));
  Ok(entry)
}

fn build_worker_transcript(
  store: &Store,
  session_id: &str,
  signature: Signature,
) -> StoreResult<TranscriptEntry> {
  let run_records = store.list_run_records_sync(session_id)?;
  let facts_events = store.load_all_facts_shared_sync(session_id)?;
  let cfg = store.config();
  let mut placed_facts = PlacedFacts::from_facts(facts_events.as_slice(), &cfg.backends)?;
  let node = store.node_state(session_id)?;
  let mut boot = HostBoot::default();
  let mut states = BTreeMap::new();
  for run in &run_records {
    states.insert(run.id.clone(), node.display_state(run, &mut boot)?);
  }

  // The pool a run belongs to is the session's own backend; the run names the member it launched on.
  let session_backend =
    store.read_metadata_fresh(session_id)?.map_or_else(String::new, |meta| meta.backend);
  // The transcript events stay in the compact form from parse to projection fold. The builder shares its parsed
  // objects between the summary, the map, and the projection input. The compact form is the one tree that the fold
  // and the summary read in place.
  let mut transcript: Vec<SharedChatEvent> = Vec::new();
  let mut run_events_map = HashMap::new();
  let mut run_tools = HashMap::new();
  let mut run_causes = HashMap::new();
  for run in &run_records {
    let state = states.get(&run.id).expect("every listed run has a display state");
    let run_dir = store.run_dir(session_id, &run.id);
    let mut run_events: Vec<ChatEvent> = read_run_events(store, &run_dir.join(RUN_EVENTS_NAME));
    let mut error = String::new();
    if failed_state(*state)
      && let Some((text, first_line, index, timestamp)) =
        aggregator::run_cause(&run_events.iter().collect::<Vec<&ChatEvent>>())
    {
      error = text;
      run_causes.insert(run.id.clone(), (first_line, timestamp));
      run_events.remove(index);
    }
    let tool_calls =
      aggregator::run_tool_call_count(&run_events.iter().collect::<Vec<&ChatEvent>>());
    run_tools.insert(run.id.clone(), tool_calls);
    // One shared tree per event: the map, the summary, and the transcript read the same parse.
    let shared: Vec<SharedChatEvent> = run_events.into_iter().map(Arc::new).collect();
    run_events_map.insert(run.id.clone(), shared.clone());
    let launch_prompt_path = run_dir.join(LAUNCH_TEXT_FILENAME);
    let launch_prompt_ref = if launch_prompt_path.is_file() {
      launch_prompt_path.to_string_lossy().into_owned()
    } else {
      String::new()
    };
    let backend = run.backend.as_deref().unwrap_or("");
    let backend_label = run_backend_label(&cfg.backends, &session_backend, backend);
    transcript.extend(placed_facts.take_before(run.started_at.or(run.ended_at)));
    transcript.push(Arc::new(ChatEvent::from_value(&run_header_event(
      run,
      *state,
      &error,
      &backend_label,
      &launch_prompt_ref,
      if *state == RunDisplayState::Withheld {
        withheld_reason(facts_events.as_slice(), &run.id)
      } else {
        None
      },
      (!state.is_live()).then_some(tool_calls),
    ))));
    for event in shared {
      // The rewrite replaces the transcript's copy only: the summary map keeps the raw event.
      let event = if event.get("type").and_then(CompactValue::as_str) == Some(event_types::ERROR) {
        let mut value = event.as_ref().to_value();
        value["type"] = json!(event_types::RUN_ERROR);
        Arc::new(ChatEvent::from_value(&value))
      } else {
        event
      };
      transcript.push(event);
    }
    if !state.is_live() {
      transcript.push(Arc::new(ChatEvent::from_value(&run_end_event(run))));
    }
  }

  let task_state = store.task_state(session_id)?;
  transcript.extend(placed_facts.take_before(None));
  if let Some(delivery) = delivery_event(&task_state, facts_events.as_slice(), &run_records)? {
    transcript.push(Arc::new(ChatEvent::from_value(&delivery)));
  }
  let active_run_id = run_records
    .iter()
    .rev()
    .find_map(|run| states.get(&run.id).filter(|state| state.is_live()).map(|_| run.id.clone()));
  let revision = revision(&signature, &states, &task_state)?;
  let client_revision = client_revision(&signature, &run_records, &states, &task_state)?;
  let summary = build_summary(
    store,
    session_id,
    SummaryInputs {
      task_state: &task_state,
      facts_events: facts_events.as_slice(),
      run_records: &run_records,
      states: &states,
      run_events: &run_events_map,
      run_tools: &run_tools,
      run_causes: &run_causes,
    },
  )?;
  let projection = store.build_message_projection(&transcript, 0)?;
  Ok(TranscriptEntry {
    revision: client_revision,
    rebuild_key: revision,
    events: Arc::new(transcript),
    projection: Arc::new(projection),
    summary,
    active_run_id,
    states,
  })
}

/// One run's shared events borrowed as the fold input the aggregator helpers read.
fn run_event_refs<'a>(
  run_events: &'a HashMap<String, Vec<SharedChatEvent>>,
  run_id: &str,
) -> Vec<&'a ChatEvent> {
  run_events.get(run_id).map(|events| events.iter().map(Arc::as_ref).collect()).unwrap_or_default()
}

fn worker_signature(store: &Store, session_id: &str) -> StoreResult<Signature> {
  let root = store.runs_root(session_id);
  let mut parts = Vec::new();
  match fs::read_dir(&root) {
    Ok(entries) => {
      let mut directories = Vec::new();
      for entry in entries {
        let entry = entry.map_err(|error| path_error(&root, error))?;
        if entry.file_type().map_err(|error| path_error(&entry.path(), error))?.is_dir() {
          directories.push((entry.file_name().to_string_lossy().into_owned(), entry.path()));
        }
      }
      directories.sort_by(|left, right| left.0.cmp(&right.0));
      for (name, path) in directories {
        parts.push(json!([
          name,
          stat_signature(&path.join(RUN_METADATA_NAME))?,
          run_log_signature(&path.join(RUN_EVENTS_NAME))?
        ]));
      }
    }
    Err(error) if error.kind() == ErrorKind::NotFound => {}
    Err(error) => return Err(path_error(&root, error)),
  }
  parts.push(json!(["chat", stat_signature(&store.chat_events_path(session_id))?]));
  Ok(parts)
}

fn stat_signature(path: &Path) -> StoreResult<Value> {
  match fs::metadata(path) {
    Ok(metadata) => Ok(metadata_signature(&metadata)),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(Value::Null),
    Err(error) => Err(path_error(path, error)),
  }
}

/// One run event log's signature: the plain or compressed file that holds it decides when the transcript rebuilds,
/// so compressing a finished run's log changes the signature once.
fn run_log_signature(plain: &Path) -> StoreResult<Value> {
  match run_logs::stored_metadata(plain) {
    Ok(Some(metadata)) => Ok(metadata_signature(&metadata)),
    Ok(None) => Ok(Value::Null),
    Err(error) => Err(path_error(plain, error)),
  }
}

fn metadata_signature(metadata: &Metadata) -> Value {
  json!([timefmt::file_time_ns(metadata.mtime(), metadata.mtime_nsec()) as i64, metadata.size()])
}

/// One run's events.jsonl parsed into the compact form. A missing or unreadable log is an empty segment.
fn read_run_events(store: &Store, path: &Path) -> Vec<ChatEvent> {
  match store_read(store, path) {
    Ok(events) => events,
    Err(error) => {
      tracing::warn!(path = %path.display(), error = %error, "worker transcript run log could not be read");
      Vec::new()
    }
  }
}

fn store_read(store: &Store, path: &Path) -> StoreResult<Vec<ChatEvent>> {
  let mut events = store.read_ndjson_compact(path)?;
  events.retain(|event| {
    event.get("type").and_then(CompactValue::as_str) != Some(event_types::SESSION_ATTACHED)
  });
  Ok(events)
}

/// The label a run's backend reads with. A run that launched on a member of the session's pool reads `Pool → Member`;
/// any other run reads its own backend's label, so a run from before the session switched backend still names the
/// backend it ran on.
fn run_backend_label(
  backends: &BackendsConfig,
  session_backend: &str,
  run_backend: &str,
) -> String {
  if backends.display_pool_member(session_backend, run_backend).is_some() {
    backends.session_model_label(session_backend, run_backend, LabelStyle::Full)
  } else {
    backends.session_model_label(run_backend, "", LabelStyle::Full)
  }
}

fn run_header_event(
  run: &RunRecord,
  state: RunDisplayState,
  error: &str,
  backend_label: &str,
  launch_prompt_ref: &str,
  withheld: Option<String>,
  tool_calls: Option<usize>,
) -> Value {
  let started = run.started_at.map(UtcDateTime::to_isoformat_text);
  let terminal = run.ended_at.map(UtcDateTime::to_isoformat_text);
  let kind = serde_json::to_value(run.kind).expect("run kind serializes");
  json!({
    "type": event_types::RUN_HEADER,
    (event_types::RUN_ID): run.id,
    "kind": kind,
    "backend": run.backend.as_deref().unwrap_or(""),
    (event_types::BACKEND_LABEL): backend_label,
    "state": state.as_str(),
    "error": error,
    "tool_calls": tool_calls,
    "withheld": withheld,
    (STARTED_AT_FIELD): started,
    "timestamp": started.or(terminal),
    "launched": run.started_at.is_some(),
    (event_types::LAUNCH_FAILED): failed_state(state) && run.started_at.is_none(),
    (event_types::TASK_SPEC_REF): run.task_spec_ref.as_deref().unwrap_or(""),
    (event_types::LAUNCH_PROMPT_REF): launch_prompt_ref,
  })
}

fn run_end_event(run: &RunRecord) -> Value {
  let duration_seconds = match (run.started_at, run.ended_at) {
    (Some(started), Some(ended)) => {
      Some((ended.into_inner() - started.into_inner()).whole_seconds())
    }
    (None, _) | (_, None) => None,
  };
  json!({
    "type": event_types::RUN_END,
    (event_types::RUN_ID): run.id,
    "timestamp": run.ended_at.map(UtcDateTime::to_isoformat_text),
    (event_types::RUN_DURATION_SECONDS): duration_seconds,
  })
}

fn withheld_reason(events: &[SharedChatEvent], run_id: &str) -> Option<String> {
  let mut reason = None;
  for held in events {
    let event = held.to_value();
    if event.get("type").and_then(Value::as_str) != Some(event_types::RUN_LAUNCH_WITHHELD)
      || event.get(event_types::RUN_ID).and_then(Value::as_str) != Some(run_id)
    {
      continue;
    }
    reason = event
      .get("reason")
      .and_then(Value::as_str)
      .filter(|value| !value.is_empty())
      .map(str::to_string);
  }
  reason
}

fn delivery_event(
  task_state: &str,
  facts_events: &[SharedChatEvent],
  run_records: &[RunRecord],
) -> StoreResult<Option<Value>> {
  if task_state == "open" || run_records.is_empty() {
    return Ok(None);
  }
  let mut summary = String::new();
  let mut close_refs = Vec::new();
  // A non-open task state only comes from a task_closed fact, so the loop below sets this.
  let mut close_at = String::new();
  let mut outcomes = BTreeMap::new();
  for held in facts_events {
    let event = held.to_value();
    match event.get("type").and_then(Value::as_str) {
      Some(event_types::TASK_CLOSED) => {
        summary = event
          .get("summary")
          .filter(|value| !value.is_null())
          .map_or_else(String::new, |value| text_repr::field_text(Some(value)));
        close_refs = event
          .get(event_types::RESULT_REFS)
          .and_then(Value::as_array)
          .into_iter()
          .flatten()
          .map(|value| text_repr::field_text(Some(value)))
          .collect();
        close_at = event
          .get("timestamp")
          .map(|value| text_repr::field_text(Some(value)))
          .ok_or_else(|| StoreError::new("task_closed fact has no timestamp"))?;
      }
      Some(event_types::RUN_FINISHED) => {
        if let Some(run_id) = event.get(event_types::RUN_ID) {
          outcomes.insert(
            text_repr::field_text(Some(run_id)),
            event
              .get("outcome")
              .map_or_else(String::new, |value| text_repr::field_text(Some(value))),
          );
        }
      }
      // The facts log holds every fact type; this fold reads only the two types named above.
      _ => {}
    }
  }
  let delivered = run_records
    .iter()
    .rev()
    .find(|run| {
      outcomes.get(&run.id).is_some_and(|outcome| outcome == RunOutcomeKind::Success.as_str())
    })
    .unwrap_or_else(|| run_records.last().expect("run records are non-empty"));
  Ok(Some(json!({
    "type": event_types::RUN_DELIVERY,
    TASK_STATE: task_state,
    "summary": summary,
    (event_types::RESULT_REFS): close_refs,
    (OBSERVATION_RAW_LOG_REF): delivered.raw_log_ref.as_deref().unwrap_or(""),
    (OBSERVATION_EVENTS_REF): delivered.events_ref.as_deref().unwrap_or(""),
    (OBSERVATION_RESULT_REF): delivered.result_ref.as_deref().unwrap_or(""),
    (OBSERVATION_REPO_PATH): delivered.repo_path.as_deref().unwrap_or(""),
    (OBSERVATION_BASE_BRANCH): delivered.base_branch.as_deref().unwrap_or(""),
    (OBSERVATION_BRANCH_NAME): delivered.branch_name.as_deref().unwrap_or(""),
    (event_types::RUN_ID): delivered.id,
    "timestamp": close_at,
  })))
}

struct SummaryInputs<'a> {
  task_state: &'a str,
  facts_events: &'a [SharedChatEvent],
  run_records: &'a [RunRecord],
  states: &'a BTreeMap<String, RunDisplayState>,
  run_events: &'a HashMap<String, Vec<SharedChatEvent>>,
  run_tools: &'a HashMap<String, usize>,
  run_causes: &'a HashMap<String, (String, String)>,
}

fn build_summary(store: &Store, session_id: &str, inputs: SummaryInputs<'_>) -> StoreResult<Value> {
  let SummaryInputs {
    task_state,
    facts_events,
    run_records,
    states,
    run_events,
    run_tools,
    run_causes,
  } = inputs;
  // The pool a run belongs to is the session's own backend; the run names the member it launched on.
  let session_backend =
    store.read_metadata_fresh(session_id)?.map_or_else(String::new, |meta| meta.backend);
  let mut closed_at = String::new();
  let mut landed = String::new();
  let mut outcomes = BTreeMap::new();
  for held in facts_events {
    let event = held.to_value();
    match event.get("type").and_then(Value::as_str) {
      Some(event_types::TASK_CLOSED) => {
        closed_at = text_repr::truthy_field_text(event.get("timestamp"));
        if let Some(refs) = event.get(event_types::RESULT_REFS).and_then(Value::as_array) {
          for reference in refs {
            let reference = text_repr::field_text(Some(reference));
            if let Some(value) = reference.strip_prefix(LANDING_REF_PREFIX) {
              landed = value.to_string();
            }
          }
        }
      }
      Some(event_types::RUN_FINISHED) => {
        let run_id = text_repr::field_text(event.get(event_types::RUN_ID));
        outcomes.insert(run_id, text_repr::truthy_field_text(event.get("outcome")));
      }
      // The facts log holds every fact type; this fold reads only the two types named above.
      _ => {}
    }
  }

  let runs = run_records
    .iter()
    .map(|run| {
      let backend = run.backend.as_deref().unwrap_or("");
      let backend_label = run_backend_label(&store.config().backends, &session_backend, backend);
      json!({
        (event_types::RUN_ID): run.id,
        "kind": serde_json::to_value(run.kind).expect("run kind serializes"),
        (event_types::BACKEND_LABEL): backend_label,
        "state": states.get(&run.id).map(|state| state.as_str()).unwrap_or(RunDisplayState::Queued.as_str()),
        (STARTED_AT_FIELD): run.started_at.map(UtcDateTime::to_isoformat_text),
        (ENDED_AT_FIELD): run.ended_at.map(UtcDateTime::to_isoformat_text),
        "tool_calls": run_tools.get(&run.id).copied().unwrap_or(0),
      })
    })
    .collect::<Vec<_>>();

  let newest = run_records.last();
  let active = match newest
    .filter(|run| states.get(&run.id).is_some_and(|state| *state == RunDisplayState::Running))
  {
    Some(run) => {
      let events = run_event_refs(run_events, &run.id);
      json!({
        (event_types::RUN_ID): run.id,
        (STARTED_AT_FIELD): run.started_at.map(UtcDateTime::to_isoformat_text),
        "tool_calls": run_tools.get(&run.id).copied().unwrap_or(0),
        "last_text": aggregator::run_last_assistant_text(&events)?,
        "last_tool": aggregator::run_last_tool(&events),
      })
    }
    None => Value::Null,
  };

  let closing_for = |kind: RunKind| -> StoreResult<Value> {
    let Some(run) = run_records.iter().rev().find(|run| run.kind == kind) else {
      return Ok(Value::Null);
    };
    let text = aggregator::run_last_text(&run_event_refs(run_events, &run.id))?
      .and_then(|value| value.get("text").cloned())
      .unwrap_or(Value::Null);
    Ok(json!({(event_types::RUN_ID): run.id, "text": text}))
  };
  let closing = json!({
    (RunKind::Work.as_str()): closing_for(RunKind::Work)?,
    (RunKind::Review.as_str()): closing_for(RunKind::Review)?,
  });

  let cause = run_records
    .iter()
    .rev()
    .find(|run| states.get(&run.id).is_some_and(|state| failed_state(*state)))
    .and_then(|run| {
      run_causes.get(&run.id).map(|(first_line, timestamp)| {
        json!({
          (event_types::RUN_ID): run.id,
          "text": first_line,
          "timestamp": timestamp,
        })
      })
    })
    .unwrap_or(Value::Null);

  let stop = facts_events
    .iter()
    .rev()
    .find(|held| {
      held.get("type").and_then(charliebot_store::compact::CompactValue::as_str)
        == Some(event_types::RUN_STOP_REQUESTED)
    })
    .map(|held| {
      let event = held.to_value();
      json!({
        (event_types::RUN_ID): text_repr::truthy_field_text(event.get(event_types::RUN_ID)),
        (event_types::REQUEST_ID): text_repr::truthy_field_text(event.get(event_types::REQUEST_ID)),
        "timestamp": text_repr::truthy_field_text(event.get("timestamp")),
      })
    })
    .unwrap_or(Value::Null);

  let delivery = if task_state != "open" {
    run_records.last().map(|last| {
      let delivered = run_records
        .iter()
        .rev()
        .find(|run| {
          outcomes.get(&run.id).is_some_and(|outcome| outcome == RunOutcomeKind::Success.as_str())
        })
        .unwrap_or(last);
      json!({
        (event_types::RUN_ID): delivered.id,
        (OBSERVATION_RAW_LOG_REF): delivered.raw_log_ref.as_deref().unwrap_or(""),
        (OBSERVATION_EVENTS_REF): delivered.events_ref.as_deref().unwrap_or(""),
        (OBSERVATION_RESULT_REF): delivered.result_ref.as_deref().unwrap_or(""),
        (OBSERVATION_REPO_PATH): delivered.repo_path.as_deref().unwrap_or(""),
        (OBSERVATION_BASE_BRANCH): delivered.base_branch.as_deref().unwrap_or(""),
        (OBSERVATION_BRANCH_NAME): delivered.branch_name.as_deref().unwrap_or(""),
      })
    })
  } else {
    None
  }
  .unwrap_or(Value::Null);

  let links = newest
    .map(|run| {
      let launch_prompt_path = store.run_dir(session_id, &run.id).join(LAUNCH_TEXT_FILENAME);
      json!({
        (event_types::TASK_SPEC_REF): run.task_spec_ref.as_deref().unwrap_or(""),
        (event_types::LAUNCH_PROMPT_REF): if launch_prompt_path.is_file() { launch_prompt_path.to_string_lossy().into_owned() } else { String::new() },
        (OBSERVATION_RAW_LOG_REF): run.raw_log_ref.as_deref().unwrap_or(""),
        (OBSERVATION_EVENTS_REF): run.events_ref.as_deref().unwrap_or(""),
      })
    })
    .unwrap_or_else(|| json!({}));

  Ok(json!({
    TASK_STATE: task_state,
    "closed_at": if closed_at.is_empty() { Value::Null } else { json!(closed_at) },
    "landed": if landed.is_empty() { Value::Null } else { json!(landed) },
    "delivery": delivery,
    "runs": runs,
    "active": active,
    "closing": closing,
    "cause": cause,
    "stop": stop,
    "links": links,
  }))
}

fn revision(
  signature: &[Value],
  states: &BTreeMap<String, RunDisplayState>,
  task_state: &str,
) -> StoreResult<String> {
  let state_pairs: Vec<Value> =
    states.iter().map(|(run_id, state)| json!([run_id, state.as_str()])).collect();
  let mut payload = signature.to_vec();
  payload.push(Value::Array(state_pairs));
  payload.push(Value::String(task_state.to_string()));
  let text = text_repr::json_dumps(&Value::Array(payload), &text_repr::DEFAULT_JSON);
  Ok(text_repr::sha256_hex(&text)[..24].to_string())
}

fn client_revision(
  signature: &[Value],
  run_records: &[RunRecord],
  states: &BTreeMap<String, RunDisplayState>,
  task_state: &str,
) -> StoreResult<String> {
  let mut stats = HashMap::new();
  let all_but_last = signature.iter().take(signature.len() - 1);
  for part in all_but_last {
    let Some(values) = part.as_array() else { continue };
    let Some(run_id) = values.first().and_then(Value::as_str) else { continue };
    let metadata = values.get(1).cloned().unwrap_or(Value::Null);
    let events = values.get(2).cloned().unwrap_or(Value::Null);
    stats.insert(run_id.to_string(), (metadata, events));
  }
  let run_ids = run_records.iter().map(|run| run.id.clone()).collect::<Vec<_>>();
  let metadata_stats = run_records
    .iter()
    .map(|run| stats.get(&run.id).map(|(metadata, _)| metadata.clone()).unwrap_or(Value::Null))
    .collect::<Vec<_>>();
  let state_values = run_records
    .iter()
    .map(|run| states.get(&run.id).map(|state| json!(state.as_str())).unwrap_or(Value::Null))
    .collect::<Vec<_>>();
  let newest_index = run_records.len().saturating_sub(1);
  let event_stats = run_records
    .iter()
    .enumerate()
    .filter(|(index, run)| {
      *index != newest_index
        || !states.get(&run.id).is_some_and(|state| *state == RunDisplayState::Running)
    })
    .map(|(_, run)| stats.get(&run.id).map(|(_, events)| events.clone()).unwrap_or(Value::Null))
    .collect::<Vec<_>>();
  let payload = json!([
    run_ids,
    metadata_stats,
    signature.last().expect("worker signature includes the chat stat"),
    state_values,
    task_state,
    event_stats,
  ]);
  let text = text_repr::json_dumps(&payload, &text_repr::DEFAULT_JSON);
  Ok(text_repr::sha256_hex(&text)[..24].to_string())
}

#[cfg(test)]
mod tests {
  use std::fs;

  use charliebot_services::FeatureContext;
  use charliebot_store::metadata::TaskProfile;
  use charliebot_store::run_records::{RunOutcome, RunOutcomeKind};

  use super::*;
  use crate::test_support::{GatedHome, create_node, feature_context};
  use charliebot_core::config::{BackendOption, CallsConfig, PoolConfig, PoolMember, PoolRule};

  /// A run reads `Pool → Member` only when it launched on a member of the session's pool. A run whose backend is no
  /// member of the session's pool keeps its own backend's label, so a run from before a backend switch stays truthful.
  #[test]
  fn a_run_names_the_backend_it_launched_on() {
    let option = |id: &str, label: &str| BackendOption {
      id: id.to_string(),
      label: label.to_string(),
      model: "synthetic-model".to_string(),
      prompt_overlay: None,
      billing: None,
      backend_type: "synthetic".to_string(),
      type_fields: Default::default(),
      visible: true,
    };
    let backends = BackendsConfig {
      entries: Default::default(),
      routing: None,
      options: vec![option("member-a", "CC · Member A"), option("single-a", "CC · Single A")],
      pools: vec![PoolConfig {
        fallback: Vec::new(),
        id: "pool-a".to_string(),
        label: "Pool A".to_string(),
        rule: PoolRule::Rotate,
        members: vec![PoolMember { backend: "member-a".to_string() }],
        visible: true,
      }],
      calls: CallsConfig::default(),
    };
    assert_eq!(run_backend_label(&backends, "pool-a", "member-a"), "Pool A → CC · Member A");
    // The session switched to a single option after the run; the run still names the member it launched on.
    assert_eq!(run_backend_label(&backends, "single-a", "member-a"), "CC · Member A");
    // A run on an option outside the session's pool names that option.
    assert_eq!(run_backend_label(&backends, "pool-a", "single-a"), "CC · Single A");
  }

  pub(super) async fn worker_context(
    label: &str,
  ) -> (crate::test_support::GatedHome, Arc<charliebot_services::FeatureContext>, String) {
    let (home, handles) = feature_context();
    let features = Arc::clone(&handles.features);
    let root =
      create_node(features.store.as_ref(), &format!("{label}-manager"), None, TaskProfile::Manager)
        .await;
    let worker = create_node(
      features.store.as_ref(),
      &format!("{label}-worker"),
      Some(&root.id),
      TaskProfile::Worker,
    )
    .await;
    (home, features, worker.id)
  }

  pub(super) fn run_record(
    id: &str,
    session_id: &str,
    kind: RunKind,
    started_at: Option<UtcDateTime>,
  ) -> RunRecord {
    RunRecord {
      charliebot_home: None,
      id: id.to_string(),
      session_id: session_id.to_string(),
      kind,
      input_event_ids: Vec::new(),
      task_spec_hash: None,
      task_spec_ref: None,
      prompt_snapshot_ref: None,
      retry_of_run_id: None,
      review_of_run_id: None,
      backend: Some("synthetic-a".to_string()),
      model: Some("model-a".to_string()),
      native_session_id: None,
      pid: None,
      pid_start: None,
      started_at,
      ended_at: None,
      exit_code: None,
      error: None,
      repo_path: None,
      base_branch: None,
      branch_name: None,
      worktree_path: None,
      work_commits: None,
      review_start_sha: None,
      force_push_start_sha: None,
      sequence_ref: None,
      raw_log_ref: None,
      events_ref: None,
      result_ref: None,
      claimed_at: None,
      held_since: None,
    }
  }

  pub(super) async fn register_run(store: &Store, run: RunRecord) -> RunRecord {
    let session_id = run.session_id.clone();
    let guard = store.control_lock().await;
    store.register_run_locked(&guard, &session_id, run, None).await.unwrap()
  }

  pub(super) async fn finish_run(
    store: &Store,
    session_id: &str,
    run_id: &str,
    outcome: RunOutcomeKind,
    ended_at: UtcDateTime,
  ) {
    let guard = store.control_lock().await;
    store
      .record_finish_locked(
        &guard,
        session_id,
        run_id,
        RunOutcome {
          outcome,
          input_event_ids: Vec::new(),
          exit_code: Some(if outcome == RunOutcomeKind::Success { 0 } else { 1 }),
          ended_at: Some(ended_at),
          error: None,
        },
      )
      .await
      .unwrap();
  }

  fn write_run_events(store: &Store, session_id: &str, run_id: &str, events: &[Value]) {
    let path = store.run_dir(session_id, run_id).join("events.jsonl");
    let lines = events
      .iter()
      .map(|event| serde_json::to_string(event).unwrap())
      .collect::<Vec<_>>()
      .join("\n");
    fs::write(path, format!("{lines}\n")).unwrap();
  }

  /// The transcript a worker session projects from its run logs is the same before and after the compaction stores
  /// those logs compressed. The reader resolves the plain or the `.zst` file and yields the same content.
  #[tokio::test]
  async fn a_compressed_run_log_projects_the_same_transcript() {
    let (_home, features, session_id) =
      worker_context(&format!("compressed-{}", uuid::Uuid::new_v4())).await;
    let store = features.store.as_ref();
    let started = UtcDateTime::parse("2026-10-17T09:00:00Z").unwrap();
    let ended = UtcDateTime::parse("2026-10-17T09:10:00Z").unwrap();
    register_run(store, run_record("run-work", &session_id, RunKind::Work, Some(started))).await;
    write_run_events(
      store,
      &session_id,
      "run-work",
      &[
        json!({"type": "tool_use", "name": "Bash", "input": {"command": "cargo test"}, "timestamp": "tool-time"}),
        json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "Done."}]}, "timestamp": "answer-time"}),
      ],
    );
    finish_run(store, &session_id, "run-work", RunOutcomeKind::Success, ended).await;

    let events_of = |store: &Store| -> Vec<Value> {
      load_worker_transcript(store, &session_id)
        .unwrap()
        .events
        .iter()
        .map(|event| event.to_value())
        .collect()
    };
    let before = events_of(store);

    let plain = store.run_dir(&session_id, "run-work").join(RUN_EVENTS_NAME);
    let compressed = run_logs::compressed_path(&plain);
    fs::write(
      &compressed,
      zstd::stream::encode_all(fs::read(&plain).unwrap().as_slice(), 3).unwrap(),
    )
    .unwrap();
    fs::remove_file(&plain).unwrap();
    assert!(!plain.exists() && compressed.is_file(), "the log is stored compressed");

    assert_eq!(
      events_of(store),
      before,
      "the transcript reads the same events from the compressed log"
    );
  }

  #[tokio::test]
  async fn delivered_summary_has_run_rows_closing_text_and_bootstrap_links() {
    let (_home, features, session_id) =
      worker_context(&format!("delivered-{}", uuid::Uuid::new_v4())).await;
    let store = features.store.as_ref();
    let work_started = UtcDateTime::parse("2026-10-17T09:00:00Z").unwrap();
    let work_ended = UtcDateTime::parse("2026-10-17T09:00:10.900Z").unwrap();
    let review_started = UtcDateTime::parse("2026-10-17T09:00:11Z").unwrap();
    let review_ended = UtcDateTime::parse("2026-10-17T09:00:13Z").unwrap();
    let work = run_record("run-work", &session_id, RunKind::Work, Some(work_started));
    register_run(store, work).await;
    write_run_events(
      store,
      &session_id,
      "run-work",
      &[
        json!({"type": "tool_use", "name": "Bash", "input": {"command": "uv run pytest"}, "timestamp": "tool-time"}),
        json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "All checks pass."}]}, "timestamp": "answer-time"}),
      ],
    );
    finish_run(store, &session_id, "run-work", RunOutcomeKind::Success, work_ended).await;

    let review = run_record("run-review", &session_id, RunKind::Review, Some(review_started));
    register_run(store, review).await;
    write_run_events(
      store,
      &session_id,
      "run-review",
      &[
        json!({"type": "tool_use", "name": "Read", "input": {"file_path": "/tmp/diff"}, "timestamp": "review-tool-time"}),
        json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "Review approved."}]}, "timestamp": "review-answer-time"}),
      ],
    );
    finish_run(store, &session_id, "run-review", RunOutcomeKind::Success, review_ended).await;
    store
      .append_chat_event(
        &session_id,
        json!({
          "type": "task_closed",
          "outcome": "completed",
          "summary": "Delivered result",
          "result_refs": ["run:run-work", "review:run-review", "landed:origin/main@abc123"],
          "timestamp": "2026-10-17T09:00:14Z",
        }),
      )
      .await
      .unwrap();

    let entry = load_worker_transcript(store, &session_id).unwrap();
    let summary = &entry.summary;
    assert_eq!(summary["task_state"], "completed");
    assert_eq!(summary["closed_at"], "2026-10-17T09:00:14Z");
    assert_eq!(summary["landed"], "origin/main@abc123");
    assert_eq!(summary["delivery"]["run_id"], "run-review");
    assert_eq!(summary["active"], Value::Null);
    assert_eq!(summary["cause"], Value::Null);
    assert_eq!(summary["stop"], Value::Null);
    assert_eq!(summary["runs"].as_array().unwrap().len(), 2);
    assert_eq!(summary["runs"][0]["state"], "success");
    assert_eq!(summary["runs"][0]["tool_calls"], 1);
    assert_eq!(summary["runs"][1]["tool_calls"], 1);
    assert_eq!(
      summary["closing"]["work"],
      json!({"run_id": "run-work", "text": "All checks pass."})
    );
    assert_eq!(
      summary["closing"]["review"],
      json!({"run_id": "run-review", "text": "Review approved."})
    );
    assert_eq!(summary["links"]["task_spec_ref"], "");
    assert_eq!(summary["links"][event_types::LAUNCH_PROMPT_REF], "");
    assert_eq!(summary["delivery"]["raw_log_ref"], "");
    assert!(summary["links"].get("raw_log_ref").is_some());
    assert!(summary["links"].get("events_ref").is_some());

    let messages = entry.projection.committed();
    let headers = messages
      .iter()
      .filter(|message| message["kind"] == event_types::RUN_HEADER)
      .collect::<Vec<_>>();
    let ends =
      messages.iter().filter(|message| message["kind"] == event_types::RUN_END).collect::<Vec<_>>();
    let deliveries = messages
      .iter()
      .filter(|message| message["role"] == event_types::RUN_DELIVERY)
      .collect::<Vec<_>>();
    assert_eq!([headers.len(), ends.len(), deliveries.len()], [2, 2, 1]);
    assert!(headers[0]["content"].as_str().unwrap().ends_with("1 tool call"));
    assert_eq!(ends[0]["thinking_seconds"], 10);
    assert_eq!(ends[1]["thinking_seconds"], 2);
    let run_end_events =
      entry.events.iter().filter(|event| event["type"] == event_types::RUN_END).collect::<Vec<_>>();
    assert_eq!(run_end_events[0]["timestamp"].to_value(), summary["runs"][0]["ended_at"]);
    assert_eq!(run_end_events[0]["duration_seconds"].to_value(), 10);

    let bootstrap = crate::detail::build_bootstrap_payload(
      store,
      &features.hooks,
      &features.config.get().unwrap(),
      &features.store.get_session(&session_id).await.unwrap().unwrap(),
    )
    .unwrap();
    assert_eq!(bootstrap.value["worker_summary"], summary.clone());
  }

  /// The rebuild parses each run log once for its whole byte count. The counter moves by the log sizes
  /// on the first build, and by nothing on an unchanged memo hit. It moves by the grown log only after
  /// an append changes that log's signature.
  #[tokio::test]
  async fn a_transcript_rebuild_parses_each_run_log_once_for_its_bytes() {
    let (_home, features, session_id) =
      worker_context(&format!("run-bytes-{}", uuid::Uuid::new_v4())).await;
    let store = features.store.as_ref();
    let started_at = UtcDateTime::parse("2026-10-17T09:00:00Z").unwrap();
    register_run(store, run_record("run-bytes-a", &session_id, RunKind::Work, Some(started_at)))
      .await;
    register_run(store, run_record("run-bytes-b", &session_id, RunKind::Work, Some(started_at)))
      .await;
    write_run_events(
      store,
      &session_id,
      "run-bytes-a",
      &[json!({"type": "result", "result": "first"})],
    );
    write_run_events(
      store,
      &session_id,
      "run-bytes-b",
      &[json!({"type": "result", "result": "second"})],
    );
    let log_a = store.run_dir(&session_id, "run-bytes-a").join("events.jsonl");
    let log_b = store.run_dir(&session_id, "run-bytes-b").join("events.jsonl");
    let both = fs::metadata(&log_a).unwrap().len() + fs::metadata(&log_b).unwrap().len();

    let before = store.history_work().run_event_bytes_read;
    load_worker_transcript(store, &session_id).unwrap();
    assert_eq!(
      store.history_work().run_event_bytes_read - before,
      both,
      "the first build parses both logs"
    );

    let before = store.history_work().run_event_bytes_read;
    load_worker_transcript(store, &session_id).unwrap();
    assert_eq!(
      store.history_work().run_event_bytes_read - before,
      0,
      "an unchanged memo hit parses nothing"
    );

    use std::io::Write as _;
    let mut log = fs::OpenOptions::new().append(true).open(&log_b).unwrap();
    log.write_all(b"{\"type\":\"result\",\"result\":\"appended\"}\n").unwrap();
    log.flush().unwrap();
    let grown = fs::metadata(&log_b).unwrap().len();

    let before = store.history_work().run_event_bytes_read;
    load_worker_transcript(store, &session_id).unwrap();
    let size_a = fs::metadata(&log_a).unwrap().len();
    assert_eq!(
      store.history_work().run_event_bytes_read - before,
      size_a + grown,
      "the rebuild parses every run log once, never twice"
    );
  }

  #[tokio::test]
  async fn worker_transcript_cache_hit_uses_the_sealed_state_without_reading_history() {
    let (_home, features, session_id) =
      worker_context(&format!("cache-hit-{}", uuid::Uuid::new_v4())).await;
    let store = features.store.as_ref();
    let started_at = UtcDateTime::parse("2026-10-17T09:00:00Z").unwrap();
    register_run(store, run_record("run-cache", &session_id, RunKind::Work, Some(started_at)))
      .await;
    write_run_events(
      store,
      &session_id,
      "run-cache",
      &[json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "cached"}]}})],
    );

    let first = load_worker_transcript(store, &session_id).unwrap();
    store.evict_recovery_history(&session_id);
    let file_reads = store.history_work().file_reads;

    let cached = load_worker_transcript(store, &session_id).unwrap();

    assert!(Arc::ptr_eq(&first, &cached), "unchanged run files keep the transcript memo entry");
    assert_eq!(
      store.history_work().file_reads,
      file_reads,
      "a cache hit reads no chat history file"
    );
  }

  #[tokio::test]
  async fn running_summary_tracks_appends_without_moving_the_client_revision() {
    let (_home, handles) = feature_context();
    let features = Arc::clone(&handles.features);
    let worker = create_node(
      features.store.as_ref(),
      &format!("running-{}", uuid::Uuid::new_v4()),
      None,
      TaskProfile::Worker,
    )
    .await;
    let session_id = worker.id;
    let store = features.store.as_ref();
    register_run(store, run_record("run-live", &session_id, RunKind::Work, None)).await;
    let process = charliebot_core::proc_identity::read_pid_stat(std::process::id()).unwrap();
    store
      .record_launch(&session_id, "run-live", std::process::id(), &process.pid_start)
      .await
      .unwrap();

    let entry = load_worker_transcript(store, &session_id).unwrap();
    let summary = &entry.summary;
    assert_eq!(summary["task_state"], "open");
    assert_eq!(summary["delivery"], Value::Null);
    assert_eq!(summary["active"]["run_id"], "run-live");
    assert_eq!(summary["active"]["last_text"], Value::Null);
    assert_eq!(summary["active"]["last_tool"], Value::Null);
    assert_eq!(summary["closing"]["work"], json!({"run_id": "run-live", "text": null}));
    assert_eq!(summary["runs"][0]["tool_calls"], 0);
    assert!(
      !entry.projection.committed().iter().any(|message| message["kind"] == event_types::RUN_END)
    );
    let revision = entry.revision.clone();

    write_run_events(
      store,
      &session_id,
      "run-live",
      &[
        json!({"type": "tool_use", "name": "Read", "input": {"file_path": "/tmp/notes.md"}, "timestamp": "tool-time"}),
        json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "Working through it."}]}, "timestamp": "assistant-time"}),
        json!({"type": "result", "result": "A later result event", "timestamp": "result-time"}),
      ],
    );
    let entry = load_worker_transcript(store, &session_id).unwrap();
    assert_eq!(entry.summary["active"]["tool_calls"], 1);
    assert_eq!(
      entry.summary["active"]["last_tool"],
      json!({
        "name": "Read",
        "input": {"file_path": "/tmp/notes.md"},
        "timestamp": "tool-time",
      })
    );
    assert_eq!(entry.summary["active"]["last_text"]["text"], "Working through it.");
    assert_eq!(entry.summary["active"]["last_text"]["timestamp"], "assistant-time");
    assert_eq!(entry.summary["closing"]["work"]["text"], "A later result event");
    assert_eq!(entry.summary["runs"][0]["tool_calls"], 1);
    assert_eq!(entry.revision, revision);
  }

  #[tokio::test]
  async fn failed_summary_selects_the_run_cause_and_latest_stop_request() {
    let (_home, features, session_id) =
      worker_context(&format!("failed-{}", uuid::Uuid::new_v4())).await;
    let store = features.store.as_ref();
    let started = UtcDateTime::now();
    register_run(store, run_record("run-dead", &session_id, RunKind::Work, Some(started))).await;
    write_run_events(
      store,
      &session_id,
      "run-dead",
      &[
        json!({
          "type": "error",
          "content": "peer closed connection\nwhile streaming",
          "message": "peer closed connection\nwhile streaming",
          "timestamp": "cause-time",
        }),
        json!({"type": "error", "content": "newer stderr noise", "timestamp": "noise-time"}),
      ],
    );
    store.request_stop(&session_id, "run-dead", "chat-cancel:synthetic-session").await.unwrap();
    finish_run(store, &session_id, "run-dead", RunOutcomeKind::Failed, UtcDateTime::now()).await;

    let entry = load_worker_transcript(store, &session_id).unwrap();
    let summary = &entry.summary;
    assert_eq!(summary["task_state"], "open");
    assert_eq!(
      summary["cause"],
      json!({
        "run_id": "run-dead",
        "text": "peer closed connection",
        "timestamp": "cause-time",
      })
    );
    assert_eq!(summary["stop"]["run_id"], "run-dead");
    assert_eq!(summary["stop"]["request_id"], "chat-cancel:synthetic-session");
    assert!(!summary["stop"]["timestamp"].as_str().unwrap().is_empty());
    let messages = entry.projection.committed();
    let headers = messages
      .iter()
      .filter(|message| message["kind"] == event_types::RUN_HEADER)
      .collect::<Vec<_>>();
    let ends =
      messages.iter().filter(|message| message["kind"] == event_types::RUN_END).collect::<Vec<_>>();
    let run_errors = messages
      .iter()
      .filter(|message| message["kind"] == event_types::RUN_ERROR)
      .collect::<Vec<_>>();
    assert_eq!([headers.len(), ends.len(), run_errors.len()], [1, 1, 1]);
    assert_eq!(headers[0]["error"], "peer closed connection\nwhile streaming");
    assert_eq!(run_errors[0]["content"], "Error: newer stderr noise");
    assert!(ends[0]["timestamp"].is_string());
    assert!(ends[0]["thinking_seconds"].as_i64().unwrap() >= 0);
  }

  async fn append_task_closed(store: &Store, session_id: &str, timestamp: &str) {
    store
      .append_chat_event(
        session_id,
        json!({
          "type": "task_closed",
          "outcome": "completed",
          "summary": "Delivered result",
          "result_refs": [],
          "timestamp": timestamp,
        }),
      )
      .await
      .unwrap();
  }

  fn delivery_timestamp(entry: &TranscriptEntry) -> String {
    let messages = entry.projection.committed();
    let deliveries = messages
      .iter()
      .filter(|message| message["role"] == event_types::RUN_DELIVERY)
      .collect::<Vec<_>>();
    assert_eq!(deliveries.len(), 1);
    deliveries[0]["timestamp"].as_str().unwrap().to_string()
  }

  async fn closed_delivery_context() -> (GatedHome, Arc<FeatureContext>, String) {
    let (home, features, session_id) =
      worker_context(&format!("close-time-{}", uuid::Uuid::new_v4())).await;
    let store = features.store.as_ref();
    register_run(store, run_record("run-work", &session_id, RunKind::Work, None)).await;
    let work_ended = UtcDateTime::parse("2026-10-17T09:00:10Z").unwrap();
    finish_run(store, &session_id, "run-work", RunOutcomeKind::Success, work_ended).await;
    append_task_closed(store, &session_id, "2026-10-17T09:00:14Z").await;
    (home, features, session_id)
  }

  #[tokio::test]
  async fn delivery_card_timestamp_is_the_task_close_time() {
    let (_home, features, session_id) = closed_delivery_context().await;
    let store = features.store.as_ref();

    let entry = load_worker_transcript(store, &session_id).unwrap();
    assert_eq!(delivery_timestamp(&entry), "2026-10-17T09:00:14Z");

    // A fresh build of the same run files, bypassing the memo. The memo is process-wide, and clearing it would
    // drop the entries of the tests that run beside this one.
    let signature = worker_signature(store, &session_id).unwrap();
    let rebuilt = build_worker_transcript(store, &session_id, signature).unwrap();
    assert_eq!(delivery_timestamp(&rebuilt), "2026-10-17T09:00:14Z");
  }

  #[tokio::test]
  async fn delivery_card_timestamp_updates_after_reopening_and_closing() {
    let (_home, features, session_id) = closed_delivery_context().await;
    let store = features.store.as_ref();
    let entry = load_worker_transcript(store, &session_id).unwrap();
    assert_eq!(delivery_timestamp(&entry), "2026-10-17T09:00:14Z");

    store
      .append_chat_event(
        &session_id,
        json!({"type": "task_reopened", "reason": "test", "timestamp": "2026-10-17T09:01:00Z"}),
      )
      .await
      .unwrap();
    append_task_closed(store, &session_id, "2026-10-17T09:05:00Z").await;

    // The appended events grow the chat log, so this load rebuilds.
    let entry = load_worker_transcript(store, &session_id).unwrap();
    assert_eq!(delivery_timestamp(&entry), "2026-10-17T09:05:00Z");
  }
}
