//! `GET /api/artifacts/page-answers?page=<page path>`: the last answer the user sent for each question of an artifact
//! page, so a page opened again shows it. The record is the comment tray's messages in the chat logs of every session,
//! because the session that received an answer need not be the page's owner. A message older than the page file's last
//! change answered another version of the page and counts for nothing.
//!
//! The server serves the page without this read, and the page asks for its answers afterwards. An
//! in-memory index holds, for each log read so far, the page answers of the part that was needed:
//! the end of the log back to the page's change (`log_back`). A request for an older page reads the
//! missing part before it, and every request reads only the lines a log gained since. A log that
//! was last written before the page is never opened. A walk that would go far back in a live log
//! takes the older lines from the session's fact checkpoint, which keeps every message the user
//! typed in a small part of the log's bytes.
//!
//! A log that vanishes between the listing and its read is left out: a session directory that is still being made
//! is listed under its staging name and then renamed.
//!
//! Each log has its own locks, so a request waits for another request only on a log both still have to read. At most
//! `READ_THREADS` large reads run at a time across requests.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, ErrorKind, Seek, SeekFrom};
use std::ops::Range;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::SystemTime;

use anyhow::Context;
use axum::Router;
use axum::extract::{RawQuery, State};
use axum::response::Response;
use charliebot_compat::urlquote::query_value;
use charliebot_compat::{file_urls, responses, routing};
use charliebot_core::{
  event_types,
  fsutil::{self, FileBytes},
  io_ledger, page_answer_message, paths,
};
use charliebot_services::FeatureContext;
use charliebot_store::{StoreResult, chat_events, layout};
use http::StatusCode;
use jiff::Timestamp;
use memchr::memmem::Finder;
use memchr::{memchr, memrchr};
use serde_json::{Value, json};

use crate::artifact_view::artifact_session_id;
use crate::log_back::{self, Walk};

pub(crate) const PAGE_ANSWERS_PATH: &str = "/api/artifacts/page-answers";
/// The threads that read the logs a lookup has not read yet, and the large reads that run at once.
const READ_THREADS: usize = 4;
/// A read of at most this many bytes takes no turn, so a request with little left to read never queues behind the
/// large reads of another.
const SMALL_READ: u64 = 4 << 20;
/// The bytes a walk reads from a live log's end before it asks for a checkpoint. It takes one whose
/// lines are shorter than the part of the log that they stand in for.
const WALK_BEFORE_CHECKPOINT: u64 = 64 << 10;

/// [`charliebot_store::Store::kept_history`]: the checkpoint of a session id, given the bytes of its
/// live log.
type Checkpoints<'a> = &'a (dyn Fn(&str, &[u8]) -> StoreResult<Option<History>> + Sync);

/// A checkpoint, the range of its event lines and the bytes of the live log they cover.
type History = (FileBytes, Range<usize>, usize);

/// The older part of a log as its session's checkpoint gives it.
struct Kept {
  /// The offset of the line where the walk hands over.
  floor: u64,
  checkpoint: FileBytes,
  /// The range of the event lines in `checkpoint`.
  lines: Range<usize>,
}

/// The option picks of one stored message.
struct Message {
  page: PathBuf,
  at: Timestamp,
  /// Each question's reference, `Q<n>`, with the answer sent for it.
  picks: Vec<(String, String)>,
}

/// What the index holds of one log: the messages of its complete lines from `start` to `consumed`.
struct Log {
  start: u64,
  /// That part holds every answer sent since any time at or after this one.
  since: Timestamp,
  consumed: u64,
  messages: Vec<Message>,
}

/// One log file of the index. `back` is held while the part before `Log::start` is read and `front` while the part
/// after `Log::consumed` is read; `log` itself is locked only to look at it or to add what was read.
#[derive(Default)]
struct Slot {
  inode: u64,
  back: Mutex<()>,
  front: Mutex<()>,
  log: Mutex<Option<Log>>,
}

impl Slot {
  fn log(&self) -> MutexGuard<'_, Option<Log>> {
    self.log.lock().expect("a log's mutex is not poisoned")
  }

  fn is_read(&self, len: u64, changed: Timestamp) -> bool {
    self.log().as_ref().is_some_and(|log| log.since <= changed && log.consumed >= len)
  }
}

/// The turns of the large reads.
struct Turns {
  free: Mutex<usize>,
  freed: Condvar,
}

struct Turn<'a>(&'a Turns);

impl Default for Turns {
  fn default() -> Self {
    Self { free: Mutex::new(READ_THREADS), freed: Condvar::new() }
  }
}

impl Turns {
  /// A turn for a read of up to `bytes`; a small read needs none.
  fn take(&self, bytes: u64) -> Option<Turn<'_>> {
    (bytes > SMALL_READ).then(|| {
      let free = self.free.lock().expect("the turns mutex is not poisoned");
      let mut free =
        self.freed.wait_while(free, |free| *free == 0).expect("the turns mutex is not poisoned");
      *free -= 1;
      Turn(self)
    })
  }
}

impl Drop for Turn<'_> {
  fn drop(&mut self) {
    *self.0.free.lock().expect("the turns mutex is not poisoned") += 1;
    self.0.freed.notify_one();
  }
}

#[derive(Default)]
pub(crate) struct PageAnswers {
  logs: Mutex<HashMap<PathBuf, Arc<Slot>>>,
  turns: Turns,
  /// The bytes read from all logs.
  #[cfg(test)]
  bytes_read: AtomicU64,
}

impl PageAnswers {
  /// The last answer to each question of `page` among the messages sent since the page file last changed.
  fn last_answers(
    &self,
    checkpoints: Checkpoints<'_>,
    sessions_dir: &Path,
    page: &Path,
  ) -> anyhow::Result<BTreeMap<String, String>> {
    let changed = fs::metadata(page)
      .and_then(|metadata| metadata.modified())
      .with_context(|| format!("could not stat {}", page.display()))?;
    let logs = logs_written_since(sessions_dir, changed)?;
    let changed = Timestamp::try_from(changed).context("the page's change time is out of range")?;
    let mut slots: Vec<_> = {
      let mut index = self.logs.lock().expect("page answers mutex is not poisoned");
      logs
        .into_iter()
        .map(|(path, inode, len)| {
          let slot = index.entry(path.clone()).or_default();
          // A replaced or shortened file is another file: it is read again.
          let shortened = slot.log().as_ref().is_some_and(|log| log.consumed > len)
            // Another request may have read past this listing's length; only the file's length now tells.
            && fs::metadata(&path)
              .is_ok_and(|now| slot.log().as_ref().is_some_and(|log| log.consumed > now.len()));
          if slot.inode != inode || shortened {
            *slot = Arc::new(Slot { inode, ..Slot::default() });
          }
          (path, Arc::clone(slot), len)
        })
        .collect()
    };
    self.read_behind(checkpoints, &mut slots, changed)?;
    let mut last: BTreeMap<String, (Timestamp, String)> = BTreeMap::new();
    for (_, slot, _) in &slots {
      let log = slot.log();
      for message in log.iter().flat_map(|log| &log.messages) {
        if message.page != page || message.at < changed {
          continue;
        }
        for (question, answer) in &message.picks {
          if last.get(question).is_none_or(|(at, _)| *at <= message.at) {
            last.insert(question.clone(), (message.at, answer.clone()));
          }
        }
      }
    }
    Ok(last.into_iter().map(|(question, (_, answer))| (question, answer)).collect())
  }

  /// Reads each log of which the index does not hold everything up to its length and back to `changed`.
  fn read_behind(
    &self,
    checkpoints: Checkpoints<'_>,
    slots: &mut [(PathBuf, Arc<Slot>, u64)],
    changed: Timestamp,
  ) -> anyhow::Result<()> {
    let mut behind: Vec<_> =
      slots.iter_mut().filter(|(_, slot, len)| !slot.is_read(*len, changed)).collect();
    if behind.is_empty() {
      return Ok(());
    }
    let share = behind.len().div_ceil(READ_THREADS);
    let category = io_ledger::current();
    std::thread::scope(|scope| {
      let readers: Vec<_> = behind
        .chunks_mut(share)
        .map(|chunk| {
          scope.spawn(move || {
            io_ledger::inherit(category, || {
              chunk.iter_mut().try_for_each(|(path, slot, len)| {
                if !self.read_back(checkpoints, path, slot, *len, changed)?
                  || !self.read_on(path, slot, *len)?
                {
                  // Drop cached answers for this request without disturbing concurrent readers.
                  *slot = Arc::default();
                }
                Ok(())
              })
            })
          })
        })
        .collect();
      readers.into_iter().try_for_each(|reader| reader.join().expect("a log reader does not panic"))
    })
  }

  /// Reads the part of a log that answers since `changed` need and the index does not hold yet, from its end on the
  /// first read and from the start of the held part after that. False when the log has vanished.
  fn read_back(
    &self,
    checkpoints: Checkpoints<'_>,
    path: &Path,
    slot: &Slot,
    len: u64,
    changed: Timestamp,
  ) -> anyhow::Result<bool> {
    let covered = || slot.log().as_ref().map(|log| (log.since <= changed, log.start));
    if covered().is_some_and(|(covered, _)| covered) {
      return Ok(true);
    }
    let _back = slot.back.lock().expect("a log's mutex is not poisoned");
    let end = match covered() {
      Some((true, _)) => return Ok(true),
      Some((false, start)) => start,
      None => len,
    };
    let _turn = self.turns.take(end);
    let Some(file) = open_log(path)? else { return Ok(false) };
    let header = Finder::new(page_answer_message::HEADER_PREFIX);
    let mut messages = Vec::new();
    let pause = end.saturating_sub(WALK_BEFORE_CHECKPOINT);
    let mut kept = None;
    let floor_of = || {
      kept = kept_of(checkpoints, path, pause)?;
      Ok(kept.as_ref().map_or(0, |kept| kept.floor))
    };
    let Walk { mut start, end, since, read } =
      log_back::walk_back(&file, end, changed, pause, floor_of, |line| {
        messages.extend(message_in(path, &header, line));
      })
      .with_context(|| format!("could not read {}", path.display()))?;
    self.count_read(read);
    messages.reverse();
    if let Some(kept) = kept
      && start == kept.floor
      && since == Timestamp::MIN
    {
      let lines = &kept.checkpoint[kept.lines];
      let mut older = messages_in(path, &header, lines);
      older.append(&mut messages);
      messages = older;
      start = 0;
      self.count_read(lines.len() as u64);
    }
    let mut held = slot.log();
    match held.as_mut() {
      Some(log) => {
        messages.append(&mut log.messages);
        (log.start, log.since, log.messages) = (start, since, messages);
      }
      None => *held = Some(Log { start, since, consumed: end, messages }),
    }
    Ok(true)
  }

  /// Adds the page answers of the complete lines after the held part. A line still being written stays unread.
  fn read_on(&self, path: &Path, slot: &Slot, len: u64) -> anyhow::Result<bool> {
    let _front = slot.front.lock().expect("a log's mutex is not poisoned");
    let mut consumed = slot.log().as_ref().expect("the log was read back first").consumed;
    if consumed >= len {
      return Ok(true);
    }
    let _turn = self.turns.take(len - consumed);
    let Some(mut file) = open_log(path)? else { return Ok(false) };
    file.seek(SeekFrom::Start(consumed))?;
    let mut reader = BufReader::with_capacity(1 << 20, file);
    let header = Finder::new(page_answer_message::HEADER_PREFIX);
    let mut messages = Vec::new();
    let mut line = Vec::new();
    loop {
      line.clear();
      let read = reader
        .read_until(b'\n', &mut line)
        .with_context(|| format!("could not read {}", path.display()))?;
      self.count_read(read as u64);
      if line.last() != Some(&b'\n') {
        break;
      }
      consumed += read as u64;
      messages.extend(message_in(path, &header, &line));
    }
    let mut held = slot.log();
    let log = held.as_mut().expect("the log was read back first");
    log.consumed = consumed;
    log.messages.append(&mut messages);
    Ok(true)
  }

  fn count_read(&self, _bytes: u64) {
    #[cfg(test)]
    self.bytes_read.fetch_add(_bytes, Ordering::Relaxed);
  }
}

/// The log opened for reading, or `None` when it has vanished.
fn open_log(path: &Path) -> anyhow::Result<Option<File>> {
  match File::open(path) {
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
    file => file.map(Some).with_context(|| format!("could not open {}", path.display())),
  }
}

/// The checkpoint's stand-in for the older part of the log at `path`, handing over within the part
/// the checkpoint covers and at or before offset `pause`. An archive file has none.
fn kept_of(checkpoints: Checkpoints<'_>, path: &Path, pause: u64) -> anyhow::Result<Option<Kept>> {
  let Some(session_dir) = path.parent().and_then(Path::parent) else { return Ok(None) };
  if layout::chat_events_path(session_dir) != path {
    return Ok(None);
  }
  let Some(session_id) = session_dir.file_name().and_then(|name| name.to_str()) else {
    return Ok(None);
  };
  let live = match fsutil::read_or_map_file(path) {
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
    live => live.with_context(|| format!("could not read {}", path.display()))?,
  };
  let Some(live) = live else { return Ok(None) };
  // The checkpoint only shortens the walk. A session whose lookup fails is walked whole.
  let history = checkpoints(session_id, &live).unwrap_or_else(|error| {
    tracing::warn!(session_id, %error, "page_answers_checkpoint_unusable");
    None
  });
  Ok(history.and_then(|(checkpoint, lines, live_offset)| {
    let limit = live_offset.min(pause as usize).min(live.len());
    let floor = memrchr(b'\n', &live[..limit]).map_or(0, |newline| newline + 1);
    // A checkpoint also holds the archived events, so it can be longer than a short log.
    (lines.len() < floor).then_some(Kept { floor: floor as u64, checkpoint, lines })
  }))
}

/// The page answers that the lines hold, in their order. Only a line that holds the header is
/// decoded.
fn messages_in(path: &Path, header: &Finder<'_>, lines: &[u8]) -> Vec<Message> {
  let mut messages = Vec::new();
  let mut done = 0;
  for at in header.find_iter(lines) {
    if at < done {
      continue;
    }
    let start = memrchr(b'\n', &lines[..at]).map_or(0, |newline| newline + 1);
    done = memchr(b'\n', &lines[at..]).map_or(lines.len(), |newline| at + newline);
    messages.extend(message_in(path, header, &lines[start..done]));
  }
  messages
}

/// The page answers that the log line holds.
fn message_in(path: &Path, header: &Finder<'_>, line: &[u8]) -> Vec<Message> {
  if header.find(line).is_none() {
    return Vec::new();
  }
  match chat_events::decode_line(line) {
    Ok(event) => messages_of(&event),
    Err(error) => {
      tracing::warn!(path = %path.display(), %error, "page_answers_line_unreadable");
      Vec::new()
    }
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
      let metadata = match fs::metadata(&path) {
        Err(error) if error.kind() == ErrorKind::NotFound => continue,
        metadata => metadata.with_context(|| format!("could not stat {}", path.display()))?,
      };
      if metadata.modified()? >= since {
        logs.push((path, metadata.ino(), metadata.len()));
      }
    }
  }
  Ok(logs)
}

/// The page answers of `event`: one per page of the user's own comment message that holds an option pick.
fn messages_of(event: &Value) -> Vec<Message> {
  let Some(content) = event_types::operator_message_text(event) else { return Vec::new() };
  let Some(at) = event.get("timestamp").and_then(Value::as_str).and_then(|at| at.parse().ok())
  else {
    return Vec::new();
  };
  page_answer_message::sections(content)
    .into_iter()
    .filter_map(|(link, entries)| {
      let page = paths::realpath(&file_urls::host_file(Some(link)).ok()??);
      let picks: Vec<_> = entries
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
    })
    .collect()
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
  let store = Arc::clone(&state.features.store);
  let read = tokio::task::spawn_blocking(move || {
    let Ok(Some(path)) = file_urls::host_file(link.as_deref()) else { return Ok(None) };
    let page = paths::realpath(&path);
    if artifact_session_id(&sessions_dir, &page).is_none() || !page.is_file() {
      return Ok(None);
    }
    let checkpoints = |session_id: &str, live: &[u8]| store.kept_history(session_id, live);
    io_ledger::measured("page_answers", || {
      state.answers.last_answers(&checkpoints, &sessions_dir, &page)
    })
    .map(Some)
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
