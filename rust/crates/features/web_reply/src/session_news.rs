//! The reader that `RuntimeHooks::session_news` holds: the open Waiting on you items (`status::open_items`) and the web
//! replies of every manager session, archived ones included.
//!
//! No index names replies by time, so the reader keeps a byte position in each session's live log and reads only what
//! was appended after it. A log it has not read yet, or one that was rewritten, is read backward from its end until a
//! line older than the asked time. A log unchanged since that time is not read at all. So the first call after a server
//! start costs one stat per manager session and the bytes appended since the asked time.

use std::collections::HashMap;
use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::num::NonZero;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Arc, Mutex};

use charliebot_core::event_types;
use charliebot_services::hooks::SessionNewsFn;
use charliebot_services::session_news::{NewsReply, SessionNews};
use charliebot_store::Store;
use charliebot_store::metadata::{TaskProfile, UtcDateTime};
use serde_json::Value;
use time::OffsetDateTime;

use crate::status::open_items::open_items;

/// The bytes the first backward step reads. A step that holds no line end doubles it.
const BACKWARD_STEP: u64 = 256 * 1024;
/// The most threads that read logs at once.
const READERS: usize = 8;

/// The end of what was read of one log: the file's inode and the byte after its last whole line.
#[derive(Clone, Copy)]
struct Position {
  inode: u64,
  offset: u64,
}

/// What the reader keeps between calls: the positions, and the replies later than `since`.
#[derive(Default)]
struct Kept {
  since: Option<UtcDateTime>,
  positions: HashMap<String, Position>,
  replies: Vec<NewsReply>,
}

/// What one reader thread read: for each log that moved, its session, new position and new replies.
type Moved = anyhow::Result<Vec<(String, Position, Vec<NewsReply>)>>;

/// One manager session as the reply read sees it.
struct Followed {
  session_id: String,
  name: String,
  position: Option<Position>,
}

/// The reader, over its own kept positions.
pub(crate) fn reader() -> SessionNewsFn {
  let kept = Arc::new(Mutex::new(Kept::default()));
  Arc::new(move |features, read_session, since| {
    let kept = Arc::clone(&kept);
    Box::pin(async move {
      // The items come first: a reply posted between the two reads is then in this answer or later than every item.
      let items = open_items(&features, &read_session).await?;
      // A caller that asks for no time gets the items alone, and the kept positions stay as they are.
      let Some(since) = since else { return Ok(SessionNews { items, replies: Vec::new() }) };
      let store = Arc::clone(&features.store);
      let replies = tokio::task::spawn_blocking(move || {
        let mut kept = kept.lock().expect("the news positions are not poisoned");
        read_replies(&store, &mut kept, since)
      })
      .await??;
      Ok(SessionNews { items, replies })
    })
  })
}

fn read_replies(
  store: &Store,
  kept: &mut Kept,
  since: UtcDateTime,
) -> anyhow::Result<Vec<NewsReply>> {
  // An earlier time than the kept one needs lines that were passed over.
  if kept.since.is_some_and(|read| since < read) {
    *kept = Kept::default();
  }
  kept.since = Some(since);
  let (metas, _) = store.load_session_metas_versioned(None)?;
  let followed: Vec<Followed> = metas
    .iter()
    .filter(|meta| meta.profile == TaskProfile::Manager)
    .map(|meta| Followed {
      session_id: meta.id.clone(),
      name: meta.name.clone(),
      position: kept.positions.get(&meta.id).copied(),
    })
    .collect();
  let readers = std::thread::available_parallelism().map_or(1, NonZero::get).min(READERS);
  let per_reader = followed.len().div_ceil(readers).max(1);
  let read: Vec<Moved> = std::thread::scope(|scope| {
    let handles: Vec<_> = followed
      .chunks(per_reader)
      .map(|part| {
        scope.spawn(move || {
          let mut read = Vec::new();
          for session in part {
            let path = store.chat_events_path(&session.session_id);
            if let Some((position, replies)) = read_log(&path, session, since)? {
              read.push((session.session_id.clone(), position, replies));
            }
          }
          Ok(read)
        })
      })
      .collect();
    handles.into_iter().map(|handle| handle.join().expect("a log reader does not panic")).collect()
  });
  for part in read {
    for (session_id, position, replies) in part? {
      kept.positions.insert(session_id, position);
      kept.replies.extend(replies);
    }
  }
  kept.replies.retain(|reply| reply.at > since);
  kept.replies.sort_by(|a, b| (a.at, &a.session_id).cmp(&(b.at, &b.session_id)));
  Ok(kept.replies.clone())
}

/// The replies that `path` gained after the session's kept position, with the new position, or `None` when there is no
/// log or nothing to move.
fn read_log(
  path: &Path,
  session: &Followed,
  since: UtcDateTime,
) -> anyhow::Result<Option<(Position, Vec<NewsReply>)>> {
  let stat = match std::fs::metadata(path) {
    Ok(stat) => stat,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
    Err(error) => return Err(anyhow::anyhow!("stat {}: {error}", path.display())),
  };
  let (inode, size) = (stat.ino(), stat.len());
  let appended_from = session
    .position
    .filter(|position| position.inode == inode && position.offset <= size)
    .map(|position| position.offset);
  if appended_from == Some(size) {
    return Ok(None);
  }
  // A log unchanged since the asked time holds no such reply: its position starts at its end.
  if appended_from.is_none() && UtcDateTime::from(OffsetDateTime::from(stat.modified()?)) < since {
    return Ok(Some((Position { inode, offset: size }, Vec::new())));
  }
  let mut file =
    File::open(path).map_err(|error| anyhow::anyhow!("open {}: {error}", path.display()))?;
  let mut replies = Vec::new();
  let mut take = |lines: &[u8]| {
    for line in lines.split(|byte| *byte == b'\n') {
      if let Some((at, text)) = reply_of(line).filter(|(at, _)| *at > since) {
        replies.push(NewsReply {
          session_id: session.session_id.clone(),
          session_name: session.name.clone(),
          at,
          text,
        });
      }
    }
  };
  let offset = match appended_from {
    Some(from) => {
      let bytes = read_range(&mut file, from, size)?;
      let whole = whole_lines(&bytes);
      take(&bytes[..whole]);
      from + whole as u64
    }
    None => read_back(&mut file, size, since, &mut take)?,
  };
  Ok(Some((Position { inode, offset }, replies)))
}

/// Hands `take` the whole lines at the end of the file, newest block first, until a block starts before `since`.
/// Returns the byte after the file's last whole line.
fn read_back(
  file: &mut File,
  size: u64,
  since: UtcDateTime,
  take: &mut impl FnMut(&[u8]),
) -> anyhow::Result<u64> {
  let mut end = size;
  let mut step = BACKWARD_STEP;
  let mut read_to = None;
  while end > 0 {
    let start = end.saturating_sub(step);
    let bytes = read_range(file, start, end)?;
    // The first line of a block that starts inside the file is cut, so it is left for the next block.
    let from = match start {
      0 => 0,
      _ => match memchr::memchr(b'\n', &bytes) {
        Some(at) => at + 1,
        None => bytes.len(),
      },
    };
    let lines = &bytes[from..];
    let whole = whole_lines(lines);
    if whole == 0 && start > 0 {
      step *= 2;
      continue;
    }
    take(&lines[..whole]);
    read_to.get_or_insert(start + (from + whole) as u64);
    if lines[..whole].split(|byte| *byte == b'\n').find_map(time_of).is_some_and(|at| at < since) {
      break;
    }
    end = start + from as u64;
  }
  Ok(read_to.unwrap_or(0))
}

fn read_range(file: &mut File, from: u64, to: u64) -> anyhow::Result<Vec<u8>> {
  let mut bytes = vec![0; usize::try_from(to - from)?];
  file.seek(SeekFrom::Start(from))?;
  file.read_exact(&mut bytes)?;
  Ok(bytes)
}

/// The length of `bytes` up to and including its last line end.
fn whole_lines(bytes: &[u8]) -> usize {
  memchr::memrchr(b'\n', bytes).map_or(0, |at| at + 1)
}

/// The time an event line carries. A line that is no event, or carries none, gives `None`.
fn time_of(line: &[u8]) -> Option<UtcDateTime> {
  let event: Value = serde_json::from_slice(line).ok()?;
  UtcDateTime::parse(event["timestamp"].as_str()?).ok()
}

/// The time and the text of a `web_reply` line. Only a line that names the type is parsed.
fn reply_of(line: &[u8]) -> Option<(UtcDateTime, String)> {
  memchr::memmem::find(line, event_types::WEB_REPLY.as_bytes())?;
  let event: Value = serde_json::from_slice(line).ok()?;
  if event["type"] != event_types::WEB_REPLY {
    return None;
  }
  let at = UtcDateTime::parse(event["timestamp"].as_str()?).ok()?;
  Some((at, event["content"].as_str()?.to_string()))
}

#[cfg(test)]
mod tests {
  use std::fs::OpenOptions;
  use std::io::Write;

  use charliebot_services::host_row::{HostLoginRow, RowState};
  use charliebot_store::control_events;
  use serde_json::json;

  use super::*;
  use crate::test_support::{Home, set_login_rows};

  fn store_waiting(home: &Home, session_id: &str, items: &Value) {
    home.seed_manager(session_id, None);
    let store = &home.features.store;
    let path = store.metadata_path(session_id);
    let mut meta: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    meta[event_types::WEB_STATUS] = json!({"waiting": items, "updated_at": "2026-01-01T00:00:00Z"});
    std::fs::write(&path, meta.to_string()).unwrap();
    store.invalidate_cache(session_id);
  }

  fn item(text: &str, link: Option<&str>, kind: &str) -> Value {
    json!({"text": text, "context": null, "link": link, "kind": kind, "since": "2026-01-01T00:00:00Z"})
  }

  async fn read(read: &SessionNewsFn, home: &Home, since: &str) -> SessionNews {
    let since = UtcDateTime::parse(since).unwrap();
    read(Arc::clone(&home.features), "talk".to_string(), Some(since)).await.unwrap()
  }

  #[tokio::test]
  async fn an_answered_item_a_read_item_and_a_finished_login_are_not_open() {
    let home = Home::new();
    let login = |state| HostLoginRow {
      name: "synthetic".to_string(),
      label: "synthetic".to_string(),
      alias: None,
      state,
      detail: String::new(),
      approved_at: None,
      renewal: None,
    };
    set_login_rows(&home.root(), vec![login(RowState::NeedsUser)]);
    store_waiting(
      &home,
      "a",
      &json!([
        item("Pick a layout", None, "takeoff"),
        item("Read the report", None, "read"),
        item("Approve the login", Some("/host-auth#login:synthetic"), "user_action"),
      ]),
    );
    let reader = reader();
    let open = read(&reader, &home, "2026-01-01T00:00:00Z").await.items;
    let texts: Vec<&str> = open.iter().map(|item| item.text.as_str()).collect();
    assert_eq!(texts, ["Pick a layout", "Approve the login"]);

    set_login_rows(&home.root(), vec![login(RowState::Ok)]);
    let event = json!({
      "type": "user",
      "content": "done",
      (event_types::ANSWERED_ITEMS): [open[0].item_id],
    });
    home.append("a", event).await;
    assert_eq!(read(&reader, &home, "2026-01-01T00:00:00Z").await.items, []);

    store_waiting(&home, "b", &json!([item("Pick a color", None, "takeoff")]));
    let before = read(&reader, &home, "2026-01-01T00:00:00Z").await.items[0].item_id.clone();
    store_waiting(&home, "b", &json!([item("Pick a colour", None, "takeoff")]));
    assert_ne!(read(&reader, &home, "2026-01-01T00:00:00Z").await.items[0].item_id, before);
  }

  #[tokio::test]
  async fn replies_are_read_back_to_the_asked_time_and_then_only_what_was_appended() {
    let home = Home::new();
    home.seed_manager("a", None);
    let reply = |at: &str, text: &str| {
      json!({"type": "web_reply", "id": control_events::stable_request_event_id("a", text),
             "content": text, "timestamp": at})
    };
    // A line longer than one backward step sits between the two replies.
    home.append("a", reply("2026-01-01T00:00:00Z", "too old")).await;
    home.append("a", reply("2026-01-03T00:00:00Z", "first")).await;
    let filler = "x".repeat(usize::try_from(BACKWARD_STEP).unwrap() * 3);
    home
      .append(
        "a",
        json!({"type": "tool_result", "content": filler, "timestamp": "2026-01-03T00:00:01Z"}),
      )
      .await;
    home.append("a", reply("2026-01-04T00:00:00Z", "second")).await;
    let reader = reader();
    let texts = |news: SessionNews| news.replies.into_iter().map(|r| r.text).collect::<Vec<_>>();
    assert_eq!(texts(read(&reader, &home, "2026-01-02T00:00:00Z").await), ["first", "second"]);

    // A half-written line is left for the call that finds it whole.
    let path = home.features.store.chat_events_path("a");
    let line = reply("2026-01-05T00:00:00Z", "third").to_string();
    let (head, tail) = line.split_at(line.len() / 2);
    let mut log = OpenOptions::new().append(true).open(path).unwrap();
    log.write_all(head.as_bytes()).unwrap();
    assert_eq!(texts(read(&reader, &home, "2026-01-02T00:00:00Z").await), ["first", "second"]);
    writeln!(log, "{tail}").unwrap();
    assert_eq!(texts(read(&reader, &home, "2026-01-03T12:00:00Z").await), ["second", "third"]);
  }
}
