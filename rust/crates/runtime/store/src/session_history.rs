//! One session's full chat history read from its files: the archived segments in order, then the live log. A caller
//! with no `Store` at hand reads a session this way. A caller that holds a `Store` reads its cached view instead, which
//! `Store::load_all_facts_view_sync` returns.

use std::fs;
use std::path::Path;

use crate::ChatEvent;
use crate::chat_events::is_chat_events_archive;
use crate::error::{StoreError, StoreResult};
use crate::layout;
use crate::ndjson;

/// The events of the session in `session_dir`: its archived segments in file-name order, then its live log. A session
/// with neither has no events.
pub fn read_session_history(session_dir: &Path) -> StoreResult<Vec<ChatEvent>> {
  let archives = layout::archives_dir(session_dir);
  let mut paths = Vec::new();
  match fs::read_dir(&archives) {
    Ok(entries) => {
      for entry in entries {
        let entry = entry.map_err(|error| StoreError::new(format!("{}: {error}", archives.display())))?;
        if is_chat_events_archive(&entry.file_name().to_string_lossy()) {
          paths.push(entry.path());
        }
      }
    }
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
    Err(error) => return Err(StoreError::new(format!("{}: {error}", archives.display()))),
  }
  paths.sort();
  let mut events = Vec::new();
  for path in &paths {
    events.extend(ndjson::read_file_compact(path)?);
  }
  let live = layout::chat_events_path(session_dir);
  if live.is_file() {
    events.extend(ndjson::read_file_compact(&live)?);
  }
  Ok(events)
}
