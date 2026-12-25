//! Which of a session's own artifact pages its web replies and web statuses link. The task fold records them in
//! [`TaskFacts::linked_pages`], so the fact checkpoint keeps them, and [`Store::linked_pages`] answers from it.
//! The same links also name the sessions the page search lists: [`Store::artifact_page_sessions`] walks the
//! sessions directory once for the `artifacts` directories, and an appended link marks its session as it lands.

use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::sync::Arc;

use charliebot_compat::file_urls::{FILE_SERVER_MOUNT, FILE_SERVER_ROOT_URL, percent_decode_lossy};
use charliebot_core::parallel_walk;

use crate::compact::CompactValue;
use crate::event_types::{ChatEvent, FileIdentity};
use crate::lock::lock;
use crate::task_tree_state::{LinkedPagesMemo, NodeFacts, NodeFactsKey};
use crate::{Store, StoreError, StoreResult, path_error};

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
    let artifacts = self.session_dir(session_id).join("artifacts");
    let artifacts = std::path::absolute(&artifacts).expect("a session directory path is not empty");
    let page_root = format!("{FILE_SERVER_MOUNT}{}/", artifacts.to_string_lossy());
    FoldSession { id: session_id, page_root }
  }

  /// The paths, relative to the session's `artifacts` directory, that its web replies and web statuses link, over its
  /// whole history. It answers from the fact checkpoint and the log's tail past it, and keeps only the paths: a search
  /// reads many sessions, and their facts must not stay in the caches that serve the open ones.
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
    if let Some(memo) = self
      .linked_pages_memo
      .lock()
      .expect("linked pages memo mutex is not poisoned")
      .get(session_id)
      && memo.identity == identity
      && memo.archived == archived
    {
      return Ok(Arc::clone(&memo.pages));
    }
    let facts = self.unretained_facts(session_id, identity, archived)?;
    let pages = Arc::new(facts.task()?.linked_pages.clone());
    self.linked_pages_memo.lock().expect("linked pages memo mutex is not poisoned").insert(
      session_id.to_string(),
      LinkedPagesMemo { identity, archived, pages: Arc::clone(&pages) },
    );
    Ok(pages)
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
      let root = sessions_dir.join(&**name).join("artifacts");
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
