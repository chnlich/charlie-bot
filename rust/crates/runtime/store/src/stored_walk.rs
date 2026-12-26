//! The bounded walk over a session's stored events, which the listener's turn rule reads.
//!
//! A walk visits the live log newest first and then each archive file, newest first. It parses only the lines that
//! contain the caller's needle, holds one parsed event at a time, and stops when the visitor returns a value. Nothing
//! is cached, so a walk leaves no memory behind. The session's event-cache entry lock is held only to read the live
//! log's identity, never across the walk, so a walk does not stall other reads of the session.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::atomic::Ordering;

use memchr::memmem;

use crate::events::{ChatEvent, FileIdentity, ReverseFactLines};
use crate::file_scan::open_fact_file;
use crate::lock::lock;
use crate::{Store, StoreResult, ndjson};

impl Store {
  /// Visit the session's stored events newest first, until `visit` returns a value, and return that value. The live log
  /// is walked first, then each archive file, newest first. Only the lines that contain `needle` are parsed, so the
  /// caller names bytes that every event it wants holds; an event that `visit` does not keep is dropped at once.
  pub fn visit_stored_events_from_end<T>(
    &self,
    session_id: &str,
    needle: &[u8],
    mut visit: impl FnMut(ChatEvent) -> Option<T>,
  ) -> StoreResult<Option<T>> {
    let live_path = self.chat_events_path(session_id);
    let live_end = {
      let cache_entry = self.events_cache_entry(session_id);
      let _guard = lock(&cache_entry, "session event cache mutex");
      FileIdentity::read(&live_path)?.map_or(0, |identity| identity.size())
    };
    if let Some(value) = self.visit_lines_containing(&live_path, live_end, needle, &mut visit)? {
      return Ok(Some(value));
    }
    let archives = self.archive_paths(session_id)?;
    let newest_first = archives.iter().rev();
    for archive in newest_first {
      let len = match fs::metadata(archive) {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == ErrorKind::NotFound => continue,
        Err(error) => return Err(crate::path_error(archive, error)),
      };
      if let Some(value) = self.visit_lines_containing(archive, len, needle, &mut visit)? {
        return Ok(Some(value));
      }
    }
    Ok(None)
  }

  /// Visit the lines of one NDJSON file from byte `end` back to its start, newest first, parsing a line only when it
  /// contains `needle`.
  pub(crate) fn visit_lines_containing<T>(
    &self,
    path: &Path,
    end: u64,
    needle: &[u8],
    visit: &mut impl FnMut(ChatEvent) -> Option<T>,
  ) -> StoreResult<Option<T>> {
    let Some(bytes) = open_fact_file(path)? else { return Ok(None) };
    Ok(self.visit_byte_lines_containing(&bytes, 0, end, needle, visit))
  }

  /// [`Store::visit_lines_containing`] over the bytes of an open file, from `end` back to `floor`, which is 0 or the
  /// byte after a newline.
  pub(crate) fn visit_byte_lines_containing<T>(
    &self,
    bytes: &[u8],
    floor: u64,
    end: u64,
    needle: &[u8],
    visit: &mut impl FnMut(ChatEvent) -> Option<T>,
  ) -> Option<T> {
    let mut lines = ReverseFactLines::new(bytes, floor, end);
    while let Some(line) = lines.next_line() {
      if memmem::find(line, needle).is_none() {
        continue;
      }
      let Some(event) = ndjson::parse_line_compact(line) else { continue };
      self.history_work.stored_events_parsed.fetch_add(1, Ordering::Relaxed);
      if let Some(value) = visit(event) {
        return Some(value);
      }
    }
    None
  }
}
