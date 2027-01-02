//! The `msg_sig` of a session's message rows: the position in the history they cover, and the hash of the file marks
//! they were written under. One mark's share can be replaced without reading the others.

use charliebot_core::text_repr::sha256_hex;
use charliebot_state_db::{FileMark, RunRow, SessionRow};

/// Where a session's message rows stand in its history: the fold's covered lines, the indexed
/// events and the last indexed id's hash. `msg_sig` carries it, so a live change names the rows it
/// moved without re-deriving the session.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct MessagePosition {
  /// The fold's `covered`: every parsed event line, indexed or not.
  pub lines: usize,
  /// The indexed events: the unique string ids, first occurrences.
  pub events: usize,
  /// `event_id_hash` of the last indexed event's id; 0 when the index is empty.
  pub last: u64,
}

/// A stored `msg_sig`: the position the rows cover and the hash of the marks they were written under.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct MessageSig {
  pub position: MessagePosition,
  pub marks: u64,
}

/// Parse a `msg_sig` of this version's form `m3:<lines>:<events>:<last id hash>:<marks hash>`.
/// `None` for an older version's text and anything else, which owes a whole derivation.
pub(crate) fn parse_message_sig(text: &str) -> Option<MessageSig> {
  let mut parts = text.split(':');
  if parts.next()? != "m3" {
    return None;
  }
  let position = MessagePosition {
    lines: parts.next()?.parse().ok()?,
    events: parts.next()?.parse().ok()?,
    last: u64::from_str_radix(parts.next()?, 16).ok()?,
  };
  let marks = u64::from_str_radix(parts.next()?, 16).ok()?;
  if parts.next().is_some() {
    return None;
  }
  Some(MessageSig { position, marks })
}

/// The `msg_sig` text of `position` written under `marks`. The leading `m3` versions the
/// derivation: a change to what the rows hold bumps it and re-derives every session once.
pub(crate) fn message_sig_text(position: &MessagePosition, marks: u64) -> String {
  format!("m3:{}:{}:{:016x}:{:016x}", position.lines, position.events, position.last, marks)
}

/// One mark's share of [`marks_hash`]: a hash of its tag and text, so each mark replaces its own.
pub(crate) fn mark_part(tag: &str, mark: &Option<FileMark>) -> u64 {
  let text = mark.map_or_else(|| "-".to_string(), |mark| mark.to_string());
  u64::from_str_radix(&sha256_hex(&format!("{tag}{text}"))[..16], 16).unwrap_or(0)
}

/// One run's share of [`marks_hash`], replaceable on its own: a run pass swaps it when the run's
/// mark moves, without reading the session's other marks.
pub(crate) fn run_mark_part(run_id: &str, mark: &Option<FileMark>) -> u64 {
  mark_part(&format!("run:{run_id}="), mark)
}

/// The hash of every mark the message rows derive from: the session row's three and each run row's,
/// XORed so one mark's share is replaced without reading the others.
pub(crate) fn marks_hash(session: &SessionRow, runs: &[RunRow]) -> u64 {
  let mut hash = mark_part("meta:", &session.meta_sig)
    ^ mark_part("log:", &session.log_sig)
    ^ mark_part("runs:", &session.runs_sig);
  for run in runs {
    hash ^= run_mark_part(&run.id, &run.file_sig);
  }
  hash
}
