//! The verify-result trailer: the one authority for the `RESULT:` line a verify report ends with.
//! The verify prompt shows it, and `trailer_counts` reads it.

use std::sync::LazyLock;

use regex::Regex;

/// The trailer as a regular expression, in source form.
pub const VERIFY_RESULT_TRAILER_PATTERN: &str =
  r"RESULT: (?:clean|[1-9][0-9]* mismatch(?:es)? \([0-9]+ approval\))";

/// The trailer as a whole-line match.
static TRAILER_LINE: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(&format!("^(?:{VERIFY_RESULT_TRAILER_PATTERN})$"))
    .expect("the verify trailer pattern is a valid regex")
});

/// The mismatches and approvals that `line` states, or `None` when the whole line is not the
/// trailer. A clean trailer states none; a counted trailer states at least one mismatch.
pub fn trailer_counts(line: &str) -> Option<(usize, usize)> {
  if !TRAILER_LINE.is_match(line) {
    return None;
  }
  // The pattern fixes the numbers' order, and a clean trailer holds none. A number too large to
  // parse states no counts.
  let mut numbers = line.split(|c: char| !c.is_ascii_digit()).filter(|digits| !digits.is_empty());
  match numbers.next() {
    None => Some((0, 0)),
    Some(mismatches) => Some((mismatches.parse().ok()?, numbers.next()?.parse().ok()?)),
  }
}

/// The last line of `report` that is the trailer, trimmed.
pub fn last_trailer_line(report: &str) -> Option<&str> {
  report.lines().rev().map(str::trim).find(|line| TRAILER_LINE.is_match(line))
}

/// Whether a verify report carries the trailer on one of its lines.
pub fn report_has_result_trailer(report: &str) -> bool {
  last_trailer_line(report).is_some()
}

/// The trailer as the verify prompt names it: the pattern in backticks (`VERIFY_RESULT_TRAILER_EXPECTED`).
pub fn verify_result_trailer_expected() -> String {
  format!("`{VERIFY_RESULT_TRAILER_PATTERN}`")
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn trailer_accepts_clean_and_counted_results_only() {
    let trailer = regex::Regex::new(VERIFY_RESULT_TRAILER_PATTERN)
      .expect("the trailer pattern is a valid regex");
    assert!(trailer.is_match("RESULT: clean"));
    assert!(trailer.is_match("RESULT: 2 mismatches (1 approval)"));
    assert!(!trailer.is_match("RESULT: 0 mismatches (0 approval)"));
  }

  #[test]
  fn a_report_carries_the_trailer_on_its_own_line() {
    assert!(report_has_result_trailer("the checks ran\n  RESULT: clean  \n"));
    assert!(!report_has_result_trailer("the checks say RESULT: clean in prose"));
    assert!(!report_has_result_trailer("Reached free model rate limit. Resets in 2h"));
  }
}
