//! The JSON of a usage record, as the golden tests compare it.

use charliebot_services::usage::{RecordKind, UsageRecord};
use serde_json::{Value, json};

pub fn record_json(record: &UsageRecord) -> Value {
  json!({
    "record_id": record.record_id,
    "kind": match record.kind {
      RecordKind::Native => "native",
      RecordKind::Fallback => "fallback",
    },
    "source": record.source,
    "model": record.model,
    "account": record.account,
    "ts": record.ts,
    "in_fresh": record.in_fresh,
    "cache_write": record.cache_write,
    "cache_read": record.cache_read,
    "output": record.output,
    "in_unsplit": record.in_unsplit,
    "sessions": record.sessions,
  })
}
