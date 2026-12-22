//! The cold read of a changed Now line: one light probe of the Now text, its four answers, and the refusal lines they
//! make.
//!
//! Question (1) quotes each part of the Now that names something the user is to do, question (2) each shorthand that
//! lacks its gloss, and question (4) each sentence that reads as rule wording. A quoted part of any of them refuses the
//! status, and its line names the test it fails in the reader's words. Question (3) quotes each child report that the
//! Now claims; `now_claim` checks those against this session's report sources. An answer that does not parse is read
//! again through the shared reread path
//! (`cold_read_reread::read_until_readable`), and the last unreadable read ends the check with a reader-fault error, so
//! an off-form answer is never a finding.

use charliebot_agents::cli_host::CliHost;
use charliebot_cli_common::exit::CliExit;
use charliebot_tasks::cold_read::LightProbe;
use charliebot_tasks::cold_read_reread::{self, ReadBudget};
use charliebot_tasks::{cold_read, cold_read_answer, cold_read_shorthand, reader_vocabulary};

/// The test that a quoted part of the Now fails, named in the words of its question.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NowTest {
  /// Question (1): the part names something the user is to do.
  UserAction,
  /// Question (2): the part is a shorthand that lacks its gloss.
  Shorthand,
  /// Question (4): the sentence reads as rule or system wording rather than a colleague's speech.
  RuleWording,
}

impl NowTest {
  /// The test in the reader's words, as the refusal line quotes it.
  fn words(self) -> &'static str {
    match self {
      NowTest::UserAction => "names something the user is to do",
      NowTest::Shorthand => "a shorthand that lacks its gloss",
      NowTest::RuleWording => "reads as rule or system wording rather than a colleague's speech",
    }
  }
}

/// One quoted part of the Now that fails a test.
#[derive(Debug, PartialEq, Eq)]
pub struct NowFinding {
  pub test: NowTest,
  pub quote: String,
}

impl NowFinding {
  /// The refusal line of this finding: the quoted part, then the test it fails.
  pub fn refusal_line(&self) -> String {
    format!("FAIL Now: {} — fails the test \"{}\"", one_line(&self.quote), self.test.words())
  }
}

/// The parts of one Now answer: its findings from questions (1), (2) and (4), and the report claims of question (3).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct NowReading {
  pub findings: Vec<NowFinding>,
  pub claims: Vec<String>,
}

/// One answered Now read: the answer text the model gave, the backend that gave it, and the parts that the answer judges.
#[derive(Debug, PartialEq, Eq)]
pub struct NowAnswer {
  pub answer: String,
  pub backend: String,
  pub reading: NowReading,
}

/// The outcome of a Now read: the answer, or no light backend that answered, with each failed attempt.
pub enum NowRead {
  Answered(NowAnswer),
  Unanswered { attempts: Vec<(String, String)> },
}

/// Reads the Now text cold: one probe through `run`, read again while its answer does not parse, all within the read's
/// total limit. `run` sends a probe prompt with its system prompt to the light backends inside the budget it is given, as
/// `cold_read::run_probe_within` does.
pub fn read(
  host: &CliHost,
  now: &str,
  run: impl FnMut(&ReadBudget, &str, &str) -> Result<LightProbe, CliExit>,
) -> Result<NowRead, CliExit> {
  let (system_prompt, questions) = cold_read::row(cold_read::NOW)
    .expect("the Now row is registered")
    .prompt_pair(&host.repo_root)
    .map_err(anyhow_exit)?;
  let rule = cold_read_shorthand::text_rule(host, now).map_err(anyhow_exit)?;
  let vocabulary =
    reader_vocabulary::probe_block(&host.repo_root, &host.cfg.ui).map_err(anyhow_exit)?;
  let probe_prompt =
    cold_read::text_probe_input(now, &vocabulary, &rule, &questions).map_err(anyhow_exit)?;
  read_probe(&probe_prompt, &system_prompt, run)
}

/// Sends one Now probe through `run`, and reads the probe again while its answer does not parse. The last unreadable
/// read ends the check with a reader-fault error, so no unreadable answer reaches the findings.
pub(crate) fn read_probe(
  probe_prompt: &str,
  system_prompt: &str,
  mut run: impl FnMut(&ReadBudget, &str, &str) -> Result<LightProbe, CliExit>,
) -> Result<NowRead, CliExit> {
  let probe = cold_read_reread::read_until_readable(
    cold_read::COLD_READ_TOTAL_TIMEOUT,
    |budget| run(budget, probe_prompt, system_prompt),
    |probe| cold_read_reread::answer_fault(probe.answer.as_deref(), judge),
    |tries, reason| CliExit::error(format!("cold-read reader fault after {tries} reads: {reason}")),
  )?;
  match probe.answer {
    Some(answer) => {
      let backend = probe.backend_id.expect("an answered probe names its backend");
      let reading = judge(&answer).map_err(anyhow_exit)?;
      Ok(NowRead::Answered(NowAnswer { answer, backend, reading }))
    }
    None => Ok(NowRead::Unanswered { attempts: probe.attempts }),
  }
}

/// Judges one Now answer. Questions (1), (2) and (4) give the findings, question (3) the claims. An answer that the
/// parser refuses is an error here, and the read treats it as a reader fault.
pub fn judge(answer: &str) -> anyhow::Result<NowReading> {
  let mut questions = cold_read_answer::parse_questions(answer, cold_read::NOW_QUESTION_COUNT)?;
  let rule_wording = questions.pop().expect("a Now answer has its rule-wording question");
  let claims = questions.pop().expect("a Now answer has its claim question");
  let shorthand = questions.pop().expect("a Now answer has its shorthand question");
  let user_action = questions.pop().expect("a Now answer has its user-action question");
  let findings = tagged(user_action, NowTest::UserAction)
    .chain(tagged(shorthand, NowTest::Shorthand))
    .chain(tagged(rule_wording, NowTest::RuleWording))
    .collect();
  Ok(NowReading { findings, claims })
}

/// The findings of one test, each quoted part as its own finding.
fn tagged(quotes: Vec<String>, test: NowTest) -> impl Iterator<Item = NowFinding> {
  quotes.into_iter().map(move |quote| NowFinding { test, quote })
}

/// A quoted part on one line: its lines joined by spaces, each line without its list mark.
fn one_line(quote: &str) -> String {
  quote
    .lines()
    .map(|line| line.trim().trim_start_matches("- ").trim())
    .filter(|line| !line.is_empty())
    .collect::<Vec<_>>()
    .join(" ")
}

fn anyhow_exit(error: anyhow::Error) -> CliExit {
  CliExit::error(format!("{error:#}"))
}

#[cfg(test)]
mod tests {
  use super::*;

  /// The reading of one Now answer, which the tests judge as the read does.
  fn reading(answer: &str) -> NowReading {
    judge(answer).expect("the answer is readable")
  }

  /// The quoted parts of one test, in order.
  fn quotes(reading: &NowReading, test: NowTest) -> Vec<&str> {
    reading
      .findings
      .iter()
      .filter(|finding| finding.test == test)
      .map(|finding| finding.quote.as_str())
      .collect()
  }

  #[test]
  fn each_question_reads_its_own_findings_and_claims() {
    let answer = "(1) \"Please approve the release.\"\n(2) none\n(3) \"The worker reports back here.\"\n(4) \"Reply to withdraw.\"";
    let reading = reading(answer);

    assert_eq!(quotes(&reading, NowTest::UserAction), ["\"Please approve the release.\""]);
    assert!(quotes(&reading, NowTest::Shorthand).is_empty());
    assert_eq!(reading.claims, ["\"The worker reports back here.\""]);
    assert_eq!(quotes(&reading, NowTest::RuleWording), ["\"Reply to withdraw.\""]);
  }

  #[test]
  fn a_shorthand_quote_is_a_shorthand_finding_and_not_a_user_action() {
    let reading = reading("(1) none\n(2) \"QX-7 stays open.\"\n(3) none\n(4) none");

    assert!(quotes(&reading, NowTest::UserAction).is_empty());
    assert_eq!(quotes(&reading, NowTest::Shorthand), ["\"QX-7 stays open.\""]);
    let line = reading.findings[0].refusal_line();
    assert!(line.contains(NowTest::Shorthand.words()), "{line}");
  }

  #[test]
  fn an_agent_side_sentence_with_none_on_both_findings_questions_is_no_finding() {
    let chinese = "（1）无。\n（2）无。\n（3）本线的一个 worker 正在按这 12 处修改计划页。\n（4）无，每句都是本线的工作。";
    let english = "(1) none — the Now names no user action.\n(2) none.\n(3) \"The child is still running.\"\n(4) none, agent-side only.";

    for answer in [chinese, english] {
      let reading = reading(answer);
      assert!(reading.findings.is_empty(), "{answer}");
      assert_eq!(reading.claims.len(), 1, "{answer}");
    }
  }

  #[test]
  fn a_user_action_quote_fails_question_one_in_either_language() {
    let chinese = reading("(1) 请你在计划页上选 A 或 B。\n(2) none\n(3) none\n(4) none");
    assert_eq!(quotes(&chinese, NowTest::UserAction), ["请你在计划页上选 A 或 B。"]);

    let english = reading("(1) \"Pick A or B on the plan page.\"\n(2) none\n(3) none\n(4) none.");
    assert_eq!(quotes(&english, NowTest::UserAction), ["\"Pick A or B on the plan page.\""]);
  }

  #[test]
  fn an_off_form_answer_is_a_reader_fault_and_never_a_finding() {
    let off_form = [
      "(1) none.",
      "(1) none.\n(2) none.",
      "(1) none.\n(2) none.\n(3) none.",
      "No findings in this status, all clear.",
    ];
    for answer in off_form {
      assert!(judge(answer).is_err(), "{answer}");
      assert!(cold_read_reread::answer_fault(Some(answer), judge).is_some(), "{answer}");
    }
  }

  #[test]
  fn a_conflicting_answer_to_one_question_is_a_reader_fault_and_never_a_finding() {
    let conflict = "(1) none\n(1) \"Please approve the release.\"\n(2) none\n(3) none\n(4) none";
    assert!(judge(conflict).is_err());
  }

  #[test]
  fn a_refusal_line_quotes_the_part_and_names_its_test_on_one_line() {
    let finding = NowFinding {
      test: NowTest::RuleWording,
      quote: "- \"本线已派出一个 worker。\"\n- \"本线在等它的报告。\"".to_string(),
    };
    let line = finding.refusal_line();

    assert!(
      line.contains("本线已派出一个 worker。") && line.contains("本线在等它的报告。"),
      "{line}"
    );
    assert!(line.contains(NowTest::RuleWording.words()), "{line}");
    assert!(!line.contains('\n'), "{line}");
  }

  #[test]
  fn a_user_action_refusal_line_names_the_user_action_test() {
    let finding = NowFinding {
      test: NowTest::UserAction,
      quote: "请你在计划页上选 A 或 B。".to_string(),
    };
    assert!(finding.refusal_line().contains(NowTest::UserAction.words()));
  }

  /// A light probe that answered `answer`, or that no backend answered when `answer` is `None`.
  fn probe(answer: Option<&str>) -> cold_read::LightProbe {
    cold_read::LightProbe {
      attempts: Vec::new(),
      backend_id: answer.map(|_| "probe-option".to_string()),
      answer: answer.map(str::to_string),
    }
  }

  #[test]
  fn an_off_form_answer_is_read_again_and_a_readable_one_ends_the_read() {
    let mut answers = vec!["No findings.", "(1) none\n(2) none\n(3) none\n(4) none"].into_iter();
    let read = read_probe("prompt", "system", |_, _, _| Ok(probe(answers.next())));

    let Ok(NowRead::Answered(answered)) = read else { panic!("the second read answers") };
    assert!(answered.reading.findings.is_empty());
    assert!(answers.next().is_none(), "the read stopped at the readable answer");
  }

  #[test]
  fn three_off_form_answers_end_the_read_with_a_reader_fault_and_no_finding() {
    let mut reads = 0;
    let read = read_probe("prompt", "system", |_, _, _| {
      reads += 1;
      Ok(probe(Some("No findings.")))
    });

    assert!(read.is_err(), "the read ends with an error");
    assert_eq!(reads, cold_read_reread::READER_FAULT_TRIES);
  }

  #[test]
  fn a_read_with_no_answering_backend_is_unanswered_with_its_attempts() {
    let read = read_probe("prompt", "system", |_, _, _| {
      Ok(cold_read::LightProbe {
        attempts: vec![("probe-a".to_string(), "RuntimeError: boom".to_string())],
        backend_id: None,
        answer: None,
      })
    });

    let Ok(NowRead::Unanswered { attempts }) = read else { panic!("no backend answered") };
    assert_eq!(attempts.len(), 1);
  }
}
