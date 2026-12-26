//! What a reader keeps of a live log it has read, so that its next read takes the appended bytes alone.
//!
//! The line count of a log and the usage fold both come from the whole log. A session's log reaches hundreds of
//! megabytes, so a second read of it costs seconds once its pages left the page cache. Each reader keeps its result
//! with an [`Anchor`] and reads on from there, whether or not the parsed events are still cached.

use std::fs::{self, File, Metadata};
use std::io::ErrorKind;
use std::path::PathBuf;

use crate::event_types::ChatEvent;
use crate::log_anchor::{Anchor, read_up_to};
use crate::{Store, StoreResult, ndjson, path_error};

/// The bytes one batch of a suffix read takes, before it reaches to the end of its last line.
const BATCH_BYTES: usize = 4 * 1024 * 1024;

/// Where a reader's previous read of a live log ended.
#[derive(Clone, Debug)]
pub struct LiveLogMark(Anchor);

/// One read of a live log from a mark on, handed out in batches of parsed events.
pub struct LiveLogRead {
  /// Whether the read continues the mark. Otherwise it starts at the log's head, and the reader starts over.
  pub resumed: bool,
  file: Option<(File, Metadata)>,
  path: PathBuf,
  position: u64,
  partial: Vec<u8>,
  /// The mark of a log with nothing to read, which stays unopened.
  unchanged: Option<LiveLogMark>,
}

impl LiveLogRead {
  /// The events of the next complete lines, or `None` once the read has passed the last one.
  pub fn next_batch(&mut self) -> StoreResult<Option<Vec<ChatEvent>>> {
    let Some((file, metadata)) = &self.file else { return Ok(None) };
    let mut bytes = std::mem::take(&mut self.partial);
    loop {
      let read_from = self.position + bytes.len() as u64;
      let want = (metadata.len().saturating_sub(read_from) as usize).min(BATCH_BYTES);
      if want == 0 {
        // What is left has no terminator yet.
        self.partial = bytes;
        return Ok(None);
      }
      let held = bytes.len();
      bytes.resize(held + want, 0);
      let read = read_up_to(file, &mut bytes[held..], read_from, &self.path)?;
      bytes.truncate(held + read);
      if read == 0 {
        self.partial = bytes;
        return Ok(None);
      }
      if let Some(last) = memchr::memrchr(b'\n', &bytes) {
        self.partial = bytes.split_off(last + 1);
        self.position += bytes.len() as u64;
        return Ok(Some(
          bytes.split(|byte| *byte == b'\n').filter_map(ndjson::parse_line_compact).collect(),
        ));
      }
    }
  }

  /// The event of a final line that has no terminator. The mark stays before it, so a later read takes it again.
  pub fn unterminated(&self) -> Option<ChatEvent> {
    ndjson::parse_line_compact(&self.partial)
  }

  /// Where a later read continues, after the batches taken so far. `None` when the session has no log.
  pub fn mark(&self) -> StoreResult<Option<LiveLogMark>> {
    let Some((file, metadata)) = &self.file else { return Ok(self.unchanged.clone()) };
    Ok(Anchor::at(file, metadata, self.position, &self.path)?.map(LiveLogMark))
  }
}

impl Store {
  /// Read the session's live log from `mark` on, or whole when the log no longer holds the mark. The parsed-events
  /// cache is neither read nor filled.
  pub fn read_live_log_since(
    &self,
    session_id: &str,
    mark: Option<&LiveLogMark>,
  ) -> StoreResult<LiveLogRead> {
    let path = self.chat_events_path(session_id);
    let unopened = |path, unchanged: Option<LiveLogMark>| LiveLogRead {
      resumed: unchanged.is_some(),
      file: None,
      path,
      position: 0,
      partial: Vec::new(),
      unchanged,
    };
    if let Some(mark) = mark
      && fs::metadata(&path).is_ok_and(|metadata| mark.0.is_whole(&metadata))
    {
      return Ok(unopened(path, Some(mark.clone())));
    }
    let file = match File::open(&path) {
      Ok(file) => file,
      Err(error) if error.kind() == ErrorKind::NotFound => {
        return Ok(unopened(path, None));
      }
      Err(error) => return Err(path_error(&path, error)),
    };
    let metadata = file.metadata().map_err(|error| path_error(&path, error))?;
    let resumed = match mark {
      Some(mark) => mark.0.holds(&file, &metadata, &path)?,
      None => false,
    };
    let position = mark.filter(|_| resumed).map_or(0, |mark| mark.0.end);
    charliebot_core::read_tally::note(&path);
    let file = Some((file, metadata));
    Ok(LiveLogRead { resumed, file, path, position, partial: Vec::new(), unchanged: None })
  }
}
