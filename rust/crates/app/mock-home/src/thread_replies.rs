//! The chat thread messages of a version 21 serve home: thread replies whose text carries Slack mention markers
//! (`<@U…>`), as a session that answers a thread stores them.
//!
//! Every `MENTION_EVERY`th manager session whose live log closes a turn takes them, ahead of the last
//! `master_done` of that log, so its newest round holds them. The lines are one inbound message from the person
//! `SENDER_ID`, the acknowledgement of that input, and the `slack_reply` rows of `bodies`. The person
//! `SILENT_ID` is mentioned and never sends a message. The acknowledgement keeps the inbound message from standing as
//! a pending input, which a server start would run a turn for.
//!
//! Every id, name and link is made up. A session draws its text from its own seeded stream, so no other byte of the
//! home changes.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use charliebot_chat_threads::listener::arrival::{
  ARRIVAL_THREAD, LISTENER_ARRIVAL, REPLY_PLACE, reply_place,
};
use charliebot_chat_threads::listener::sender_role::{SENDER_ROLE, SenderRole};
use charliebot_core::event_types::{
  AGENT_MESSAGE, FROM_SESSION_NAME, INPUT_IDS, LISTENER_PLACE, MASTER_DONE, REQUEST_ID,
  SENDER_USER_ID, SLACK_REPLY, TASK_INPUT_ACKNOWLEDGED,
};
use charliebot_store::control_events::{
  ACTOR_AGENT, ACTOR_USER, build_control_event, stable_input_ack_event_id, stable_request_event_id,
};
use charliebot_store::encode_line;
use charliebot_store::metadata::TaskProfile;
use serde_json::{Value, json};

use crate::rng::Rng;
use crate::text;
use crate::{DataVersion, Language, replies};

/// One in this many manager sessions with a closed turn takes the thread messages, the first one included.
const MENTION_EVERY: usize = 25;
/// The person who sends the inbound message, and whose mention therefore has a name in the session.
const SENDER_ID: &str = "U0EXAMPLE01";
const SENDER_NAME: &str = "Sample Sender";
/// A person the replies mention who sends no message in the session.
const SILENT_ID: &str = "U0EXAMPLE02";
const CHANNEL_ID: &str = "C0EXAMPLE01";
const TEAM_ID: &str = "T0EXAMPLE01";
/// The character count a reply's text falls in.
const MIN_CHARS: usize = 190;
const MAX_CHARS: usize = 290;

/// The thread pass over the sessions of a home, in plan order.
pub(crate) struct ThreadReplyPass {
  data_version: DataVersion,
  language: Language,
  managers: usize,
}

impl ThreadReplyPass {
  pub(crate) fn new(data_version: DataVersion, language: Language) -> Self {
    Self { data_version, language, managers: 0 }
  }

  /// Adds the thread messages to the live log `log` of the session `id` when the pass picks it, and returns the bytes
  /// added.
  pub(crate) fn add_to_node(&mut self, id: &str, profile: TaskProfile, log: &Path) -> Result<u64> {
    if !self.data_version.seeds_thread_replies() || profile != TaskProfile::Manager {
      return Ok(0);
    }
    let text = fs::read_to_string(log).with_context(|| format!("cannot read {}", log.display()))?;
    let Some((at, timestamp)) = last_separator(&text, log)? else {
      return Ok(0);
    };
    let picked = self.managers.is_multiple_of(MENTION_EVERY);
    self.managers += 1;
    if !picked {
      return Ok(0);
    }
    let added: String = rows(id, self.language, &timestamp).iter().map(encode_line).collect();
    let grown = [&text[..at], &added, &text[at..]].concat();
    fs::write(log, grown).with_context(|| format!("cannot write {}", log.display()))?;
    Ok(added.len() as u64)
  }
}

/// The byte offset and timestamp of the last `master_done` line of `log`.
fn last_separator(log: &str, path: &Path) -> Result<Option<(usize, String)>> {
  let mut end = log.len();
  for line in log.split_inclusive('\n').rev() {
    end -= line.len();
    if !line.contains(MASTER_DONE) {
      continue;
    }
    let event: Value = serde_json::from_str(line)
      .with_context(|| format!("{} holds a line that is not JSON", path.display()))?;
    if event["type"] == MASTER_DONE {
      let timestamp = event["timestamp"]
        .as_str()
        .with_context(|| format!("{} holds a separator without a timestamp", path.display()))?;
      return Ok(Some((end, timestamp.to_string())));
    }
  }
  Ok(None)
}

/// The thread lines of the session `id`, each stamped `timestamp`.
fn rows(id: &str, language: Language, timestamp: &str) -> Vec<Value> {
  let mut rng = Rng::new(replies::fnv1a(format!("thread/{id}").as_bytes()));
  let thread = format!("1700{:06}.{:06}", rng.below(1_000_000), rng.below(1_000_000));
  let message_id = format!("1700{:06}.{:06}", rng.below(1_000_000), rng.below(1_000_000));

  let arrival_request = format!("slack-arrival:{message_id}");
  let arrival_id = stable_request_event_id(id, &arrival_request);
  let mut inbound = build_control_event(
    AGENT_MESSAGE,
    ACTOR_AGENT,
    id,
    Some(&arrival_id),
    None,
    [
      ("content".to_string(), json!(text::phrase(&mut rng, language))),
      (REQUEST_ID.to_string(), json!(arrival_request)),
      (FROM_SESSION_NAME.to_string(), json!(SENDER_NAME)),
      (
        "slack".to_string(),
        json!({
          "channel_id": CHANNEL_ID,
          "thread_ts": thread,
          "message_ts": message_id,
          "message_id": message_id,
          (LISTENER_PLACE): format!("{TEAM_ID}-{CHANNEL_ID}-{thread}"),
          (LISTENER_ARRIVAL): ARRIVAL_THREAD,
          (SENDER_ROLE): SenderRole::Other.as_str(),
          (SENDER_USER_ID): SENDER_ID,
        }),
      ),
      (REPLY_PLACE.to_string(), reply_place(&format!("Slack #example thread {thread}"), &thread)),
    ],
  );
  inbound["timestamp"] = json!(timestamp);

  let ack_request = format!("thread-ack:{message_id}");
  let mut ack = build_control_event(
    TASK_INPUT_ACKNOWLEDGED,
    ACTOR_USER,
    id,
    Some(&stable_input_ack_event_id(id, &ack_request)),
    None,
    [
      (REQUEST_ID.to_string(), json!(ack_request)),
      (INPUT_IDS.to_string(), json!([arrival_id])),
      ("note".to_string(), Value::Null),
    ],
  );
  ack["timestamp"] = json!(timestamp);

  let mut rows = vec![inbound, ack];
  let indexed_openings = openings().into_iter().enumerate();
  for (index, opening) in indexed_openings {
    let content = body(&mut rng, language, &opening);
    // A request id of the live length, 35 characters.
    let request_id = format!("thread-reply:{index:06}{:016x}", rng.next_u64());
    let mut payload = json!({"chars": content.chars().count(), "chunks": 1});
    // The first reply names its thread; the others take the session's own.
    if index == 0 {
      payload["thread"] = json!(thread);
    }
    rows.push(json!({
      "id": stable_request_event_id(id, &request_id),
      (REQUEST_ID): request_id,
      "type": SLACK_REPLY,
      "content": content,
      (SLACK_REPLY): payload,
      "timestamp": timestamp,
    }));
  }
  rows
}

/// What each reply opens with: the person who sent a message, twice; no mention; both people in one reply; the person
/// who sent none.
fn openings() -> [String; 5] {
  [
    format!("<@{SENDER_ID}> "),
    format!("<@{SENDER_ID}> "),
    String::new(),
    format!("<@{SENDER_ID}> <@{SILENT_ID}> "),
    format!("<@{SILENT_ID}> "),
  ]
}

/// A reply of `MIN_CHARS` to `MAX_CHARS` characters: `opening`, a long link, then sentences.
fn body(rng: &mut Rng, language: Language, opening: &str) -> String {
  let mut content = format!(
    "{opening}https://example.invalid/reports/{:016x}{:016x}.html",
    rng.next_u64(),
    rng.next_u64()
  );
  while content.chars().count() < MIN_CHARS {
    let sentence = text::phrase(rng, language);
    if content.chars().count() + 1 + sentence.chars().count() <= MAX_CHARS {
      content.push(' ');
      content.push_str(sentence);
    }
  }
  content
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::generate::generate;
  use crate::manifest::Manifest;
  use crate::{Shape, declared_files};

  /// A version 21 serve home holds the mention replies of each kind in the shape the live writer stores, and every
  /// inbound message of it is acknowledged.
  #[test]
  #[ignore = "integration"]
  fn a_version_21_home_holds_thread_replies_with_mentions() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    generate(&home, 43, 6, Shape::ServeTaskTree, Language::Mixed, DataVersion::V21).unwrap();
    let manifest = Manifest::read(&home).unwrap();

    let mut replies = Vec::new();
    let mut inbound = Vec::new();
    let mut acknowledged = Vec::new();
    for session in &manifest.sessions {
      let log =
        fs::read_to_string(charliebot_store::layout::chat_events_path(&home.join(&session.id)))
          .unwrap();
      for line in log.lines() {
        let event: Value = serde_json::from_str(line).unwrap();
        if event["type"] == SLACK_REPLY {
          replies.push(event["content"].as_str().unwrap().to_string());
        } else if event["type"] == AGENT_MESSAGE && event.get("slack").is_some() {
          assert_eq!(event["slack"][SENDER_USER_ID], SENDER_ID);
          inbound.push(event["id"].clone());
        } else if event["type"] == TASK_INPUT_ACKNOWLEDGED {
          acknowledged.extend(event[INPUT_IDS].as_array().unwrap().clone());
        }
      }
    }
    assert!(!inbound.is_empty());
    assert!(inbound.iter().all(|id| acknowledged.contains(id)));
    let both = format!("<@{SENDER_ID}> <@{SILENT_ID}> ");
    assert!(replies.iter().any(|content| content.starts_with(&both)));
    assert!(replies.iter().any(|content| content.starts_with(&format!("<@{SILENT_ID}> "))));
    assert!(replies.iter().any(|content| !content.contains("<@")));
    assert!(replies.iter().all(|c| (MIN_CHARS..=MAX_CHARS).contains(&c.chars().count())));
    assert!(declared_files::mismatches(&home, &manifest).is_empty());
  }
}
