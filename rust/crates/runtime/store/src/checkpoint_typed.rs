//! A by-type history read answered from the session's fact checkpoint ([`crate::fact_checkpoint`]).
//!
//! The checkpoint keeps every event of the history it covers, in log order, and holds each event that is not chat
//! content in full. Its lines are a small part of the logs they cover, so a reader of other types reads them and the
//! live log's tail past them, not the archives and the live log.

use charliebot_core::event_types::USER;

use crate::fact_scan::{CHAT_CONTENT_TYPES, read_log};
use crate::store::CachedChatEvents;
use crate::typed_reads::{has_type, scan_typed_lines};
use crate::{ChatEventHistory, SharedChatEvent, Store, StoreResult};

use std::sync::Arc;

impl Store {
  /// The events of `types` in the first `archived` archived events and the live log, or `None` when the checkpoint
  /// cannot answer: it keeps one of `types` in short form, no valid checkpoint covers this history, or the cache holds
  /// all that the read needs. The caller holds the session's event-cache lock, and `cached` is what it guards.
  pub(crate) fn typed_history_from_checkpoint(
    &self,
    session_id: &str,
    cached: Option<&CachedChatEvents>,
    archived: usize,
    types: &[&str],
  ) -> StoreResult<Option<ChatEventHistory>> {
    if !self.use_checkpoint_typed_reads
      || (cached.is_some() && archived == 0)
      || types.iter().any(|kind| *kind == USER || CHAT_CONTENT_TYPES.contains(kind))
    {
      return Ok(None);
    }
    let Some(parsed) = self.open_checkpoint(session_id) else { return Ok(None) };
    let mapped = read_log(&self.chat_events_path(session_id))?;
    let file = mapped.as_deref().unwrap_or(&[]);
    if !parsed.checkpoint.covers(file, archived, &self.archive_marks(session_id)?) {
      return Ok(None);
    }
    let lines = &parsed.prefix.bytes[parsed.prefix.lines_start..parsed.prefix.lines_end];
    let mut old = Vec::new();
    let (_, live_start) = scan_typed_lines(lines, types, archived, &mut old);
    let live: Vec<SharedChatEvent> = match cached {
      Some(cached) => {
        cached.events.iter().filter(|event| has_type(event, types)).map(Arc::clone).collect()
      }
      None => {
        let mut live = Vec::new();
        let tail = &file[parsed.checkpoint.log.offset as usize..];
        for bytes in [&lines[live_start..], tail] {
          scan_typed_lines(bytes, types, usize::MAX, &mut live);
        }
        live
      }
    };
    Ok(Some(ChatEventHistory { archived: old, live: Arc::new(live) }))
  }
}

#[cfg(test)]
#[path = "checkpoint_typed_tests.rs"]
mod tests;
