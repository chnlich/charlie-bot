//! The Gemini 4 implicit-cache split for the rows that capture writes from usage logs. Their counts are `Count`s, so
//! the split reads them as whole tokens and applies `charliebot_core::gemini_implicit_cache` to them.

use anyhow::{Context, bail};
use charliebot_core::gemini_implicit_cache::{implicit_cache_split, is_gemini_4};
use rusqlite::types::Value as SqlValue;

use crate::count::Count;

/// The ledger's `(in_fresh, cache_write)` for a captured request of `model` at `timestamp`. A model that is not
/// Gemini 4 keeps its counts, so no other model's row can fail here.
pub(crate) fn split_captured(
  model: &str,
  timestamp: &SqlValue,
  in_fresh: Count,
  cache_write: Count,
  cache_read: Count,
) -> anyhow::Result<(Count, Count)> {
  if !is_gemini_4(model) {
    return Ok((in_fresh, cache_write));
  }
  // A timestamp that is not text is read as an empty time, which does not parse, so the error names the record.
  let text = match timestamp {
    SqlValue::Text(text) => text.as_str(),
    _ => "",
  };
  let (fresh, written) = implicit_cache_split(
    model,
    text,
    whole(in_fresh, model)?,
    whole(cache_write, model)?,
    whole(cache_read, model)?,
  )
  .with_context(|| format!("{model}: usage time {text:?} is not RFC 3339"))?;
  Ok((Count::Int(fresh), Count::Int(written)))
}

fn whole(count: Count, model: &str) -> anyhow::Result<i64> {
  match count {
    Count::Int(number) => Ok(number),
    Count::Real(number) => bail!("{model}: token count {number} is not a whole number"),
  }
}
