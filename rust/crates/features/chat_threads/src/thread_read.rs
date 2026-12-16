//! The read window that every chat channel's thread read shares: where the window starts, which unread messages it
//! acks, how many it leaves out, and the field names of the reply's message view.
//!
//! A channel crate pages its own thread through its client and builds its own message views from this module's field
//! names. The window itself is this module's rule, so a channel's read answers the same messages and moves the same
//! read point.

use std::collections::HashSet;
use std::sync::Arc;

use charliebot_session_api::Handles;
use serde_json::{Value, json};

use crate::thread_entry::{ThreadAdapter, ThreadReplyError, ack_messages};

/// The reply field that counts the unread messages the window leaves out.
pub const MORE_UNREAD: &str = "more_unread";

/// The reply field that holds the messages the read answers, in the read's own order.
pub const MESSAGES: &str = "messages";

/// The reply field that holds one message view's id.
pub const ID: &str = "id";

/// The reply field that holds the platform account id that wrote the message.
pub const AUTHOR_ID: &str = "author_id";

/// The reply field that holds the configured person name of the message's author, when the config names the author.
pub const PERSON: &str = "person";

/// The reply field that holds the message's timestamp in the platform's format.
pub const TIMESTAMP: &str = "timestamp";

/// The reply field that holds the message's text.
pub const CONTENT: &str = "content";

/// The reply field that counts the messages older than an earlier-history page, which that page leaves out.
pub const MORE_OLDER: &str = "more_older";

/// The reply field that marks a message the read point still counts as unread.
pub const UNREAD: &str = "unread";

/// The reply field that marks the message a pending summon answers.
pub const SUMMON: &str = "summon";

/// The thread listing a read answers from, and the state that picks its window.
pub struct ThreadRead<'a, M> {
  /// The thread's messages, oldest first.
  pub messages: &'a [M],
  /// The ids of the thread's unread messages.
  pub unread_ids: &'a HashSet<String>,
  /// The ids of the messages that carry a pending summon.
  pub pending: &'a HashSet<String>,
  /// The session's read point before the ack.
  pub read_point: Option<&'a str>,
  /// The most messages the window holds.
  pub limit: usize,
}

impl<M> ThreadRead<'_, M> {
  /// The window's first index, the index one past its last, and the unread count it leaves out. It starts at the
  /// oldest pending summon's message when that message and the oldest unread message fit inside one `limit`-sized
  /// window, and otherwise at the oldest unread message, so a positive `limit` puts an unread message in the window.
  /// Without an unread message it starts at the oldest pending summon's message, and with neither it holds the newest
  /// `limit` messages.
  fn bounds(&self, message_id: impl Fn(&M) -> &str) -> (usize, usize, usize) {
    let unread = |message: &M| self.unread_ids.contains(message_id(message));
    let summoned = |message: &M| self.pending.contains(message_id(message));
    let first_unread = self.messages.iter().position(unread);
    let first_summon = self.messages.iter().position(summoned);
    let first = match (first_unread, first_summon) {
      (Some(unread), Some(summon)) if summon < unread && unread - summon < self.limit => summon,
      (Some(unread), _) => unread,
      (None, Some(summon)) => summon,
      (None, None) => self.messages.len().saturating_sub(self.limit),
    };
    let last = first + self.limit.min(self.messages.len() - first);
    let unread_in_window =
      self.messages[first..last].iter().filter(|message| unread(message)).count();
    (first, last, self.unread_ids.len() - unread_in_window)
  }
}

/// The slice of the thread's messages that a read answers with, the unread it leaves out, and the read point the ack
/// left.
pub struct ReadWindow {
  /// The index of the window's first message.
  pub first: usize,
  /// The index one past the window's last message.
  pub last: usize,
  /// The unread messages outside the window.
  pub more_unread: usize,
  /// The session's read point after the window's unread messages are acked, and the read point as it stood when the
  /// window holds no unread message.
  pub read_point: Value,
}

/// Pick the window and ack its unread messages. It answers the window's bounds as indices into `read.messages`, so the
/// caller builds its own views from that slice.
pub async fn read_window<A, M>(
  adapter: &Arc<A>,
  handles: &Arc<Handles>,
  session_id: &str,
  thread: &str,
  read: ThreadRead<'_, M>,
  message_id: impl Fn(&M) -> &str,
) -> Result<ReadWindow, ThreadReplyError>
where
  A: ThreadAdapter + 'static,
{
  let (first, last, more_unread) = read.bounds(&message_id);
  let unread_in_window: Vec<String> = read.messages[first..last]
    .iter()
    .filter(|message| read.unread_ids.contains(message_id(message)))
    .map(|message| message_id(message).to_string())
    .collect();
  let mut read_point = json!(read.read_point);
  if !unread_in_window.is_empty() {
    let dyn_adapter: Arc<dyn ThreadAdapter> = adapter.clone();
    let ack =
      ack_messages(&dyn_adapter, handles, session_id, Some(thread), &unread_in_window).await?;
    read_point = ack[adapter.platform().read_point_key().as_str()].clone();
  }
  Ok(ReadWindow { first, last, more_unread, read_point })
}

#[cfg(test)]
mod tests {
  use std::collections::HashSet;

  use super::ThreadRead;

  struct Message {
    id: &'static str,
  }

  fn ids(names: &[&str]) -> HashSet<String> {
    names.iter().map(|name| name.to_string()).collect()
  }

  fn bounds(
    message_names: &[&'static str],
    unread: &[&str],
    pending: &[&str],
    limit: usize,
  ) -> (usize, usize, usize) {
    let messages: Vec<Message> = message_names.iter().map(|id| Message { id }).collect();
    let unread_ids = ids(unread);
    let pending_ids = ids(pending);
    let read = ThreadRead {
      messages: &messages,
      unread_ids: &unread_ids,
      pending: &pending_ids,
      read_point: None,
      limit,
    };
    read.bounds(|message| message.id)
  }

  #[test]
  fn the_window_starts_at_the_oldest_unread_message() {
    assert_eq!(bounds(&["a", "b", "c", "d", "e"], &["c", "d", "e"], &[], 2), (2, 4, 1));
  }

  #[test]
  fn a_pending_summon_older_than_the_oldest_unread_opens_the_window() {
    assert_eq!(bounds(&["a", "b", "c", "d", "e"], &["d"], &["c"], 2), (2, 4, 0));
  }

  #[test]
  fn a_pending_summon_too_far_before_the_oldest_unread_leaves_the_window_to_the_unread() {
    assert_eq!(bounds(&["a", "b", "c", "d", "e"], &["d"], &["b"], 2), (3, 5, 0));
  }

  #[test]
  fn a_limit_of_one_still_windows_the_oldest_unread() {
    assert_eq!(bounds(&["a", "b", "c"], &["c"], &["b"], 1), (2, 3, 0));
  }

  #[test]
  fn repeated_reads_behind_a_pending_summon_cover_the_thread_without_repeating_a_window() {
    let message_names = ["a", "b", "c", "d", "e", "f"];
    let messages: Vec<Message> = message_names.iter().map(|id| Message { id }).collect();
    let pending_ids = ids(&["a"]);
    let mut unread_ids = ids(&["b", "c", "d", "e", "f"]);
    let mut windows = Vec::new();
    let mut more_unread = Vec::new();
    for _ in 0..message_names.len() {
      let read = ThreadRead {
        messages: &messages,
        unread_ids: &unread_ids,
        pending: &pending_ids,
        read_point: None,
        limit: 2,
      };
      let (first, last, left_out) = read.bounds(|message| message.id);
      windows.push((first, last));
      more_unread.push(left_out);
      for message in &messages[first..last] {
        unread_ids.remove(message.id);
      }
      if left_out == 0 {
        break;
      }
    }

    assert_eq!(windows, [(0, 2), (2, 4), (4, 6)]);
    assert_eq!(more_unread, [4, 2, 0]);
    assert!(unread_ids.is_empty());
  }

  #[test]
  fn the_newest_limit_messages_answer_when_nothing_is_unread_or_pending() {
    assert_eq!(bounds(&["a", "b", "c", "d", "e"], &[], &[], 2), (3, 5, 0));
  }

  #[test]
  fn a_limit_past_the_listing_holds_every_message() {
    assert_eq!(bounds(&["a", "b"], &["a"], &[], 10), (0, 2, 0));
  }

  #[test]
  fn the_largest_limit_still_holds_the_pending_summon_and_unread() {
    assert_eq!(bounds(&["a", "b", "c"], &["c"], &["b"], usize::MAX), (1, 3, 0));
  }
}
