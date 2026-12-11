//! The intake refusal log: one INFO line for each message that a listened place does not take, naming the reason. A line
//! is written only where a session listens, so a place nobody listens to costs no line. The service log is its only
//! sink; the session page shows none of it.

use std::path::Path;

use charliebot_core::event_types;
use charliebot_store::listener_files::{self, ListenerFile};

use crate::listener::place::split_key;
use crate::thread_base::{ThreadPlatform, ThreadReplyError};

/// Why a listened place did not take a message. Each variant is the `result` its log line carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
  /// The event is not a new message: an edit, a deletion or another subtype.
  NotNewMessage,
  /// The channel and thread match a listened place, but the message's workspace is not that place's.
  WorkspaceMismatch,
  /// The sender is outside the roster that the thread's `@` opened, or a bot's post in such a thread.
  SenderNotOnRoster,
  /// The listening session is archived, so it takes no input.
  SessionArchived,
  /// The listener file moved away or changed its session while the message was being stored.
  ListenerMoved,
  /// The sender is neither a person nor an app.
  UnknownSender,
}

impl Refusal {
  /// The `result` field of the refusal line.
  pub fn result(self) -> &'static str {
    match self {
      Refusal::NotNewMessage => "not_new_message",
      Refusal::WorkspaceMismatch => "workspace_mismatch",
      Refusal::SenderNotOnRoster => "sender_not_on_roster",
      Refusal::SessionArchived => "session_archived",
      Refusal::ListenerMoved => event_types::LISTENER_MOVED,
      Refusal::UnknownSender => "unknown_sender",
    }
  }
}

/// Write the refusal line of one message: the platform's `<platform>_intake_decision` event, with the session that
/// listens, the place (its listener file key), the message id and the result.
pub fn log(platform: &ThreadPlatform, session_id: &str, place: &str, message_id: &str, refusal: Refusal) {
  let event = format!("{}_intake_decision", platform.name);
  tracing::info!(event = %event, session = %session_id, place = %place, message_id = %message_id, result = %refusal.result());
}

/// The channel part of a listener file key: the middle field of a thread key or of a channel key.
fn channel_of_key(key: &str) -> Option<&str> {
  split_key(key, 3).or_else(|| split_key(key, 2)).map(|parts| parts[1])
}

/// The listened place that a channel, and a thread of it when `thread` names one, reaches: the thread's own listener
/// file first, else the channel's. With no thread, any listener file of the channel counts. The file is read only for
/// the place that matches, so a channel nobody listens to reads nothing.
pub fn listened_place(
  home: &Path,
  platform: &ThreadPlatform,
  channel: &str,
  thread: Option<&str>,
) -> Result<Option<(String, ListenerFile)>, ThreadReplyError> {
  let keys = listener_files::listener_keys(home, platform.name)?;
  let found = match thread {
    Some(thread) => keys
      .iter()
      .find(|key| split_key(key, 3).is_some_and(|parts| parts[1] == channel && parts[2] == thread))
      .or_else(|| keys.iter().find(|key| split_key(key, 2).is_some_and(|parts| parts[1] == channel))),
    None => keys.iter().find(|key| channel_of_key(key) == Some(channel)),
  };
  listened(home, platform, found)
}

/// The listened place that names `id` as its channel part or its thread part, for a platform whose messages carry only
/// the thread's own id (Discord's thread messages name the thread as their channel).
pub fn listened_place_naming(
  home: &Path,
  platform: &ThreadPlatform,
  id: &str,
) -> Result<Option<(String, ListenerFile)>, ThreadReplyError> {
  let keys = listener_files::listener_keys(home, platform.name)?;
  let found =
    keys.iter().find(|key| channel_of_key(key) == Some(id) || split_key(key, 3).is_some_and(|parts| parts[2] == id));
  listened(home, platform, found)
}

fn listened(
  home: &Path,
  platform: &ThreadPlatform,
  found: Option<&String>,
) -> Result<Option<(String, ListenerFile)>, ThreadReplyError> {
  let Some(key) = found else {
    return Ok(None);
  };
  Ok(listener_files::read_listener(home, platform.name, key)?.map(|file| (key.clone(), file)))
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::platforms::slack::thread_contract::SLACK;
  use charliebot_core::test_support::LogCapture;

  /// Write a listener file of Slack's directory the way `write_listener` lays it out.
  fn listen(home: &Path, key: &str, session: &str) {
    let dir = home.join(listener_files::LISTENERS_DIR).join("slack");
    std::fs::create_dir_all(&dir).expect("a platform directory");
    let text = format!(r#"{{"session_id": "{session}", "label": "Slack", "read_points": {{}}}}"#);
    std::fs::write(dir.join(format!("{key}.json")), text).expect("a listener file");
  }

  #[test]
  fn each_refusal_names_its_result() {
    let cases = [
      (Refusal::NotNewMessage, "not_new_message"),
      (Refusal::WorkspaceMismatch, "workspace_mismatch"),
      (Refusal::SenderNotOnRoster, "sender_not_on_roster"),
      (Refusal::SessionArchived, "session_archived"),
      (Refusal::ListenerMoved, "listener_moved"),
      (Refusal::UnknownSender, "unknown_sender"),
    ];
    for (refusal, result) in cases {
      assert_eq!(refusal.result(), result);
    }
  }

  /// Capture the one refusal line `log` writes for `refusal` at Slack's place `T1-C1-1.0`.
  fn refusal_line(refusal: Refusal) -> String {
    let capture = LogCapture::default();
    {
      let _guard = capture.install();
      log(&SLACK, "s-1", "T1-C1-1.0", "1.5", refusal);
    }
    capture.text()
  }

  /// Assert that the refusal line of `refusal` is one INFO line naming the event, session, place, message id and result.
  fn assert_refusal_line(refusal: Refusal) {
    let text = refusal_line(refusal);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 1, "{text}");
    let line = lines[0];
    assert!(line.contains("INFO"), "{line}");
    assert!(line.contains("slack_intake_decision"), "{line}");
    assert!(line.contains("session=s-1"), "{line}");
    assert!(line.contains("place=T1-C1-1.0"), "{line}");
    assert!(line.contains("message_id=1.5"), "{line}");
    assert!(line.contains(&format!("result={}", refusal.result())), "{line}");
  }

  macro_rules! refusal_line_test {
    ($name:ident, $refusal:expr) => {
      #[test]
      fn $name() {
        assert_refusal_line($refusal);
      }
    };
  }

  refusal_line_test!(a_not_new_message_writes_its_refusal_line, Refusal::NotNewMessage);
  refusal_line_test!(a_workspace_mismatch_writes_its_refusal_line, Refusal::WorkspaceMismatch);
  refusal_line_test!(a_roster_refusal_writes_its_refusal_line, Refusal::SenderNotOnRoster);
  refusal_line_test!(an_archived_session_writes_its_refusal_line, Refusal::SessionArchived);
  refusal_line_test!(a_moved_listener_writes_its_refusal_line, Refusal::ListenerMoved);
  refusal_line_test!(an_unknown_sender_writes_its_refusal_line, Refusal::UnknownSender);

  #[test]
  fn a_place_nobody_listens_to_names_no_place() {
    let home = tempfile::tempdir().expect("a scratch home");
    assert!(listened_place(home.path(), &SLACK, "C1", Some("1.0")).expect("reads").is_none());
    assert!(listened_place(home.path(), &SLACK, "C1", None).expect("reads").is_none());
  }

  #[test]
  fn a_thread_file_then_a_channel_file_answers_a_threaded_message() {
    let home = tempfile::tempdir().expect("a scratch home");
    listen(home.path(), "T1-C1-1.0", "s-thread");
    listen(home.path(), "T1-C2", "s-channel");
    let (key, file) = listened_place(home.path(), &SLACK, "C1", Some("1.0")).expect("reads").expect("listened");
    assert_eq!((key.as_str(), file.session_id.as_str()), ("T1-C1-1.0", "s-thread"));
    let (key, file) = listened_place(home.path(), &SLACK, "C2", Some("9.0")).expect("reads").expect("listened");
    assert_eq!((key.as_str(), file.session_id.as_str()), ("T1-C2", "s-channel"));
    // A channel with a thread listener and no channel listener answers any top-level message of its channel.
    let (key, _) = listened_place(home.path(), &SLACK, "C1", None).expect("reads").expect("listened");
    assert_eq!(key, "T1-C1-1.0");
    assert!(listened_place(home.path(), &SLACK, "C1", Some("2.0")).expect("reads").is_none());
  }
}
