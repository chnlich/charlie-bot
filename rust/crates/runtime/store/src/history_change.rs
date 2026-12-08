//! Whether a chat history changed since a snapshot, judged from the appended live-log suffix.
//!
//! A snapshot holder asks which events landed after its version. The check reads only the bytes that an append added,
//! and it fails closed on every other change: archives, a replaced or truncated live log, and an in-place rewrite.

use crate::event_types::{ChatEvent, FileIdentity};
use crate::events::open_fact_file;
use crate::history_version::ChatHistoryVersion;
use crate::ndjson;
use crate::{Store, StoreError, StoreResult};

/// The verdict of a history change check.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HistoryChangeCheck {
  /// No relevant event landed since the snapshot; the history now stands at this version.
  Unchanged(ChatHistoryVersion),
  /// A relevant event landed, or the change cannot be judged from the appended bytes.
  Changed,
}

/// How the live log moved since a snapshot.
pub(crate) enum LiveChange {
  Unchanged,
  /// The same file grew: its bytes `floor..end` are new.
  Appended {
    floor: u64,
    end: u64,
  },
  /// The file was created, deleted, truncated, replaced, or rewritten without growing.
  Replaced,
}

/// The live-log change between two identities of the same history, shared with the by-id suffix lookup.
pub(crate) fn live_change(since: Option<FileIdentity>, current: Option<FileIdentity>) -> LiveChange {
  match (since, current) {
    (None, None) => LiveChange::Unchanged,
    (None, Some(current)) => LiveChange::Appended { floor: 0, end: current.size() },
    (Some(previous), Some(current)) if previous.inode == current.inode && current.size() > previous.size() => {
      LiveChange::Appended { floor: previous.size(), end: current.size() }
    }
    (Some(previous), Some(current)) if previous == current => LiveChange::Unchanged,
    _ => LiveChange::Replaced,
  }
}

impl Store {
  /// Check whether a relevant event landed since `since`. Reads only the live-log suffix that an append added. Fails
  /// with an error on a corrupt appended line, and reports `Changed` on any change it cannot inspect.
  pub fn check_history_change_since_sync<F>(
    &self,
    session_id: &str,
    since: &ChatHistoryVersion,
    mut is_relevant: F,
  ) -> StoreResult<HistoryChangeCheck>
  where
    F: FnMut(&ChatEvent) -> bool,
  {
    let current = self.chat_history_version_sync(session_id)?;
    if current == *since {
      return Ok(HistoryChangeCheck::Unchanged(current));
    }
    if current.archive_offset != since.archive_offset || current.archives != since.archives {
      return Ok(HistoryChangeCheck::Changed);
    }
    let (floor, end) = match live_change(since.live, current.live) {
      LiveChange::Unchanged => return Ok(HistoryChangeCheck::Unchanged(current)),
      LiveChange::Replaced => return Ok(HistoryChangeCheck::Changed),
      LiveChange::Appended { floor, end } => (floor, end),
    };
    let Some(map) = open_fact_file(&self.chat_events_path(session_id))? else { return Ok(HistoryChangeCheck::Changed) };
    if (map.len() as u64) < end {
      return Ok(HistoryChangeCheck::Changed);
    }
    let floor = usize::try_from(floor).expect("a mapped file offset fits in usize");
    let end = usize::try_from(end).expect("a mapped file offset fits in usize");
    // An append starts a line: the byte before it ends the old log, or the byte at it ends an empty line. Otherwise an
    // existing line was extended in place.
    if floor > 0 && map[floor - 1] != b'\n' && map[floor] != b'\n' {
      return Ok(HistoryChangeCheck::Changed);
    }
    for line in map[floor..end].split(|byte| *byte == b'\n') {
      if line.iter().all(u8::is_ascii_whitespace) {
        continue;
      }
      let Some(event) = ndjson::parse_line_compact(line).filter(ChatEvent::is_object) else {
        return Err(StoreError::new("a line appended to the session history is not a JSON object"));
      };
      if is_relevant(&event) {
        return Ok(HistoryChangeCheck::Changed);
      }
    }
    Ok(HistoryChangeCheck::Unchanged(current))
  }
}

#[cfg(test)]
mod tests {
  use std::fs::{self, OpenOptions};
  use std::io::Write;

  use serde_json::json;

  use super::*;
  use crate::compact::CompactValue;
  use crate::metadata::{TaskProfile, UtcDateTime};
  use crate::task_tree::tests::{create_node, make_store};

  fn user_only(event: &ChatEvent) -> bool {
    event.get("type").and_then(CompactValue::as_str) == Some("user")
  }

  #[tokio::test]
  async fn check_reads_nothing_when_the_version_holds_and_ignores_listed_suffix_events() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let node = create_node(&store, "history-change", None, TaskProfile::Manager).await;
    let since = store.chat_history_version_sync(&node.id).unwrap();

    let unchanged = store.check_history_change_since_sync(&node.id, &since, |_| unreachable!("no suffix to read"));
    assert_eq!(unchanged.unwrap(), HistoryChangeCheck::Unchanged(since.clone()));

    store.append_chat_event(&node.id, json!({"type": "assistant", "content": "working"})).await.unwrap();
    store.append_chat_event(&node.id, json!({"type": "tool_progress"})).await.unwrap();
    let after = store.chat_history_version_sync(&node.id).unwrap();
    assert_eq!(
      store.check_history_change_since_sync(&node.id, &since, user_only).unwrap(),
      HistoryChangeCheck::Unchanged(after.clone())
    );

    store.append_chat_event(&node.id, json!({"type": "tool_progress"})).await.unwrap();
    store.append_chat_event(&node.id, json!({"type": "user", "content": "wait"})).await.unwrap();
    assert_eq!(
      store.check_history_change_since_sync(&node.id, &since, user_only).unwrap(),
      HistoryChangeCheck::Changed
    );
  }

  #[tokio::test]
  async fn check_fails_closed_on_archive_change_and_live_log_replacement() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let node = create_node(&store, "history-change-archive", None, TaskProfile::Manager).await;
    store.append_chat_event(&node.id, json!({"type": "assistant", "content": "old"})).await.unwrap();
    let since = store.chat_history_version_sync(&node.id).unwrap();

    let far_future = UtcDateTime::parse("2100-01-01T00:00:00Z").unwrap();
    store.archive_events_before(&node.id, far_future).await.unwrap();
    assert_eq!(
      store.check_history_change_since_sync(&node.id, &since, user_only).unwrap(),
      HistoryChangeCheck::Changed
    );

    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let node = create_node(&store, "history-change-replace", None, TaskProfile::Manager).await;
    store.append_chat_event(&node.id, json!({"type": "assistant", "content": "old"})).await.unwrap();
    let since = store.chat_history_version_sync(&node.id).unwrap();
    let path = store.chat_events_path(&node.id);

    let bytes = fs::read(&path).unwrap();
    fs::write(&path, b"").unwrap();
    assert_eq!(
      store.check_history_change_since_sync(&node.id, &since, user_only).unwrap(),
      HistoryChangeCheck::Changed
    );

    fs::write(&path, &bytes).unwrap();
    let replacement = path.with_file_name("replacement.tmp");
    fs::write(&replacement, &bytes).unwrap();
    fs::rename(&replacement, &path).unwrap();
    assert_eq!(
      store.check_history_change_since_sync(&node.id, &since, user_only).unwrap(),
      HistoryChangeCheck::Changed
    );

    let mut rewritten = bytes.clone();
    rewritten[0] = if rewritten[0] == b' ' { b'\t' } else { b' ' };
    fs::write(&path, &rewritten).unwrap();
    assert_eq!(
      store.check_history_change_since_sync(&node.id, &since, user_only).unwrap(),
      HistoryChangeCheck::Changed
    );
  }

  #[tokio::test]
  async fn check_fails_fast_on_a_corrupt_appended_line() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let node = create_node(&store, "history-change-corrupt", None, TaskProfile::Manager).await;
    let since = store.chat_history_version_sync(&node.id).unwrap();
    let mut log = OpenOptions::new().append(true).open(store.chat_events_path(&node.id)).unwrap();
    writeln!(log, "{{\"type\": \"assistant\"").unwrap();
    drop(log);

    assert!(store.check_history_change_since_sync(&node.id, &since, user_only).is_err());
  }

  #[tokio::test]
  async fn guarded_append_lands_past_ignorable_events_and_refuses_relevant_ones() {
    let home = tempfile::tempdir().unwrap();
    let store = make_store(home.path());
    let node = create_node(&store, "history-guarded", None, TaskProfile::Manager).await;
    let version = store.chat_history_version_sync(&node.id).unwrap();
    store.append_chat_event(&node.id, json!({"type": "tool_progress"})).await.unwrap();

    let appended = store
      .append_chat_event_if_history_unchanged(&node.id, json!({"type": "web_reply"}), &version, user_only)
      .await
      .unwrap();
    assert!(appended.is_some(), "only ignorable events landed");

    store.append_chat_event(&node.id, json!({"type": "user", "content": "wait"})).await.unwrap();
    let refused = store
      .append_chat_event_if_history_unchanged(&node.id, json!({"type": "web_reply"}), &version, user_only)
      .await
      .unwrap();
    assert!(refused.is_none(), "a relevant event landed");
  }
}
