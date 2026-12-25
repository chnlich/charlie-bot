//! The dispatch read of a script-run task spec: one model read of its whole text, through the cold-read call class,
//! that lists each test condition the spec states outside its `## Test Conditions` section and each passage that
//! needs the worker to look at a picture.
//!
//! The questions are the `task_conditions` row of `prompts/cold_read.md`. The reader's findings hold the dispatch;
//! the rounds that count the holds of a spec file are `reply_rounds::round_of`, read by the server's round route.

use charliebot_agents::cli_host::CliHost;
use charliebot_core::config::CallClass;

use crate::cold_read;
use crate::cold_read_answer;
use crate::cold_read_probe::{no_verdict_reason, read_probe};

/// The route that answers whether a spec file's submission is read, or posts with the findings of its held reads
/// recorded. The CLI and the server share this path.
pub const ROUND_PATH: &str = "/api/internal/task-conditions/round";

/// One model read of a task spec: the backend that answered, its verbatim answer, and the findings of that answer.
pub struct SpecReading {
  pub backend: String,
  pub answer: String,
  pub findings: Vec<String>,
}

/// Both numbered answers are required. Only an unflagged command needs the picture passages.
pub fn findings_of_answer(answer: &str, needs_images: bool) -> anyhow::Result<Vec<String>> {
  let mut questions = cold_read_answer::parse_questions(answer, 2)?.into_iter();
  let mut findings = questions.next().unwrap();
  if !needs_images {
    for passage in questions.next().unwrap() {
      findings.push(format!("Add --needs-images for this passage: {passage}"));
    }
  }
  Ok(findings)
}

/// One read of `spec` through the `backends.calls.cold_read` call class. `needs_images` says the command carries
/// `--needs-images`, under which a yes on question (2) holds nothing. `Err` carries the read's true reason, for a
/// read that gives no answer.
pub fn read_spec(host: &CliHost, spec: &str, needs_images: bool) -> Result<SpecReading, String> {
  let (system_prompt, questions) = cold_read::row(cold_read::TASK_CONDITIONS)
    .expect("the task-conditions row is registered")
    .prompt_pair(&host.repo_root)
    .map_err(|error| format!("{error:#}"))?;
  let prompt = format!("{spec}\n\n{questions}");
  let probe = read_probe(host, CallClass::ColdRead, &prompt, &system_prompt, |answer| {
    findings_of_answer(answer, needs_images)
  })
  .map_err(|error| no_verdict_reason(&error))?;
  let (Some(backend), Some(answer)) = (probe.backend_id, probe.answer) else {
    return Err(format!(
      "no cold-read backend answered; attempts: [{}]",
      attempts_text(&probe.attempts)
    ));
  };
  let findings = findings_of_answer(&answer, needs_images).map_err(|error| format!("{error:#}"))?;
  Ok(SpecReading { backend, answer, findings })
}

fn attempts_text(attempts: &[(String, String)]) -> String {
  attempts
    .iter()
    .map(|(backend, error)| format!("{backend}: {error}"))
    .collect::<Vec<_>>()
    .join("; ")
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn only_the_flag_clears_the_picture_finding() {
    let passage = "Compare both screenshots";
    let answer = format!("(1) none\n(2) {passage}");
    let findings = findings_of_answer(&answer, false).unwrap();
    assert_eq!(findings.len(), 1);
    assert!(findings[0].contains("--needs-images") && findings[0].contains(passage));
    assert!(findings_of_answer(&answer, true).unwrap().is_empty());
  }

  #[test]
  fn the_flag_leaves_all_uncovered_conditions_in_place() {
    let answer = "(1) timeout of 60 seconds\n(1) skip empty pages\n(2) Inspect the layout";
    let conditions = findings_of_answer(answer, true).unwrap();
    assert_eq!(conditions, ["timeout of 60 seconds", "skip empty pages"]);
    let all = findings_of_answer(answer, false).unwrap();
    assert_eq!(&all[..2], conditions);
    assert_eq!(all.len(), 3);
    assert!(all[2].contains("--needs-images"));
  }

  #[test]
  fn a_condition_hold_and_a_picture_hold_exhaust_the_same_two_rounds() {
    use crate::reply_rounds::{CheckRecord, Round, round_of};

    let records = ["(1) skip empty pages\n(2) none", "(1) none\n(2) Inspect the layout"]
      .map(|answer| CheckRecord { findings: findings_of_answer(answer, false).unwrap() });
    assert_eq!(round_of(&records[..1]), Round::Read { round: 2 });
    let Round::Post { findings } = round_of(&records) else {
      panic!("third submission was held");
    };
    assert_eq!(findings.len(), 2);
  }

  #[test]
  fn a_clean_read_passes_with_or_without_the_flag() {
    for flag in [false, true] {
      assert!(findings_of_answer("(1) none\n(2) no", flag).unwrap().is_empty());
    }
  }

  #[test]
  fn both_answers_are_required_even_with_the_flag() {
    for answer in ["", "(1) none", "(2) none"] {
      assert!(findings_of_answer(answer, false).is_err());
      assert!(findings_of_answer(answer, true).is_err());
    }
  }
}
