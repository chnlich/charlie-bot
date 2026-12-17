//! The verdict slot of a verify report's verdict line: its first `|`-separated field. The slot holds a verdict word. A
//! label before the word is dropped. A slot that holds an item tag in place of the word is still a verdict line, with
//! its verdict left unread: the report's trailer settles that verdict.

use std::sync::LazyLock;

use regex::Regex;

use crate::fork_tag;

/// The verdict words a verify line may carry, with the verdict each names.
const VERDICTS: [(&str, Verdict); 4] = [
  ("confirmed", Verdict::Confirmed),
  ("mismatch", Verdict::Mismatch),
  ("mismatch-approval", Verdict::MismatchApproval),
  ("unverifiable", Verdict::Unverifiable),
];

static BARE_TAG: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"^\[?[FS][1-9][0-9]*\]?$").expect("the bare tag pattern is a valid regex")
});

/// One verdict's kind, as its line's first field names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
  Confirmed,
  Mismatch,
  MismatchApproval,
  Unverifiable,
}

/// The parts of a line that may be a verdict line. `verdict` is `None` when the slot holds no verdict word. `fields`
/// holds the claim, the anchor and the evidence, in that order; a `|` after the third field stays in the evidence.
#[derive(Debug)]
pub struct Shape<'a> {
  pub verdict: Option<Verdict>,
  pub fields: Vec<&'a str>,
}

/// The shape of `line` when it may be a verdict line, or `None` when it is not one. A line with no `|` is not one.
/// A line is one when its slot holds a verdict word, or when its slot holds an item tag alone and the next field leads
/// with an item tag, or when it has three fields and the first leads with an item tag.
pub fn shape_of(line: &str) -> Option<Shape<'_>> {
  if !line.contains('|') {
    return None;
  }
  let fields: Vec<&str> = line.splitn(4, '|').map(str::trim).collect();
  if let Some(verdict) = verdict_word(fields[0]) {
    return Some(Shape { verdict: Some(verdict), fields: fields[1..].to_vec() });
  }
  if fields.len() == 4
    && BARE_TAG.is_match(fields[0])
    && fork_tag::leading_kind(fields[1]).is_some()
  {
    return Some(Shape { verdict: None, fields: fields[1..].to_vec() });
  }
  let claim_led: Vec<&str> = line.splitn(3, '|').map(str::trim).collect();
  if claim_led.len() == 3 && fork_tag::leading_kind(claim_led[0]).is_some() {
    return Some(Shape { verdict: None, fields: claim_led });
  }
  None
}

/// The verdict word that names `verdict`.
pub fn word(verdict: Verdict) -> &'static str {
  VERDICTS
    .iter()
    .find(|(_, known)| *known == verdict)
    .map(|(name, _)| *name)
    .expect("every verdict has a word in VERDICTS")
}

/// The verdict a slot names: its text after any leading label, when that text is a verdict word.
fn verdict_word(slot: &str) -> Option<Verdict> {
  let word = fork_tag::strip_leading(slot).trim();
  VERDICTS.iter().find(|(name, _)| *name == word).map(|(_, verdict)| *verdict)
}
