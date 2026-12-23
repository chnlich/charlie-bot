//! The session's `model_switch` answer field: the fallback notice of the last model switch of the main conversation
//! while that switch is in force. A switch is in force until a later run starts on a model other than the one the
//! switch names as new.
//!
//! The answer is polled during a turn, so it reads no whole history. The switches of the session's own log come from
//! the store's fact fold. A worker's refusal notice is written to its run's log, which this module reads once and then
//! only past the bytes it has read.

use std::cmp::Reverse;
use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::event_types;
use charliebot_core::model_id::model_key;
use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
use charliebot_store::run_records::{RUN_EVENTS_NAME, RunRecord};
use charliebot_store::{
  ChatEvent, CompactValue, SharedChatEvent, Store, StoreError, StoreResult, path_error, run_logs,
};
use lru::LruCache;
use memchr::memmem::Finder;
use serde_json::Value;

/// The answer payload's key.
pub(crate) const MODEL_SWITCH_FIELD: &str = "model_switch";

/// One switch of the main conversation: when it was written, the notice the page shows, and what names its new model.
struct Switch {
  at: UtcDateTime,
  message: Value,
  /// The new models' comparison forms ([`model_key`]).
  models: HashSet<String>,
  /// The new names as the notice states them, which name an option that states no model.
  names: Vec<String>,
}

/// The option a notice's name means: a quota switch names option labels, and a detector names model ids.
fn option_labelled<'a>(cfg: &'a CharlieBotConfig, name: &str) -> Option<&'a BackendOption> {
  cfg.backends.options.iter().find(|option| option.label == name)
}

fn model_of_name(cfg: &CharlieBotConfig, name: &str) -> Option<String> {
  let model = option_labelled(cfg, name).map_or(name, |option| option.model.as_str());
  model_key(model).map(str::to_string)
}

/// The switch `event` records, or `None` when it records no change of model: a notice without both names, a
/// subagent's notice, or a move to another login of the same model.
fn switch_of(
  store: &Store,
  cfg: &CharlieBotConfig,
  event: &SharedChatEvent,
) -> StoreResult<Option<Switch>> {
  let Some(message) =
    store.events_to_messages_shared(std::slice::from_ref(event))?.into_iter().next()
  else {
    return Ok(None);
  };
  if !charliebot_store::for_you::is_switch_notice(&message)
    || message[event_types::FALLBACK_NOTICE_SUBAGENT] == Value::Bool(true)
  {
    return Ok(None);
  }
  let configured = message[event_types::CONFIGURED_MODEL].as_str().unwrap_or_default();
  let names: Vec<String> = message[event_types::SERVED_MODELS]
    .as_array()
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .map(str::to_string)
    .collect();
  let models: HashSet<String> = names.iter().filter_map(|name| model_of_name(cfg, name)).collect();
  let from = model_of_name(cfg, configured);
  if from.is_some() && models.len() == 1 && from.as_ref() == models.iter().next() {
    return Ok(None);
  }
  let Some(stamp) = event.get("timestamp").and_then(CompactValue::as_str) else { return Ok(None) };
  let at = UtcDateTime::parse(stamp)
    .map_err(|error| StoreError::new(format!("notice timestamp {stamp}: {error}")))?;
  Ok(Some(Switch { at, message, models, names }))
}

/// Whether `run` ran on the model the switch names as new.
fn runs_on_new_model(cfg: &CharlieBotConfig, switch: &Switch, run: &RunRecord) -> bool {
  let option = run.backend.as_deref().and_then(|backend| cfg.get_backend_option(backend));
  let model = run
    .model
    .as_deref()
    .and_then(model_key)
    .or_else(|| option.and_then(|option| model_key(&option.model)));
  model.is_some_and(|model| switch.models.contains(model))
    || option.is_some_and(|option| switch.names.contains(&option.label))
}

/// The notice of the switch in force for `meta`, or `Null`.
pub(crate) fn model_switch_in_force(
  store: &Store,
  meta: &SessionMetadata,
  cfg: &CharlieBotConfig,
) -> StoreResult<Value> {
  let mut last = None;
  for event in store.status_model_switches(&meta.id)?.iter().rev() {
    if let Some(switch) = switch_of(store, cfg, event)? {
      last = Some(switch);
      break;
    }
  }
  // A session with no switch of its own log has one only if it is a worker, whose runs' logs may hold one.
  if last.is_none() && meta.profile != TaskProfile::Worker {
    return Ok(Value::Null);
  }
  let mut runs = store.list_run_records_sync(&meta.id)?;
  runs.retain(|run| run.started_at.is_some());
  runs.sort_by_key(|run| Reverse(run.started_at));
  if meta.profile == TaskProfile::Worker {
    last = newest_of_run_logs(store, cfg, &meta.id, &runs, last)?;
  }
  let Some(switch) = last else { return Ok(Value::Null) };
  let left = runs
    .iter()
    .take_while(|run| run.started_at.is_some_and(|started| started > switch.at))
    .any(|run| !runs_on_new_model(cfg, &switch, run));
  Ok(if left { Value::Null } else { switch.message })
}

/// The newer of `last` and the newest switch that a run's log records. The walk goes from the newest run back and
/// stops where no older switch can be newer than `last` or still in force.
fn newest_of_run_logs(
  store: &Store,
  cfg: &CharlieBotConfig,
  session_id: &str,
  newest_first: &[RunRecord],
  last: Option<Switch>,
) -> StoreResult<Option<Switch>> {
  let mut later_models = HashSet::new();
  for run in newest_first {
    if last.as_ref().is_some_and(|last| run.ended_at.is_some_and(|ended| ended < last.at)) {
      break;
    }
    let log = store.run_dir(session_id, &run.id).join(RUN_EVENTS_NAME);
    if let Some(event) = last_notice_of_log(&log)?
      && let Some(switch) = switch_of(store, cfg, &event)?
    {
      let newer = last.as_ref().is_none_or(|last| switch.at > last.at);
      return Ok(if newer { Some(switch) } else { last });
    }
    later_models.insert(run.model.clone().or_else(|| run.backend.clone()));
    // Every run after a switch in force runs on its new model, so two models after this run rule out any older one.
    if later_models.len() > 1 {
      break;
    }
  }
  Ok(last)
}

/// What one run log's reads found: its stored size and time, the bytes of complete lines read, and the newest notice
/// of the main conversation in them.
#[derive(Clone)]
struct LogRead {
  stored: (u64, i64),
  consumed: u64,
  notice: Option<SharedChatEvent>,
}

/// The run logs whose reads are kept. A session holds far fewer runs.
const LOG_READS_KEPT: usize = 4_096;

static LOG_READS: LazyLock<Mutex<LruCache<PathBuf, LogRead>>> = LazyLock::new(|| {
  Mutex::new(LruCache::new(NonZeroUsize::new(LOG_READS_KEPT).expect("the limit is nonzero")))
});

fn last_notice_of_log(plain: &Path) -> StoreResult<Option<SharedChatEvent>> {
  use std::os::unix::fs::MetadataExt;
  let failed = |error| path_error(plain, error);
  let Some(metadata) = run_logs::stored_metadata(plain).map_err(failed)? else { return Ok(None) };
  let stored = (metadata.size(), metadata.mtime() * 1_000_000_000 + metadata.mtime_nsec());
  let held = LOG_READS.lock().expect("the run log read mutex is not poisoned").get(plain).cloned();
  if let Some(held) = &held
    && held.stored == stored
  {
    return Ok(held.notice.clone());
  }
  let Some(log) = run_logs::resolve(plain) else { return Ok(None) };
  // A plain log that grew is read from where the last read stopped. A compressed or replaced log is read whole.
  let resume = held.filter(|held| !log.is_compressed() && stored.0 >= held.consumed);
  let mut read = resume.unwrap_or(LogRead { stored, consumed: 0, notice: None });
  read.stored = stored;
  let reader: Box<dyn Read> = if log.is_compressed() {
    let Some(reader) = log.open().map_err(failed)? else { return Ok(None) };
    reader
  } else {
    let mut file = File::open(plain).map_err(failed)?;
    file.seek(SeekFrom::Start(read.consumed)).map_err(failed)?;
    Box::new(file)
  };
  let mut reader = BufReader::new(reader);
  let needle = Finder::new(event_types::MODEL_FALLBACK_NOTICE);
  let mut line = Vec::new();
  loop {
    line.clear();
    let length = reader.read_until(b'\n', &mut line).map_err(failed)?;
    // A line that has no newline yet is still being written: the next read takes it whole.
    if length == 0 || line.last() != Some(&b'\n') {
      break;
    }
    read.consumed += length as u64;
    if needle.find(&line).is_none() {
      continue;
    }
    let Ok(event) = serde_json::from_slice::<Value>(&line) else { continue };
    if event["type"] == event_types::MODEL_FALLBACK_NOTICE
      && event[event_types::FALLBACK_NOTICE_SUBAGENT] != Value::Bool(true)
      && event[event_types::CONFIGURED_MODEL].is_string()
      && event[event_types::SERVED_MODELS].is_array()
    {
      read.notice = Some(Arc::new(ChatEvent::from_value(&event)));
    }
  }
  let notice = read.notice.clone();
  LOG_READS.lock().expect("the run log read mutex is not poisoned").put(plain.to_path_buf(), read);
  Ok(notice)
}
