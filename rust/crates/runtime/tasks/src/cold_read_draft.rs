//! The cold read of a draft card: the reply questions that a draft reuses, and the preamble that frames them.
//!
//! A draft is read with the reply questions that `DRAFT_QUESTION_NUMBERS` names. Their text stays in the reply section
//! of `prompts/cold_read.md`, and this module selects those lines, so no question is written twice.

use charliebot_core::RepoRoot;

use crate::cold_read;
use crate::cold_read_answer;
use crate::spawner_prompt;

/// The reply questions a draft's cold read answers: question (2), the terms a reader cannot follow, and question (6),
/// the whole sentences that read as rule or system wording.
pub const DRAFT_QUESTION_NUMBERS: [usize; 2] = [2, 6];

/// The section of the draft preamble under `prompts/cold_read.md`.
pub const DRAFT_QUESTIONS_SECTION: &str = "draft_questions";
/// The route that answers whether a draft card's body still needs a cold read before it registers.
pub const DRAFT_UNREAD_PATH: &str = "/api/internal/web/draft/unread";

/// The system prompt and questions of a draft's cold read, read fresh from `prompts/cold_read.md`: the reply system
/// prompt, then the draft preamble and the reply questions that `DRAFT_QUESTION_NUMBERS` names, verbatim.
pub fn draft_prompt_pair(repo: &RepoRoot) -> anyhow::Result<(String, String)> {
  let sections = spawner_prompt::load_marker_sections(
    repo,
    &format!("prompts/{}", cold_read::PROMPT_FILENAME),
    &[cold_read::REPLY_SYSTEM_SECTION, DRAFT_QUESTIONS_SECTION, cold_read::REPLY_QUESTIONS_SECTION],
    "cold-read",
  )?;
  let system = sections[cold_read::REPLY_SYSTEM_SECTION].trim_end_matches('\n');
  let preamble = sections[DRAFT_QUESTIONS_SECTION].trim_end_matches('\n');
  let questions =
    numbered_lines(&sections[cold_read::REPLY_QUESTIONS_SECTION], &DRAFT_QUESTION_NUMBERS)?;
  Ok((system.to_string(), format!("{preamble}\n\n{questions}")))
}

/// The findings of a draft's probe answer: each finding of the draft's questions, in answer order.
pub fn draft_findings(answer: &str) -> anyhow::Result<Vec<String>> {
  let readings = cold_read_answer::parse_numbered_readings(answer, &DRAFT_QUESTION_NUMBERS)?;
  Ok(cold_read_answer::findings_of(&readings, answer)?.into_iter().flatten().collect())
}

/// The lines of the questions `numbers` in `questions`: each question's label line and the lines after it, up to the
/// next labelled line. Fails when a number has no question.
fn numbered_lines(questions: &str, numbers: &[usize]) -> anyhow::Result<String> {
  let mut kept = Vec::new();
  let mut found = Vec::new();
  let mut keeping = false;
  for line in questions.lines() {
    if let Some(number) = question_label(line) {
      keeping = numbers.contains(&number);
      if keeping {
        found.push(number);
      }
    }
    if keeping {
      kept.push(line);
    }
  }
  for number in numbers {
    anyhow::ensure!(found.contains(number), "the reply questions have no question ({number})");
  }
  Ok(kept.join("\n"))
}

/// The number of a line that opens with a question label `(N) `, or `None` for any other line.
fn question_label(line: &str) -> Option<usize> {
  let (digits, _) = line.strip_prefix('(')?.split_once(") ")?;
  digits.parse().ok()
}

#[cfg(test)]
mod tests {
  use std::path::Path;

  use super::*;

  fn repo_root() -> RepoRoot {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(4).expect("repo root");
    RepoRoot::new(Some(path.as_os_str().to_os_string())).expect("repo root is valid")
  }

  /// The draft's questions are the reply's questions two and six, line for line, and nothing else.
  #[test]
  fn the_draft_questions_are_the_reply_questions_two_and_six_verbatim() {
    let (_, questions) = draft_prompt_pair(&repo_root()).unwrap();
    let (_, reply_questions) =
      cold_read::row(cold_read::REPLY).unwrap().prompt_pair(&repo_root()).unwrap();

    let labelled: Vec<&str> =
      questions.lines().filter(|line| question_label(line).is_some()).collect();
    let reply_two_and_six: Vec<&str> = reply_questions
      .lines()
      .filter(|line| {
        question_label(line).is_some_and(|number| DRAFT_QUESTION_NUMBERS.contains(&number))
      })
      .collect();

    assert_eq!(labelled, reply_two_and_six);
    assert_eq!(labelled.len(), DRAFT_QUESTION_NUMBERS.len());
  }

  #[test]
  fn a_number_without_a_reply_question_is_refused() {
    assert!(numbered_lines("(1) one\n(2) two", &[3]).is_err());
  }
}
