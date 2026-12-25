//! `GET /api/artifacts/page-answers?page=<page path>`: the last answer the user sent for each question of an artifact
//! page, so a page opened again shows it. The record is the comment tray's messages in the chat logs of every session,
//! because the session that received an answer need not be the page's owner. A message older than the page file's last
//! change answered another version of the page and counts for nothing.
//!
//! The server serves the page without this read, and the page asks for its answers afterwards. An in-memory index
//! holds the page answers of each log read so far and reads only what a log gained since. A log that was last written
//! before the page is never opened.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use anyhow::Context;
use axum::Router;
use axum::extract::{RawQuery, State};
use axum::response::Response;
use charliebot_compat::urlquote::query_value;
use charliebot_compat::{file_urls, responses, routing};
use charliebot_core::{event_types, page_answer_message, paths};
use charliebot_services::FeatureContext;
use charliebot_store::chat_events;
use http::StatusCode;
use jiff::Timestamp;
use memchr::memmem;
use serde_json::{Value, json};

use crate::artifact_view::artifact_session_id;

pub(crate) const PAGE_ANSWERS_PATH: &str = "/api/artifacts/page-answers";
/// The threads that read the logs a lookup has not read yet. The first lookup after a start reads the most.
const READ_THREADS: usize = 4;

/// The option picks of one stored message.
struct Message {
  page: PathBuf,
  at: Timestamp,
  /// Each question's reference, `Q<n>`, with the answer sent for it.
  picks: Vec<(String, String)>,
}

/// What the index holds of one log: the messages of its complete lines up to `consumed`.
#[derive(Default)]
struct Log {
  inode: u64,
  consumed: u64,
  messages: Vec<Message>,
}

#[derive(Default)]
pub(crate) struct PageAnswers {
  logs: Mutex<HashMap<PathBuf, Log>>,
}

impl PageAnswers {
  /// The last answer to each question of `page` among the messages sent since the page file last changed.
  fn last_answers(
    &self,
    sessions_dir: &Path,
    page: &Path,
  ) -> anyhow::Result<BTreeMap<String, String>> {
    let changed = fs::metadata(page)
      .and_then(|metadata| metadata.modified())
      .with_context(|| format!("could not stat {}", page.display()))?;
    let logs = logs_written_since(sessions_dir, changed)?;
    let changed = Timestamp::try_from(changed).context("the page's change time is out of range")?;
    let mut index = self.logs.lock().expect("page answers mutex is not poisoned");
    let mut behind = Vec::new();
    for (path, inode, len) in &logs {
      let mut log = index.remove(path).unwrap_or_default();
      // A replaced or shortened file is another file: it is read again from its start.
      if log.inode != *inode || log.consumed > *len {
        log = Log { inode: *inode, ..Log::default() };
      }
      behind.push((path.clone(), log, *len));
    }
    read_behind(&mut behind)?;
    let mut last: BTreeMap<&str, (Timestamp, &str)> = BTreeMap::new();
    for (path, log, _) in behind {
      index.insert(path, log);
    }
    for (path, ..) in &logs {
      for message in &index[path].messages {
        if message.page != page || message.at < changed {
          continue;
        }
        for (question, answer) in &message.picks {
          if last.get(question.as_str()).is_none_or(|(at, _)| *at <= message.at) {
            last.insert(question, (message.at, answer));
          }
        }
      }
    }
    Ok(last.into_iter().map(|(question, (_, answer))| (question.into(), answer.into())).collect())
  }
}

/// The chat event logs of every session that were written at or after `since`, with their inode and length.
fn logs_written_since(
  sessions_dir: &Path,
  since: SystemTime,
) -> anyhow::Result<Vec<(PathBuf, u64, u64)>> {
  let mut logs = Vec::new();
  for entry in fs::read_dir(sessions_dir)
    .with_context(|| format!("could not list {}", sessions_dir.display()))?
  {
    let session_dir = entry?.path();
    for path in chat_events::session_log_paths(&session_dir)
      .with_context(|| format!("could not list the logs of {}", session_dir.display()))?
    {
      let metadata =
        fs::metadata(&path).with_context(|| format!("could not stat {}", path.display()))?;
      if metadata.modified()? >= since {
        logs.push((path, metadata.ino(), metadata.len()));
      }
    }
  }
  Ok(logs)
}

/// Reads each log that is longer than what the index holds of it.
fn read_behind(logs: &mut [(PathBuf, Log, u64)]) -> anyhow::Result<()> {
  let mut behind: Vec<_> = logs.iter_mut().filter(|(_, log, len)| log.consumed < *len).collect();
  if behind.is_empty() {
    return Ok(());
  }
  let share = behind.len().div_ceil(READ_THREADS);
  std::thread::scope(|scope| {
    let readers: Vec<_> = behind
      .chunks_mut(share)
      .map(|chunk| {
        scope.spawn(move || chunk.iter_mut().try_for_each(|(path, log, _)| read_on(path, log)))
      })
      .collect();
    readers.into_iter().try_for_each(|reader| reader.join().expect("a log reader does not panic"))
  })
}

/// Adds the page answers of the complete lines after `log.consumed`. A line still being written stays unread.
fn read_on(path: &Path, log: &mut Log) -> anyhow::Result<()> {
  let mut file = File::open(path).with_context(|| format!("could not open {}", path.display()))?;
  file.seek(SeekFrom::Start(log.consumed))?;
  let mut reader = BufReader::with_capacity(1 << 20, file);
  let header = memmem::Finder::new(page_answer_message::HEADER_PREFIX);
  let mut line = Vec::new();
  loop {
    line.clear();
    let read = reader
      .read_until(b'\n', &mut line)
      .with_context(|| format!("could not read {}", path.display()))?;
    if line.last() != Some(&b'\n') {
      return Ok(());
    }
    log.consumed += read as u64;
    if header.find(&line).is_none() {
      continue;
    }
    match chat_events::decode_line(&line) {
      Ok(event) => log.messages.extend(message_of(&event)),
      Err(error) => {
        tracing::warn!(path = %path.display(), %error, "page_answers_line_unreadable")
      }
    }
  }
}

/// The page answer that `event` is, when it is the user's own comment message with an option pick.
fn message_of(event: &Value) -> Option<Message> {
  let content = event_types::operator_message_text(event)?;
  let link = page_answer_message::page(content)?;
  let page = paths::realpath(&file_urls::host_file(Some(link)).ok()??);
  let at = event.get("timestamp")?.as_str()?.parse().ok()?;
  let picks: Vec<_> = page_answer_message::entries(content)
    .into_iter()
    .filter(|entry| {
      entry
        .reference
        .strip_prefix('Q')
        .is_some_and(|number| !number.is_empty() && !number.contains(char::is_whitespace))
    })
    .map(|entry| (entry.reference, entry.answer))
    .collect();
  (!picks.is_empty()).then_some(Message { page, at, picks })
}

#[derive(Clone)]
struct Routes {
  features: Arc<FeatureContext>,
  answers: Arc<PageAnswers>,
}

pub(crate) fn routes(features: &Arc<FeatureContext>, answers: &Arc<PageAnswers>) -> Router {
  let state = Routes { features: Arc::clone(features), answers: Arc::clone(answers) };
  Router::new().route(PAGE_ANSWERS_PATH, routing::get_only(page_answers)).with_state(state)
}

/// `{"answers": {"Q<n>": "<answer>"}}`. A page that is not a session artifact page is refused.
async fn page_answers(State(state): State<Routes>, RawQuery(query): RawQuery) -> Response {
  let link = query.as_deref().and_then(|query| query_value(query, "page"));
  let config = match state.features.config.get() {
    Ok(config) => config,
    Err(error) => {
      return responses::internal_error(responses::CONFIG_ERROR_CLASS, error.to_string());
    }
  };
  let sessions_dir = config.sessions_dir();
  let read = tokio::task::spawn_blocking(move || {
    let Ok(Some(path)) = file_urls::host_file(link.as_deref()) else { return Ok(None) };
    let page = paths::realpath(&path);
    if artifact_session_id(&sessions_dir, &page).is_none() || !page.is_file() {
      return Ok(None);
    }
    state.answers.last_answers(&sessions_dir, &page).map(Some)
  })
  .await
  .map_err(anyhow::Error::from)
  .and_then(|read| read);
  match read {
    Ok(Some(answers)) => responses::json(StatusCode::OK, &json!({ "answers": answers })),
    Ok(None) => responses::http_exception_with_detail(
      StatusCode::BAD_REQUEST,
      "page is not a session artifact page",
    ),
    Err(error) => responses::internal_error("OSError", format!("{error:#}")),
  }
}

#[cfg(test)]
#[path = "page_answers_tests.rs"]
mod tests;
