//! The content digest a finish check compares: one 128-bit value over a session's stored session row and run rows,
//! so the check verifies every session's content without shipping the documents. The same rows always give the
//! same digest on either side of the comparison.

use crate::{FileMark, RunRow, SessionRow};

/// FNV-1a over the stored columns of `session` and `runs`, in a canonical order. Generated columns take no part:
/// they recompute from `doc` and `facts`, so the stored fields are the whole content.
pub fn rows_digest<'a>(
  session: Option<&SessionRow>,
  runs: impl IntoIterator<Item = &'a RunRow>,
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

  #[test]
  fn the_same_rows_digest_the_same() {
    let mut row = session("s");
    row.meta_sig = Some(FileMark::agreed(3, 4));
    let runs = [run("r1", "s"), run("r2", "s")];
    let digest = rows_digest(Some(&row), &runs);
    assert_eq!(digest, rows_digest(Some(&row), &runs));
    // Run order does not matter: the digest sorts by id.
    assert_eq!(digest, rows_digest(Some(&row), runs.iter().rev()));
  }

  #[test]
  fn a_changed_field_changes_the_digest() {
    let row = session("s");
    let runs = [run("r1", "s")];
    let base = rows_digest(Some(&row), &runs);
    let mut doc_changed = session("s");
    doc_changed.doc = r#"{"id":"s","name":"new"}"#.to_string();
    assert_ne!(base, rows_digest(Some(&doc_changed), &runs));
    let mut facts_changed = session("s");
    facts_changed.facts = r#"{"state":"closed"}"#.to_string();
    assert_ne!(base, rows_digest(Some(&facts_changed), &runs));
    let mut marked = session("s");
    marked.log_sig = Some(FileMark::agreed(1, 2));
    assert_ne!(base, rows_digest(Some(&marked), &runs));
    assert_ne!(base, rows_digest(None, &runs));
    assert_ne!(base, rows_digest(Some(&row), []));
    let mut run_changed = run("r1", "s");
    run_changed.facts = r#"{"outcome":"failed"}"#.to_string();
    assert_ne!(base, rows_digest(Some(&row), [&run_changed]));
  }
}
