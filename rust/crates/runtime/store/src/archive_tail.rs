//! The event lines of an archive file found by walking back from its end, which [`crate::archive_range`] reads from.

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;

use crate::{StoreResult, path_error};

/// The bytes one backwards step reads.
const STEP_BYTES: u64 = 512 * 1024;

/// The event lines of one archive file found so far, walking back from its end.
#[derive(Clone, Default)]
pub(crate) struct ArchiveTail {
  /// The byte span of each line that is not blank, newest first.
  pub(crate) lines: Vec<(u64, u64)>,
  /// The bytes before this offset are not walked yet. It starts a line, or the file's end.
  pub(crate) floor: u64,
}

impl ArchiveTail {
  /// Walk back until `want` lines are known or the file's head is reached.
  pub(crate) fn extend(&mut self, file: &File, want: usize, path: &Path) -> StoreResult<()> {
    let mut step = STEP_BYTES;
    while self.lines.len() < want && self.floor > 0 {
      let start = self.floor.saturating_sub(step);
      let mut bytes = vec![0; (self.floor - start) as usize];
      file.read_exact_at(&mut bytes, start).map_err(|error| path_error(path, error))?;
      // Unless the window starts the file, its first segment may begin inside a line and waits for the next step.
      let first = if start == 0 {
        0
      } else {
        match memchr::memchr(b'\n', &bytes) {
          Some(newline) if newline + 1 < bytes.len() => newline + 1,
          // One line fills the window.
          _ => {
            step *= 2;
            continue;
          }
        }
      };
      let mut end = bytes.len();
      while end > first {
        let content = end - usize::from(bytes[end - 1] == b'\n');
        let line =
          memchr::memrchr(b'\n', &bytes[first..content]).map_or(first, |at| first + at + 1);
        if !bytes[line..content].iter().all(u8::is_ascii_whitespace) {
          self.lines.push((start + line as u64, (content - line) as u64));
        }
        end = line;
      }
      self.floor = start + first as u64;
    }
    Ok(())
  }
}
