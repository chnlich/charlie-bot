//! The run-log record readers that capture and run_split share: a run file's metadata and result, its session
//! ids, the usage source a backend id attributes to, and the JSON field readers that turn a run's usage into the
//! counts a record binds. A leaf module: it reads files and JSON, and it imports no capture or split code.

use anyhow::{Context, anyhow, bail};
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::event_types::{
  RESULT, USAGE_CACHE_CREATION_INPUT_TOKENS, USAGE_CACHE_READ_INPUT_TOKENS, USAGE_INPUT_TOKENS,
  USAGE_OUTPUT_TOKENS,
};
use charliebot_core::text_repr::is_truthy;
use charliebot_services::RuntimeHooks;
use charliebot_services::acp_update::USAGE_UPDATE;
use charliebot_services::usage::{
  CODEX_THREAD_STARTED, CODEX_TURN_COMPLETED, UsageSource, cache_write_1h_split,
};
use charliebot_store::layout;
use charliebot_store::metadata::{MetadataReadError, read_metadata_object};
use charliebot_store::run_records::NATIVE_SESSION_ID_FIELD;
use rusqlite::types::Value as SqlValue;
use serde_json::{Map, Number, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::LazyLock;

use crate::count::Count;

pub(crate) const CHARLIE_BOT_SOURCE: &str = "charlie-bot";

/// Markers for result events, session identifiers and ACP responses that can contribute to a run record.
pub(crate) fn run_markers() -> [String; 7] {
  [
    "\"type\": \"result\"".to_string(),
    "\"type\":\"result\"".to_string(),
    format!("\"{CODEX_TURN_COMPLETED}\""),
    "\"session_id\"".to_string(),
    "\"id\"".to_string(),
    format!("\"{USAGE_UPDATE}\""),
    format!("\"{CODEX_THREAD_STARTED}\""),
  ]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
  Native,
  CodexRule,
  Fallback,
}

pub(crate) fn run_metadata(path: &Path) -> anyhow::Result<Map<String, Value>> {
  let run_dir =
    path.parent().ok_or_else(|| anyhow!("{} has no run metadata path", path.display()))?;
  let metadata_path = layout::run_metadata_path(run_dir);
  match read_metadata_object(&metadata_path) {
    Ok(Some(object)) => Ok(object),
    Ok(None) => Err(anyhow!("{}: metadata is not an object", metadata_path.display())),
    Err(error) => Err(metadata_read_error(error, &metadata_path)),
  }
}

/// The read failure under the verb the step reports: an unreadable file reads `reading` and a file that is not
/// JSON reads `parsing`.
pub(crate) fn metadata_read_error(error: MetadataReadError, metadata_path: &Path) -> anyhow::Error {
  match error {
    MetadataReadError::Io(error) => {
      anyhow::Error::new(error).context(format!("reading {}", metadata_path.display()))
    }
    MetadataReadError::Json(message) => {
      anyhow::Error::msg(message).context(format!("parsing {}", metadata_path.display()))
    }
  }
}

pub(crate) fn last_result(objects: &[Value]) -> anyhow::Result<Option<&Map<String, Value>>> {
  let values = objects.iter().rev();
  for value in values {
    let object = as_object(value, "run event")?;
    if is_type(object, RESULT) {
      return Ok(Some(object));
    }
  }
  Ok(None)
}

/// Every result line of a run, in log order. Claude Code writes one result per turn, each with that turn's counts.
pub(crate) fn result_objects(objects: &[Value]) -> anyhow::Result<Vec<&Map<String, Value>>> {
  let mut results = Vec::new();
  for value in objects {
    let object = as_object(value, "run event")?;
    if is_type(object, RESULT) {
      results.push(object);
    }
  }
  Ok(results)
}

pub(crate) fn run_session_ids(
  objects: &[Value],
  metadata: &Map<String, Value>,
) -> anyhow::Result<HashSet<String>> {
  let mut ids = HashSet::new();
  ids.extend(session_text(metadata, NATIVE_SESSION_ID_FIELD));
  for value in objects {
    let object = as_object(value, "run event")?;
    ids.extend(session_text(object, "session_id"));
    if is_type(object, CODEX_THREAD_STARTED) {
      ids.extend(session_text(object, "thread_id"));
    }
  }
  Ok(ids)
}

/// The usage source one backend id attributes to, or `None` when it has none. A
/// registered id reads its config type, and an id that left the config reads the id prefix its source registers.
pub(crate) fn backend_source<'a>(
  backend: &str,
  config: &CharlieBotConfig,
  registry: &'a RuntimeHooks,
) -> anyhow::Result<Option<&'a UsageSource>> {
  if let Some(option) = config.get_backend_option(backend) {
    return registry.usage_source_for(&option.backend_type);
  }
  Ok(
    registry
      .usage_sources()
      .find(|source| source.id_prefixes.iter().any(|prefix| backend.starts_with(prefix))),
  )
}

pub(crate) fn backend_verdict<'a>(
  backend: &str,
  config: &CharlieBotConfig,
  registry: &'a RuntimeHooks,
) -> anyhow::Result<Option<(Verdict, &'a UsageSource)>> {
  let Some(source) = backend_source(backend, config, registry)? else {
    return Ok(None);
  };
  let verdict = if source.run_logs_only {
    Verdict::Native
  } else if source
    .implementation
    .as_ref()
    .is_some_and(|implementation| implementation.ops().live_cli_sessions)
  {
    Verdict::CodexRule
  } else {
    Verdict::Fallback
  };
  Ok(Some((verdict, source)))
}

pub(crate) fn admitted(
  verdict: Verdict,
  source: &UsageSource,
  ids: &HashSet<String>,
  live: &mut LiveSessions,
  config: &CharlieBotConfig,
) -> anyhow::Result<bool> {
  match verdict {
    Verdict::Native => Ok(true),
    Verdict::Fallback => Ok(!ids.is_empty()),
    Verdict::CodexRule => Ok(!ids.is_empty() && !live.excludes(source, ids, config)?),
  }
}

#[derive(Default)]
pub(crate) struct LiveSessions {
  by_source: HashMap<&'static str, HashSet<String>>,
}

impl LiveSessions {
  fn excludes(
    &mut self,
    source: &UsageSource,
    ids: &HashSet<String>,
    config: &CharlieBotConfig,
  ) -> anyhow::Result<bool> {
    if !self.by_source.contains_key(source.name) {
      let implementation = source.implementation.as_ref().ok_or_else(|| {
        anyhow!("usage source {} declares live_cli_sessions without an implementation", source.name)
      })?;
      if !implementation.ops().live_cli_sessions {
        bail!("usage source {} does not declare live_cli_sessions", source.name);
      }
      self.by_source.insert(source.name, implementation.live_cli_sessions(config)?);
    }
    let live = self.by_source.get(source.name).expect("the source was inserted above");
    Ok(ids.iter().any(|session| live.contains(session)))
  }
}

pub(crate) fn run_logs_only(
  option: &BackendOption,
  registry: &RuntimeHooks,
) -> anyhow::Result<bool> {
  Ok(registry.usage_source_for(&option.backend_type)?.is_some_and(|source| source.run_logs_only))
}

pub(crate) fn thread_row_model(
  metadata: &Map<String, Value>,
  config: &CharlieBotConfig,
  registry: &RuntimeHooks,
  backend: &str,
) -> anyhow::Result<String> {
  if let Some(model) = truthy_string(metadata, "model")? {
    return Ok(bare_model(&model));
  }
  if let Some(option) = config.get_backend_option(backend)
    && !option.model.is_empty()
  {
    return Ok(bare_model(&option.model));
  }
  let mut prefix = "";
  for source in registry.usage_sources() {
    if let Some(known) = source.id_prefixes.iter().find(|prefix| backend.starts_with(**prefix)) {
      prefix = known;
      break;
    }
  }
  Ok(backend.strip_prefix(prefix).unwrap_or(backend).to_string())
}

/// A thread result's (in_fresh, cache_write, cache_read, output, in_unsplit), split by the backend's verdict. The
/// capture reads all four keys but adds or binds only the ones the verdict keeps, so a value under a dropped key cannot
/// fail the capture. Only the kept keys are read here.
/// The 1-hour part of the cache writes a record counts, from the usage object they came from (see
/// `cache_write_1h_split`). A count that is not whole tokens has no split, so its 1-hour part is unknown.
pub(crate) fn cache_write_1h_of_counts(
  usage: &Map<String, Value>,
  cache_write: Count,
  record_id: &str,
) -> anyhow::Result<Option<i64>> {
  match cache_write {
    Count::Int(cache_write) => cache_write_1h_split(usage, cache_write, record_id),
    Count::Real(_) => Ok(None),
  }
}

pub(crate) fn verdict_counts(
  usage: &Map<String, Value>,
  verdict: Verdict,
) -> anyhow::Result<(Count, Count, Count, Count, Count)> {
  match verdict {
    Verdict::CodexRule => {
      let input = count(usage, USAGE_INPUT_TOKENS)?;
      let cache_read = count(usage, USAGE_CACHE_READ_INPUT_TOKENS)?;
      let output = count(usage, USAGE_OUTPUT_TOKENS)?;
      Ok((
        input.sub(cache_read, "thread cached tokens")?,
        Count::Int(0),
        cache_read,
        output,
        Count::Int(0),
      ))
    }
    Verdict::Native => {
      let input = count(usage, USAGE_INPUT_TOKENS)?;
      let output = count(usage, USAGE_OUTPUT_TOKENS)?;
      Ok((Count::Int(0), Count::Int(0), Count::Int(0), output, input))
    }
    Verdict::Fallback => {
      let (input, cache_write, cache_read, output) = usage_counts(usage)?;
      Ok((input, cache_write, cache_read, output, Count::Int(0)))
    }
  }
}

pub(crate) fn usage_counts(
  usage: &Map<String, Value>,
) -> anyhow::Result<(Count, Count, Count, Count)> {
  Ok((
    count(usage, USAGE_INPUT_TOKENS)?,
    count(usage, USAGE_CACHE_CREATION_INPUT_TOKENS)?,
    count(usage, USAGE_CACHE_READ_INPUT_TOKENS)?,
    count(usage, USAGE_OUTPUT_TOKENS)?,
  ))
}

pub(crate) fn usage_object(value: Option<&Value>) -> anyhow::Result<&Map<String, Value>> {
  match value {
    None => Ok(empty_object()),
    Some(value) if !is_truthy(value) => Ok(empty_object()),
    Some(Value::Object(object)) => Ok(object),
    Some(_) => bail!("usage field is not an object"),
  }
}

pub(crate) fn empty_object() -> &'static Map<String, Value> {
  static EMPTY: LazyLock<Map<String, Value>> = LazyLock::new(Map::new);
  &EMPTY
}

/// One usage count as the capture reads it: an absent or falsy value is 0, `true` is 1, and a
/// number keeps its integer or real type. Any other value fails here. The ledger fails where the value is added or
/// bound.
pub(crate) fn count(object: &Map<String, Value>, key: &str) -> anyhow::Result<Count> {
  match object.get(key) {
    None => Ok(Count::Int(0)),
    Some(value) if !is_truthy(value) => Ok(Count::Int(0)),
    Some(Value::Bool(_)) => Ok(Count::Int(1)),
    Some(Value::Number(number)) => {
      number_count(number).with_context(|| format!("usage count {key}"))
    }
    Some(_) => bail!("usage count {key} is not a number"),
  }
}

/// A JSON number as the ledger binds it: an integer within the signed 64-bit range, else a real.
/// serde_json reads an integer literal past u64 as an f64, the value the ledger format stores for that literal.
pub(crate) fn number_count(number: &Number) -> anyhow::Result<Count> {
  if let Some(integer) = number.as_i64() {
    return Ok(Count::Int(integer));
  }
  match number.as_f64() {
    Some(real) if number.is_f64() => Ok(Count::Real(real)),
    _ => bail!("integer {number} is outside the signed 64-bit range"),
  }
}

/// The TEXT column's value under `key`. A falsy value is "", a string is itself,
/// and `true` or a number binds as the INTEGER or REAL that the column stores as text. A list or map fails the bind.
pub(crate) fn text_value(object: &Map<String, Value>, key: &str) -> anyhow::Result<SqlValue> {
  match object.get(key) {
    None => Ok(SqlValue::Text(String::new())),
    Some(value) if !is_truthy(value) => Ok(SqlValue::Text(String::new())),
    Some(Value::String(text)) => Ok(SqlValue::Text(text.clone())),
    Some(Value::Bool(_)) => Ok(SqlValue::Integer(1)),
    Some(Value::Number(number)) => {
      Ok(number_count(number).with_context(|| format!("field {key}"))?.into())
    }
    Some(_) => bail!("field {key} is neither a string nor a number"),
  }
}

/// The string under `key` read through the truth test: an absent or falsy value is None, and a truthy value
/// that is not a string fails the capture.
pub(crate) fn truthy_string(
  object: &Map<String, Value>,
  key: &str,
) -> anyhow::Result<Option<String>> {
  match object.get(key) {
    None => Ok(None),
    Some(value) if !is_truthy(value) => Ok(None),
    Some(Value::String(value)) => Ok(Some(value.clone())),
    Some(_) => bail!("field {key} is not a string"),
  }
}

/// The non-empty string under `key`. Any other value names no session and is ignored.
pub(crate) fn session_text(object: &Map<String, Value>, key: &str) -> Option<String> {
  object.get(key).and_then(Value::as_str).filter(|session| !session.is_empty()).map(str::to_string)
}

/// Whether the line's `type` is the string `kind`. A `type` that is not a string matches no kind.
pub(crate) fn is_type(object: &Map<String, Value>, kind: &str) -> bool {
  object.get("type").and_then(Value::as_str) == Some(kind)
}

pub(crate) fn as_object<'a>(
  value: &'a Value,
  label: &str,
) -> anyhow::Result<&'a Map<String, Value>> {
  value.as_object().ok_or_else(|| anyhow!("{label} is not an object"))
}

pub(crate) fn bare_model(model: &str) -> String {
  model.rsplit('/').next().unwrap_or(model).to_string()
}

pub(crate) fn sorted_ids(ids: &HashSet<String>) -> Vec<String> {
  let mut ids = ids.iter().cloned().collect::<Vec<_>>();
  ids.sort();
  ids
}

pub(crate) fn run_id(path: &Path) -> anyhow::Result<&str> {
  path
    .parent()
    .and_then(Path::file_name)
    .and_then(|id| id.to_str())
    .ok_or_else(|| anyhow!("{} has no UTF-8 run id", path.display()))
}
