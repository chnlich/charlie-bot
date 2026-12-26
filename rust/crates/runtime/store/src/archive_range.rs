//! A bounded archive range read from the newest archived event backwards.
//!
//! A session's archives reach gigabytes, and a page asks for events near their end. The archives hold exactly the
//! `archive_offset` events before the live log, so an event's place follows from the files after it alone. The read
//! therefore opens the newest file first, finds line starts from its end back to the range, and parses the range's
//! lines. Files and lines older than the range are never read.

use std::fs::File;
use std::io::ErrorKind;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::Arc;

use crate::archive_tail::ArchiveTail;
use crate::event_types::SharedChatEvent;
use crate::lock::lock;
use crate::read_memos::stamped_signature_of;
use crate::{Store, StoreResult, ndjson, path_error};

impl Store {
  /// The events at archived indices `[start, end)`, of the `archived` events the session's archives hold.
  pub(crate) fn load_archive_range_from_newest(
    &self,
    session_id: &str,
    start: usize,
    end: usize,
    archived: usize,
  ) -> StoreResult<Vec<SharedChatEvent>> {
    let mut newest_first = Vec::new();
    // The index after the newest event of the file in hand.
    let mut after = archived;
    for path in self.archive_paths(session_id)?.iter().rev() {
      if after <= start {
        break;
      }
      // The events of this file that the range and the events after it take, counted from the file's end.
      let want = after - start;
      let skip = after.saturating_sub(end);
      let held = self.archive_file_tail(path, skip, want, &mut newest_first)?;
      if held >= want {
        break;
      }
      after -= held;
    }
    newest_first.reverse();
    Ok(newest_first)
  }

  /// Push this file's events from the `skip`th newest up to the `want`th newest onto `out`, newest first, and return
  /// how many events the walk found: `want` or more, or the file's whole count.
  fn archive_file_tail(
    &self,
    path: &Path,
    skip: usize,
    want: usize,
    out: &mut Vec<SharedChatEvent>,
  ) -> StoreResult<usize> {
    let stamp = match stamped_signature_of(path) {
      Ok(stamp) => stamp,
      Err(error) if error.kind() == ErrorKind::NotFound => return Ok(0),
      Err(error) => return Err(path_error(path, error)),
    };
    let key = path.to_path_buf();
    let (parsed, tail) = {
      let mut caches = lock(&self.event_read_caches, "event read cache mutex");
      (
        caches.archive_events.fresh(&key, stamp.signature),
        caches.archive_tails.fresh(&key, stamp.signature),
      )
    };
    if let Some(events) = parsed {
      out.extend(events.iter().rev().take(want).skip(skip).cloned());
      return Ok(events.len());
    }
    let file = File::open(path).map_err(|error| path_error(path, error))?;
    let mut tail = tail
      .unwrap_or_else(|| Arc::new(ArchiveTail { lines: Vec::new(), floor: stamp.signature.size }));
    if tail.lines.len() < want && tail.floor > 0 {
      charliebot_core::read_tally::note(path);
      Arc::make_mut(&mut tail).extend(&file, want, path)?;
      lock(&self.event_read_caches, "event read cache mutex").archive_tails.record_settled(
        key,
        stamp,
        Arc::clone(&tail),
      );
    }
    let found = tail.lines.len();
    if let Some(lines) = tail.lines.get(skip..want.min(found))
      && let (Some(&(newest, newest_len)), Some(&(oldest, _))) = (lines.first(), lines.last())
    {
      let mut bytes = vec![0; (newest + newest_len - oldest) as usize];
      file.read_exact_at(&mut bytes, oldest).map_err(|error| path_error(path, error))?;
      // The recycle archives only lines that parse, so a line and an event take the same place.
      out.extend(lines.iter().filter_map(|&(line, len)| {
        let at = (line - oldest) as usize;
        ndjson::parse_line_compact(&bytes[at..at + len as usize]).map(Arc::new)
      }));
    }
    Ok(found)
  }
}
