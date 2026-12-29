//! Learning a rule from an operator's correction. The rewrite and the specificity check are one tool-less call each.
//! Code checks the wording first, and a refused rule is never written.

use std::path::Path;

use anyhow::bail;
use serde_json::{Value, json};

use crate::checks;
use crate::rules;

const REWRITE_SYSTEM: &str = "You write one general rule for an assistant that answers Slack messages for an operator. \
You are given the operator's correction of one reply. Write the rule that the correction teaches, as one imperative \
sentence that applies to any later message of the same kind. Do not name a person, a link, a number, a date or any \
fact about this one case. If the correction teaches no general rule, answer NONE. Answer with the rule sentence or NONE \
only.";

const SPECIFIC_SYSTEM: &str = "You check one rule for an assistant that answers Slack messages. Answer SPECIFIC when \
the rule states a fact about one case, such as a date, a figure, a status, the state of a project or one person's \
situation. Answer GENERAL when it tells how to reply to a kind of message. Answer with SPECIFIC or GENERAL only.";

/// Turns `correction` into a rule and writes it to `path` when it passes the checks. `ask` makes one tool-less call with
/// a prompt and a system text. The known names are the Slack users the session's log names; the code check refuses a
/// rule that names one of them. The answer is the correction route's reply: its `outcome` is `written` with the `rule`,
/// `already_there` with the `rule` the file already holds, `rejected` with the `reason`, or `none` when the correction
/// teaches no general rule.
pub async fn learn<Answer: Future<Output = anyhow::Result<String>>>(
  ask: impl Fn(String, &'static str) -> Answer,
  path: &Path,
  correction: &str,
  known_names: &[String],
) -> anyhow::Result<Value> {
  let answer = ask(format!("Correction of one reply:\n{correction}"), REWRITE_SYSTEM).await?;
  let Some(rule) = parse_rewrite(&answer)? else {
    return Ok(json!({"outcome": "none"}));
  };
  if let Some(refusal) = checks::refusal(&rule, known_names) {
    let reason = format!("{refusal}, so the rule is not written");
    return Ok(json!({"outcome": "rejected", "reason": reason}));
  }
  if parse_specific(&ask(format!("Rule:\n{rule}"), SPECIFIC_SYSTEM).await?)? {
    let reason = "the rule states a fact about one case, so it is not written";
    return Ok(json!({"outcome": "rejected", "reason": reason}));
  }
  let outcome = if rules::append(path, &rule)? { "written" } else { "already_there" };
  Ok(json!({"outcome": outcome, "rule": rule}))
}

/// The rewrite's answer: `NONE`, or one rule sentence.
fn parse_rewrite(answer: &str) -> anyhow::Result<Option<String>> {
  let answer = answer.trim();
  if answer.eq_ignore_ascii_case("NONE") {
    return Ok(None);
  }
  if answer.is_empty() || answer.contains('\n') {
    bail!("the rule call did not answer one sentence or NONE: {answer:?}");
  }
  Ok(Some(answer.to_string()))
}

/// The check's answer: `SPECIFIC` or `GENERAL`.
fn parse_specific(answer: &str) -> anyhow::Result<bool> {
  match answer.trim() {
    "SPECIFIC" => Ok(true),
    "GENERAL" => Ok(false),
    other => bail!("the rule check did not answer SPECIFIC or GENERAL: {other:?}"),
  }
}

#[cfg(test)]
mod tests {
  use std::cell::Cell;

  use charliebot_core::home::SLACK_AUTO_REPLY_FILE_NAME;

  use super::*;

  #[tokio::test]
  async fn only_a_general_rule_is_written_and_only_once() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join(SLACK_AUTO_REPLY_FILE_NAME);
    let rule = "Say when a fix is still open.";
    let rejected = |reason: &str| Some(json!({"outcome": "rejected", "reason": reason}));
    // The rewrite's answer, the check's answer, the calls made, and the outcome, or `None` for a failure.
    for (rewrite, check, calls, outcome) in [
      ("NONE", "GENERAL", 1, Some(json!({"outcome": "none"}))),
      (
        "Tell Colleague A that it stopped.",
        "GENERAL",
        1,
        rejected("the rule names Colleague A, so the rule is not written"),
      ),
      (
        "Say the build is green today.",
        "SPECIFIC",
        2,
        rejected("the rule states a fact about one case, so it is not written"),
      ),
      ("First.\nSecond.", "GENERAL", 1, None),
      ("  ", "GENERAL", 1, None),
      (rule, "maybe", 2, None),
      (
        " Say when a fix is still open. ",
        "GENERAL",
        2,
        Some(json!({"outcome": "written", "rule": rule})),
      ),
      (rule, "GENERAL", 2, Some(json!({"outcome": "already_there", "rule": rule}))),
    ] {
      let asked = Cell::new(0);
      let ask = async |_, system| {
        asked.set(asked.get() + 1);
        Ok(if system == REWRITE_SYSTEM { rewrite } else { check }.to_string())
      };
      let answer = learn(ask, &path, "the correction", &["Colleague A".to_string()]).await;
      assert_eq!(answer.ok(), outcome, "{rewrite} {check}");
      assert_eq!(asked.get(), calls, "{rewrite} {check}");
    }
    assert_eq!(rules::read(&path).unwrap(), [rule]);
  }
}
