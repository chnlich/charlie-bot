//! The `taste-cited` check: every choice precedent a page cites must be an active row of the taste store, unless the
//! sentence or parenthetical that cites it names the precedent's historical status. The scan reads the page's visible
//! text (no `style`, `script`, `pre` or `svg` text, no attribute values) with a character-boundary scanner, so it needs
//! no regex dependency.

use std::collections::BTreeSet;
use std::path::Path;

use charliebot_html::{self, BLOCK_TAGS, EventKind, VOID_TAGS};
use serde_json::Value;

use crate::store::{self, RowStatus, Store};

/// Words and phrases that name a precedent's historical status where it is cited.
const HISTORICAL_NOTES: [&str; 9] = [
  "covered",
  "superseded",
  "retracted",
  "historical",
  "已覆盖",
  "已替代",
  "已撤回",
  "旧先例",
  "修订",
];

/// Words that make a `T4` a GPU model rather than a precedent.
const GPU_CONTEXT: [&str; 8] = ["GPU", "NVIDIA", "TESLA", "L4", "A100", "H100", "V100", "显卡"];

/// A range `T<first>–T<last>` expands only up to this many ids; a wider one checks its ends as separate citations.
const MAX_RANGE_SPAN: u64 = 20;

/// Characters that end a sentence for the historical-note search.
const SENTENCE_ENDS: [char; 9] = ['。', '.', '!', '?', '！', '？', ';', '；', '\n'];

/// Characters that end a link word for the URL exclusion.
const LINK_EDGES: [char; 14] =
  ['(', ')', '（', '）', '<', '>', '"', '\'', '，', '。', '、', '；', ';', ','];

/// Elements whose text a reader does not see as page prose.
const HIDDEN_TAGS: [&str; 4] = ["style", "script", "pre", "svg"];

/// The outcome of the check over one page: the precedents it cites, and the reasons any of them fails.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CitationReport {
  pub cited: BTreeSet<String>,
  pub failures: Vec<String>,
}

impl CitationReport {
  /// The `taste-cited` verdict: whether the check passes, and the detail line that names its reasons.
  pub fn outcome(&self) -> (bool, String) {
    if self.cited.is_empty() {
      (true, "no citations".to_owned())
    } else if self.failures.is_empty() {
      (true, format!("{} citation(s) active", self.cited.len()))
    } else {
      (false, self.failures.join("; "))
    }
  }
}

/// The verdict of the check over the HTML page `html`, against the taste store under `home`.
pub fn verdict(html: &str, home: &Path) -> anyhow::Result<(bool, String)> {
  let taste = store::load_store(&store::taste_dir(home))?;
  Ok(check_html(html, &taste)?.outcome())
}

/// The check over one HTML page, against the rows of `taste`.
pub fn check_html(html: &str, taste: &Store) -> anyhow::Result<CitationReport> {
  Ok(check_visible(&visible_text(html, false)?, taste))
}

/// The ids a plain-text line names, under the same token rules as the page check. A report line uses it to find the
/// precedents its finding names.
pub fn named_ids(text: &str) -> BTreeSet<String> {
  citations_in(text)
    .into_iter()
    .filter(|found| found.id != "4" || !gpu_context(text, found.start, found.end))
    .map(|found| found.id)
    .collect()
}

fn check_visible(text: &str, taste: &Store) -> CitationReport {
  let mut report = CitationReport::default();
  let mut judged = BTreeSet::new();
  for found in citations_in(text) {
    if found.id == "4" && gpu_context(text, found.start, found.end) {
      continue;
    }
    report.cited.insert(found.id.clone());
    if !judged.insert(found.id.clone()) {
      continue;
    }
    let row = format!("T{}", found.id);
    let status = match taste.status(&row) {
      None => {
        report.failures.push(format!("{row} is not in the taste table"));
        continue;
      }
      Some(RowStatus::Active) => continue,
      Some(status) => status,
    };
    if annotated(text, found.start, found.end) {
      continue;
    }
    report.failures.push(match status {
      RowStatus::Covered(entry) => {
        format!("{row} is covered by {entry} and is cited without a historical note")
      }
      RowStatus::Superseded(newer) => {
        format!("{row} is superseded by {newer} and is cited without a historical note")
      }
      RowStatus::Retracted(reason) => {
        format!("{row} is retracted ({reason}) and is cited without a historical note")
      }
      RowStatus::Active => unreachable!("an active row passes before the annotation check"),
    });
  }
  report
}

/// One citation in a text: the id it names, and the byte span of its token (a range shares one span).
pub(crate) struct Found {
  pub(crate) id: String,
  pub(crate) start: usize,
  pub(crate) end: usize,
}

/// The decoded text nodes of an HTML page, with block and hidden elements separating adjacent text. With `skip_demo`,
/// the text inside each `.demo` block is left out: a page shows a before and after example there.
pub(crate) fn visible_text(html: &str, skip_demo: bool) -> anyhow::Result<String> {
  let mut text = String::new();
  let mut hidden = Vec::<String>::new();
  // Every open element, with whether it is a `.demo` block. A close tag pops back to its own open element.
  let mut open = Vec::<(String, bool)>::new();
  charliebot_html::parse_with(html, true, |event| match event.kind {
    EventKind::Data if hidden.is_empty() && !open.iter().any(|(_, demo)| *demo) => {
      text.push_str(event.args[0].as_str().expect("HTML data events carry text"));
    }
    EventKind::StartTag => {
      let tag = event.args[0].as_str().expect("HTML start-tag events carry a tag name");
      if hidden.is_empty() && (is_text_boundary(tag) || HIDDEN_TAGS.contains(&tag)) {
        text.push('\n');
      }
      if HIDDEN_TAGS.contains(&tag) {
        hidden.push(tag.to_owned());
      }
      if !VOID_TAGS.contains(&tag) {
        open.push((tag.to_owned(), skip_demo && has_class(&event.args[1], "demo")));
      }
    }
    EventKind::StartEndTag => {
      let tag = event.args[0].as_str().expect("HTML start-end-tag events carry a tag name");
      if hidden.is_empty() && is_text_boundary(tag) {
        text.push('\n');
      }
    }
    EventKind::EndTag => {
      let tag = event.args[0].as_str().expect("HTML end-tag events carry a tag name");
      if let Some(index) = open.iter().rposition(|(open_tag, _)| open_tag.as_str() == tag) {
        open.truncate(index);
      }
      if let Some(index) = hidden.iter().rposition(|hidden_tag| hidden_tag.as_str() == tag) {
        hidden.remove(index);
      }
      if hidden.is_empty() && (is_text_boundary(tag) || HIDDEN_TAGS.contains(&tag)) {
        text.push('\n');
      }
    }
    EventKind::Data
    | EventKind::EntityReference
    | EventKind::CharacterReference
    | EventKind::Comment
    | EventKind::Declaration
    | EventKind::ProcessingInstruction
    | EventKind::UnknownDeclaration => {}
  })?;
  Ok(text)
}

fn is_text_boundary(tag: &str) -> bool {
  tag == "br" || BLOCK_TAGS.contains(&tag)
}

/// Whether a start tag's attributes, as the HTML parser lists them as `[name, value]` pairs, give the element `class`.
fn has_class(attributes: &Value, class: &str) -> bool {
  attributes.as_array().into_iter().flatten().any(|pair| {
    pair[0].as_str() == Some("class")
      && pair[1].as_str().is_some_and(|value| value.split_whitespace().any(|name| name == class))
  })
}

/// Every citation of `text` in order: each id of a range, and each single id, with its token's byte span.
pub(crate) fn citations_in(text: &str) -> Vec<Found> {
  let mut found = Vec::new();
  let mut from = 0;
  while let Some(offset) = text[from..].find('T') {
    let start = from + offset;
    from = start + 1;
    let Some((first, end)) = digits_at(text, start + 1) else {
      continue;
    };
    if !citation_start(text, start) || !citation_end(text, end) || in_link_word(text, start, end) {
      continue;
    }
    if let Some((last, last_end)) = range_end(text, end, &first) {
      let first = first.parse::<u64>().expect("a range has a representable first id");
      found.extend((first..=last).map(|id| Found { id: id.to_string(), start, end: last_end }));
      from = last_end;
      continue;
    }
    found.push(Found { id: first, start, end });
  }
  found
}

/// The id a run of digits starting at `at` names, and the byte after the run. A precedent id starts with 1 to 9.
fn digits_at(text: &str, at: usize) -> Option<(String, usize)> {
  let bytes = text.as_bytes();
  if !matches!(bytes.get(at), Some(b'1'..=b'9')) {
    return None;
  }
  let mut end = at;
  while bytes.get(end).is_some_and(u8::is_ascii_digit) {
    end += 1;
  }
  Some((text[at..end].to_owned(), end))
}

/// The last id of a range `T<first>–T<last>` or `T<first>-T<last>` after the token that ends at `end`, when the range
/// is ascending and within the span limit.
fn range_end(text: &str, end: usize, first: &str) -> Option<(u64, usize)> {
  let dash = if text[end..].starts_with('–') {
    '–'.len_utf8()
  } else if text[end..].starts_with('-') {
    1
  } else {
    return None;
  };
  let tail = end + dash;
  if !text[tail..].starts_with('T') {
    return None;
  }
  let (last, last_end) = digits_at(text, tail + 1)?;
  let first = first.parse::<u64>().ok()?;
  let last = last.parse::<u64>().ok()?;
  let within = last > first && last - first <= MAX_RANGE_SPAN;
  (within && citation_end(text, last_end)).then_some((last, last_end))
}

/// Whether the byte before `start` leaves `T` a token of its own: not a word, path, time or version part.
fn citation_start(text: &str, start: usize) -> bool {
  text[..start]
    .chars()
    .next_back()
    .is_none_or(|prev| !(prev.is_ascii_alphanumeric() || "_/:.-".contains(prev)))
}

/// Whether the character at `end` leaves the id a token of its own.
fn citation_end(text: &str, end: usize) -> bool {
  text[end..].chars().next().is_none_or(|next| !(next.is_ascii_alphanumeric() || next == '_'))
}

/// Whether the whitespace-delimited link word around the token holds a URL scheme.
fn in_link_word(text: &str, start: usize, end: usize) -> bool {
  let is_edge = |c: char| c.is_whitespace() || LINK_EDGES.contains(&c);
  let word_start = text[..start]
    .char_indices()
    .rev()
    .find(|&(_, c)| is_edge(c))
    .map_or(0, |(at, c)| at + c.len_utf8());
  let word_end =
    text[end..].char_indices().find(|&(_, c)| is_edge(c)).map_or(text.len(), |(at, _)| end + at);
  text[word_start..word_end].contains("://")
}

/// Whether a GPU term stands within 24 characters before or 12 characters after a `T4` token.
pub(crate) fn gpu_context(text: &str, start: usize, end: usize) -> bool {
  let before: String =
    text[..start].chars().rev().take(24).collect::<Vec<_>>().into_iter().rev().collect();
  let after: String = text[end..].chars().take(12).collect();
  let window = format!("{before}{after}").to_ascii_uppercase();
  GPU_CONTEXT.iter().any(|term| window.contains(&term.to_ascii_uppercase()))
}

/// Whether the sentence or the adjacent parenthetical around the token names a historical status.
fn annotated(text: &str, start: usize, end: usize) -> bool {
  let sentence = sentence_around(text, start, end);
  let parenthetical = parenthetical_around(text, start, end);
  [sentence, parenthetical].iter().any(|scope| {
    let lower = scope.to_lowercase();
    HISTORICAL_NOTES.iter().any(|note| names_note(&lower, note))
  })
}

/// Whether `lower` names the note. An English note must start a word of its own, so `covered` does not match
/// `discovered` or `uncovered`; a CJK note has no word boundary and matches anywhere.
fn names_note(lower: &str, note: &str) -> bool {
  lower.match_indices(note).any(|(at, _)| {
    !note.is_ascii()
      || lower[..at].chars().next_back().is_none_or(|prev| !prev.is_ascii_alphanumeric())
  })
}

fn sentence_around(text: &str, start: usize, end: usize) -> &str {
  let from = text[..start]
    .char_indices()
    .rev()
    .find(|&(_, c)| SENTENCE_ENDS.contains(&c))
    .map_or(0, |(at, c)| at + c.len_utf8());
  let to = text[end..]
    .char_indices()
    .find(|&(_, c)| SENTENCE_ENDS.contains(&c))
    .map_or(text.len(), |(at, _)| end + at);
  &text[from..to]
}

/// The text inside the parenthetical that opens right after the token or closes right before it.
fn parenthetical_around(text: &str, start: usize, end: usize) -> &str {
  if text[end..].starts_with(['(', '（'])
    && let Some(close) = text[end..].find([')', '）'])
  {
    return &text[end..end + close];
  }
  if text[..start].ends_with([')', '）'])
    && let Some(open) = text[..start].rfind(['(', '（'])
  {
    return &text[open..start];
  }
  ""
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::store::{Mark, MarkStatus, Record, Row, RowKind, Source, SourceRef};

  /// The ids of a text's citations in order, before any dedupe, for the scan's boundary rules.
  fn ids(text: &str) -> Vec<u64> {
    citations_in(text).into_iter().map(|found| found.id.parse().unwrap()).collect()
  }

  fn row(id: &str, supersedes: Option<&str>) -> Record {
    Record::Row(Box::new(Row {
      id: id.to_owned(),
      decided_at: "2026-01-01T00:00:00Z".to_owned(),
      domain: "engineering/git-workflow".to_owned(),
      kind: RowKind::Choice,
      situation: "a situation".to_owned(),
      options: vec!["a".to_owned(), "b".to_owned()],
      recommended: None,
      chosen: "a".to_owned(),
      reason: "a reason".to_owned(),
      source: Source {
        session_id: "s".to_owned(),
        url: "u".to_owned(),
        reference: SourceRef::Event("e".to_owned()),
        comment_item: None,
      },
      supersedes: supersedes.map(str::to_owned),
    }))
  }

  /// Active T1 and T2; T3 covered; T5 superseded by T6; T7 retracted; T6 active.
  fn taste() -> Store {
    Store {
      records: vec![
        row("T1", None),
        row("T2", None),
        row("T3", None),
        row("T5", None),
        row("T6", Some("T5")),
        row("T7", None),
        Record::Mark(Mark {
          row: "T3".to_owned(),
          status: MarkStatus::Covered("memory entry".to_owned()),
        }),
        Record::Mark(Mark {
          row: "T7".to_owned(),
          status: MarkStatus::Retracted("wrong source".to_owned()),
        }),
      ],
    }
  }

  fn failures(html: &str) -> Vec<String> {
    check_html(html, &taste()).unwrap().failures
  }

  #[test]
  fn an_active_citation_passes_and_a_missing_one_fails() {
    assert!(failures("<p>The choice is T1 and T6.</p>").is_empty());
    assert_eq!(failures("<p>See T999.</p>"), vec!["T999 is not in the taste table".to_owned()]);
  }

  #[test]
  fn an_unannotated_historical_citation_fails_with_its_target() {
    assert_eq!(
      failures("<p>T3 applies here.</p>"),
      vec!["T3 is covered by memory entry and is cited without a historical note".to_owned()]
    );
    assert_eq!(
      failures("<p>Use T5 for this.</p>"),
      vec!["T5 is superseded by T6 and is cited without a historical note".to_owned()]
    );
    assert_eq!(
      failures("<p>Use T7 for this.</p>"),
      vec!["T7 is retracted (wrong source) and is cited without a historical note".to_owned()]
    );
  }

  #[test]
  fn an_annotated_historical_citation_passes() {
    assert!(failures("<p>The covered precedent T3 is kept for history.</p>").is_empty());
    assert!(failures("<p>旧先例 T5（已替代）被 T6 取代。</p>").is_empty());
    assert!(failures("<p>T7 (已撤回) is not the basis.</p>").is_empty());
    assert!(failures("<p>T3 is historically kept.</p>").is_empty());
  }

  #[test]
  fn an_english_note_inside_a_longer_word_is_no_annotation() {
    assert_eq!(
      failures("<p>We discovered that T3 applies here.</p>"),
      vec!["T3 is covered by memory entry and is cited without a historical note".to_owned()]
    );
    assert_eq!(
      failures("<p>The uncovered gap needs T3.</p>"),
      vec!["T3 is covered by memory entry and is cited without a historical note".to_owned()]
    );
  }

  #[test]
  fn a_range_expands_and_checks_each_id() {
    assert_eq!(ids("T1–T4"), vec![1, 2, 3, 4]);
    assert_eq!(ids("T1-T3"), vec![1, 2, 3]);
    assert_eq!(
      failures("<p>T1652–T1654 apply.</p>"),
      vec![
        "T1652 is not in the taste table".to_owned(),
        "T1653 is not in the taste table".to_owned(),
        "T1654 is not in the taste table".to_owned(),
      ]
    );
  }

  #[test]
  fn a_descending_or_wide_range_checks_its_ends_as_separate_citations() {
    assert_eq!(ids("T5–T2"), vec![5, 2]);
    assert_eq!(ids("T1–T30"), vec![1, 30]);
  }

  /// The ids the page check counts as citations, against a store that holds none of them.
  fn cited(html: &str) -> BTreeSet<String> {
    check_html(html, &taste()).unwrap().cited
  }

  #[test]
  fn timestamps_urls_hidden_elements_zero_and_gpu_models_are_not_citations() {
    assert!(cited("<p>2026-12-04T10:00:00Z</p>").is_empty());
    assert!(cited("<p>see https://example.com/?id=T999 for it</p>").is_empty());
    assert!(cited("<pre>T999</pre>").is_empty());
    assert!(cited("<style>.x::after{content:'T999'}</style>").is_empty());
    assert!(cited("<script>var t = 'T999';</script>").is_empty());
    assert!(cited(concat!("<sv", "g><text>T999</text></svg>")).is_empty());
    assert!(cited("<p><a href=\"/x?T999\">link</a></p>").is_empty());
    assert!(cited("<p>T0 is the memory id</p>").is_empty());
    assert!(cited("<p>runs on NVIDIA T4 cards</p>").is_empty());
    assert!(cited("<p>显卡 T4 行</p>").is_empty());
  }

  #[test]
  fn a_t4_without_gpu_context_is_a_citation() {
    assert_eq!(cited("<p>the precedent T4 holds</p>"), BTreeSet::from(["4".to_owned()]));
    assert!(named_ids("NVIDIA T4").is_empty());
    assert_eq!(named_ids("precedent T4"), BTreeSet::from(["4".to_owned()]));
  }

  #[test]
  fn text_inside_a_code_span_or_details_body_is_checked() {
    assert_eq!(
      cited("<details><summary>s</summary><p>T12</p></details>"),
      BTreeSet::from(["12".to_owned()])
    );
    assert_eq!(cited("<p>use <code>T12</code> here</p>"), BTreeSet::from(["12".to_owned()]));
  }

  #[test]
  fn character_references_are_checked_and_script_text_does_not_hide_later_content() {
    assert!(failures("<p>The choice is T&#49;.</p>").is_empty());
    assert_eq!(
      failures("<p>See T&#57;&#57;&#57;.</p>"),
      vec!["T999 is not in the taste table".to_owned()]
    );
    assert_eq!(
      cited("<script>const fake = '<script>'; T999</script><p>T1</p>"),
      BTreeSet::from(["1".to_owned()])
    );
  }

  #[test]
  fn a_numeric_id_outside_the_store_id_range_fails_instead_of_disappearing() {
    assert_eq!(
      failures("<p>See T18446744073709551616.</p>"),
      vec!["T18446744073709551616 is not in the taste table".to_owned()]
    );
  }

  #[test]
  fn a_page_without_citations_passes_with_no_citations() {
    let report = check_html("<p>No precedent here.</p>", &taste()).unwrap();
    assert_eq!(report.outcome(), (true, "no citations".to_owned()));
  }
}
