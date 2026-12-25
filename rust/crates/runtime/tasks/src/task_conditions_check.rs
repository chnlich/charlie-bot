//! The dispatch read of a task spec: one model read of its whole text, through the cold-read call class. It lists each
//! passage that asks the worker to look at a picture and, for a script-run spec, each test condition the spec states
//! outside its `## Test Conditions` section.
//!
//! The questions are the `task_conditions` and `picture_need` sections of `prompts/cold_read.md`. The reader's findings
//! hold the dispatch; the rounds that count the holds of a spec file are `reply_rounds::round_of`, read by the server's
//! round route.

use charliebot_agents::cli_host::CliHost;
use charliebot_core::config::CallClass;
use charliebot_core::repo_root::RepoRoot;

use crate::cold_read;
use crate::cold_read_answer;
use crate::cold_read_checks::{PICTURE_NEED_QUESTIONS_SECTION, TASK_CONDITIONS_SYSTEM_SECTION};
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

/// What one dispatch read asks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Questions {
  /// Test conditions, then pictures: a script-run spec. `flag_pictures` is false when no picture passage may hold.
  ConditionsAndPictures { flag_pictures: bool },
  /// Pictures alone.
  Pictures,
}

/// Every asked question must be answered. Test conditions are findings as they stand; a picture passage is a finding
/// that names the flag to add and why.
pub fn findings_of_answer(answer: &str, asked: Questions) -> anyhow::Result<Vec<String>> {
  let (count, flag_pictures) = match asked {
    Questions::ConditionsAndPictures { flag_pictures } => (2, flag_pictures),
    Questions::Pictures => (1, true),
  };
  let mut answers = cold_read_answer::parse_questions(answer, count)?;
  let passages = answers.pop().expect("parse_questions returns one list per question");
  let mut findings: Vec<String> = answers.into_iter().flatten().collect();
  if flag_pictures {
    for passage in passages {
      findings.push(format!(
        "Add --needs-images: a model this task can be sent to cannot read pictures, and the worker must look at one: \
         {passage}"
      ));
    }
  }
  Ok(findings)
}

/// The system prompt and questions of one read, fresh from `prompts/cold_read.md`.
fn prompt_pair(repo: &RepoRoot, asked: Questions) -> anyhow::Result<(String, String)> {
  let (system_prompt, conditions) = cold_read::row(cold_read::TASK_CONDITIONS)
    .expect("the task-conditions row is registered")
    .prompt_pair(repo)?;
  let (_, pictures) = cold_read::load_prompt_pair(
    repo,
    TASK_CONDITIONS_SYSTEM_SECTION,
    PICTURE_NEED_QUESTIONS_SECTION,
  )?;
  Ok((
    system_prompt,
    match asked {
      Questions::ConditionsAndPictures { .. } => {
        format!("{conditions}\n{}", pictures.replace("{n}", "2"))
      }
      Questions::Pictures => pictures.replace("{n}", "1"),
    },
  ))
}

/// One read of `spec` through the `backends.calls.cold_read` call class. `Err` carries the read's true reason, for a
/// read that gives no answer.
pub fn read_spec(host: &CliHost, spec: &str, asked: Questions) -> Result<SpecReading, String> {
  let (system_prompt, questions) =
    prompt_pair(&host.repo_root, asked).map_err(|error| format!("{error:#}"))?;
  let prompt = format!("{spec}\n\n{questions}");
  let probe = read_probe(host, CallClass::ColdRead, &prompt, &system_prompt, |answer| {
    findings_of_answer(answer, asked)
  })
  .map_err(|error| no_verdict_reason(&error))?;
  let (Some(backend), Some(answer)) = (probe.backend_id, probe.answer) else {
    return Err(format!(
      "no cold-read backend answered; attempts: [{}]",
      attempts_text(&probe.attempts)
    ));
  };
  let findings = findings_of_answer(&answer, asked).map_err(|error| format!("{error:#}"))?;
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

  const HOLDING: Questions = Questions::ConditionsAndPictures { flag_pictures: true };
  const COVERED: Questions = Questions::ConditionsAndPictures { flag_pictures: false };

  #[test]
  fn a_picture_passage_holds_only_when_pictures_are_flagged() {
    let passage = "Compare both screenshots";
    let answer = format!("(1) none\n(2) {passage}");
    let alone = format!("(1) {passage}");
    for (answer, asked) in [(&answer, HOLDING), (&alone, Questions::Pictures)] {
      let findings = findings_of_answer(answer, asked).unwrap();
      assert_eq!(findings.len(), 1);
      assert!(findings[0].contains("--needs-images") && findings[0].contains(passage));
    }
    assert!(findings_of_answer(&answer, COVERED).unwrap().is_empty());
  }

  #[test]
  fn covered_pictures_leave_all_uncovered_conditions_in_place() {
    let answer = "(1) timeout of 60 seconds\n(1) skip empty pages\n(2) Inspect the layout";
    let conditions = findings_of_answer(answer, COVERED).unwrap();
    assert_eq!(conditions, ["timeout of 60 seconds", "skip empty pages"]);
    let all = findings_of_answer(answer, HOLDING).unwrap();
    assert_eq!(&all[..2], conditions);
    assert_eq!(all.len(), 3);
    assert!(all[2].contains("--needs-images"));
  }

  #[test]
  fn a_condition_hold_and_a_picture_hold_exhaust_the_same_two_rounds() {
    use crate::reply_rounds::{CheckRecord, Round, round_of};

    let records = ["(1) skip empty pages\n(2) none", "(1) none\n(2) Inspect the layout"]
      .map(|answer| CheckRecord { findings: findings_of_answer(answer, HOLDING).unwrap() });
    assert_eq!(round_of(&records[..1]), Round::Read { round: 2 });
    let Round::Post { findings } = round_of(&records) else {
      panic!("third submission was held");
    };
    assert_eq!(findings.len(), 2);
  }

  #[test]
  fn a_clean_read_passes_and_a_missing_answer_fails() {
    assert!(findings_of_answer("(1) none\n(2) no", HOLDING).unwrap().is_empty());
    assert!(findings_of_answer("(1) none", Questions::Pictures).unwrap().is_empty());
    for answer in ["", "(1) none", "(2) none"] {
      assert!(findings_of_answer(answer, HOLDING).is_err());
      assert!(findings_of_answer(answer, COVERED).is_err());
    }
  }
}
