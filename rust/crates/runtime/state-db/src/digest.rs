//! The content digest a finish check compares: one 128-bit value over a session's stored session row, run rows
//! and message rows, so the check verifies every session's content without shipping the documents. The same rows
//! always give the same digest on either side of the comparison.

use crate::{FileMark, MessageRow, RunRow, SessionRow};

/// FNV-1a over the stored columns of `session`, `runs` and `messages`, in a canonical order. Generated columns
/// take no part: they recompute from `doc` and `facts`, so the stored fields are the whole content.
pub fn rows_digest<'a>(
  session: Option<&SessionRow>,
  runs: impl IntoIterator<Item = &'a RunRow>,
  messages: impl IntoIterator<Item = &'a MessageRow>,
) -> u128 {
  let mut hash = Fnv::new();
  match session {
    Some(session) => {
      hash.field(b"s");
      hash.text(&session.doc);
      hash.text(&session.facts);
      hash.mark(session.meta_sig);
      hash.mark(session.log_sig);
      hash.mark(session.runs_sig);
      hash.opt_text(session.msg_sig.as_deref());
    }
    None => hash.field(b"-"),
  }
  let mut runs: Vec<&RunRow> = runs.into_iter().collect();
  runs.sort_by(|a, b| a.id.cmp(&b.id));
  hash.number(runs.len() as u64);
  for run in runs {
    hash.field(b"r");
    hash.text(&run.id);
    hash.text(&run.doc);
    hash.text(&run.facts);
    hash.mark(run.file_sig);
  }
  let mut messages: Vec<&MessageRow> = messages.into_iter().collect();
  messages.sort_by(|a, b| a.id.cmp(&b.id));
  hash.number(messages.len() as u64);
  for message in messages {
    hash.field(b"m");
    hash.text(&message.session_id);
    hash.text(&message.id);
    hash.number(message.seq as u64);
    hash.text(&message.kind);
    hash.opt_text(message.request_id.as_deref());
    hash.text(&message.state);
    hash.opt_text(message.run_id.as_deref());
    hash.opt_text(message.delivered_run.as_deref());
    hash.opt_text(message.no_wake.map(|flag| if flag { "1" } else { "0" }));
    hash.opt_text(message.place.as_deref());
    hash.text(&message.text);
    hash.text(&message.digest);
    hash.text(&message.data);
  }
  hash.finish()
}

/// FNV-1a with a 128-bit state; every field is length-prefixed so no two layouts share a byte stream.
struct Fnv(u128);

impl Fnv {
  fn new() -> Self {
    Self(0x6c62_272e_07bb_0142_62b8_2175_6295_c58d)
  }

  fn byte(&mut self, byte: u8) {
    self.0 ^= u128::from(byte);
    self.0 = self.0.wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013b);
  }

  fn number(&mut self, number: u64) {
    for byte in number.to_le_bytes() {
      self.byte(byte);
    }
  }

  fn field(&mut self, tag: &[u8]) {
    self.number(tag.len() as u64);
    for &byte in tag {
      self.byte(byte);
    }
  }

  fn text(&mut self, text: &str) {
    self.number(text.len() as u64);
    for &byte in text.as_bytes() {
      self.byte(byte);
    }
  }

  fn opt_text(&mut self, text: Option<&str>) {
    match text {
      Some(text) => self.text(text),
      None => self.field(b"-"),
    }
  }

  fn mark(&mut self, mark: Option<FileMark>) {
    match mark {
      Some(mark) => self.text(&mark.to_string()),
      None => self.field(b"-"),
    }
  }

  fn finish(self) -> u128 {
    self.0
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn session(id: &str) -> SessionRow {
    SessionRow::new(id, format!(r#"{{"id":"{id}"}}"#), r#"{"state":"open"}"#)
  }

  fn run(id: &str, session: &str) -> RunRow {
    RunRow::new(id, session, format!(r#"{{"id":"{id}"}}"#), r#"{"outcome":"success"}"#)
  }

  fn message(id: &str, session: &str) -> MessageRow {
    let mut row = MessageRow::new(session, id);
    row.seq = 1;
    row.kind = "user".to_string();
    row.state = "waiting".to_string();
    row.digest = "d".to_string();
    row.data = "{}".to_string();
    row
  }

  #[test]
  fn the_same_rows_digest_the_same() {
    let mut row = session("s");
    row.meta_sig = Some(FileMark::agreed(3, 4));
    row.msg_sig = Some("m".to_string());
    let runs = [run("r1", "s"), run("r2", "s")];
    let messages = [message("u1", "s"), message("u2", "s")];
    let digest = rows_digest(Some(&row), &runs, &messages);
    assert_eq!(digest, rows_digest(Some(&row), &runs, &messages));
    // Run and message order does not matter: the digest sorts by id.
    assert_eq!(digest, rows_digest(Some(&row), runs.iter().rev(), messages.iter().rev()));
  }

  #[test]
  fn a_changed_field_changes_the_digest() {
    let row = session("s");
    let runs = [run("r1", "s")];
    let messages = [message("u1", "s")];
    let base = rows_digest(Some(&row), &runs, &messages);
    let mut doc_changed = session("s");
    doc_changed.doc = r#"{"id":"s","name":"new"}"#.to_string();
    assert_ne!(base, rows_digest(Some(&doc_changed), &runs, &messages));
    let mut facts_changed = session("s");
    facts_changed.facts = r#"{"state":"closed"}"#.to_string();
    assert_ne!(base, rows_digest(Some(&facts_changed), &runs, &messages));
    let mut marked = session("s");
    marked.log_sig = Some(FileMark::agreed(1, 2));
    assert_ne!(base, rows_digest(Some(&marked), &runs, &messages));
    let mut msg_marked = session("s");
    msg_marked.msg_sig = Some("m".to_string());
    assert_ne!(base, rows_digest(Some(&msg_marked), &runs, &messages));
    assert_ne!(base, rows_digest(None, &runs, &messages));
    assert_ne!(base, rows_digest(Some(&row), [], &messages));
    assert_ne!(base, rows_digest(Some(&row), &runs, []));
    let mut run_changed = run("r1", "s");
    run_changed.facts = r#"{"outcome":"failed"}"#.to_string();
    assert_ne!(base, rows_digest(Some(&row), [&run_changed], &messages));
    let mut message_changed = message("u1", "s");
    message_changed.state = "done".to_string();
    assert_ne!(base, rows_digest(Some(&row), &runs, [&message_changed]));
    let mut message_run = message("u1", "s");
    message_run.run_id = Some("r9".to_string());
    assert_ne!(base, rows_digest(Some(&row), &runs, [&message_run]));
  }
}
