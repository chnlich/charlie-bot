//! The names behind the mentions in a page's thread replies. A posted reply holds `<@id>`, and the message that names
//! the id can be older than every message the page loads, so the page's answer carries the pairs it needs.

use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use charliebot_core::event_types::{
  AGENT_MESSAGE, FROM_SESSION_NAME, NUDGE_OF, SENDER_USER_ID, THREAD_PLATFORM_KEYS,
  THREAD_REPLY_ROLE,
};
use charliebot_core::off_worker::off_worker;
use serde_json::{Map, Value};

use crate::events::{ChatEvent, FileIdentity};
use crate::file_scan::open_fact_file;
use crate::for_you::{SYSTEM_ROLE, legacy_thread_reply, platform_label};
use crate::lock::lock;
use crate::mention_names_memo::LiveLookup;
use crate::{Store, StoreResult};

/// The page answer's field: `{mention_key: name}`. An answer whose replies need no name omits it.
pub const MENTION_NAMES_FIELD: &str = "mention_names";

/// The key of one mentioned id in every name map the page reads, `<platform>:<user id>`. The page builds the
/// same key to look a mention up (`web/static/js/chat/shared.js`).
pub fn mention_key(platform: &str, id: &str) -> String {
  format!("{platform}:{id}")
}

/// The platform and text of a thread reply row, legacy system lines included.
fn thread_reply(message: &Value) -> Option<(&str, &str)> {
  let content = message["content"].as_str()?;
  match message["role"].as_str()? {
    THREAD_REPLY_ROLE => Some((message["platform"].as_str()?, content)),
    SYSTEM_ROLE => legacy_thread_reply(content),
    _ => None,
  }
}

/// The ids that `text` mentions, as `<@id>` or Discord's `<@!id>`.
fn mentioned_ids(text: &str) -> impl Iterator<Item = &str> {
  text.split("<@").skip(1).filter_map(|rest| {
    let rest = rest.strip_prefix('!').unwrap_or(rest);
    let (id, _) = rest.split_once('>')?;
    let is_id = !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    is_id.then_some(id)
  })
}

/// The name an inbound message gives the sender `id`. The stored name falls back to the id, or to the platform's label
/// on an old summon, and neither is a name.
fn sender_name(event: &ChatEvent, platform: &str, id: &str) -> Option<String> {
  if event.get("type").and_then(ChatEvent::as_str) != Some(AGENT_MESSAGE) {
    return None;
  }
  let block = event.get(platform)?;
  if block.get(NUDGE_OF).is_some()
    || block.get(SENDER_USER_ID).and_then(ChatEvent::as_str) != Some(id)
  {
    return None;
  }
  let name = event.get(FROM_SESSION_NAME).and_then(ChatEvent::as_str)?;
  (!name.is_empty() && name != id && name != platform_label(platform)).then(|| name.to_string())
}

impl Store {
  /// Add [`MENTION_NAMES_FIELD`] to a page answer, for the mentions that the session's history names in the thread
  /// replies of its message arrays `fields`.
  pub fn insert_mention_names(
    &self,
    session_id: &str,
    answer: &mut Value,
    fields: &[&str],
  ) -> StoreResult<()> {
    let mut wanted = BTreeSet::new();
    for field in fields {
      for message in answer[*field].as_array().into_iter().flatten() {
        let Some((platform, text)) = thread_reply(message) else { continue };
        let Some(platform) = THREAD_PLATFORM_KEYS.iter().find(|key| **key == platform) else {
          continue;
        };
        wanted.extend(mentioned_ids(text).map(|id| (*platform, id.to_string())));
      }
    }
    if wanted.is_empty() {
      return Ok(());
    }
    let mut names = Map::new();
    off_worker(|| -> StoreResult<()> {
      for (platform, id) in &wanted {
        if let Some(name) = self.mention_name(session_id, platform, id)? {
          names.insert(mention_key(platform, id), Value::String(name));
        }
      }
      Ok(())
    })?;
    if !names.is_empty() {
      answer[MENTION_NAMES_FIELD] = Value::Object(names);
    }
    Ok(())
  }

  /// The newest name the history gives one sender id: the live log, then each archive, newest first. Each answer is
  /// kept, so a mention that no message names searches each stored line once.
  fn mention_name(
    &self,
    session_id: &str,
    platform: &str,
    id: &str,
  ) -> StoreResult<Option<String>> {
    let needle = format!("\"{id}\"");
    let mut visit = |event: ChatEvent| sender_name(&event, platform, id);
    let live = self.chat_events_path(session_id);
    let key = mention_key(platform, id);
    if let Some(name) = self.live_mention_name(&live, &key, needle.as_bytes(), &mut visit)? {
      return Ok(Some(name));
    }
    for archive in self.archive_paths(session_id)?.iter().rev() {
      let len = match fs::metadata(archive) {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == ErrorKind::NotFound => continue,
        Err(error) => return Err(crate::path_error(archive, error)),
      };
      let key = (archive.clone(), len, key.clone());
      let known =
        lock(&self.mention_names_memo, "mention names memo mutex").archives.get(&key).cloned();
      let name = match known {
        Some(name) => name,
        None => {
          let name = self.visit_lines_containing(archive, len, needle.as_bytes(), &mut visit)?;
          lock(&self.mention_names_memo, "mention names memo mutex")
            .archives
            .insert(key, name.clone());
          name
        }
      };
      if name.is_some() {
        return Ok(name);
      }
    }
    Ok(None)
  }

  /// The newest name the live log gives the id of `key`. Only the lines added since the last lookup are searched,
  /// unless the log was replaced or shortened since.
  fn live_mention_name(
    &self,
    path: &Path,
    key: &str,
    needle: &[u8],
    visit: &mut impl FnMut(ChatEvent) -> Option<String>,
  ) -> StoreResult<Option<String>> {
    // Read before the bytes: a log replaced in between is recorded under the old inode and searched again.
    let Some(identity) = FileIdentity::read(path)? else { return Ok(None) };
    let Some(bytes) = open_fact_file(path)? else { return Ok(None) };
    let memo_key = (path.to_path_buf(), key.to_string());
    let known = lock(&self.mention_names_memo, "mention names memo mutex")
      .live
      .get(&memo_key)
      .filter(|lookup| lookup.still_holds(identity.inode, &bytes))
      .cloned();
    let (floor, known_name) = known.map_or((0, None), |lookup| (lookup.end, lookup.name));
    let name = self
      .visit_byte_lines_containing(&bytes, floor as u64, bytes.len() as u64, needle, visit)
      .or(known_name);
    lock(&self.mention_names_memo, "mention names memo mutex")
      .live
      .insert(memo_key, LiveLookup::new(identity.inode, &bytes, name.clone()));
    Ok(name)
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use charliebot_core::event_types::USER;
  use serde_json::json;

  use super::*;
  use crate::hooks::EmptyRuntimeEventHooks;
  use crate::metadata::{SessionMetadata, TaskProfile};
  use crate::store::test_support::make_test_store_with_runtime;

  #[tokio::test]
  async fn a_reply_takes_the_name_from_a_message_the_answer_does_not_hold() {
    let (_home, store) = make_test_store_with_runtime(Arc::new(EmptyRuntimeEventHooks));
    let metadata = SessionMetadata::new("mentions", "synthetic", TaskProfile::Manager);
    let path = store.metadata_path("mentions");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, metadata.to_json_string(&[], true)).unwrap();
    for event in [
      json!({"type": AGENT_MESSAGE, "content": "hi", "from_session_name": "Dana Example",
        "slack": {"sender_user_id": "U1"}}),
      json!({"type": AGENT_MESSAGE, "content": "old", "from_session_name": "Slack",
        "slack": {"sender_user_id": "U2"}}),
      json!({"type": USER, "content": "question"}),
    ] {
      store.append_chat_event("mentions", event).await.unwrap();
    }

    let mut answer = json!({"messages": [
      {"role": THREAD_REPLY_ROLE, "platform": "slack", "content": "<@U1> <@U2> <@U3>"},
      {"role": SYSTEM_ROLE, "content": "Posted to Slack: <@U1>"},
    ]});
    store.insert_mention_names("mentions", &mut answer, &["messages"]).unwrap();
    assert_eq!(answer[MENTION_NAMES_FIELD], json!({"slack:U1": "Dana Example"}));
  }

  /// A lookup searches only the lines added since the last one, and searches a replaced or shortened log whole.
  #[test]
  fn a_repeat_lookup_reads_only_new_lines_until_the_log_is_replaced_or_cut() {
    let (_home, store) = make_test_store_with_runtime(Arc::new(EmptyRuntimeEventHooks));
    let path = store.chat_events_path("mentions");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let line = |name: &str| {
      let event = json!({"type": AGENT_MESSAGE, "from_session_name": name,
        "slack": {"sender_user_id": "U3"}});
      format!("{event}\n")
    };
    // The name "Slack" is the platform's label, so these lines mention the id and name nobody.
    let unnamed = line("Slack");
    let lookup = || {
      let parsed = store.history_work().stored_events_parsed;
      let name = store.mention_name("mentions", "slack", "U3").unwrap();
      (name, store.history_work().stored_events_parsed - parsed)
    };
    let named = |name: &str| Some(name.to_string());

    std::fs::write(&path, unnamed.repeat(2)).unwrap();
    assert_eq!(lookup(), (None, 2));
    assert_eq!(lookup(), (None, 0));
    std::fs::write(&path, unnamed.repeat(3)).unwrap();
    assert_eq!(lookup(), (None, 1));
    std::fs::write(&path, unnamed.repeat(3) + &line("Dana Example")).unwrap();
    assert_eq!(lookup(), (named("Dana Example"), 1));
    assert_eq!(lookup(), (named("Dana Example"), 0));

    // Cut and regrown past its old length on the same inode, as a failed sync and a later append leave it.
    std::fs::write(&path, unnamed.repeat(6)).unwrap();
    assert_eq!(lookup(), (None, 6));

    let replacement = path.with_file_name("replacement.tmp");
    std::fs::write(&replacement, line("Lee Example") + &unnamed.repeat(6)).unwrap();
    std::fs::rename(&replacement, &path).unwrap();
    assert_eq!(lookup(), (named("Lee Example"), 7));

    std::fs::write(&path, &unnamed).unwrap();
    assert_eq!(lookup(), (None, 1));
  }
}
