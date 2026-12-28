//! The re-read count of a page's cold read. Question 5 of the eight-question read lists the points the reader could not
//! follow without going back. The count is advisory: the cold-read report prints it with its points, and no count fails
//! the page. An answer the reader cannot read is a reader-format fault: it is read again, and it never fails the page.
//! `read_until_readable` is the read-again loop that every check shares, the Now check included.
//!
//! `cold_read_answer::parse_readings` splits the answer into the raw readings of its eight questions. This module judges
//! question 5 and renders the judgment lines that the cold-read report carries.

use std::fmt::Display;
use std::time::Duration;

use tokio::time::Instant;

use crate::cold_read_answer::{findings_of, is_none_verdict, parse_readings};

/// The number of questions in the page cold read.
const PAGE_QUESTION_COUNT: usize = 8;
/// The index of question 5, which lists the re-read points.
const REREAD_QUESTION_INDEX: usize = 4;
/// The cold reads that a check makes before a reader fault ends it with an error. A reader fault is read again, so
/// a reader that keeps breaking the format cannot hold the check.
pub const READER_FAULT_TRIES: usize = 3;

/// The judgment of one page cold-read answer.
pub enum Judgment {
  /// The answer reads: question 5 lists `points` re-read points, and `none` counts as zero.
  Read { points: usize },
  /// The answer cannot be read: a reader-format fault, with its reason. It is no page verdict.
  ReaderFault(String),
}

/// The total time of one cold read: every read and reread of its check, with each probe attempt inside it. Once it is
/// spent, the next probe attempt fails with the limit instead of waiting. The deadline is on tokio's clock, so a test
/// that pauses the runtime's clock runs the limit in virtual time; outside such a test it is the wall clock.
pub struct ReadBudget {
  total: Duration,
  deadline: Instant,
}

impl ReadBudget {
  pub fn new(total: Duration) -> Self {
    Self { total, deadline: Instant::now() + total }
  }

  /// The time left before the limit: zero once the limit is reached.
  pub fn remaining(&self) -> Duration {
    self.deadline.saturating_duration_since(Instant::now())
  }

  /// The limit this budget was made with.
  pub fn total(&self) -> Duration {
    self.total
  }
}

/// The reason that an answer is a reader fault, or `None` when the answer reads.
pub fn reader_fault(answer: &str) -> Option<String> {
  match judge(answer) {
    Judgment::ReaderFault(reason) => Some(reason),
    Judgment::Read { .. } => None,
  }
}

/// The message of a check that ends on a reader fault after `tries` reads; `reason` is the last read's fault. Every
/// check words that end here.
pub fn reader_fault_message(tries: usize, reason: impl Display) -> String {
  format!("cold-read reader fault after {tries} reads: {reason}")
}

/// Reads with `read` until its answer reads. `fault` gives the reason that an answer is a reader fault, or `None` when
/// it reads. A fault is read again, `READER_FAULT_TRIES` reads in all; the last fault ends the read with
/// `error(tries, reason)`, so the caller gets no verdict. A read that fails stops at once with its own error. All the
/// reads share one budget of `total`, which `read` receives with each read.
pub fn read_until_readable<T, E>(
  total: Duration,
  mut read: impl FnMut(&ReadBudget) -> Result<T, E>,
  fault: impl Fn(&T) -> Option<String>,
  error: impl Fn(usize, &str) -> E,
) -> Result<T, E> {
  let budget = ReadBudget::new(total);
  let mut tries = 0;
  loop {
    tries += 1;
    let answer = read(&budget)?;
    let Some(reason) = fault(&answer) else { return Ok(answer) };
    if tries == READER_FAULT_TRIES {
      return Err(error(tries, &reason));
    }
  }
}

/// The reason that a probe answer is a reader fault: the error that `parse` gives for it. An absent answer, from a call
/// that no backend answered, is no fault here, and the caller reports that case itself.
pub fn answer_fault<T>(
  answer: Option<&str>,
  parse: impl Fn(&str) -> anyhow::Result<T>,
) -> Option<String> {
  answer.and_then(|answer| parse(answer).err()).map(|error| format!("{error:#}"))
}

/// What one line of question 5 is.
enum Line {
  None,
  Point,
  Heading,
  Other,
}

impl Judgment {
  /// The judgment lines of the cold-read report: the re-read count, or the reader fault's reason.
  pub fn lines(&self) -> Vec<String> {
    match self {
      Judgment::Read { points } => vec![format!("re-read points: {points}")],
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

  const READ_LIMIT: Duration = Duration::from_secs(60);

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
  fn none_and_two_points_are_counted() {
    assert_eq!(judge(&page_answer("(5) none")).lines(), ["re-read points: 0"]);

    let two = judge(&page_answer("(5) - the fork in section 2\n- the run's variables"));
    assert_eq!(two.lines(), ["re-read points: 2"]);
  }

  #[test]
  fn a_list_under_a_heading_counts_its_points_and_the_heading_is_no_point() {
    let two =
      judge(&page_answer("(5)\nRe-read points:\n- the fork in section 2\n- the run's variables"));
    assert_eq!(two.lines(), ["re-read points: 2"]);

    let three = judge(&page_answer("(5) Points I had to re-read:\n- a\n- b\n- c"));
    assert_eq!(three.lines(), ["re-read points: 3"]);
  }

  #[test]
  fn a_bare_list_counts_its_points_at_any_count() {
    let three = judge(&page_answer("(5) - first point\n- second point\n- third point"));
    assert_eq!(three.lines(), ["re-read points: 3"]);

    let five = judge(&page_answer("(5)\n- a\n- b\n- c\n- d\n- e"));
    assert!(matches!(five, Judgment::Read { points: 5 }));
    assert_eq!(five.lines(), ["re-read points: 5"]);
  }

  #[test]
  fn unreadable_prose_is_a_reader_fault() {
    let prose = judge(&page_answer(
      "(5) The page used two terms I had to look up in the sections before it.",
    ));
    assert!(matches!(prose, Judgment::ReaderFault(_)));
    assert_eq!(
      prose.lines(),
      [
        "reader fault: answer 5 is not a list: The page used two terms I had to look up in the sections before it."
      ]
    );

    let empty = judge(&page_answer("(5)"));
    assert_eq!(empty.lines(), ["reader fault: answer 5 is not a list: it lists no point"]);
  }

  #[test]
  fn a_none_beside_a_list_and_a_heading_without_a_point_are_reader_faults() {
    let none_and_list = judge(&page_answer("(5) none\n- a\n- b\n- c"));
    assert_eq!(none_and_list.lines(), ["reader fault: answer 5 says none beside a list"]);

    let heading_only = judge(&page_answer("(5)\nRe-read points:"));
    assert_eq!(heading_only.lines(), ["reader fault: answer 5 is not a list: it lists no point"]);
  }

  #[test]
  fn an_answer_missing_question_5_or_6_is_a_reader_fault_with_the_parser_message() {
    let without_5 = judge(&page_answer(""));
    assert!(matches!(without_5, Judgment::ReaderFault(_)));
    assert!(
      without_5.lines()[0]
        .starts_with("reader fault: cold-read answer must answer all 8 numbered questions")
    );

    let without_6 =
      "(1) The page is a plan.\n(2) confirmed.\n(3) none\n(4) none\n(5) none\n(7) none\n(8) none";
    let judgment = judge(without_6);
    assert!(
      judgment.lines()[0]
        .starts_with("reader fault: cold-read answer must answer all 8 numbered questions")
    );
  }

  #[test]
  fn read_until_readable_reads_again_until_an_answer_reads() {
    let mut answers = vec!["off", "off", "readable"].into_iter();
    let mut reads = 0;
    let got = read_until_readable(
      READ_LIMIT,
      |_| {
        reads += 1;
        Ok::<_, String>(answers.next().expect("a scripted answer"))
      },
      |answer| (*answer != "readable").then(|| "off form".to_string()),
      |_, _| "error".to_string(),
    );

    assert_eq!(got, Ok("readable"));
    assert_eq!(reads, 3);
  }

  #[test]
  fn read_until_readable_ends_with_the_error_after_the_last_fault() {
    let mut reads = 0;
    let got = read_until_readable(
      READ_LIMIT,
      |_| {
        reads += 1;
        Ok::<_, String>("off")
      },
      |_| Some("off form".to_string()),
      |tries, reason| format!("{tries} reads: {reason}"),
    );

    assert_eq!(got, Err(format!("{READER_FAULT_TRIES} reads: off form")));
    assert_eq!(reads, READER_FAULT_TRIES);
  }

  #[test]
  fn read_until_readable_stops_at_a_failed_read_with_its_own_error() {
    let mut reads = 0;
    let got = read_until_readable(
      READ_LIMIT,
      |_| {
        reads += 1;
        Err::<&str, _>("no backend".to_string())
      },
      |_| Some("off form".to_string()),
      |_, _| "fault".to_string(),
    );

    assert_eq!(got, Err("no backend".to_string()));
    assert_eq!(reads, 1);
  }

  #[test]
  fn answer_fault_is_the_parse_error_and_an_absent_answer_is_no_fault() {
    let parse = |answer: &str| {
      if answer.starts_with('(') { Ok(()) } else { Err(anyhow::anyhow!("not numbered")) }
    };

    assert!(answer_fault(Some("(1) none"), parse).is_none());
    assert!(answer_fault(Some("none"), parse).is_some_and(|fault| fault.contains("not numbered")));
    assert!(answer_fault(None, parse).is_none());
  }

  #[test]
  fn a_read_budget_counts_down_to_zero_and_keeps_its_limit() {
    let budget = ReadBudget::new(Duration::from_millis(20));
    assert_eq!(budget.total(), Duration::from_millis(20));
    assert!(budget.remaining() <= Duration::from_millis(20));
    std::thread::sleep(Duration::from_millis(30));
    assert!(budget.remaining().is_zero());
    assert_eq!(budget.total(), Duration::from_millis(20));
  }
}
