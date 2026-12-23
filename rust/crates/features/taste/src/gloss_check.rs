//! The `shorthand-glossed` check. A taste row id (`T<n>` naming a row of the taste store) in text that the user reads
//! stands with its gloss at the id's first occurrence in that text: a bracket right after the id that states its key
//! point and holds the row's decided date in UTC. The model reader never sees the store, so the date is checked here.
//!
//! The check reads text as the reader sees it. A quoted id alone (`「T978」`) is under discussion, not cited, and a
//! page's `.demo` blocks show before and after examples, so neither is judged. Ids outside the store are left to the
//! model reader.
//!
//! The cutover is the running release's start, read by `charliebot_core::release_start` from the `current` link that
//! the release switch makes, so it needs no value set by hand. A page with a finding passes when it was last modified
//! before that start: it was written by a server without this check. The link is read only for a page with a finding.
//! Every text that a caller passes here is judged. A caller passes only the texts that the stored status does not hold
//! unchanged, so this module keeps no cutover for text: `features/web_reply` leaves out each Waiting on you item, Now,
//! goal and Remaining entry that the stored status already holds.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::time::SystemTime;

use anyhow::Context;
use charliebot_core::release_start::release_started_at;
use charliebot_tasks::cold_read_advice::refusal_of;
use time::OffsetDateTime;
use time::UtcOffset;
use time::format_description::well_known::Rfc3339;

use crate::citation_check;
use crate::store::{self, Row, Store};

/// The quote pairs that make an id alone inside them a quoted id, which is under discussion and not cited.
const QUOTE_PAIRS: [(char, char); 4] = [('「', '」'), ('『', '』'), ('“', '”'), ('"', '"')];

/// The findings of the texts a command would deliver, in text order; empty when every text passes. A caller passes only
/// the texts that it must judge: an unchanged text the stored state already holds is not among them.
pub fn findings_of_texts(texts: &[&str], home: &Path) -> anyhow::Result<Vec<String>> {
  let taste = store::load_store(&store::taste_dir(home))?;
  let mut findings = Vec::new();
  for text in texts {
    findings.extend(text_findings(text, &taste)?);
  }
  Ok(findings)
}

/// The library ids that `texts` cite, each as `T<id>`, for the ids the library holds. The scan is the one the gloss check
/// uses, so these are the ids the check judged.
pub fn library_ids_in(texts: &[&str], home: &Path) -> anyhow::Result<BTreeSet<String>> {
  let taste = store::load_store(&store::taste_dir(home))?;
  let mut ids = BTreeSet::new();
  for text in texts {
    for id in citation_check::named_ids(text) {
      let row_id = format!("T{id}");
      if taste.row(&row_id).is_some() {
        ids.insert(row_id);
      }
    }
  }
  Ok(ids)
}

/// The refusal for the HTML page at `page`, or `None` when it passes. A file that is not an HTML page passes, and so
/// does a page whose findings are all before the running release started.
pub fn check_page(page: &Path, home: &Path) -> anyhow::Result<Option<String>> {
  check_page_with(page, home, || release_started_at().map_err(anyhow::Error::from))
}

/// [`check_page`] with the release start supplied by `released`, which runs only when the page has a finding.
pub(crate) fn check_page_with(
  page: &Path,
  home: &Path,
  released: impl FnOnce() -> anyhow::Result<SystemTime>,
) -> anyhow::Result<Option<String>> {
  if page.extension().and_then(OsStr::to_str) != Some("html") || !page.is_file() {
    return Ok(None);
  }
  let html =
    fs::read_to_string(page).with_context(|| format!("could not read {}", page.display()))?;
  let taste = store::load_store(&store::taste_dir(home))?;
  let text = citation_check::visible_text(&html, true)?;
  let findings = text_findings(&text, &taste)?;
  if findings.is_empty() {
    return Ok(None);
  }
  let modified = fs::metadata(page)
    .and_then(|metadata| metadata.modified())
    .with_context(|| format!("could not read the modification time of {}", page.display()))?;
  if modified < released()? {
    return Ok(None);
  }
  Ok(refusal_of(&findings))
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
      Some(bracket) if is_gloss(bracket) => {
        let date = date_span(bracket, month, day);
        let mut missing = Vec::new();
        if date.is_none() {
          missing.push(format!("its UTC date {month}-{day}"));
        }
        if !states_key_point(bracket, date) {
          missing.push("its key point".to_owned());
        }
        if !missing.is_empty() {
          findings.push(format!("shorthand-glossed: {id} gloss lacks {}", missing.join(" and ")));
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

/// Whether a bracket is a gloss attempt: it holds text and does not open with another id, which makes it a list.
fn is_gloss(bracket: &str) -> bool {
  let trimmed = bracket.trim();
  !trimmed.is_empty() && !starts_with_id(trimmed)
}

/// Whether the text opens with a `T` followed by a digit, which is an id.
fn starts_with_id(text: &str) -> bool {
  let mut chars = text.chars();
  chars.next() == Some('T') && chars.next().is_some_and(|digit| digit.is_ascii_digit())
}

/// Whether the bracket states a key point: at least two letters or ideographs once the date span is removed. Digits,
/// punctuation and spaces do not count, so `10-19` alone states none.
fn states_key_point(bracket: &str, date: Option<(usize, usize)>) -> bool {
  let rest: String = match date {
    Some((start, end)) => format!("{}{}", &bracket[..start], &bracket[end..]),
    None => bracket.to_owned(),
  };
  rest.chars().filter(|character| character.is_alphabetic()).count() >= 2
}

/// The byte span of the month and day that the bracket holds as two runs of digits joined by `-`, `/` or `月`, padded or
/// not. A `月` form takes the `日` that follows the day, so the span is the whole date.
fn date_span(bracket: &str, month: u8, day: u8) -> Option<(usize, usize)> {
  let runs = digit_runs(bracket);
  runs.windows(2).find_map(|pair| {
    let (first, second) = (pair[0], pair[1]);
    let separator = &bracket[first.1..second.0];
    let matches = matches!(separator, "-" | "/" | "月")
      && number(bracket, first) == Some(u32::from(month))
      && number(bracket, second) == Some(u32::from(day));
    if !matches {
      return None;
    }
    let end = if separator == "月" && bracket[second.1..].starts_with('日') {
      second.1 + '日'.len_utf8()
    } else {
      second.1
    };
    Some((first.0, end))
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

#[cfg(test)]
mod tests {
  use std::fs::File;
  use std::path::PathBuf;
  use std::time::Duration;

  use serde_json::Value;

  use super::*;
  use crate::store::{Mark, MarkStatus, Record, RowKind, Source, SourceRef};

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
    let mut records: Vec<Record> =
      DATES.iter().map(|(id, at)| Record::Row(Box::new(row(id, at)))).collect();
    records.push(Record::Mark(Mark {
      row: "T636".to_owned(),
      status: MarkStatus::Covered("memory entry".to_owned()),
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
  fn a_bracket_with_the_decided_date_and_a_key_point_glosses_the_id_padded_or_not() {
    assert!(findings("T978（10-19：中英混写要打回）").is_empty());
    assert!(findings("T978(10-19: bounce it)").is_empty());
    assert!(findings("T978（10/19：中英混写要打回）").is_empty());
    assert!(findings("T978（2026-10-19：中英混写要打回）").is_empty());
    assert!(findings("T636（10月5日：一个代码常量）").is_empty());
    assert!(findings("T636（10-05：一个代码常量）").is_empty());
  }

  #[test]
  fn a_date_without_a_key_point_is_refused_and_the_refusal_says_what_is_missing() {
    assert_eq!(
      findings("T978（10-19）"),
      vec!["shorthand-glossed: T978 gloss lacks its key point"]
    );
    assert_eq!(
      findings("T978（10-19：）"),
      vec!["shorthand-glossed: T978 gloss lacks its key point"]
    );
    assert_eq!(
      findings("T978（10-19：2026）"),
      vec!["shorthand-glossed: T978 gloss lacks its key point"]
    );
  }

  #[test]
  fn a_bracket_with_the_wrong_date_names_the_expected_date() {
    assert_eq!(
      findings("T978（10-18：中英混写要打回）"),
      vec!["shorthand-glossed: T978 gloss lacks its UTC date 10-19"]
    );
  }

  #[test]
  fn a_key_point_without_a_date_names_the_date_it_lacks() {
    assert_eq!(
      findings("T978（中英混写要打回）"),
      vec!["shorthand-glossed: T978 gloss lacks its UTC date 10-19"]
    );
    assert_eq!(
      findings("T978（10-18）"),
      vec!["shorthand-glossed: T978 gloss lacks its UTC date 10-19 and its key point"]
    );
  }

  #[test]
  fn a_refusal_names_each_finding_and_ends_with_the_closing_sentence() {
    use charliebot_tasks::cold_read_advice::GLOSS_HINT;

    let refused = refusal_of(&findings("T978（10-18：中英混写要打回）")).unwrap();

    assert_eq!(
      refused,
      format!("shorthand-glossed: T978 gloss lacks its UTC date 10-19. {GLOSS_HINT}")
    );
    assert_eq!(refusal_of(&[]), None);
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
    assert!(
      found.iter().any(|line| line.starts_with("shorthand-glossed: T1400 has no gloss")),
      "{found:?}"
    );
  }

  #[test]
  fn a_bracket_must_be_right_after_the_first_occurrence() {
    assert!(findings("T978（10-19：中英混写要打回） 后又 T978").is_empty());
    let found = findings("先 T978，后 T978（10-19：中英混写要打回）");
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
  fn an_empty_bracket_is_no_gloss() {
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
    let lines: Vec<String> =
      DATES.iter().map(|(id, at)| store::row_value(&row(id, at)).to_string()).collect();
    fs::write(dir.join(store::ROWS_FILENAME), lines.join("\n") + "\n").unwrap();
  }

  #[test]
  fn the_texts_a_caller_passes_are_each_judged() {
    let home = tempfile::tempdir().unwrap();
    home_with_rows(home.path());

    assert!(!findings_of_texts(&["推翻 T636"], home.path()).unwrap().is_empty());
    assert!(
      findings_of_texts(&["推翻 T636（10-05：一个代码常量）"], home.path()).unwrap().is_empty()
    );
  }

  /// Writes a page whose visible text holds `text`, last modified at `modified`.
  fn write_page(dir: &Path, name: &str, text: &str, modified: SystemTime) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, format!("<p>{text}</p>")).unwrap();
    File::options().write(true).open(&path).unwrap().set_modified(modified).unwrap();
    path
  }

  #[test]
  fn a_page_modified_before_the_release_started_passes_and_one_modified_after_is_refused() {
    let home = tempfile::tempdir().unwrap();
    home_with_rows(home.path());
    let dir = tempfile::tempdir().unwrap();
    let released = SystemTime::now();
    let old = write_page(dir.path(), "old.html", "推翻 T636", released - Duration::from_secs(3600));
    let new = write_page(dir.path(), "new.html", "推翻 T636", released + Duration::from_secs(3600));
    let release = || Ok(released);

    assert_eq!(check_page_with(&old, home.path(), release).unwrap(), None);
    assert!(check_page_with(&new, home.path(), release).unwrap().is_some());
  }

  #[test]
  fn a_page_without_a_finding_never_reads_the_release_start() {
    let home = tempfile::tempdir().unwrap();
    home_with_rows(home.path());
    let dir = tempfile::tempdir().unwrap();
    let page =
      write_page(dir.path(), "glossed.html", "推翻 T636（10-05：一个代码常量）", SystemTime::now());
    let release = || anyhow::bail!("the release start was read");

    assert_eq!(check_page_with(&page, home.path(), release).unwrap(), None);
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
    let samples: Value =
      serde_json::from_str(include_str!("../tests/fixtures/shorthand_gloss_samples.json")).unwrap();
    let rows = samples["rows"].as_object().unwrap();
    let records: Vec<Record> =
      rows.iter().map(|(id, at)| Record::Row(Box::new(row(id, at.as_str().unwrap())))).collect();
    let taste = Store { records };
    for sample in samples["refused"].as_array().unwrap() {
      let text = sample["text"].as_str().unwrap();
      assert!(
        !text_findings(text, &taste).unwrap().is_empty(),
        "passed but should be refused: {text}"
      );
    }
    for sample in samples["passed"].as_array().unwrap() {
      let text = sample["text"].as_str().unwrap();
      assert_eq!(text_findings(text, &taste).unwrap(), Vec::<String>::new(), "refused: {text}");
    }
  }
}
