//! The rows `session find` prints: the search's matches, one line of text each. The search owns the matching.

use std::collections::BTreeSet;
use std::fmt::Display;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use charliebot_store::chat_events::lines_from_reader;
use charliebot_store::metadata::SessionMetadata;
use charliebot_store::{Store, StoreResult};
use serde_json::Value;

use crate::api::ChatLeftOut;
use crate::search::{
  self, SEARCH_RESULT_LIMIT, Scope, SearchRun, goals, holds, name_and_goal_group, shared_memos,
};

/// The rows each phase answers with. `session find` prints every one, so both together bound its output.
const FIND_TITLE_ROWS: usize = 30;
const FIND_CHAT_ROWS: usize = 10;
/// The characters one row's line holds, and how many of them lead up to the match.
const LINE_CHARS: usize = 120;
const LINE_LEAD_CHARS: usize = 40;

pub(crate) struct FindRow {
  pub meta: Arc<SessionMetadata>,
  pub text: String,
}

pub(crate) struct FindRows {
  pub rows: Vec<FindRow>,
  pub total: usize,
  pub more: bool,
  pub left_out: Option<ChatLeftOut>,
}

/// The sessions directories whose chat files a `session find` search is reading now.
static CHAT_READING: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

/// The one chat-text search of a store that may read, held while it reads.
struct ChatReader(PathBuf);

impl ChatReader {
  /// `None` while another search of this sessions directory reads.
  fn claim(sessions_dir: PathBuf) -> Option<Self> {
    let mut reading = CHAT_READING.lock().unwrap_or_else(PoisonError::into_inner);
    reading.insert(sessions_dir.clone()).then(|| Self(sessions_dir))
  }
}

impl Drop for ChatReader {
  fn drop(&mut self) {
    CHAT_READING.lock().unwrap_or_else(PoisonError::into_inner).remove(&self.0);
  }
}

/// The sessions whose name or goal holds `query`, archived ones included. It reads no chat file.
pub(crate) fn find_names_and_goals(store: &Store, query: &str) -> StoreResult<FindRows> {
  let needle = query.to_lowercase();
  let found = name_and_goal_rows(store, &needle)?;
  let rows = found
    .iter()
    .take(FIND_TITLE_ROWS)
    .map(|meta| {
      let meta = Arc::clone(meta);
      let goal = goals(&meta)
        .find(|goal| holds(goal, &needle))
        .or_else(|| goals(&meta).next())
        .unwrap_or_default();
      let text = one_line(&goal, &needle);
      FindRow { meta, text }
    })
    .collect();
  Ok(FindRows { rows, total: found.len(), more: false, left_out: None })
}

/// The name and goal matches of `needle`, which is lowercase already: every name match, then every goal-only match.
fn name_and_goal_rows(store: &Store, needle: &str) -> StoreResult<Vec<Arc<SessionMetadata>>> {
  let sessions_dir = store.config().sessions_dir();
  let (all, _) = store.load_session_metas_snapshot_versioned(None)?;
  let work = shared_memos().lock().expect("session search memo mutex is not poisoned").corpus_work(
    &all,
    &sessions_dir,
    store,
  );
  let rows = name_and_goal_group(&all, &work.lowered_names, &work.lowered_goals, needle);
  Ok(rows.into_iter().map(|row| Arc::clone(&all[row])).collect())
}

/// The sessions that only their chat text matches, in the sidebar sweep's scope and order.
///
/// One such search reads at a time. A second one answers at once, with no rows.
pub(crate) fn find_chat_text(
  store: &Store,
  query: &str,
  run: &Arc<SearchRun>,
) -> StoreResult<FindRows> {
  let Some(_reader) = ChatReader::claim(store.config().sessions_dir()) else {
    let left_out = Some(ChatLeftOut::Busy);
    return Ok(FindRows { rows: Vec::new(), total: 0, more: false, left_out });
  };
  let needle = query.to_lowercase();
  let answer =
    search::search_scoped(store, query, shared_memos(), SEARCH_RESULT_LIMIT, Scope::Find, run)?;
  let left_out = answer
    .partial
    .map(|coverage| ChatLeftOut::TimeLimit { searched: coverage.searched, total: coverage.total });
  let found = answer.rows;
  let total = found.len();
  let rows = found
    .into_iter()
    .take(FIND_CHAT_ROWS)
    .map(|meta| {
      let text = chat_line(store, &meta.id, &needle, run);
      FindRow { meta, text }
    })
    .collect();
  Ok(FindRows { rows, total, more: total == SEARCH_RESULT_LIMIT, left_out })
}

/// The text around the first match in a session's chat file, or nothing when the file cannot be read or the run stops.
fn chat_line(store: &Store, session_id: &str, needle: &str, run: &Arc<SearchRun>) -> String {
  let failed = |error: &dyn Display| {
    tracing::debug!(session_id, %error, "find_read_failed");
    String::new()
  };
  let path = store.chat_events_path(session_id);
  let reader = match run.line_reader(&path) {
    Ok(reader) => reader,
    Err(_) if run.has_stopped() => return String::new(),
    Err(error) => return failed(&error),
  };
  for line in lines_from_reader(&path, reader) {
    let line = match line {
      Ok(line) => line,
      Err(_) if run.has_stopped() => break,
      Err(error) => return failed(&error),
    };
    if !holds(&line.text, needle) {
      continue;
    }
    // The text of the event's own string that holds the match; a match across the encoded form shows the raw line.
    let value = line.decode().ok();
    let text = value.as_ref().and_then(|value| matching_string(value, needle));
    return one_line(text.unwrap_or(&line.text), needle);
  }
  String::new()
}

fn matching_string<'a>(value: &'a Value, needle: &str) -> Option<&'a str> {
  match value {
    Value::String(text) => holds(text, needle).then_some(text.as_str()),
    Value::Array(items) => items.iter().find_map(|item| matching_string(item, needle)),
    Value::Object(fields) => fields.values().find_map(|item| matching_string(item, needle)),
    Value::Null | Value::Bool(_) | Value::Number(_) => None,
  }
}

/// `text` as one line of at most [`LINE_CHARS`] characters, around the first match of `needle` when it has one.
fn one_line(text: &str, needle: &str) -> String {
  let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
  let lowered = flat.to_lowercase();
  let at = lowered.find(needle).map_or(0, |byte| lowered[..byte].chars().count());
  let start =
    if at + needle.chars().count() <= LINE_CHARS { 0 } else { at - LINE_LEAD_CHARS.min(at) };
  let mut line: String = flat.chars().skip(start).take(LINE_CHARS).collect();
  if start > 0 {
    line.insert_str(0, "...");
  }
  if flat.chars().count() > start + LINE_CHARS {
    line.push_str("...");
  }
  line
}
