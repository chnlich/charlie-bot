//! The dispatch read of a script-run task spec: one model read of its whole text, through the cold-read call class, that
//! lists each test condition the spec states outside its `## Test Conditions` section.
//!
//! The question is the `task_conditions` row of `prompts/cold_read.md`. The reader's findings hold the dispatch; the
//! rounds that count the holds of a spec file are `reply_rounds::round_of`, read by the server's round route.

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

/// The findings of one answer: the lines that question (1) lists, `none` excluded. An answer without a question (1)
/// label fails to parse.
pub fn findings_of_answer(answer: &str) -> anyhow::Result<Vec<String>> {
  let readings = cold_read_answer::parse_numbered_readings(answer, &[1])?;
  Ok(cold_read_answer::findings_of(&readings, answer)?.into_iter().flatten().collect())
}

/// One read of `spec` through the `backends.calls.cold_read` call class. `Err` carries the read's true reason, for a
/// read that gives no answer.
pub fn read_spec(host: &CliHost, spec: &str) -> Result<SpecReading, String> {
  let (system_prompt, questions) = cold_read::row(cold_read::TASK_CONDITIONS)
    .expect("the task-conditions row is registered")
    .prompt_pair(&host.repo_root)
    .map_err(|error| format!("{error:#}"))?;
  let prompt = format!("{spec}\n\n{questions}");
  let probe = read_probe(host, CallClass::ColdRead, &prompt, &system_prompt, findings_of_answer)
    .map_err(|error| no_verdict_reason(&error))?;
  let (Some(backend), Some(answer)) = (probe.backend_id, probe.answer) else {
    return Err(format!(
      "no cold-read backend answered; attempts: [{}]",
      attempts_text(&probe.attempts)
    ));
  };
  let findings = findings_of_answer(&answer).map_err(|error| format!("{error:#}"))?;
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
  fn the_findings_are_the_listed_conditions_of_question_one() {
    let answer = "(1) the page timeout is 60 seconds\n(1) pages without a title are left out\n";
    assert_eq!(
      findings_of_answer(answer).unwrap(),
      ["the page timeout is 60 seconds", "pages without a title are left out"]
    );
  }

  #[test]
  fn none_is_no_finding() {
    assert!(findings_of_answer("(1) none").unwrap().is_empty());
  }

  #[test]
  fn an_empty_answer_is_unparsable() {
    assert!(findings_of_answer("").is_err());
  }
}
