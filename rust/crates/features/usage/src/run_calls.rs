//! The per-call records of a Claude Code run whose transcript the ledger does not hold. The run's log has each
//! assistant message's usage, so the run splits into one `call:` record per message. The run's input, cache-write
//! and cache-read totals, summed over its result lines, must equal the messages' sums, else the split fails and names
//! the run. The output the stream did not show is shared among the calls: each call's share follows its own prompt
//! length when it is priced.

use std::collections::HashMap;

use anyhow::{Context, anyhow, bail};
use charliebot_core::event_types::{
  USAGE_CACHE_CREATION_INPUT_TOKENS, USAGE_CACHE_READ_INPUT_TOKENS, USAGE_INPUT_TOKENS,
  USAGE_OUTPUT_TOKENS,
};
use charliebot_core::model_id::SYNTHETIC_MODEL;
use charliebot_services::usage::{RecordKind, cache_write_1h_split};
use rusqlite::types::Value as SqlValue;
use serde_json::{Map, Value};

use crate::count::Count;
use crate::ledger::StoredRecord;
use crate::record_id::CALL_PREFIX;
use crate::run_fields::CHARLIE_BOT_SOURCE;

/// The run facts a split names its records with.
pub(crate) struct RunFacts<'a> {
  pub run_id: &'a str,
  pub account: &'a str,
  pub started_at: SqlValue,
  pub sessions: Vec<String>,
}

/// The run's totals: the input, cache-write and cache-read counts the whole-run row holds, and the output, each summed
/// over the run's result lines.
pub(crate) struct RunTotals {
  pub input: i64,
  pub cache_write: i64,
  pub cache_read: i64,
  pub output: i64,
}

/// One assistant message of the run, after its id's last copy wins.
struct Call {
  id: String,
  model: String,
  input: i64,
  cache_write: i64,
  cache_read: i64,
  streamed_output: i64,
  cache_write_1h: Option<i64>,
}

/// The per-call records of a run, or `None` when the run's log holds no assistant usage. A split whose sums differ
/// from the run's totals fails, naming the run and both sums.
pub(crate) fn split_calls<'a>(
  run: &RunFacts,
  objects: &[Value],
  totals: impl Into<Option<&'a RunTotals>>,
) -> anyhow::Result<Option<Vec<StoredRecord>>> {
  let calls = messages(objects).with_context(|| format!("run {} does not split", run.run_id))?;
  if calls.is_empty() {
    return Ok(None);
  }
  let log = calls.iter().fold((0, 0, 0), |sums, call| {
    (sums.0 + call.input, sums.1 + call.cache_write, sums.2 + call.cache_read)
  });
  let streamed: i64 = calls.iter().map(|call| call.streamed_output).sum();
  // Without a result, output may only include the start of each message. Keep that lower bound.
  let remainder = if let Some(totals) = totals.into() {
    let ledger = (totals.input, totals.cache_write, totals.cache_read);
    if log != ledger {
      bail!(
        "run {} does not split: its messages sum to input {} / cache write {} / cache read {}, \
         its results to {} / {} / {}",
        run.run_id,
        log.0,
        log.1,
        log.2,
        ledger.0,
        ledger.1,
        ledger.2
      );
    }
    let remainder = totals.output - streamed;
    if remainder < 0 {
      bail!(
        "run {}: its streamed output {streamed} exceeds the run's output {}",
        run.run_id,
        totals.output
      );
    }
    remainder
  } else {
    0
  };
  let count = calls.len() as i64;
  let share = remainder / count;
  let last_extra = remainder - share * count;
  let last = calls.len() - 1;
  let SqlValue::Text(_) = &run.started_at else {
    bail!("run {} has a start time that is not text: {:?}", run.run_id, run.started_at);
  };
  // The sums above are the logged counts, so each call's record is written only after they match the run's totals.
  let records = calls
    .into_iter()
    .enumerate()
    .map(|(index, call)| -> anyhow::Result<StoredRecord> {
      let extra = if index == last { last_extra } else { 0 };
      Ok(StoredRecord {
        calls: None,
        record_id: format!("{CALL_PREFIX}{}/{}", run.run_id, call.id),
        kind: RecordKind::Fallback,
        source: CHARLIE_BOT_SOURCE.to_string(),
        model: call.model,
        account: run.account.to_string(),
        ts: run.started_at.clone(),
        in_fresh: Count::Int(call.input),
        cache_write: Count::Int(call.cache_write),
        cache_read: Count::Int(call.cache_read),
        output: Count::Int(call.streamed_output + share + extra),
        in_unsplit: Count::Int(0),
        cache_write_1h: call.cache_write_1h,
        sessions: run.sessions.clone(),
      })
    })
    .collect::<anyhow::Result<Vec<_>>>()?;
  Ok(Some(records))
}

pub(crate) fn message_count(objects: &[Value]) -> Option<i64> {
  let ids = objects
    .iter()
    .filter(|line| line["type"] == "assistant")
    .map(|line| &line["message"])
    .filter(|message| message["model"] != SYNTHETIC_MODEL)
    .filter_map(|message| message["id"].as_str().filter(|id| !id.is_empty()))
    .collect::<std::collections::HashSet<_>>();
  (!ids.is_empty()).then_some(ids.len() as i64)
}

/// The run's assistant messages in first-seen order of their ids, each id once. A message with no usage, no id, no
/// model or the `<synthetic>` model is not an API call and is skipped.
fn messages(objects: &[Value]) -> anyhow::Result<Vec<Call>> {
  let mut position: HashMap<String, usize> = HashMap::new();
  let mut calls: Vec<Call> = Vec::new();
  for value in objects {
    let object = value.as_object().ok_or_else(|| anyhow!("run event is not an object"))?;
    if object.get("type").and_then(Value::as_str) != Some("assistant") {
      continue;
    }
    let Some(Value::Object(message)) = object.get("message") else {
      continue;
    };
    let Some(Value::Object(usage)) = message.get("usage") else {
      continue;
    };
    let Some(id) = message.get("id").and_then(Value::as_str).filter(|id| !id.is_empty()) else {
      continue;
    };
    let Some(model) =
      message.get("model").and_then(Value::as_str).filter(|model| !model.is_empty())
    else {
      continue;
    };
    if model == SYNTHETIC_MODEL {
      continue;
    }
    let record_id = format!("{CALL_PREFIX}{id}");
    let cache_write = int_field(usage, USAGE_CACHE_CREATION_INPUT_TOKENS)?;
    let call = Call {
      id: id.to_string(),
      model: model.to_string(),
      input: int_field(usage, USAGE_INPUT_TOKENS)?,
      cache_write,
      cache_read: int_field(usage, USAGE_CACHE_READ_INPUT_TOKENS)?,
      streamed_output: int_field(usage, USAGE_OUTPUT_TOKENS)?,
      cache_write_1h: cache_write_1h_split(usage, cache_write, &record_id)?,
    };
    match position.get(id) {
      Some(&index) => calls[index] = call,
      None => {
        position.insert(id.to_string(), calls.len());
        calls.push(call);
      }
    }
  }
  Ok(calls)
}

/// A usage count of a message: a missing or falsy value is 0, and a truthy one must be an integer.
fn int_field(usage: &Map<String, Value>, key: &str) -> anyhow::Result<i64> {
  match usage.get(key) {
    Some(value) if charliebot_core::text_repr::is_truthy(value) => {
      value.as_i64().with_context(|| format!("message usage {key} is not an integer: {value}"))
    }
    Some(_) | None => Ok(0),
  }
}

#[cfg(test)]
#[path = "run_calls_tests.rs"]
mod tests;
