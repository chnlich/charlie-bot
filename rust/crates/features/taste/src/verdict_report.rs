//! The verify report of a taste-match child: one verdict line per checked open decision or settled line, then the
//! `RESULT:` trailer. Each verdict line has four `|`-separated fields: the verdict word, the claim (which starts with
//! the item's fork tag), the anchor (its category and matching `T<id>`s), and the evidence (prose). The parser splits a
//! line at its first three pipes only, so any later `|` stays inside the evidence. Only the anchor carries a category,
//! so prose in the evidence never changes it. Before the trailer, a line that is not a verdict line is prose and is
//! ignored wherever it stands, unless it is a broken verdict line: one that holds a `|` and an item tag or at least
//! three `|`. A verdict word that carries a label before it is read without the label (`verdict_line`). When exactly
//! one verdict line has no verdict word, the trailer's mismatch count decides it: equal to the other lines'
//! mismatches means confirmed, one more means mismatch, and any other count is a fault. The trailer is the report's
//! last `RESULT:` line; prose after it is a trailing note and is ignored, but a verdict line after it is a fault. The
//! parser checks that the trailer's counts agree with the verdict lines, and that no taste finding hides under a clean
//! trailer. `faults` lists every fault a report holds, each with the rule it breaks; `parse` refuses the report with
//! its first fault, and the gate refuses the page it judges.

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

/// The rules a report breaks. Each states the whole form that a report must take, so a fault names the rule it breaks.
const RULE_TRAILER: &str = "the report holds a `RESULT:` trailer line after its verdict lines.";
const RULE_TRAILER_LAST: &str = "no verdict line follows the `RESULT:` trailer.";
const RULE_NON_VERDICT: &str = "before the trailer, each line is a verdict line or prose; a line that holds a `|` and an item tag or at least three `|` is a broken verdict line.";
const RULE_VERDICT_LINES: &str =
  "the report holds one verdict line for each checked open decision and each settled line.";
const RULE_MISSING_WORD: &str = "each verdict line starts with its verdict word. One line may omit it only when the trailer's counts settle it: \
   `confirmed` when the other lines' mismatches equal the count, `mismatch` when they are one fewer.";
const RULE_FIELDS: &str = "each verdict line has four `|`-separated fields: the verdict word, the claim, the anchor and the evidence.";
const RULE_EMPTY: &str = "each of the four fields of a verdict line has text.";
const RULE_UNVERIFIABLE: &str = "each item takes a verdict word from the allowed-verdicts table, and `unverifiable` is in no row of it.";
const RULE_CATEGORY: &str = "the anchor names exactly one decision category: `settled-by-taste`, `omitted-taste`, `stays-with-user` or `uncovered`.";
const RULE_COUNTS: &str = "the trailer's mismatch and approval counts equal those of the verdict lines, and `RESULT: clean` appears only when \
   no verdict line is a mismatch.";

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

/// Every category, in the order the rewrite request and the template list them.
pub const CATEGORIES: [Category; 4] =
  [Category::SettledByTaste, Category::OmittedTaste, Category::StaysWithUser, Category::Uncovered];

/// The verdict words a verdict line may carry for its item. A settled line (`settled` true) takes one verdict per
/// category: `confirmed` when a precedent settles it, and `mismatch` otherwise. An open decision takes `mismatch` for
/// `settled-by-taste` and `omitted-taste`, `confirmed` or `mismatch` (or `mismatch-approval`) for `stays-with-user`,
/// and `confirmed` or `mismatch` for `uncovered`. `unverifiable` is in no row.
pub fn allowed_verdicts(settled: bool, category: Category) -> &'static [Verdict] {
  match (settled, category) {
    (true, Category::SettledByTaste) => &[Verdict::Confirmed],
    (true, _) => &[Verdict::Mismatch],
    (false, Category::SettledByTaste | Category::OmittedTaste) => &[Verdict::Mismatch],
    (false, Category::StaysWithUser) => {
      &[Verdict::Confirmed, Verdict::Mismatch, Verdict::MismatchApproval]
    }
    (false, Category::Uncovered) => &[Verdict::Confirmed, Verdict::Mismatch],
  }
}

/// One fault a report holds: the message that names the line or the trailer, and the rule the report breaks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fault {
  pub message: String,
  pub rule: String,
}

impl Fault {
  fn new(message: impl Into<String>, rule: impl Into<String>) -> Self {
    Self { message: message.into(), rule: rule.into() }
  }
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
  match find_trailer(&lines) {
    Some((at, _)) => {
      verdict_after(&lines, at).is_none()
        && lines[..at].iter().any(|line| verdict_line::shape_of(line).is_some())
    }
    None => false,
  }
}

/// The verdict lines of a complete report, in report order. The error names the report's first fault; `faults` lists
/// every fault the report holds.
pub fn parse(text: &str) -> Result<Vec<Line>, String> {
  let checked = check(text);
  match checked.faults.first() {
    Some(fault) => Err(fault.message.clone()),
    None => Ok(checked.lines),
  }
}

/// Every fault the report holds, in report order, each with the rule it breaks. Empty exactly when `parse` accepts the
/// report.
pub fn faults(text: &str) -> Vec<Fault> {
  check(text).faults
}

/// The verdict lines the report reads, and every fault it holds. A check that needs a value another fault left unread,
/// such as a verdict or a category, is not run, so one pass names every fault it can read.
struct Checked {
  lines: Vec<Line>,
  faults: Vec<Fault>,
}

fn check(text: &str) -> Checked {
  let lines = trimmed_lines(text);
  let mut faults = Vec::new();
  let trailer = find_trailer(&lines);
  let body_end = match &trailer {
    Some((at, _)) => {
      if let Some(after) = verdict_after(&lines, *at) {
        faults.push(Fault::new(
          format!("a verdict line follows the RESULT: trailer: {after}"),
          RULE_TRAILER_LAST,
        ));
      }
      *at
    }
    None => {
      faults.push(Fault::new("the report holds no RESULT: trailer line", RULE_TRAILER));
      lines.len()
    }
  };
  let trailer_counts = trailer.as_ref().map(|(_, counts)| counts);
  let mut shapes = Vec::new();
  for line in &lines[..body_end] {
    match verdict_line::shape_of(line) {
      Some(shape) => shapes.push((*line, shape)),
      // Any other line before the trailer is prose and is ignored, unless it is a broken verdict line.
      None if broken_verdict_line(line) => faults.push(Fault::new(
        format!("a broken verdict line appears before the RESULT: trailer: {line}"),
        RULE_NON_VERDICT,
      )),
      None => {}
    }
  }
  if shapes.is_empty() {
    faults.push(Fault::new("the report has no verdict line", RULE_VERDICT_LINES));
  }
  let known: Vec<Verdict> = shapes.iter().filter_map(|(_, shape)| shape.verdict).collect();
  let missing = shapes.len() - known.len();
  if missing > 1 {
    faults.push(Fault::new(
      format!(
        "{missing} verdict lines have no verdict word, and the RESULT: trailer settles only one"
      ),
      RULE_MISSING_WORD,
    ));
  }
  let mut parsed = Vec::new();
  let mut verdicts = Vec::new();
  let mut all_read = true;
  for (line, shape) in shapes {
    let verdict = match (shape.verdict, missing) {
      (Some(verdict), _) => Some(verdict),
      (None, 1) => match read_missing_verdict(line, &known, trailer_counts) {
        Ok(verdict) => Some(verdict),
        Err(message) => {
          faults.push(Fault::new(message, RULE_MISSING_WORD));
          None
        }
      },
      (None, _) => None,
    };
    match verdict {
      Some(verdict) => verdicts.push(verdict),
      None => all_read = false,
    }
    let fields = shape.fields;
    if fields.len() != 3 {
      faults
        .push(Fault::new(format!("a verdict line does not have four fields: {line}"), RULE_FIELDS));
      continue;
    }
    if fields.iter().any(|field| field.is_empty()) {
      faults.push(Fault::new(format!("a verdict line has an empty field: {line}"), RULE_EMPTY));
    }
    if verdict == Some(Verdict::Unverifiable) {
      faults.push(Fault::new(
        format!("a taste-match decision is unverifiable: {line}"),
        RULE_UNVERIFIABLE,
      ));
    }
    let (claim, anchor) = (fields[0], fields[1]);
    let category = match category_of(anchor, line) {
      Ok(category) => Some(category),
      Err(message) => {
        faults.push(Fault::new(message, RULE_CATEGORY));
        None
      }
    };
    let (Some(verdict), Some(category)) = (verdict, category) else {
      continue;
    };
    let settled = fork_tag::tags_in(claim).iter().any(|(kind, _)| *kind == Kind::Settled);
    if verdict != Verdict::Unverifiable && !allowed_verdicts(settled, category).contains(&verdict) {
      faults.push(Fault::new(
        format!("the verdict contradicts the {} category: {line}", category_name(category)),
        allowed_rule(settled, category),
      ));
    }
    parsed.push(Line {
      verdict,
      category,
      claim: claim.to_owned(),
      anchor: anchor.to_owned(),
      text: line.to_owned(),
    });
  }
  let counted = trailer_counts.filter(|_| all_read);
  if let Some(message) = counted.and_then(|counts| count_fault(counts, &verdicts)) {
    faults.push(Fault::new(message, RULE_COUNTS));
  }
  Checked { lines: parsed, faults }
}

/// The fault that the trailer's counts make against the verdict lines, when they disagree.
fn count_fault(trailer: &Counts, verdicts: &[Verdict]) -> Option<String> {
  let mismatches = verdicts
    .iter()
    .filter(|verdict| matches!(verdict, Verdict::Mismatch | Verdict::MismatchApproval))
    .count();
  let approvals = verdicts.iter().filter(|verdict| **verdict == Verdict::MismatchApproval).count();
  match trailer {
    Counts::Clean if mismatches > 0 => {
      Some(format!("RESULT: clean contradicts {mismatches} mismatch line(s)"))
    }
    Counts::Clean => None,
    Counts::Counted { mismatches: stated, approvals: stated_approvals }
      if *stated != mismatches || *stated_approvals != approvals =>
    {
      Some(format!(
        "the RESULT: trailer states {stated} mismatch(es) and {stated_approvals} approval(s), but the lines hold \
         {mismatches} and {approvals}"
      ))
    }
    Counts::Counted { .. } => None,
  }
}

/// The index of the report's last `RESULT:` trailer line and the counts it states, or `None` when it has none.
fn find_trailer(lines: &[&str]) -> Option<(usize, Counts)> {
  lines.iter().enumerate().rev().find_map(|(index, line)| counts(line).map(|found| (index, found)))
}

/// The first verdict line after the trailer at `at`, which the report refuses. Any other line after the trailer is a
/// trailing note.
fn verdict_after<'a>(lines: &[&'a str], at: usize) -> Option<&'a str> {
  lines[at + 1..].iter().copied().find(|line| verdict_line::shape_of(line).is_some())
}

/// Whether a line that `verdict_line::shape_of` does not read as a verdict line is a broken verdict line rather than
/// prose: it holds a `|` and an item tag, or at least three `|`.
fn broken_verdict_line(line: &str) -> bool {
  line.contains('|') && (!fork_tag::tags_in(line).is_empty() || line.matches('|').count() >= 3)
}

/// The rule a verdict line breaks when its verdict is not in the allowed row for its item's kind and category.
fn allowed_rule(settled: bool, category: Category) -> String {
  let kind = if settled { "a settled line" } else { "an open decision" };
  let words: Vec<String> = allowed_verdicts(settled, category)
    .iter()
    .map(|verdict| format!("`{}`", verdict_line::word(*verdict)))
    .collect();
  format!(
    "{kind} whose anchor names `{}` takes only {}.",
    category_name(category),
    words.join(", ")
  )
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

/// The category word that names `category` in an anchor.
pub fn category_name(category: Category) -> &'static str {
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
/// approvals must agree, since this reading never adds an approval. `known` holds the other lines' verdicts. Without a
/// trailer, no count settles the line.
fn read_missing_verdict(
  line: &str,
  known: &[Verdict],
  trailer: Option<&Counts>,
) -> Result<Verdict, String> {
  let Some(trailer) = trailer else {
    return Err(format!(
      "a verdict line omits its verdict word, and no RESULT: trailer settles it: {line}"
    ));
  };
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
  fn a_tagged_sentence_without_a_pipe_before_each_verdict_is_ignored() {
    let second = "confirmed | [F2] Which label? | uncovered; none | no row matches";
    let report = format!(
      "[F1] is an open decision.\n{CONFIRMED}\n\
       [F2] is another open decision.\n{second}\nRESULT: clean"
    );

    let lines = parse(&report).expect("tagged prose before each verdict line is ignored");
    assert_eq!(lines.len(), 2);
  }

  #[test]
  fn a_sentence_quoting_one_pipe_is_ignored() {
    let report = format!("The fields are separated by `|`.\n{CONFIRMED}\nRESULT: clean");

    assert_eq!(parse(&report).expect("a quoted pipe is prose").len(), 1);
  }

  /// A line that is not a verdict line but holds a `|` and an item tag, or at least three `|`, is a broken verdict
  /// line. It is refused before the first verdict line and between verdict lines.
  #[test]
  fn a_broken_verdict_line_is_refused_before_and_between_verdict_lines() {
    let broken = [
      "confirm | [F1] title | uncovered none | rationale",
      "| verdict | claim | anchor | evidence |",
      "`confirmed | [F1] Which store? | uncovered; none | no precedent`",
      "fork [F1] | remains open",
    ];
    for line in broken {
      let before = format!("{line}\n{CONFIRMED}\nRESULT: clean");
      assert!(
        parse(&before)
          .unwrap_err()
          .contains("broken verdict line appears before the RESULT: trailer"),
        "{line}"
      );
      let between = format!("{CONFIRMED}\n{line}\n{CONFIRMED}\nRESULT: clean");
      assert!(
        parse(&between)
          .unwrap_err()
          .contains("broken verdict line appears before the RESULT: trailer"),
        "{line}"
      );
    }
  }

  #[test]
  fn prose_between_verdict_lines_is_ignored() {
    let report = format!("{CONFIRMED}\nSummary of the check.\n{CONFIRMED}\nRESULT: clean");
    let lines = parse(&report).expect("prose between verdict lines is ignored");
    assert_eq!(lines.len(), 2);

    let piped = format!("{CONFIRMED}\na | b | c\n{CONFIRMED}\nRESULT: clean");
    assert_eq!(parse(&piped).expect("two pipes without a tag are prose").len(), 2);
  }

  #[test]
  fn prose_between_the_last_verdict_and_the_trailer_is_ignored() {
    let report = format!("{CONFIRMED}\nSummary of the check.\nRESULT: clean");

    assert_eq!(parse(&report).expect("the note before the trailer is ignored").len(), 1);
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
