//! The per-call records of a Claude Code run whose transcript the ledger does not hold. The run's log has each
//! assistant message's usage, so the run splits into one `call:` record per message. The result's input, cache-write
//! and cache-read totals must equal the messages' sums, else the split fails and names the run. The output the stream
//! did not show is shared among the calls: each call's share follows its own prompt length when it is priced.

use std::collections::HashMap;

use anyhow::{Context, anyhow, bail};
use charliebot_core::gemini_implicit_cache::implicit_cache_split;
use charliebot_services::usage::{RecordKind, cache_write_1h_split};
use rusqlite::types::Value as SqlValue;
use serde_json::{Map, Value};

use crate::count::Count;
use crate::ledger::StoredRecord;
use crate::run_fields::CHARLIE_BOT_SOURCE;

/// The `record_id` prefix of a per-call record: `call:<run id>/<message id>`.
pub(crate) const CALL_PREFIX: &str = "call:";

/// The run facts a split names its records with.
pub(crate) struct RunFacts<'a> {
  pub run_id: &'a str,
  pub account: &'a str,
  pub started_at: SqlValue,
  pub sessions: Vec<String>,
}

/// The result's totals: the input, cache-write and cache-read counts the whole-run row holds, and the output.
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
/// from the result's totals fails, naming the run and both sums.
pub(crate) fn split_calls(
  run: &RunFacts,
  objects: &[Value],
  totals: &RunTotals,
) -> anyhow::Result<Option<Vec<StoredRecord>>> {
  let calls = messages(objects).with_context(|| format!("run {} does not split", run.run_id))?;
  if calls.is_empty() {
    return Ok(None);
  }
  let log = calls.iter().fold((0, 0, 0), |sums, call| {
    (sums.0 + call.input, sums.1 + call.cache_write, sums.2 + call.cache_read)
  });
  let ledger = (totals.input, totals.cache_write, totals.cache_read);
  if log != ledger {
    bail!(
      "run {} does not split: its messages sum to input {} / cache write {} / cache read {}, \
       its result to {} / {} / {}",
      run.run_id,
      log.0,
      log.1,
      log.2,
      ledger.0,
      ledger.1,
      ledger.2
    );
  }
  let streamed: i64 = calls.iter().map(|call| call.streamed_output).sum();
  let remainder = totals.output - streamed;
  if remainder < 0 {
    bail!(
      "run {}: its streamed output {streamed} exceeds the result's output {}",
      run.run_id,
      totals.output
    );
  }
  let count = calls.len() as i64;
  let share = remainder / count;
  let last_extra = remainder - share * count;
  let last = calls.len() - 1;
  // The sums above are the logged counts, so each call is classified only after they match the result's.
  let SqlValue::Text(started_at) = &run.started_at else {
    bail!("run {} has a start time that is not text: {:?}", run.run_id, run.started_at);
  };
  let records = calls
    .into_iter()
    .enumerate()
    .map(|(index, call)| -> anyhow::Result<StoredRecord> {
      let extra = if index == last { last_extra } else { 0 };
      let (in_fresh, cache_write) = implicit_cache_split(
        &call.model,
        started_at,
        call.input,
        call.cache_write,
        call.cache_read,
      )
      .with_context(|| {
        format!(
          "run {} call {} ({}): its start time {started_at:?} is not RFC 3339",
          run.run_id, call.id, call.model
        )
      })?;
      Ok(StoredRecord {
        record_id: format!("{CALL_PREFIX}{}/{}", run.run_id, call.id),
        kind: RecordKind::Fallback,
        source: CHARLIE_BOT_SOURCE.to_string(),
        model: call.model,
        account: run.account.to_string(),
        ts: run.started_at.clone(),
        in_fresh: Count::Int(in_fresh),
        cache_write: Count::Int(cache_write),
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
    if model == "<synthetic>" {
      continue;
    }
    let record_id = format!("{CALL_PREFIX}{id}");
    let cache_write = int_field(usage, "cache_creation_input_tokens")?;
    let call = Call {
      id: id.to_string(),
      model: model.to_string(),
      input: int_field(usage, "input_tokens")?,
      cache_write,
      cache_read: int_field(usage, "cache_read_input_tokens")?,
      streamed_output: int_field(usage, "output_tokens")?,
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
