//! Which of a session's own artifact pages its web replies and web statuses link. The task fold records them in
//! [`TaskFacts::linked_pages`], so the fact checkpoint keeps them, and [`Store::linked_pages`] answers from it.
//! The same links also name the sessions the page search lists: [`Store::artifact_page_sessions`] walks the
//! sessions directory once for the `artifacts` directories, and an appended link marks its session as it lands.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::ErrorKind;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::sync::Arc;

use charliebot_compat::file_urls::{FILE_SERVER_MOUNT, FILE_SERVER_ROOT_URL, percent_decode_lossy};
use charliebot_core::parallel_walk;

use crate::chat_event_type::ChatEventType;
use crate::compact::CompactValue;
use crate::event_types::{ChatEvent, FileIdentity};
use crate::layout;
use crate::lock::lock;
use crate::log_prefix::LogPrefix;
use crate::task_tree_state::{LinkedPagesMemo, NodeFacts, NodeFactsKey};
use crate::{Store, StoreError, StoreResult, ndjson, path_error};

/// The session a fact fold reads: its id, and the decoded link text that precedes the relative path of one of its
/// artifact pages.
pub(crate) struct FoldSession<'a> {
  pub(crate) id: &'a str,
  pub(crate) page_root: String,
}

impl Store {
  /// The page root is absolute also for a store opened on a relative home: links name absolute paths, and the
  /// checkpoint keeps what this root matched.
  pub(crate) fn fold_session<'a>(&self, session_id: &'a str) -> FoldSession<'a> {
    let artifacts = layout::artifacts_dir(&self.session_dir(session_id));
    let artifacts = std::path::absolute(&artifacts).expect("a session directory path is not empty");
    let page_root = format!("{FILE_SERVER_MOUNT}{}/", artifacts.to_string_lossy());
    FoldSession { id: session_id, page_root }
  }

  /// The paths, relative to the session's `artifacts` directory, that its web replies and web statuses link, over its
  /// whole history. It keeps only the paths: a search reads many sessions, and their facts must not stay in the caches
  /// that serve the open ones. A kept answer takes in the bytes appended since; without one, or after any other change
  /// of the history, the fact checkpoint and the log's tail past it answer.
  pub fn linked_pages(&self, session_id: &str) -> StoreResult<Arc<BTreeSet<String>>> {
    let (identity, archived) = self.history_stamp(session_id)?;
    let Some(identity) = identity else {
      if archived == 0 {
        return Ok(Arc::default());
      }
      return Err(StoreError::HistoryRead(format!(
        "{session_id}: archive_offset {archived} without a live log"
      )));
    };
    let held = self
      .linked_pages_memo
      .lock()
      .expect("linked pages memo mutex is not poisoned")
      .get(session_id)
      .map(|memo| (memo.identity, Arc::clone(&memo.log), Arc::clone(&memo.pages)));
    if let Some((held_identity, log, pages)) = held {
      if held_identity == identity && log.archived == archived {
        return Ok(pages);
      }
      if let Some(pages) =
        self.extend_linked_pages(session_id, identity, archived, held_identity, &log, pages)?
      {
        return Ok(pages);
      }
    }
    let marks = self.archive_marks(session_id)?;
    // Read before the fold. A failed append that is cut back and followed by another append during the fold then leaves
    // a digest of bytes that are gone, which the next search refuses. The stamp is read again because the fold can come
    // from facts cached under `identity`, so the window must be of that very log.
    let window = self.log_bytes(session_id, identity, LogPrefix::window_start(identity.size()))?;
    let unchanged = self.history_stamp(session_id)? == (Some(identity), archived);
    let facts = self.unretained_facts(session_id, identity, archived)?;
    let pages = Arc::new(facts.task()?.linked_pages.clone());
    // A log that changed during the window read, or a changed archive, leaves nothing to continue.
    if unchanged
      && let Some(window) = window
      && self.archive_marks(session_id)? == marks
    {
      let log = LogPrefix::new(archived, marks, identity.size(), &window);
      self.keep_linked_pages(session_id, identity, log, &pages);
    }
    Ok(pages)
  }

  /// The links of the history that `identity` and `archived` name, from the kept `pages` of an earlier prefix and the
  /// bytes past it. `None` when the kept history is not a prefix of this one.
  fn extend_linked_pages(
    &self,
    session_id: &str,
    identity: FileIdentity,
    archived: usize,
    held_identity: FileIdentity,
    log: &LogPrefix,
    mut pages: Arc<BTreeSet<String>>,
  ) -> StoreResult<Option<Arc<BTreeSet<String>>>> {
    if held_identity.inode != identity.inode || identity.size() <= log.offset {
      return Ok(None);
    }
    let start = LogPrefix::window_start(log.offset);
    let Some(bytes) = self.log_bytes(session_id, identity, start)? else { return Ok(None) };
    let (window, appended) = bytes.split_at((log.offset - start) as usize);
    let marks = self.archive_marks(session_id)?;
    if !log.holds(window, archived, &marks) {
      return Ok(None);
    }
    let session = self.fold_session(session_id);
    let mut found = BTreeSet::new();
    for event in ndjson::split_lines_of(appended, &ndjson::parse_file_line) {
      let kind = event.get("type").and_then(CompactValue::as_str);
      if matches!(ChatEventType::of(kind), ChatEventType::WebReply | ChatEventType::WebStatus) {
        record_links(&event, &session, &mut found);
      }
    }
    if !found.is_subset(&pages) {
      Arc::make_mut(&mut pages).extend(found);
    }
    let tail = &bytes[(LogPrefix::window_start(identity.size()) - start) as usize..];
    let log = LogPrefix::new(archived, marks, identity.size(), tail);
    self.keep_linked_pages(session_id, identity, log, &pages);
    Ok(Some(pages))
  }

  /// The live log's bytes from `start` to the size that `identity` names, read at their place in the file. `None` when
  /// the log is another file by now, or holds fewer bytes.
  fn log_bytes(
    &self,
    session_id: &str,
    identity: FileIdentity,
    start: u64,
  ) -> StoreResult<Option<Vec<u8>>> {
    let path = self.chat_events_path(session_id);
    let file = match File::open(&path) {
      Ok(file) => file,
      Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
      Err(error) => return Err(path_error(&path, error)),
    };
    if file.metadata().map_err(|error| path_error(&path, error))?.ino() != identity.inode {
      return Ok(None);
    }
    let mut bytes = vec![0; (identity.size() - start) as usize];
    match file.read_exact_at(&mut bytes, start) {
      Ok(()) => Ok(Some(bytes)),
      Err(error) if error.kind() == ErrorKind::UnexpectedEof => Ok(None),
      Err(error) => Err(path_error(&path, error)),
    }
  }

  fn keep_linked_pages(
    &self,
    session_id: &str,
    identity: FileIdentity,
    log: LogPrefix,
    pages: &Arc<BTreeSet<String>>,
  ) {
    let memo = LinkedPagesMemo { identity, log: Arc::new(log), pages: Arc::clone(pages) };
    self
      .linked_pages_memo
      .lock()
      .expect("linked pages memo mutex is not poisoned")
      .insert(session_id.to_string(), memo);
  }

  /// The facts of the log prefix that `identity` names, without adding them to the store's caches. A memo of exactly
  /// that history answers; else the checkpoint and the tail; else the recovery scan, which writes the checkpoint.
  fn unretained_facts(
    &self,
    session_id: &str,
    identity: FileIdentity,
    archived: usize,
  ) -> StoreResult<Arc<NodeFacts>> {
    let held = self
      .node_facts_cache
      .lock()
      .expect("node facts cache mutex is not poisoned")
      .get(session_id)
      .filter(|entry| entry.key == NodeFactsKey::File(identity) && entry.archived == archived)
      .map(|entry| Arc::clone(&entry.facts));
    if let Some(facts) = held {
      return Ok(facts);
    }
    if let Some(folded) =
      self.fold_from_checkpoint(session_id, identity, archived, &mut || false)?
    {
      return Ok(folded.facts);
    }
    match self.scan_live_facts_shared(session_id, identity)? {
      Some(scanned) => Ok(scanned.facts()),
      None => Err(StoreError::HistoryRead(format!(
        "{session_id}: history changed during the linked pages read"
      ))),
    }
  }

  /// The sessions whose artifact pages the page search lists: every session whose `artifacts` directory the one walk
  /// of the sessions directory found, and every session whose appended web reply or web status links its own page.
  /// The first call walks; a call that arrives while the walk runs waits for it under `artifact_walk`, so the answer
  /// is complete either way. The wait is a mutex, so call it off the async workers.
  pub fn artifact_page_sessions(&self) -> StoreResult<Vec<Arc<str>>> {
    if !lock(&self.artifact_sessions, "artifact sessions mutex").walked {
      let _walk = lock(&self.artifact_walk, "artifact walk mutex");
      if !lock(&self.artifact_sessions, "artifact sessions mutex").walked {
        // The walk holds `artifact_walk` alone: `artifact_sessions` stays free for the appends that mark a delivery.
        let found = self.walk_artifact_sessions()?;
        let mut index = lock(&self.artifact_sessions, "artifact sessions mutex");
        index.sessions.extend(found);
        index.walked = true;
      }
    }
    Ok(lock(&self.artifact_sessions, "artifact sessions mutex").sessions.iter().cloned().collect())
  }

  /// One walk of the sessions directory: the names whose `artifacts` directory reads. Every other session is
  /// answered without a path of its own.
  fn walk_artifact_sessions(&self) -> StoreResult<Vec<Arc<str>>> {
    let sessions_dir = self.cfg.sessions_dir();
    let entries = fs::read_dir(&sessions_dir).map_err(|error| path_error(&sessions_dir, error))?;
    let mut names = Vec::new();
    for entry in entries {
      let entry = entry.map_err(|error| path_error(&sessions_dir, error))?;
      if let Ok(name) = entry.file_name().into_string() {
        names.push(Arc::<str>::from(name));
      }
    }
    let found = parallel_walk::map(&names, |name| {
      let root = layout::artifacts_dir(&sessions_dir.join(&**name));
      match fs::read_dir(&root) {
        Ok(_) => Ok(Some(Arc::clone(name))),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
          Ok(None)
        }
        Err(error) => Err(path_error(&root, error)),
      }
    });
    Ok(found.into_iter().collect::<StoreResult<Vec<_>>>()?.into_iter().flatten().collect())
  }

  /// Record that an appended web reply or web status links the session's own artifact pages: the page search then
  /// lists the session's `artifacts` directory. It reads no directory and holds the index lock only for the insert,
  /// a lock no search holds over file system work.
  pub(crate) fn note_artifact_page_delivery(&self, session_id: &str, event: &ChatEvent) {
    let session = self.fold_session(session_id);
    let mut found = BTreeSet::new();
    record_links(event, &session, &mut found);
    if found.is_empty() {
      return;
    }
    lock(&self.artifact_sessions, "artifact sessions mutex")
      .sessions
      .insert(Arc::<str>::from(session_id));
  }
}

/// Adds the relative path of every page of `session` that a string of the web reply or web status `event` links.
pub(crate) fn record_links(
  event: &ChatEvent,
  session: &FoldSession<'_>,
  found: &mut BTreeSet<String>,
) {
  collect_links(event, &session.page_root, found);
}

fn collect_links(value: &CompactValue, page_root: &str, found: &mut BTreeSet<String>) {
  match value {
    CompactValue::Str(text) => links_in(text, page_root, found),
    CompactValue::Array(items) => {
      items.iter().for_each(|item| collect_links(item, page_root, found));
    }
    CompactValue::Object(entries) => {
      entries.iter().for_each(|entry| collect_links(&entry.value, page_root, found));
    }
    CompactValue::Null
    | CompactValue::Bool(_)
    | CompactValue::PosInt(_)
    | CompactValue::NegInt(_)
    | CompactValue::Float(_) => {}
  }
}

/// Adds the relative path of every page under `page_root` that `text` links through the file server.
fn links_in(text: &str, page_root: &str, found: &mut BTreeSet<String>) {
  for (start, _) in text.match_indices(FILE_SERVER_ROOT_URL) {
    let token = text[start..]
      .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '`' | '?' | '#'))
      .next()
      .unwrap_or_default();
    // Prose may follow a link without a space, so the path ends at its first `.html` that no file-name byte follows.
    let Some(end) = token.match_indices(".html").map(|(at, ext)| at + ext.len()).find(|&end| {
      !token[end..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    }) else {
      continue;
    };
    if let Some(relative) = percent_decode_lossy(&token[..end]).strip_prefix(page_root) {
      found.insert(relative.to_owned());
    }
  }
}

#[cfg(test)]
mod tests {
  use std::fs::{self, OpenOptions};
  use std::io::Write;
  use std::sync::Arc;
  use std::time::SystemTime;

  use charliebot_compat::file_urls::mount_url;
  use serde_json::{Value, json};

  use crate::Store;
  use crate::metadata::{TaskProfile, UtcDateTime};
  use crate::task_tree::tests::{create_node, make_store};

  fn reply(store: &Store, session: &str, page: &str) -> Value {
    let url = mount_url(&store.session_dir(session).join("artifacts").join(page));
    json!({"type": "web_reply", "content": format!("[page](https://host.example{url})")})
  }

  /// One line written to the log past the append path.
  fn write_raw(store: &Store, session: &str, text: &str) {
    let mut log =
      OpenOptions::new().append(true).open(store.chat_events_path(session)).expect("the log opens");
    log.write_all(text.as_bytes()).expect("the line is written");
  }

  fn names(store: &Store, session: &str) -> Vec<String> {
    store.linked_pages(session).expect("the links read").iter().cloned().collect()
  }

  /// A session whose links the store already holds, with a fact checkpoint on disk.
  async fn known(home: &std::path::Path) -> (Store, String) {
    let store = make_store(home);
    let node = create_node(&store, "links", None, TaskProfile::Manager).await;
    store.append_chat_event(&node.id, reply(&store, &node.id, "a.html")).await.unwrap();
    assert_eq!(names(&store, &node.id), ["a.html"]);
    assert!(store.fact_checkpoint_path(&node.id).exists(), "the first read seals a checkpoint");
    (store, node.id)
  }

  #[tokio::test]
  async fn a_grown_log_is_answered_without_the_checkpoint() {
    let home = tempfile::tempdir().unwrap();
    let (store, id) = known(home.path()).await;
    let parses = store.history_work().checkpoint_parses;

    store.append_chat_event(&id, json!({"type": "tool_progress"})).await.unwrap();
    assert_eq!(names(&store, &id), ["a.html"]);
    store.append_chat_event(&id, reply(&store, &id, "b.html")).await.unwrap();
    assert_eq!(names(&store, &id), ["a.html", "b.html"]);
    write_raw(&store, &id, &format!("{}\n", reply(&store, &id, "c.html")));
    assert_eq!(names(&store, &id), ["a.html", "b.html", "c.html"]);

    assert_eq!(store.history_work().checkpoint_parses, parses);
    assert_eq!(names(&make_store(home.path()), &id), ["a.html", "b.html", "c.html"]);
  }

  #[tokio::test]
  async fn a_line_read_half_written_is_counted_once_it_is_whole() {
    let home = tempfile::tempdir().unwrap();
    let (store, id) = known(home.path()).await;
    let line = format!("{}\n", reply(&store, &id, "b.html"));
    let (start, rest) = line.split_at(line.len() / 2);

    write_raw(&store, &id, start);
    assert_eq!(names(&store, &id), ["a.html"]);
    write_raw(&store, &id, rest);
    assert_eq!(names(&store, &id), ["a.html", "b.html"]);
  }

  #[tokio::test]
  async fn a_changed_log_answers_as_a_fresh_store_does() {
    let home = tempfile::tempdir().unwrap();
    let (store, id) = known(home.path()).await;
    let path = store.chat_events_path(&id);
    let same_as_fresh = |expected: &[&str]| {
      assert_eq!(names(&store, &id), expected);
      assert_eq!(names(&make_store(home.path()), &id), expected);
    };
    let original = fs::read_to_string(&path).unwrap();

    // Rewritten in place and longer.
    let longer =
      format!("{}{{\"type\": \"tool_progress\"}}\n", original.replace("a.html", "z.html"));
    fs::write(&path, longer).unwrap();
    same_as_fresh(&["z.html"]);

    // Rewritten in place at the same length. The time is set so that the file's stamp differs from the last read's.
    fs::write(&path, &original).unwrap();
    same_as_fresh(&["a.html"]);
    fs::write(&path, original.replace("a.html", "y.html")).unwrap();
    let log = OpenOptions::new().write(true).open(&path).unwrap();
    log.set_modified(SystemTime::UNIX_EPOCH).unwrap();
    same_as_fresh(&["y.html"]);

    // Truncated to nothing but its first line.
    fs::write(&path, &original[..=original.find('\n').unwrap()]).unwrap();
    same_as_fresh(&[]);

    // Truncated, then appended past its old length.
    fs::write(&path, &original).unwrap();
    same_as_fresh(&["a.html"]);
    OpenOptions::new().write(true).open(&path).unwrap().set_len(0).unwrap();
    write_raw(&store, &id, &format!("{}\n", reply(&store, &id, "d.html")));
    write_raw(
      &store,
      &id,
      &format!("{{\"type\": \"tool_progress\", \"pad\": \"{}\"}}\n", "x".repeat(original.len())),
    );
    same_as_fresh(&["d.html"]);

    // Replaced by another file that holds more.
    let replacement = path.with_file_name("replacement.tmp");
    fs::write(&replacement, format!("{original}{}\n", reply(&store, &id, "b.html"))).unwrap();
    fs::rename(&replacement, &path).unwrap();
    same_as_fresh(&["a.html", "b.html"]);

    let far_future = UtcDateTime::parse("2100-01-01T00:00:00Z").unwrap();
    store.archive_events_before(&id, far_future).await.unwrap();
    store.append_chat_event(&id, reply(&store, &id, "c.html")).await.unwrap();
    same_as_fresh(&["a.html", "b.html", "c.html"]);
  }

  #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
  async fn appends_during_reads_lose_no_link() {
    let home = tempfile::tempdir().unwrap();
    let (store, id) = known(home.path()).await;
    let (held_identity, log, pages) = {
      let memos = store.linked_pages_memo.lock().unwrap();
      let memo = &memos[&id];
      (memo.identity, Arc::clone(&memo.log), Arc::clone(&memo.pages))
    };
    store.append_chat_event(&id, reply(&store, &id, "b.html")).await.unwrap();

    // The steps of `linked_pages`, with an append that lands after the read took its stamp and before it reads the log.
    let (identity, archived) = store.history_stamp(&id).unwrap();
    store.append_chat_event(&id, reply(&store, &id, "c.html")).await.unwrap();
    let read = store
      .extend_linked_pages(&id, identity.unwrap(), archived, held_identity, &log, pages)
      .unwrap()
      .expect("the kept links continue");

    assert!(
      read.iter().eq(["a.html", "b.html"]),
      "the read answers the history it stamped: {read:?}"
    );
    assert_eq!(names(&store, &id), ["a.html", "b.html", "c.html"]);
  }
}
