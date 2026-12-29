//! One message of the block that a draft's cold read gets around the message that the draft names.

use serde::Serialize;

/// The most characters of one message other than the named one and a page (`asked_seen`). The named message is whole.
pub(crate) const MESSAGE_CHARS: usize = 4000;

/// One message of the block.
#[derive(Debug, Serialize)]
pub(crate) struct Message {
  /// `operator`, `session` (what this session wrote), `draft card`, `someone else`, `waiting item` or `page`.
  pub(crate) from: &'static str,
  pub(crate) text: String,
  /// Whether this is the message the draft names.
  pub(crate) named: bool,
}

impl Message {
  /// Another message than the named one, cut at `limit` characters.
  pub(crate) fn other(from: &'static str, text: &str, limit: usize) -> Self {
    Self { from, text: text.chars().take(limit).collect(), named: false }
  }
}
