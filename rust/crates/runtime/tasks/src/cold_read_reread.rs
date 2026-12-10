//! The re-read gate of a page's cold read. Question 5 of the eight-question read lists the points the reader had to
//! re-read to follow the page, and three or more of them fail the cold-read gate.
//!
//! `cold_read_answer::parse_questions` splits the answer into its eight questions. This module judges question 5 and
//! renders the judgment lines that the cold-read report carries.

use crate::cold_read_answer::parse_questions;

/// The number of questions in the page cold read.
const PAGE_QUESTION_COUNT: usize = 8;
/// The index of question 5, which lists the re-read points.
const REREAD_QUESTION_INDEX: usize = 4;
/// The number of re-read points at which the page check fails.
pub const REREAD_LIMIT: usize = 3;

/// The judgment lines of one page cold-read answer, and whether the page check fails on it.
pub struct Judgment {
  pub lines: Vec<String>,
  pub failed: bool,
}

/// Judges a page cold-read answer. Question 5 is `none` or a list with one point per line beginning with `-`, and its
/// points count the re-read points. An answer that the parser refuses fails with the parser's message behind a `FAIL:`
/// marker, so a report that carries no `FAIL:` line always came from an answered read.
pub fn judge(answer: &str) -> Judgment {
  let questions = match parse_questions(answer, PAGE_QUESTION_COUNT) {
    Ok(questions) => questions,
    Err(error) => return Judgment { lines: vec![format!("FAIL: {error:#}")], failed: true },
  };
  let points: Vec<&str> = questions[REREAD_QUESTION_INDEX].iter().flat_map(|reading| reading.lines()).collect();
  if points.iter().any(|point| !point.starts_with('-')) {
    return Judgment { lines: vec!["FAIL: answer 5 is not a list".to_string()], failed: true };
  }
  let count = points.len();
  let failed = count >= REREAD_LIMIT;
  let mut lines = vec![format!("re-read points: {count}")];
  if failed {
    lines.push(format!("FAIL: re-read points: {count}, three or more"));
  }
  Judgment { lines, failed }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// A page answer with its question 5 given as `question_5`, and its other seven questions answered.
  fn page_answer(question_5: &str) -> String {
    [
      "(1) The page is a plan for the rollout.",
      "(2) The page claims confirmed.",
      "(3) none",
      "(4) none",
      question_5,
      "(6) Yes.",
      "(7) none",
      "(8) none",
    ]
    .join("\n")
  }

  #[test]
  fn none_and_two_points_pass() {
    let none = judge(&page_answer("(5) none"));
    assert!(!none.failed);
    assert_eq!(none.lines, ["re-read points: 0"]);

    let two = judge(&page_answer("(5) - the fork in section 2\n- the run's variables"));
    assert!(!two.failed);
    assert_eq!(two.lines, ["re-read points: 2"]);
  }

  #[test]
  fn three_and_five_points_fail_with_a_fail_line() {
    let three = judge(&page_answer("(5) - first point\n- second point\n- third point"));
    assert!(three.failed);
    assert_eq!(three.lines, ["re-read points: 3", "FAIL: re-read points: 3, three or more"]);

    let five = judge(&page_answer("(5)\n- a\n- b\n- c\n- d\n- e"));
    assert!(five.failed);
    assert_eq!(five.lines[1], "FAIL: re-read points: 5, three or more");
  }

  #[test]
  fn a_paragraph_in_question_5_is_not_a_list() {
    let judgment = judge(&page_answer("(5) The page used two terms I had to look up in the sections before it."));
    assert!(judgment.failed);
    assert_eq!(judgment.lines, ["FAIL: answer 5 is not a list"]);
  }

  #[test]
  fn an_answer_missing_question_5_or_6_fails_with_the_parser_message() {
    let without_5 = judge(&page_answer(""));
    assert!(without_5.failed);
    assert!(without_5.lines[0].starts_with("FAIL: cold-read answer must answer all 8 numbered questions"));

    let without_6 = "(1) The page is a plan.\n(2) confirmed.\n(3) none\n(4) none\n(5) none\n(7) none\n(8) none";
    let judgment = judge(without_6);
    assert!(judgment.failed);
    assert!(judgment.lines[0].starts_with("FAIL: cold-read answer must answer all 8 numbered questions"));
  }
}
