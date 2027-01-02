//! A by-type history read answered from the session's fact checkpoint ([`crate::fact_checkpoint`]).
//!
//! The checkpoint keeps every event of the history it covers, in log order, and holds each event that is not chat
//! content in full. Its lines are a small part of the logs they cover, so a reader of other types reads them and the
//! live log's tail past them, not the archives and the live log. The history lookups and the walk back from the log's
//! end take their archived events the same way.

use std::io::ErrorKind;
use std::ops::Range;
use std::sync::Arc;

use charliebot_core::event_types::{USER, is_real_user_message};
use charliebot_core::fsutil::{self, FileBytes};
use memchr::memchr_iter;

use crate::chat_event_type::CHAT_CONTENT_TYPES;
use crate::fact_checkpoint::{FactCheckpoint, STAND_IN_TAG, TYPE_ONLY_TAG};
use crate::fact_scan::{checkpoint_line, read_log};
use crate::file_scan::type_head_verdict;
use crate::scan_memo::FactFilter;
use crate::typed_reads::{TypedCapture, has_type, scan_typed_lines};
use crate::{
  ChatEvent, ChatEventHistory, CompactValue, SharedChatEvent, Store, StoreResult, ndjson,
};

/// The bytes of a line's head that [`type_head_verdict`] reads.
const HEAD_BYTES: usize = 256;

impl Store {
  /// The session's checkpoint, the range of its event lines and the bytes of the live log they
  /// cover, when a checkpoint covers `live`, the bytes of that log. The lines are the archived
  /// events, then the live log's. A `user` line whose content is a string is there whole.
  pub fn kept_history(
    &self,
    session_id: &str,
    live: &[u8],
  ) -> StoreResult<Option<(FileBytes, Range<usize>, usize)>> {
    if !self.use_checkpoint_typed_reads {
      return Ok(None);
    }
    let Some(bytes) = self.checkpoint_bytes(session_id) else { return Ok(None) };
    let Some((checkpoint, _, lines)) = FactCheckpoint::sections(&bytes) else { return Ok(None) };
    let archived = self.read_archive_offset(session_id)?;
    if !checkpoint.covers(live, archived, &self.archive_marks(session_id)?) {
      return Ok(None);
    }
    let live_offset = checkpoint.log.offset as usize;
    Ok(Some((bytes, lines, live_offset)))
  }

  /// The events of `types` that pass `filter` in the archived history, and with `with_live` also the live log, in log
  /// order, or `None` when the
  /// checkpoint cannot give them as a scan of the files would: the read wants only archived events and the history has
  /// none, no valid checkpoint covers it, `types` names a chat-content type outside `bare`, or `filter` accepts a `user` line that the checkpoint keeps
  /// in short form. An event of a type in `bare` may hold only its `id` and `type`.
  pub(crate) fn facts_from_checkpoint(
    &self,
    session_id: &str,
    types: &[&str],
    bare: &[&str],
    filter: FactFilter,
    with_live: bool,
  ) -> StoreResult<Option<Vec<ChatEvent>>> {
    let archived = self.read_archive_offset(session_id)?;
    if !self.use_checkpoint_typed_reads
      || (archived == 0 && !with_live)
      || types.iter().any(|kind| CHAT_CONTENT_TYPES.contains(kind) && !bare.contains(kind))
    {
      return Ok(None);
    }
    let path = self.fact_checkpoint_path(session_id);
    let bytes = match fsutil::read_or_map_file(&path) {
      Ok(Some(bytes)) => bytes,
      Ok(None) => return Ok(None),
      Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
      Err(error) => return Err(crate::path_error(&path, error)),
    };
    let Some((checkpoint, _, lines)) = FactCheckpoint::sections(&bytes) else { return Ok(None) };
    let mapped = read_log(&self.chat_events_path(session_id))?;
    let file = mapped.as_deref().unwrap_or(&[]);
    if !checkpoint.covers(file, archived, &self.archive_marks(session_id)?) {
      return Ok(None);
    }
    let keys = Default::default();
    let mut events = Vec::new();
    let lines = &bytes[lines];
    let mut start = 0;
    let kept_lines = if with_live { usize::MAX } else { archived };
    for end in memchr_iter(b'\n', lines).take(kept_lines) {
      let line = &lines[start..end];
      start = end + 1;
      let wanted = match line.first() {
        Some(&STAND_IN_TAG | &TYPE_ONLY_TAG) => {
          let kind = line.rsplit(|byte| *byte == b'\t').next().unwrap_or_default();
          let kind = if line[0] == TYPE_ONLY_TAG { &line[1..] } else { kind };
          types.iter().any(|candidate| candidate.as_bytes() == kind)
        }
        _ => type_head_verdict(&line[..line.len().min(HEAD_BYTES)], types) != Some(false),
      };
      if !wanted {
        continue;
      }
      let Some(event) = checkpoint_line(line, &keys) else { continue };
      if !has_type(&event, types) || !filter(&event) {
        continue;
      }
      // A `user` line with no text is a short one here, so only the files hold what the caller accepted.
      if event.get("type").and_then(CompactValue::as_str) == Some(USER)
        && !is_real_user_message(&event)
      {
        return Ok(None);
      }
      events.push(event);
    }
    if !with_live {
      return Ok(Some(events));
    }
    // The log's lines past the checkpoint.
    for line in file[checkpoint.log.offset as usize..].split(|byte| *byte == b'\n') {
      if type_head_verdict(&line[..line.len().min(HEAD_BYTES)], types) == Some(false) {
        continue;
      }
      if let Some(event) = ndjson::parse_line_compact(line)
        && has_type(&event, types)
        && filter(&event)
      {
        events.push(event);
      }
    }
    Ok(Some(events))
  }

  /// The events of `types` in the first `archived` archived events and the live log, or `None` when the checkpoint
  /// cannot answer: it keeps one of `types` in short form, no valid checkpoint covers this history, or the cache holds
  /// all that the read needs. `captured` is the history that [`Store::capture_typed`] took.
  pub(crate) fn typed_history_from_checkpoint(
    &self,
    session_id: &str,
    captured: &TypedCapture,
    types: &[&str],
  ) -> StoreResult<Option<ChatEventHistory>> {
    let (cached, archived) = (captured.cached.as_ref(), captured.archive_offset);
    if !self.use_checkpoint_typed_reads
      || (cached.is_some() && archived == 0)
      || types.iter().any(|kind| *kind == USER || CHAT_CONTENT_TYPES.contains(kind))
    {
      return Ok(None);
    }
    // The event lines answer the read. The facts line beside them is left unparsed: its parse grows
    // with the history.
    let Some(bytes) = self.checkpoint_bytes(session_id) else { return Ok(None) };
    let Some((checkpoint, _, lines)) = FactCheckpoint::sections(&bytes) else { return Ok(None) };
    let file = captured.log.as_deref().unwrap_or(&[]);
    if !checkpoint.covers(file, archived, &self.archive_marks(session_id)?) {
      return Ok(None);
    }
    let lines = &bytes[lines];
    let mut old = Vec::new();
    let (_, live_start) = scan_typed_lines(lines, types, archived, &mut old);
    let live: Vec<SharedChatEvent> = match cached {
      Some(cached) => {
        cached.iter().filter(|event| has_type(event, types)).map(Arc::clone).collect()
      }
      None => {
        let mut live = Vec::new();
        let tail = &file[checkpoint.log.offset as usize..];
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
