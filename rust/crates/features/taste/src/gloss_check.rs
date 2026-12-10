//! The `shorthand-glossed` check. A taste row id (`T<n>` naming a row of the taste store) in text that the user reads
//! stands with its gloss at the id's first occurrence in that text: a bracket right after the id that states its key
//! point and holds the row's decided date in UTC. The model reader never sees the store, so the date is checked here.
//!
//! The check reads text as the reader sees it. A quoted id alone (`「T978」`) is under discussion, not cited, and a
//! page's `.demo` blocks show before and after examples, so neither is judged. Ids outside the store are left to the
//! model reader.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

use anyhow::Context;
use charliebot_registry::taste_hooks::ShorthandText;
use time::OffsetDateTime;
use time::UtcOffset;
use time::format_description::well_known::Rfc3339;

use crate::citation_check;
use crate::store::{self, Row, Store};

/// The instant the check went live, as an RFC 3339 instant. A text stored before it and unchanged since, and a page
/// written before it, pass: they were written before the check existed.
const LIVE_AT_TEXT: &str = "2026-12-10T02:30:00Z";

static LIVE_AT: LazyLock<OffsetDateTime> =
  LazyLock::new(|| OffsetDateTime::parse(LIVE_AT_TEXT, &Rfc3339).expect("LIVE_AT_TEXT is an RFC 3339 instant"));

/// The closing sentence of every refusal, verbatim.
const FROM_NOW_ON: &str =
  "From now on, gloss each code at its first occurrence in every reply, page and Waiting on you item you write.";

/// The quote pairs that make an id alone inside them a quoted id, which is under discussion and not cited.
const QUOTE_PAIRS: [(char, char); 4] = [('「', '」'), ('『', '』'), ('“', '”'), ('"', '"')];

/// The refusal for the texts a command would deliver, or `None` when every text passes. An unchanged text stored before
/// the check went live passes; every other text is judged.
pub fn check_texts(texts: &[ShorthandText<'_>], home: &Path) -> anyhow::Result<Option<String>> {
  let taste = store::load_store(&store::taste_dir(home))?;
  let mut findings = Vec::new();
  for unit in texts {
    if unit.stored_at.is_some_and(|stored| stored.into_inner() < *LIVE_AT) {
      continue;
    }
    findings.extend(text_findings(unit.text, &taste)?);
  }
  Ok(refusal(findings))
}

/// The refusal for the HTML page at `page`, or `None` when it passes. A file that is not an HTML page passes, and so
/// does a page not written since the check went live.
pub fn check_page(page: &Path, home: &Path) -> anyhow::Result<Option<String>> {
  if page.extension().and_then(OsStr::to_str) != Some("html") || !page.is_file() {
    return Ok(None);
  }
  let modified = fs::metadata(page)
    .and_then(|metadata| metadata.modified())
    .with_context(|| format!("could not read the modification time of {}", page.display()))?;
  if OffsetDateTime::from(modified) < *LIVE_AT {
    return Ok(None);
  }
  let html = fs::read_to_string(page).with_context(|| format!("could not read {}", page.display()))?;
  let taste = store::load_store(&store::taste_dir(home))?;
  let text = citation_check::visible_text(&html, true)?;
  Ok(refusal(text_findings(&text, &taste)?))
}

/// The findings of one text: each store id whose first occurrence in the text lacks its gloss, in text order.
fn text_findings(text: &str, taste: &Store) -> anyhow::Result<Vec<String>> {
  let mut judged = BTreeSet::new();
  let mut findings = Vec::new();
  for found in citation_check::citations_in(text) {
    if (found.id == "4" && citation_check::gpu_context(text, found.start, found.end))
      || quoted(text, found.start, found.end)
      || judged.contains(&found.id)
    {
      continue;
    }
    let id = format!("T{}", found.id);
    let Some(row) = taste.row(&id) else {
      continue;
    };
    judged.insert(found.id.clone());
    let (month, day) = decided_month_day(row)?;
    match bracket_after(text, found.end) {
      Some(gloss) if is_gloss(gloss) => {
        if !has_date(gloss, month, day) {
          findings.push(format!("shorthand-glossed: {id} gloss lacks its UTC date {month}-{day}"));
        }
      }
      _ => findings.push(format!(
        "shorthand-glossed: {id} has no gloss: add a bracket after it with its key point and UTC date {month}-{day}"
      )),
    }
  }
  Ok(findings)
}

/// The UTC month and day of a row's decided instant.
fn decided_month_day(row: &Row) -> anyhow::Result<(u8, u8)> {
  let decided = OffsetDateTime::parse(&row.decided_at, &Rfc3339)
    .with_context(|| format!("{} has an unreadable decided_at {:?}", row.id, row.decided_at))?;
  let utc = decided.to_offset(UtcOffset::UTC);
  Ok((u8::from(utc.month()), utc.day()))
}

/// Whether the token from `start` to `end` is a whole quoted span: the id alone between a quote pair.
fn quoted(text: &str, start: usize, end: usize) -> bool {
  match (text[..start].chars().next_back(), text[end..].chars().next()) {
    (Some(open), Some(close)) => QUOTE_PAIRS.contains(&(open, close)),
    _ => false,
  }
}

/// The content of the bracket that follows the token ending at `end`, after optional spaces, or `None` when no bracket
/// follows or it never closes.
fn bracket_after(text: &str, end: usize) -> Option<&str> {
  let rest = text[end..].trim_start_matches([' ', '\u{3000}']);
  let first = rest.chars().next()?;
  let close = match first {
    '（' => '）',
    '(' => ')',
    _ => return None,
  };
  let body = &rest[first.len_utf8()..];
  Some(&body[..body.find(close)?])
}

/// Whether a bracket is a gloss: at least two characters, and not a list that opens with another id.
fn is_gloss(bracket: &str) -> bool {
  let trimmed = bracket.trim();
  trimmed.chars().count() >= 2 && !starts_with_id(trimmed)
}

/// Whether the text opens with a `T` followed by a digit, which is an id.
fn starts_with_id(text: &str) -> bool {
  let mut chars = text.chars();
  chars.next() == Some('T') && chars.next().is_some_and(|digit| digit.is_ascii_digit())
}

/// Whether the bracket holds the month and day as two runs of digits joined by `-`, `/` or `月`, padded or not.
fn has_date(bracket: &str, month: u8, day: u8) -> bool {
  let runs = digit_runs(bracket);
  runs.windows(2).any(|pair| {
    let (first, second) = (pair[0], pair[1]);
    matches!(&bracket[first.1..second.0], "-" | "/" | "月")
      && number(bracket, first) == Some(u32::from(month))
      && number(bracket, second) == Some(u32::from(day))
  })
}

/// The byte spans of the maximal runs of ASCII digits in `text`.
fn digit_runs(text: &str) -> Vec<(usize, usize)> {
  let mut runs = Vec::new();
  let mut start = None;
  for (at, character) in text.char_indices().chain(std::iter::once((text.len(), ' '))) {
    match (character.is_ascii_digit(), start) {
      (true, None) => start = Some(at),
      (false, Some(from)) => {
        runs.push((from, at));
        start = None;
      }
      _ => {}
    }
  }
  runs
}

/// The value of a digit run's span, or `None` when it does not fit a `u32`.
fn number(text: &str, span: (usize, usize)) -> Option<u32> {
  text[span.0..span.1].parse().ok()
}

/// The refusal that names every finding and ends with the closing sentence, or `None` when there is no finding.
fn refusal(findings: Vec<String>) -> Option<String> {
  (!findings.is_empty()).then(|| format!("{}. {FROM_NOW_ON}", findings.join("; ")))
}

#[cfg(test)]
mod tests {
  use std::time::SystemTime;

  use charliebot_core::utc_datetime::UtcDateTime;

  use super::*;
  use crate::store::{Mark, Record, RowKind, Source, SourceRef};

  /// The decided instant of each id the tests cite: the real rows' dates.
  const DATES: [(&str, &str); 4] = [
    ("T978", "2026-10-19T22:43:38.463373Z"),
    ("T1400", "2026-11-10T13:33:12.582136Z"),
    ("T636", "2026-10-05T23:02:19.223756Z"),
    ("T4", "2026-01-01T00:00:00Z"),
  ];

  fn row(id: &str, decided_at: &str) -> Row {
    Row {
      id: id.to_owned(),
      decided_at: decided_at.to_owned(),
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
      supersedes: None,
    }
  }

  fn taste() -> Store {
    let mut records: Vec<Record> = DATES.iter().map(|(id, at)| Record::Row(Box::new(row(id, at)))).collect();
    records.push(Record::Mark(Mark {
      row: "T636".to_owned(),
      status: crate::store::MarkStatus::Covered("memory entry".to_owned()),
    }));
    Store { records }
  }

  fn findings(text: &str) -> Vec<String> {
    text_findings(text, &taste()).unwrap()
  }

  #[test]
  fn a_bare_id_has_no_gloss_and_the_refusal_names_its_date() {
    let found = findings("推翻 T636 的结论");
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].starts_with("shorthand-glossed: T636 has no gloss"), "{found:?}");
    assert!(found[0].ends_with("10-5"), "{found:?}");
  }

  #[test]
  fn a_bracket_with_the_decided_date_glosses_the_id_padded_or_not() {
    assert!(findings("T978（10-19：中英混写要打回）").is_empty());
    assert!(findings("T978(10-19: bounce it)").is_empty());
    assert!(findings("T978（10/19：中英混写要打回）").is_empty());
    assert!(findings("T978（2026-10-19：中英混写要打回）").is_empty());
    assert!(findings("T636（10月5日：一个代码常量）").is_empty());
    assert!(findings("T636（10-05：一个代码常量）").is_empty());
  }

  #[test]
  fn a_bracket_with_the_wrong_date_names_the_expected_date() {
    assert_eq!(
      findings("T978（10-18：中英混写要打回）"),
      vec!["shorthand-glossed: T978 gloss lacks its UTC date 10-19"]
    );
  }

  #[test]
  fn a_refusal_names_each_finding_and_ends_with_the_closing_sentence() {
    let refused = refusal(findings("T978（10-18：x）")).unwrap();

    assert_eq!(refused, format!("shorthand-glossed: T978 gloss lacks its UTC date 10-19. {FROM_NOW_ON}"));
    assert_eq!(refusal(Vec::new()), None);
  }

  #[test]
  fn a_shared_bracket_glosses_no_id() {
    let found = findings("两处（T978、T1400）");
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found[0].starts_with("shorthand-glossed: T978 has no gloss"), "{found:?}");
    assert!(found[1].starts_with("shorthand-glossed: T1400 has no gloss"), "{found:?}");
  }

  #[test]
  fn a_bracket_that_opens_with_another_id_glosses_nothing() {
    let found = findings("T1400（T978 的依据）");
    assert!(found.iter().any(|line| line.starts_with("shorthand-glossed: T1400 has no gloss")), "{found:?}");
  }

  #[test]
  fn a_bracket_must_be_right_after_the_first_occurrence() {
    assert!(findings("T978（10-19：x） 后又 T978").is_empty());
    let found = findings("先 T978，后 T978（10-19：x）");
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].starts_with("shorthand-glossed: T978 has no gloss"), "{found:?}");
  }

  #[test]
  fn only_the_id_alone_inside_a_quote_pair_is_exempt() {
    assert!(findings("讨论「T978」这个编号").is_empty());
    assert!(findings("讨论“T978”这个编号").is_empty());
    assert!(findings("讨论 \"T978\" 这个编号").is_empty());
    let found = findings("「T978 的做法」");
    assert_eq!(found.len(), 1, "{found:?}");
  }

  #[test]
  fn a_gpu_model_and_an_unknown_id_are_not_judged() {
    assert!(findings("NVIDIA T4 跑完了").is_empty());
    assert!(findings("T999 不在库里").is_empty());
  }

  #[test]
  fn the_gloss_must_state_a_key_point() {
    let found = findings("T978（）");
    assert!(found[0].starts_with("shorthand-glossed: T978 has no gloss"), "{found:?}");
  }

  #[test]
  fn an_unreadable_decided_date_is_an_error() {
    let broken = Store { records: vec![Record::Row(Box::new(row("T978", "not a date")))] };

    assert!(text_findings("T978（10-19：x）", &broken).is_err());
  }

  /// Writes the store of `DATES` under `home`, as the taste store's own writer does.
  fn home_with_rows(home: &Path) {
    let dir = store::taste_dir(home);
    fs::create_dir_all(&dir).unwrap();
    let lines: Vec<String> = DATES.iter().map(|(id, at)| store::row_value(&row(id, at)).to_string()).collect();
    fs::write(dir.join(store::ROWS_FILENAME), lines.join("\n") + "\n").unwrap();
  }

  fn text_unit(text: &str, stored_at: Option<UtcDateTime>) -> ShorthandText<'_> {
    ShorthandText { text, stored_at }
  }

  #[test]
  fn an_unchanged_text_stored_before_the_cutover_passes_and_a_later_one_is_judged() {
    let home = tempfile::tempdir().unwrap();
    home_with_rows(home.path());
    let before = UtcDateTime::from(*LIVE_AT - time::Duration::seconds(1));
    let after = UtcDateTime::from(*LIVE_AT + time::Duration::seconds(1));

    assert_eq!(check_texts(&[text_unit("推翻 T636", Some(before))], home.path()).unwrap(), None);
    assert!(check_texts(&[text_unit("推翻 T636", Some(after))], home.path()).unwrap().is_some());
    assert!(check_texts(&[text_unit("推翻 T636", None)], home.path()).unwrap().is_some());
  }

  #[test]
  fn a_page_written_before_the_cutover_passes_and_a_later_one_is_judged() {
    let home = tempfile::tempdir().unwrap();
    home_with_rows(home.path());
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("old.html");
    let new = dir.path().join("new.html");
    for (path, when) in [(&old, *LIVE_AT - time::Duration::seconds(1)), (&new, *LIVE_AT + time::Duration::seconds(1))] {
      fs::write(path, "<p>推翻 T636</p>").unwrap();
      fs::File::options().write(true).open(path).unwrap().set_modified(SystemTime::from(when)).unwrap();
    }

    assert_eq!(check_page(&old, home.path()).unwrap(), None);
    assert!(check_page(&new, home.path()).unwrap().is_some());
  }

  #[test]
  fn a_demo_block_is_exempt_and_the_prose_around_it_is_not() {
    let html = "<p>示例：</p><div class=\"demo\"><p>T636</p></div><p>正文 T978</p>";
    let text = citation_check::visible_text(html, true).unwrap();

    assert!(!text.contains("T636"), "{text}");
    assert!(text.contains("T978"), "{text}");
  }

  #[test]
  fn a_page_outside_html_is_not_a_page() {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("notes.md");
    fs::write(&file, "T636").unwrap();

    assert_eq!(check_page(&file, home.path()).unwrap(), None);
  }

  #[test]
  fn the_samples_refused_or_passed_as_the_fixture_states() {
    let samples: serde_json::Value =
      serde_json::from_str(include_str!("../tests/fixtures/shorthand_gloss_samples.json")).unwrap();
    let rows = samples["rows"].as_object().unwrap();
    let records: Vec<Record> =
      rows.iter().map(|(id, at)| Record::Row(Box::new(row(id, at.as_str().unwrap())))).collect();
    let taste = Store { records };
    for sample in samples["refused"].as_array().unwrap() {
      let text = sample["text"].as_str().unwrap();
      assert!(!text_findings(text, &taste).unwrap().is_empty(), "passed but should be refused: {text}");
    }
    for sample in samples["passed"].as_array().unwrap() {
      let text = sample["text"].as_str().unwrap();
      assert_eq!(text_findings(text, &taste).unwrap(), Vec::<String>::new(), "refused: {text}");
    }
  }
}
