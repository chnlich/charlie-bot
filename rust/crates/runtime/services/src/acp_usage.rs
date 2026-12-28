//! ACP response token counts. Each successful prompt response contributes its own counts once;
//! output includes thought tokens, and input excludes cached reads and writes.

use serde_json::Value;

use crate::acp_update::{USAGE_UPDATE, update_kind};

/// The first request id of a prompt: the run's initial prompt. Each later prompt counts up from it.
pub const FIRST_PROMPT_ID: u64 = 4;

/// The request id of a prompt response, including an error or a response without usage.
pub fn response_id(raw: &Value) -> Option<u64> {
  if raw.get("method").is_some() {
    return None;
  }
  raw.get("id")?.as_u64().filter(|id| *id >= FIRST_PROMPT_ID)
}

#[derive(Default)]
pub struct Usage {
  pub input: i64,
  pub output: i64,
  pub cache_read: i64,
  pub cache_creation: i64,
}

impl Usage {
  /// Adds another count, such as one notification's delta.
  pub fn add(&mut self, other: &Usage) {
    self.input += other.input;
    self.output += other.output;
    self.cache_read += other.cache_read;
    self.cache_creation += other.cache_creation;
  }

  /// Adds one successful prompt response's usage and returns whether it had usage.
  pub fn add_response(&mut self, raw: &Value) -> bool {
    if response_id(raw).is_none() || raw.get("error").is_some() {
      return false;
    }
    let Some(usage) = raw.pointer("/result/usage") else { return false };
    let count = |key: &str| usage.get(key).and_then(Value::as_i64).unwrap_or(0);
    self.input += count("inputTokens");
    self.output += count("outputTokens");
    self.cache_read += count("cachedReadTokens");
    self.cache_creation += count("cachedWriteTokens");
    true
  }
}

/// Devin repeats each inference with subagent metadata. Only consecutive signatures repeat.
#[derive(Default)]
pub struct InferenceUpdates {
  last_usage: Option<[i64; 4]>,
}

impl InferenceUpdates {
  /// Returns the next inference with the provider's inclusive input count.
  pub fn observe(&mut self, update: &Value) -> Option<Usage> {
    if update_kind(update)? != USAGE_UPDATE {
      return None;
    }
    let meta = update.get("_meta");
    let count = |key: &str| {
      meta
        .and_then(|meta| meta.get(format!("cognition.ai/{key}")))
        .and_then(Value::as_i64)
        .unwrap_or(0)
    };
    let usage = Usage {
      input: count("inputTokens"),
      output: count("outputTokens"),
      cache_read: count("cachedReadTokens"),
      cache_creation: count("cachedWriteTokens"),
    };
    if usage.input == 0 && usage.output == 0 && usage.cache_read == 0 && usage.cache_creation == 0 {
      return None;
    }
    let signature = [usage.input, usage.output, usage.cache_read, usage.cache_creation];
    if self.last_usage == Some(signature) {
      return None;
    }
    self.last_usage = Some(signature);
    Some(usage)
  }
}
