//! The verify report of a taste-match child: one verdict line per checked open decision or settled line, then the
//! `RESULT:` trailer. Each verdict line has four `|`-separated fields: the verdict word, the claim (which starts with
//! the item's fork tag), the anchor (its category and matching `T<id>`s), and the evidence (prose). The parser splits a
//! line at its first three pipes only, so any later `|` stays inside the evidence. Only the anchor carries a category,
//! so prose in the evidence never changes it. Leading prose before the first verdict line is a preamble and is ignored
//! when it has no `|`. A verdict word that carries a label before it is read without the label (`verdict_line`). When
//! exactly one verdict line has no verdict word, the trailer's mismatch count decides it: equal to the other lines'
//! mismatches means confirmed, one more means mismatch, and any other count refuses the report. Every other non-verdict
//! line is refused: a line with a `|` that is not a verdict, even before the first verdict line, and a prose line after
//! the first verdict line and before the trailer. The trailer is the report's last `RESULT:` line; prose after it is a
//! trailing note and is ignored, but a verdict line after it is refused. The parser checks that the trailer's counts
//! agree with the verdict lines, and that no taste finding hides under a clean trailer. A report that fails a check is
//! unusable, and the gate refuses the page it judges.

use std::sync::LazyLock;

use charliebot_tasks::verify_trailer::VERIFY_RESULT_TRAILER_PATTERN;
use regex::Regex;

use crate::fork_tag::{self, Kind};
use crate::verdict_line::{self, Verdict};

/// The category words that a taste finding's line names.
const OMITTED: &str = "omitted-taste";
const SETTLED: &str = "settled-by-taste";
const STAYS_WITH_USER: &str = "stays-with-user";
const UNCOVERED: &str = "uncovered";

static TRAILER: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(&format!("^(?:{VERIFY_RESULT_TRAILER_PATTERN})$"))
    .expect("the trailer pattern is a valid regex")
});
static COUNTS: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"^RESULT: ([0-9]+) mismatch(?:es)? \(([0-9]+) approval\)$")
    .expect("the counts pattern is a valid regex")
});

/// One of the four decision categories the taste-match spec permits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
  SettledByTaste,
  OmittedTaste,
  StaysWithUser,
  Uncovered,
}

/// One verdict line of a report: its parsed verdict and category, its claim and anchor fields, and its full text.
#[derive(Debug, Clone)]
pub struct Line {
  pub verdict: Verdict,
  pub category: Category,
  pub claim: String,
  pub anchor: String,
  pub text: String,
}

impl Line {
  /// Whether the line is a mismatch of either kind.
  pub fn is_mismatch(&self) -> bool {
    matches!(self.verdict, Verdict::Mismatch | Verdict::MismatchApproval)
  }

  /// Whether the line reports a precedent the page leaves out of an open decision: its gate needs the precedent cited.
  pub fn omits_precedent(&self) -> bool {
    self.is_mismatch() && matches!(self.category, Category::OmittedTaste | Category::StaysWithUser)
  }

  /// Whether the line settles an open decision by a precedent, so the page must no longer hold that decision open.
  pub fn settles_by_precedent(&self) -> bool {
    self.category == Category::SettledByTaste
  }

  /// Whether the line finds that no precedent matches an open decision whose step the rules let the session take, so
  /// the page must settle that decision on its recommendation and no longer hold it open.
  pub fn settles_on_recommendation(&self) -> bool {
    self.is_mismatch() && self.category == Category::Uncovered
  }
}

/// Whether `text` holds at least one verdict line and a `RESULT:` trailer that no verdict line follows. A summary without
/// both is truncated, and its run's conclusion holds the full report.
pub fn is_complete(text: &str) -> bool {
  let lines = trimmed_lines(text);
  split_trailer(&lines)
    .is_ok_and(|(body, _)| body.iter().any(|line| verdict_line::shape_of(line).is_some()))
}

/// The verdict lines of a complete report, in report order. Each error names the check the report fails.
pub fn parse(text: &str) -> Result<Vec<Line>, String> {
  let lines = trimmed_lines(text);
  let (body, trailer_counts) = split_trailer(&lines)?;
  let mut shapes = Vec::new();
  for line in body {
    let Some(shape) = verdict_line::shape_of(line) else {
      // Before the first verdict line, a line without `|` is preamble prose. Any other non-verdict line is a cut or
      // corrupt verdict block, so it is refused.
      if shapes.is_empty() && !line.contains('|') {
        continue;
      }
      return Err(format!("a non-verdict line appears before the RESULT: trailer: {line}"));
    };
    shapes.push((*line, shape));
  }
  if shapes.is_empty() {
    return Err("the report has no verdict line".to_owned());
  }
  let known: Vec<Verdict> = shapes.iter().filter_map(|(_, shape)| shape.verdict).collect();
  let missing = shapes.len() - known.len();
  if missing > 1 {
    return Err(format!(
      "{missing} verdict lines have no verdict word, and the RESULT: trailer settles only one"
    ));
  }
  let mut verdicts = Vec::new();
  for (line, shape) in shapes {
    let verdict = match shape.verdict {
      Some(verdict) => verdict,
      None => read_missing_verdict(line, &known, &trailer_counts)?,
    };
    let fields = shape.fields;
    if fields.len() != 3 {
      return Err(format!("a verdict line does not have four fields: {line}"));
    }
    if fields.iter().any(|field| field.is_empty()) {
      return Err(format!("a verdict line has an empty field: {line}"));
    }
    if verdict == Verdict::Unverifiable {
      return Err(format!("a taste-match decision is unverifiable: {line}"));
    }
    let (claim, anchor) = (fields[0], fields[1]);
    let category = category_of(anchor, line)?;
    let settled = fork_tag::tags_in(claim).iter().any(|(kind, _)| *kind == Kind::Settled);
    let valid_verdict = match (settled, category) {
      // A settled line that the page settles by a precedent is confirmed; any other settled line is a mismatch.
      (true, Category::SettledByTaste) => verdict == Verdict::Confirmed,
      (true, _) => verdict == Verdict::Mismatch,
      (false, Category::SettledByTaste | Category::OmittedTaste) => verdict == Verdict::Mismatch,
      (false, Category::StaysWithUser) => verdict != Verdict::Unverifiable,
      (false, Category::Uncovered) => matches!(verdict, Verdict::Confirmed | Verdict::Mismatch),
    };
    if !valid_verdict {
      return Err(format!(
        "the verdict contradicts the {} category: {line}",
        category_name(category)
      ));
    }
    verdicts.push(Line {
      verdict,
      category,
      claim: claim.to_owned(),
      anchor: anchor.to_owned(),
      text: line.to_owned(),
    });
  }
  let mismatches = verdicts.iter().filter(|line| line.is_mismatch()).count();
  let approvals = verdicts.iter().filter(|line| line.verdict == Verdict::MismatchApproval).count();
  match trailer_counts {
    Counts::Clean if mismatches > 0 => {
      return Err(format!("RESULT: clean contradicts {mismatches} mismatch line(s)"));
    }
    Counts::Clean => {}
    Counts::Counted { mismatches: stated, approvals: stated_approvals }
      if stated != mismatches || stated_approvals != approvals =>
    {
      return Err(format!(
        "the RESULT: trailer states {stated} mismatch(es) and {stated_approvals} approval(s), but the lines hold \
         {mismatches} and {approvals}"
      ));
    }
    Counts::Counted { .. } => {}
  }
  Ok(verdicts)
}

/// The report's lines before its trailer, and the trailer's counts. The trailer is the last line that is a `RESULT:`
/// trailer; a verdict line after it is refused, and any other line after it is a trailing note.
fn split_trailer<'a>(lines: &'a [&'a str]) -> Result<(&'a [&'a str], Counts), String> {
  let (at, trailer_counts) = lines
    .iter()
    .enumerate()
    .rev()
    .find_map(|(index, line)| counts(line).map(|found| (index, found)))
    .ok_or_else(|| "the report holds no RESULT: trailer line".to_owned())?;
  if let Some(after) = lines[at + 1..].iter().find(|line| verdict_line::shape_of(line).is_some()) {
    return Err(format!("a verdict line follows the RESULT: trailer: {after}"));
  }
  Ok((&lines[..at], trailer_counts))
}

/// The one category the anchor names. `line` is the whole verdict line, which the error names.
fn category_of(anchor: &str, line: &str) -> Result<Category, String> {
  let categories = [
    (SETTLED, Category::SettledByTaste),
    (OMITTED, Category::OmittedTaste),
    (STAYS_WITH_USER, Category::StaysWithUser),
    (UNCOVERED, Category::Uncovered),
  ];
  let found: Vec<Category> = categories
    .iter()
    .filter(|(name, _)| anchor.contains(name))
    .map(|(_, category)| *category)
    .collect();
  match found.as_slice() {
    [category] => Ok(*category),
    [] => Err(format!("a taste-match verdict's anchor names no decision category: {line}")),
    _ => {
      Err(format!("a taste-match verdict's anchor names more than one decision category: {line}"))
    }
  }
}

fn category_name(category: Category) -> &'static str {
  match category {
    Category::SettledByTaste => SETTLED,
    Category::OmittedTaste => OMITTED,
    Category::StaysWithUser => STAYS_WITH_USER,
    Category::Uncovered => UNCOVERED,
  }
}

/// The trailer's stated counts.
enum Counts {
  Clean,
  Counted { mismatches: usize, approvals: usize },
}

impl Counts {
  /// The mismatches and approvals the trailer states. A clean trailer states none.
  fn stated(&self) -> (usize, usize) {
    match self {
      Counts::Clean => (0, 0),
      Counts::Counted { mismatches, approvals } => (*mismatches, *approvals),
    }
  }
}

/// The counts a trailer line states, or `None` when the line is not the trailer.
fn counts(line: &str) -> Option<Counts> {
  if !TRAILER.is_match(line) {
    return None;
  }
  if line == "RESULT: clean" {
    return Some(Counts::Clean);
  }
  let captures = COUNTS.captures(line)?;
  Some(Counts::Counted {
    mismatches: captures[1].parse().ok()?,
    approvals: captures[2].parse().ok()?,
  })
}

/// The verdict of the one line whose verdict slot holds no verdict word, read from the trailer's count. Its verdict is
/// confirmed when the other lines' mismatches equal the trailer's count, and a mismatch when they are one fewer. The
/// approvals must agree, since this reading never adds an approval. `known` holds the other lines' verdicts.
fn read_missing_verdict(
  line: &str,
  known: &[Verdict],
  trailer: &Counts,
) -> Result<Verdict, String> {
  let mismatches = known
    .iter()
    .filter(|verdict| matches!(verdict, Verdict::Mismatch | Verdict::MismatchApproval))
    .count();
  let approvals = known.iter().filter(|verdict| **verdict == Verdict::MismatchApproval).count();
  let (stated, stated_approvals) = trailer.stated();
  let fits_neither =
    || format!("the RESULT: trailer's count fits neither reading of this verdict line: {line}");
  if stated_approvals != approvals {
    return Err(fits_neither());
  }
  if stated == mismatches {
    Ok(Verdict::Confirmed)
  } else if stated == mismatches + 1 {
    Ok(Verdict::Mismatch)
  } else {
    Err(fits_neither())
  }
}

fn trimmed_lines(text: &str) -> Vec<&str> {
  text.lines().map(str::trim).filter(|line| !line.is_empty()).collect()
}

#[cfg(test)]
mod tests {
  use super::*;

  const CONFIRMED: &str =
    "confirmed | [F1] Which store? | uncovered; none | no active precedent matches";

  #[test]
  fn a_clean_report_with_confirmed_lines_parses() {
    let report = format!("{CONFIRMED}\nRESULT: clean");
    assert_eq!(parse(&report).expect("a clean report").len(), 1);
    assert!(is_complete(&report));
  }

  #[test]
  fn a_settled_line_is_confirmed_only_when_a_precedent_settles_it() {
    let settled =
      "confirmed | [S1] Which store? | settled-by-taste; T507 | one row matches\nRESULT: clean";
    assert!(
      parse(settled)
        .expect("a settled line the precedent settles")
        .iter()
        .all(|line| line.claim.contains("[S1]"))
    );
    let moved = "mismatch | [S1] Which store? | stays-with-user; T507 | the step is a boundary\nRESULT: 1 mismatch (0 approval)";
    assert_eq!(parse(moved).expect("a settled line that is not settleable").len(), 1);
    let kept = "confirmed | [S1] Which store? | stays-with-user; T507 | the step is a boundary\nRESULT: clean";
    assert!(parse(kept).unwrap_err().contains("contradicts the stays-with-user category"));
    let uncovered =
      "confirmed | [S1] Which store? | uncovered; none | no row matches\nRESULT: clean";
    assert!(parse(uncovered).unwrap_err().contains("contradicts the uncovered category"));
  }

  #[test]
  fn an_earlier_answer_anchor_pairs_with_the_verdict_of_its_kind() {
    let open = "mismatch | [F1] Which store? | settled-by-taste; A1 | the earlier answer settles it\n\
                RESULT: 1 mismatch (0 approval)";
    let open_line = parse(open).expect("an open decision that an earlier answer settles");
    assert_eq!(open_line[0].anchor, "settled-by-taste; A1");
    let settled = "confirmed | [S1] Which store? | settled-by-taste; A1 | the earlier answer settles it\nRESULT: clean";
    assert!(parse(settled).is_ok());
    let stays =
      "confirmed | [F1] Which store? | stays-with-user; A1 | a boundary applies\nRESULT: clean";
    assert!(parse(stays).is_ok());
    let confirmed_open = "confirmed | [F1] Which store? | settled-by-taste; A1 | the earlier answer settles it\nRESULT: clean";
    assert!(
      parse(confirmed_open).unwrap_err().contains("contradicts the settled-by-taste category")
    );
  }

  #[test]
  fn a_clean_trailer_under_a_mismatch_is_refused() {
    let report = format!(
      "{CONFIRMED}\nmismatch | Q | omitted-taste; T901 | a precedent applies\nRESULT: clean"
    );
    assert!(parse(&report).unwrap_err().contains("contradicts 1 mismatch"));
  }

  #[test]
  fn a_clean_trailer_under_an_omitted_finding_is_refused() {
    let report = "confirmed | Q | omitted-taste; T1652 | a precedent applies\nRESULT: clean";
    assert!(parse(report).unwrap_err().contains("contradicts the omitted-taste category"));
  }

  #[test]
  fn an_uncovered_mismatch_parses_and_settles_on_the_recommendation() {
    let report = "mismatch | [F1] Which store? | uncovered; none | the rules let the session take the step\n\
                  RESULT: 1 mismatch (0 approval)";
    let lines = parse(report).expect("an uncovered mismatch is a verdict");

    assert_eq!(lines[0].category, Category::Uncovered);
    assert!(lines[0].settles_on_recommendation());
    assert!(!lines[0].omits_precedent() && !lines[0].settles_by_precedent());
  }

  #[test]
  fn an_uncovered_mismatch_approval_is_refused() {
    let report = "mismatch-approval | [F1] Which store? | uncovered; none | a boundary applies\n\
                  RESULT: 1 mismatch (1 approval)";
    assert!(parse(report).unwrap_err().contains("contradicts the uncovered category"));
  }

  #[test]
  fn counted_trailers_must_match_the_lines() {
    let good = "mismatch | Q | omitted-taste; T1652 | a precedent applies\n\
                mismatch-approval | R | stays-with-user; T2 | a boundary applies\n\
                RESULT: 2 mismatches (1 approval)";
    assert_eq!(parse(good).expect("counts agree").len(), 2);
    let wrong = "mismatch | Q | omitted-taste; T1652 | a precedent applies\nRESULT: 2 mismatches (0 approval)";
    assert!(parse(wrong).unwrap_err().contains("states 2 mismatch(es)"));
  }

  #[test]
  fn a_missing_or_malformed_trailer_is_refused() {
    assert!(parse(CONFIRMED).unwrap_err().contains("no RESULT: trailer line"));
    assert!(parse(&format!("{CONFIRMED}\nRESULT: 0 mismatches (0 approval)")).is_err());
    assert!(!is_complete(CONFIRMED));
  }

  #[test]
  fn trailing_notes_after_the_trailer_leave_a_clean_report_clean() {
    let report =
      format!("{CONFIRMED}\nRESULT: clean\nScratch dumps of the query output are in /tmp.");

    assert_eq!(parse(&report).expect("the trailing note is ignored").len(), 1);
    assert!(is_complete(&report));
  }

  #[test]
  fn a_verdict_line_after_the_trailer_is_refused() {
    let report =
      format!("{CONFIRMED}\nRESULT: clean\nmismatch | Q | omitted-taste; T1 | a precedent applies");

    assert!(parse(&report).unwrap_err().contains("follows the RESULT: trailer"));
    assert!(!is_complete(&report));
  }

  #[test]
  fn a_malformed_line_before_a_trailer_with_trailing_notes_is_still_refused() {
    let report = "mismatch | Q | a\nRESULT: 1 mismatch (0 approval)\nNotes follow.";

    assert!(parse(report).unwrap_err().contains("four fields"));
  }

  #[test]
  fn a_verdict_line_with_missing_fields_is_refused() {
    let report = "mismatch | Q | a\nRESULT: 1 mismatch (0 approval)";
    assert!(parse(report).unwrap_err().contains("four fields"));
  }

  #[test]
  fn pipes_after_the_third_field_stay_in_the_evidence() {
    let report = "confirmed | [F1] Q | uncovered; none | checked A | B\nRESULT: clean";
    let lines = parse(report).expect("a pipe in the evidence leaves four fields");

    assert_eq!(lines[0].claim, "[F1] Q");
    assert_eq!(lines[0].anchor, "uncovered; none");
    assert_eq!(lines[0].category, Category::Uncovered);
  }

  #[test]
  fn an_empty_evidence_field_is_refused() {
    let report = "confirmed | [F1] Q | uncovered; none |   \nRESULT: clean";
    assert!(parse(report).unwrap_err().contains("has an empty field"));
  }

  #[test]
  fn a_category_missing_from_the_anchor_is_refused_even_when_a_later_pipe_holds_one() {
    let report = "confirmed | Q | fork B | stays-with-user; T1691 | rationale\nRESULT: clean";
    assert!(parse(report).unwrap_err().contains("names no decision category"));
  }

  #[test]
  fn a_report_with_no_verdict_line_is_refused() {
    assert!(parse("Summary of the check.\nRESULT: clean").unwrap_err().contains("no verdict line"));
    assert!(parse("RESULT: clean").unwrap_err().contains("no verdict line"));
    assert!(!is_complete("Summary of the check.\nRESULT: clean"));
  }

  #[test]
  fn unverifiable_and_unclassified_decisions_are_refused() {
    assert!(
      parse("unverifiable | Q | a | no access\nRESULT: clean")
        .unwrap_err()
        .contains("unverifiable")
    );
    assert!(
      parse("mismatch | Q | a | unspecified finding\nRESULT: 1 mismatch (0 approval)")
        .unwrap_err()
        .contains("no decision category")
    );
  }

  #[test]
  fn leading_prose_before_the_first_verdict_is_ignored() {
    let report = format!("Summary of the check.\n{CONFIRMED}\nRESULT: clean");
    assert_eq!(parse(&report).expect("the preamble is ignored").len(), 1);
    assert!(is_complete(&report));
  }

  #[test]
  fn a_multi_line_preamble_before_the_first_verdict_is_ignored() {
    let report = format!(
      "## Taste check\n\
       Open decisions: 1. Forks 1, 2, 3 and 5 carry `p.resolved`, so they are out of scope.\n\
       \n\
       {CONFIRMED}\nRESULT: clean"
    );
    assert_eq!(parse(&report).expect("the preamble is ignored").len(), 1);
  }

  #[test]
  fn a_fork_summary_line_before_the_verdicts_is_ignored() {
    let lines = parse(&twenty_six_fork_report()).expect("the summary line is a preamble");
    assert_eq!(lines.len(), 26);
    assert_eq!(lines.iter().filter(|line| line.is_mismatch()).count(), 13);
  }

  #[test]
  fn a_piped_non_verdict_line_before_the_first_verdict_is_refused() {
    let misspelled =
      format!("confirm | [F1] title | uncovered none | rationale\n{CONFIRMED}\nRESULT: clean");
    assert!(
      parse(&misspelled)
        .unwrap_err()
        .contains("non-verdict line appears before the RESULT: trailer")
    );
    let header = format!("| verdict | claim | anchor | evidence |\n{CONFIRMED}\nRESULT: clean");
    assert!(
      parse(&header).unwrap_err().contains("non-verdict line appears before the RESULT: trailer")
    );
  }

  #[test]
  fn prose_between_verdict_lines_is_refused() {
    let report = format!("{CONFIRMED}\nSummary of the check.\n{CONFIRMED}\nRESULT: clean");
    assert!(
      parse(&report).unwrap_err().contains("non-verdict line appears before the RESULT: trailer")
    );
  }

  #[test]
  fn prose_between_the_last_verdict_and_the_trailer_is_refused() {
    let report = format!("{CONFIRMED}\nSummary of the check.\nRESULT: clean");
    assert!(
      parse(&report).unwrap_err().contains("non-verdict line appears before the RESULT: trailer")
    );
  }

  /// A report shaped like a live 26-fork report: a summary line that names `[F1]`..`[F26]` and has no pipe, a blank
  /// line, 26 verdict lines with 13 mismatches, then the counted trailer.
  fn twenty_six_fork_report() -> String {
    let tags: Vec<String> = (1..=26).map(|n| format!("[F{n}]")).collect();
    let summary = format!(
      "{}: all 26 open forks are checked. Domains read in full: approval-flow.",
      tags.join(" ")
    );
    let verdicts = (1..=26).map(|n| {
      if n % 2 == 0 {
        format!("mismatch | [F{n}] Claim {n} | omitted-taste; T{n} | a precedent applies")
      } else {
        format!("confirmed | [F{n}] Claim {n} | uncovered; none | no active precedent matches")
      }
    });
    let mut lines = vec![summary, String::new()];
    lines.extend(verdicts);
    lines.push("RESULT: 13 mismatches (0 approval)".to_owned());
    lines.join("\n")
  }

  #[test]
  fn the_category_is_read_from_the_anchor_and_prose_cannot_change_it() {
    let report = "mismatch | [F1] Q | omitted-taste; T901 | not settled-by-taste, not uncovered\n\
                  RESULT: 1 mismatch (0 approval)";
    let lines = parse(report).expect("the anchor names one category");

    assert_eq!(lines[0].category, Category::OmittedTaste);
    assert_eq!(lines[0].anchor, "omitted-taste; T901");
    assert_eq!(lines[0].claim, "[F1] Q");
  }

  #[test]
  fn two_categories_in_the_anchor_are_refused() {
    let report = "mismatch | Q | omitted-taste; settled-by-taste T1 | a finding\nRESULT: 1 mismatch (0 approval)";
    assert!(parse(report).unwrap_err().contains("more than one decision category"));
  }

  #[test]
  fn a_category_named_only_in_the_evidence_is_refused() {
    let report = "mismatch | Q | T901 | omitted-taste\nRESULT: 1 mismatch (0 approval)";
    assert!(parse(report).unwrap_err().contains("names no decision category"));
  }

  /// The saved reports of taste checks 860fae1a, 160e1de6 and 5e075e35. Each has an off-form first verdict line and
  /// canonical lines after it: `F1 |` with no verdict word (860fae1a), `[F1] confirmed |` with a label before the
  /// verdict word (160e1de6), and `[F1] <question> |` with no verdict word at all (5e075e35).
  const SAVED_860FAE1A: &str = include_str!("../tests/fixtures/taste_report_860fae1a.md");
  const SAVED_160E1DE6: &str = include_str!("../tests/fixtures/taste_report_160e1de6.md");
  const SAVED_5E075E35: &str = include_str!("../tests/fixtures/taste_report_5e075e35.md");

  #[test]
  fn the_saved_reports_read_their_first_verdict_line() {
    let lines = parse(SAVED_160E1DE6).expect("a label before the verdict word is dropped");
    assert_eq!(lines[0].verdict, Verdict::Confirmed);
    let lines =
      parse(SAVED_860FAE1A).expect("the trailer's count reads the line with no verdict word");
    assert_eq!(lines[0].verdict, Verdict::Mismatch);
    let lines =
      parse(SAVED_5E075E35).expect("the trailer's count reads the line with no verdict word");
    assert_eq!(lines.len(), 9);
    assert_eq!(lines[0].verdict, Verdict::Confirmed);
    assert_eq!(lines[0].category, Category::StaysWithUser);
    assert_eq!(lines.iter().filter(|line| line.is_mismatch()).count(), 5);
  }

  #[test]
  fn a_label_before_the_verdict_word_is_dropped() {
    let report = "[F1] mismatch | [F1] Which store? | omitted-taste; T1 | a precedent applies\n\
                  RESULT: 1 mismatch (0 approval)";
    let lines = parse(report).expect("the label is dropped and the verdict word read");
    assert_eq!(lines[0].verdict, Verdict::Mismatch);
    assert_eq!(lines[0].claim, "[F1] Which store?");
  }

  #[test]
  fn a_missing_verdict_word_reads_as_confirmed_when_the_other_mismatches_equal_the_count() {
    let report = "[F1] Which store? | stays-with-user T1 | the step is a boundary\n\
                  mismatch | [F2] Which label? | omitted-taste; T2 | a precedent applies\n\
                  RESULT: 1 mismatch (0 approval)";
    let lines = parse(report).expect("the trailer's count settles the line");
    assert_eq!(lines[0].verdict, Verdict::Confirmed);
    assert_eq!(lines[0].claim, "[F1] Which store?");
    assert_eq!(lines[0].anchor, "stays-with-user T1");
  }

  #[test]
  fn a_missing_verdict_word_reads_as_a_mismatch_when_the_other_mismatches_are_one_fewer() {
    let report = "F1 | [F1] Which store? | uncovered; none | no row matches\n\
                  confirmed | [F2] Which label? | uncovered; none | no row matches\n\
                  RESULT: 1 mismatch (0 approval)";
    let lines = parse(report).expect("the trailer's count settles the line");
    assert_eq!(lines[0].verdict, Verdict::Mismatch);
  }

  #[test]
  fn a_count_that_fits_neither_reading_refuses_the_missing_verdict() {
    let report = "[F1] Which store? | stays-with-user T1 | the step is a boundary\n\
                  mismatch | [F2] Which label? | omitted-taste; T2 | a precedent applies\n\
                  RESULT: 3 mismatches (0 approval)";
    assert!(parse(report).unwrap_err().contains("fits neither reading"));
    let approval = "[F1] Which store? | stays-with-user T1 | the step is a boundary\n\
                    RESULT: 1 mismatch (1 approval)";
    assert!(parse(approval).unwrap_err().contains("fits neither reading"));
  }

  #[test]
  fn two_lines_without_a_verdict_word_are_refused() {
    let report = "F1 | [F1] Which store? | uncovered; none | no row matches\n\
                  [F2] Which label? | uncovered; none | no row matches\n\
                  RESULT: clean";
    assert!(parse(report).unwrap_err().contains("have no verdict word"));
  }
}
