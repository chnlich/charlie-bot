//! The verify report a taste-match child writes: one verdict line per checked open decision, then the `RESULT:` trailer.
//! The parser checks that the trailer's counts agree with the verdict lines, and that no taste finding hides under a
//! clean trailer. A report that fails a check is unusable, and the gate refuses the page it judges.

use std::sync::LazyLock;

use charliebot_tasks::verify_trailer::VERIFY_RESULT_TRAILER_PATTERN;
use regex::Regex;

/// The verdicts a verify line may carry.
const VERDICTS: [&str; 4] = ["confirmed", "mismatch", "mismatch-approval", "unverifiable"];

/// The category words that a taste finding's line names.
const OMITTED: &str = "omitted-taste";
const SETTLED: &str = "settled-by-taste";
const HIGH_CONSEQUENCE: &str = "high-consequence";
const UNCOVERED: &str = "uncovered";

static TRAILER: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(&format!("^(?:{VERIFY_RESULT_TRAILER_PATTERN})$")).expect("the trailer pattern is a valid regex")
});
static COUNTS: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"^RESULT: ([0-9]+) mismatch(?:es)? \(([0-9]+) approval\)$").expect("the counts pattern is a valid regex")
});

/// One verdict's kind, as its line's first field names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
  Confirmed,
  Mismatch,
  MismatchApproval,
  Unverifiable,
}

/// One of the four decision categories the taste-match spec permits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
  SettledByTaste,
  OmittedTaste,
  HighConsequence,
  Uncovered,
}

/// One verdict line of a report, with its full text.
#[derive(Debug, Clone)]
pub struct Line {
  pub verdict: Verdict,
  pub category: Category,
  pub claim: String,
  pub text: String,
}

impl Line {
  /// Whether the line is a mismatch of either kind.
  pub fn is_mismatch(&self) -> bool {
    matches!(self.verdict, Verdict::Mismatch | Verdict::MismatchApproval)
  }

  /// Whether the line reports a precedent the page leaves out of an open decision: its gate needs the precedent cited.
  pub fn omits_precedent(&self) -> bool {
    self.is_mismatch() && matches!(self.category, Category::OmittedTaste | Category::HighConsequence)
  }

  /// Whether the line settles an open decision by a precedent, so the page must no longer hold that decision open.
  pub fn settles_by_precedent(&self) -> bool {
    self.category == Category::SettledByTaste
  }
}

/// Whether `text` holds at least one verdict line and ends with the `RESULT:` trailer. A summary without both is
/// truncated, and its run's conclusion holds the full report.
pub fn is_complete(text: &str) -> bool {
  let lines = trimmed_lines(text);
  lines.last().is_some_and(|last| counts(last).is_some()) && lines.iter().any(|line| verdict_of(line).is_some())
}

/// The verdict lines of a complete report, in report order. Each error names the check the report fails.
pub fn parse(text: &str) -> Result<Vec<Line>, String> {
  let lines = trimmed_lines(text);
  let Some((trailer, body)) = lines.split_last() else {
    return Err("the report is empty".to_owned());
  };
  let trailer_counts = counts(trailer).ok_or_else(|| format!("the last line is not a RESULT: trailer: {trailer}"))?;
  let mut verdicts = Vec::new();
  for line in body {
    let Some(verdict) = verdict_of(line) else {
      continue;
    };
    if line.split('|').count() != 4 {
      return Err(format!("a verdict line does not have four fields: {line}"));
    }
    let fields: Vec<&str> = line.split('|').map(str::trim).collect();
    if fields.iter().any(|field| field.is_empty()) {
      return Err(format!("a verdict line has an empty field: {line}"));
    }
    if verdict == Verdict::Unverifiable {
      return Err(format!("a taste-match decision is unverifiable: {line}"));
    }
    let category = category_of(line)?;
    let valid_verdict = match category {
      Category::SettledByTaste | Category::OmittedTaste => verdict == Verdict::Mismatch,
      Category::HighConsequence => verdict != Verdict::Unverifiable,
      Category::Uncovered => verdict == Verdict::Confirmed,
    };
    if !valid_verdict {
      return Err(format!("the verdict contradicts the {} category: {line}", category_name(category)));
    }
    verdicts.push(Line { verdict, category, claim: fields[1].to_owned(), text: (*line).to_owned() });
  }
  if verdicts.is_empty() {
    return Err("the report has no verdict line".to_owned());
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

fn category_of(line: &str) -> Result<Category, String> {
  let categories = [
    (SETTLED, Category::SettledByTaste),
    (OMITTED, Category::OmittedTaste),
    (HIGH_CONSEQUENCE, Category::HighConsequence),
    (UNCOVERED, Category::Uncovered),
  ];
  let found: Vec<Category> =
    categories.iter().filter(|(name, _)| line.contains(name)).map(|(_, category)| *category).collect();
  match found.as_slice() {
    [category] => Ok(*category),
    [] => Err(format!("a taste-match verdict has no decision category: {line}")),
    _ => Err(format!("a taste-match verdict names more than one decision category: {line}")),
  }
}

fn category_name(category: Category) -> &'static str {
  match category {
    Category::SettledByTaste => SETTLED,
    Category::OmittedTaste => OMITTED,
    Category::HighConsequence => HIGH_CONSEQUENCE,
    Category::Uncovered => UNCOVERED,
  }
}

/// The trailer's stated counts.
enum Counts {
  Clean,
  Counted { mismatches: usize, approvals: usize },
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
  Some(Counts::Counted { mismatches: captures[1].parse().ok()?, approvals: captures[2].parse().ok()? })
}

/// The verdict a line carries: the first of its `|`-separated fields, when that field is a verdict word.
fn verdict_of(line: &str) -> Option<Verdict> {
  if !line.contains('|') {
    return None;
  }
  let first = line.split('|').next()?.trim();
  match VERDICTS.iter().position(|word| *word == first)? {
    0 => Some(Verdict::Confirmed),
    1 => Some(Verdict::Mismatch),
    2 => Some(Verdict::MismatchApproval),
    _ => Some(Verdict::Unverifiable),
  }
}

fn trimmed_lines(text: &str) -> Vec<&str> {
  text.lines().map(str::trim).filter(|line| !line.is_empty()).collect()
}

#[cfg(test)]
mod tests {
  use super::*;

  const CONFIRMED: &str = "confirmed | Which store? | work/coordination | uncovered; no matching precedent";

  #[test]
  fn a_clean_report_with_confirmed_lines_parses() {
    let report = format!("{CONFIRMED}\nRESULT: clean");
    assert_eq!(parse(&report).expect("a clean report").len(), 1);
    assert!(is_complete(&report));
  }

  #[test]
  fn a_clean_trailer_under_a_mismatch_is_refused() {
    let report = format!("{CONFIRMED}\nmismatch | Q | a | omitted-taste T1652\nRESULT: clean");
    assert!(parse(&report).unwrap_err().contains("contradicts 1 mismatch"));
  }

  #[test]
  fn a_clean_trailer_under_an_omitted_finding_is_refused() {
    let report = "confirmed | Q | a | omitted-taste T1652\nRESULT: clean";
    assert!(parse(report).unwrap_err().contains("contradicts the omitted-taste category"));
  }

  #[test]
  fn counted_trailers_must_match_the_lines() {
    let good = "mismatch | Q | a | omitted-taste T1652\n\
                mismatch-approval | R | b | high-consequence T2\n\
                RESULT: 2 mismatches (1 approval)";
    assert_eq!(parse(good).expect("counts agree").len(), 2);
    let wrong = "mismatch | Q | a | omitted-taste T1652\nRESULT: 2 mismatches (0 approval)";
    assert!(parse(wrong).unwrap_err().contains("states 2 mismatch(es)"));
  }

  #[test]
  fn a_missing_or_malformed_trailer_is_refused() {
    assert!(parse(CONFIRMED).unwrap_err().contains("not a RESULT: trailer"));
    assert!(parse(&format!("{CONFIRMED}\nRESULT: 0 mismatches (0 approval)")).is_err());
    assert!(!is_complete(CONFIRMED));
  }

  #[test]
  fn a_verdict_line_with_missing_fields_is_refused() {
    let report = "mismatch | Q | a\nRESULT: 1 mismatch (0 approval)";
    assert!(parse(report).unwrap_err().contains("four fields"));
  }

  #[test]
  fn a_report_with_no_verdict_line_is_refused() {
    assert!(parse("prose only\nRESULT: clean").unwrap_err().contains("no verdict line"));
    assert!(!is_complete("prose only\nRESULT: clean"));
  }

  #[test]
  fn unverifiable_and_unclassified_decisions_are_refused() {
    assert!(parse("unverifiable | Q | a | no access\nRESULT: clean").unwrap_err().contains("unverifiable"));
    assert!(
      parse("mismatch | Q | a | unspecified finding\nRESULT: 1 mismatch (0 approval)")
        .unwrap_err()
        .contains("no decision category")
    );
  }

  #[test]
  fn prose_lines_without_a_verdict_word_are_ignored() {
    let report = format!("Summary of the check.\n{CONFIRMED}\nRESULT: clean");
    assert_eq!(parse(&report).expect("prose is ignored").len(), 1);
  }
}
