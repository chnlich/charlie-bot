//! The re-read gate of a page's cold read. Question 5 of the eight-question read lists the points the reader had to
//! re-read to follow the page, and three or more of them fail the page. An answer the gate cannot read is a reader-format
//! fault: it is read again, and it never fails the page.
//!
//! `cold_read_answer::parse_readings` splits the answer into the raw readings of its eight questions. This module judges
//! question 5 and renders the judgment lines that the cold-read report carries.

use crate::cold_read_answer::{findings_of, is_none_verdict, parse_readings};

/// The number of questions in the page cold read.
const PAGE_QUESTION_COUNT: usize = 8;
/// The index of question 5, which lists the re-read points.
const REREAD_QUESTION_INDEX: usize = 4;
/// The number of re-read points at which the page check fails.
pub const REREAD_LIMIT: usize = 3;
/// The cold reads that a page check makes before a reader fault ends it with an error. A reader fault is read again, so
/// a reader that keeps breaking the format cannot hold the check.
pub const READER_FAULT_TRIES: usize = 3;

/// The judgment of one page cold-read answer.
pub enum Judgment {
  /// The answer reads: question 5 lists `points` re-read points, and `none` counts as zero.
  Read { points: usize },
  /// The answer cannot be read: a reader-format fault, with its reason. It is no page verdict.
  ReaderFault(String),
}

/// What one line of question 5 is.
enum Line {
  None,
  Point,
  Heading,
  Other,
}

impl Judgment {
  /// Whether the page check fails on this answer: its re-read points reach `REREAD_LIMIT`.
  pub fn failed(&self) -> bool {
    matches!(self, Judgment::Read { points } if *points >= REREAD_LIMIT)
  }

  /// The judgment lines of the cold-read report. A reader fault carries no `FAIL:` line.
  pub fn lines(&self) -> Vec<String> {
    match self {
      Judgment::Read { points } => {
        let mut lines = vec![format!("re-read points: {points}")];
        if self.failed() {
          lines.push(format!("FAIL: re-read points: {points}, three or more"));
        }
        lines
      }
      Judgment::ReaderFault(reason) => vec![format!("reader fault: {reason}")],
    }
  }
}

/// Judges a page cold-read answer. Question 5 is `none`, or a list whose points begin with `-`. A heading line opens the
/// list and is not a point: it ends with `:` or `：`, or it begins with `#`. Any other line of question 5 is not a list,
/// and an answer the parser refuses is not readable either; both are reader faults.
pub fn judge(answer: &str) -> Judgment {
  let readings = match parse_readings(answer, PAGE_QUESTION_COUNT) {
    Ok(readings) => readings,
    Err(error) => return Judgment::ReaderFault(format!("{error:#}")),
  };
  if let Err(error) = findings_of(&readings, answer) {
    return Judgment::ReaderFault(format!("{error:#}"));
  }
  let lines: Vec<&str> = readings[REREAD_QUESTION_INDEX]
    .iter()
    .flat_map(|reading| reading.lines())
    .map(str::trim)
    .filter(|line| !line.is_empty())
    .collect();
  let (mut nones, mut points, mut headings) = (0, 0, 0);
  for line in &lines {
    match classify(line) {
      Line::None => nones += 1,
      Line::Point => points += 1,
      Line::Heading => headings += 1,
      Line::Other => return Judgment::ReaderFault(format!("answer 5 is not a list: {line}")),
    }
  }
  if nones > 0 {
    if points + headings > 0 {
      return Judgment::ReaderFault("answer 5 says none beside a list".to_string());
    }
    return Judgment::Read { points: 0 };
  }
  if points == 0 {
    return Judgment::ReaderFault("answer 5 is not a list: it lists no point".to_string());
  }
  Judgment::Read { points }
}

/// The kind of one line of question 5.
fn classify(line: &str) -> Line {
  if is_none_verdict(line) {
    Line::None
  } else if line.starts_with('-') {
    Line::Point
  } else if line.starts_with('#') || line.ends_with([':', '：']) {
    Line::Heading
  } else {
    Line::Other
  }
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
    assert!(!none.failed());
    assert_eq!(none.lines(), ["re-read points: 0"]);

    let two = judge(&page_answer("(5) - the fork in section 2\n- the run's variables"));
    assert!(!two.failed());
    assert_eq!(two.lines(), ["re-read points: 2"]);
  }

  #[test]
  fn a_list_under_a_heading_counts_its_points_and_the_heading_is_no_point() {
    let two = judge(&page_answer("(5)\nRe-read points:\n- the fork in section 2\n- the run's variables"));
    assert!(!two.failed());
    assert_eq!(two.lines(), ["re-read points: 2"]);

    let three = judge(&page_answer("(5) Points I had to re-read:\n- a\n- b\n- c"));
    assert!(three.failed());
    assert_eq!(three.lines(), ["re-read points: 3", "FAIL: re-read points: 3, three or more"]);
  }

  #[test]
  fn a_bare_list_counts_its_points_and_three_fail() {
    let three = judge(&page_answer("(5) - first point\n- second point\n- third point"));
    assert!(three.failed());
    assert_eq!(three.lines(), ["re-read points: 3", "FAIL: re-read points: 3, three or more"]);

    let five = judge(&page_answer("(5)\n- a\n- b\n- c\n- d\n- e"));
    assert!(five.failed());
    assert_eq!(five.lines()[1], "FAIL: re-read points: 5, three or more");
  }

  #[test]
  fn unreadable_prose_is_a_reader_fault_and_never_a_page_failure() {
    let prose = judge(&page_answer("(5) The page used two terms I had to look up in the sections before it."));
    assert!(!prose.failed());
    assert!(matches!(prose, Judgment::ReaderFault(_)));
    assert_eq!(
      prose.lines(),
      ["reader fault: answer 5 is not a list: The page used two terms I had to look up in the sections before it."]
    );

    let empty = judge(&page_answer("(5)"));
    assert!(!empty.failed());
    assert_eq!(empty.lines(), ["reader fault: answer 5 is not a list: it lists no point"]);
  }

  #[test]
  fn a_none_beside_a_list_and_a_heading_without_a_point_are_reader_faults() {
    let none_and_list = judge(&page_answer("(5) none\n- a\n- b\n- c"));
    assert!(!none_and_list.failed());
    assert_eq!(none_and_list.lines(), ["reader fault: answer 5 says none beside a list"]);

    let heading_only = judge(&page_answer("(5)\nRe-read points:"));
    assert!(!heading_only.failed());
    assert_eq!(heading_only.lines(), ["reader fault: answer 5 is not a list: it lists no point"]);
  }

  #[test]
  fn an_answer_missing_question_5_or_6_is_a_reader_fault_with_the_parser_message() {
    let without_5 = judge(&page_answer(""));
    assert!(!without_5.failed());
    assert!(matches!(without_5, Judgment::ReaderFault(_)));
    assert!(without_5.lines()[0].starts_with("reader fault: cold-read answer must answer all 8 numbered questions"));

    let without_6 = "(1) The page is a plan.\n(2) confirmed.\n(3) none\n(4) none\n(5) none\n(7) none\n(8) none";
    let judgment = judge(without_6);
    assert!(!judgment.failed());
    assert!(judgment.lines()[0].starts_with("reader fault: cold-read answer must answer all 8 numbered questions"));
  }
}
