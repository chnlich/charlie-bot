//! Learning a rule from an operator's correction. The rewrite and the specificity check are tool-less calls behind
//! [`RuleModel`]. Code checks the wording first, and a refused rule is never written.

use std::path::Path;

use futures_util::future::BoxFuture;

use crate::checks;
use crate::rules;

/// The two tool-less calls of a correction.
pub trait RuleModel: Sync {
  /// The general rule that the correction teaches, or `None` when it teaches none.
  fn rewrite<'a>(&'a self, correction: &'a str) -> BoxFuture<'a, anyhow::Result<Option<String>>>;
  /// Whether `rule` states a fact about one case, such as a date, a figure, a status or one person's situation.
  fn is_specific<'a>(&'a self, rule: &'a str) -> BoxFuture<'a, anyhow::Result<bool>>;
}

/// What a correction came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
  /// The rule was added to the rule file.
  Written(String),
  /// The rule was already in the rule file, which is left as it was.
  AlreadyThere(String),
  /// The rule is refused and not written. The reason names the refused part.
  Rejected(String),
  /// The correction teaches no general rule.
  NoRule,
}

/// Turns `correction` into a rule and writes it to `path` when it passes the checks. The known names are the Slack
/// users the session's log names; the code check refuses a rule that names one of them.
pub async fn learn(
  model: &dyn RuleModel,
  path: &Path,
  correction: &str,
  known_names: &[String],
) -> anyhow::Result<Outcome> {
  let Some(rule) = model.rewrite(correction).await? else {
    return Ok(Outcome::NoRule);
  };
  if let Err(refusal) = checks::check(&rule, known_names) {
    return Ok(Outcome::Rejected(format!("{refusal}, so the rule is not written")));
  }
  if model.is_specific(&rule).await? {
    return Ok(Outcome::Rejected(
      "the rule states a fact about one case, so it is not written".to_string(),
    ));
  }
  let added = rules::append(path, &rule)?;
  Ok(if added { Outcome::Written(rule) } else { Outcome::AlreadyThere(rule) })
}

#[cfg(test)]
mod tests {
  use std::sync::atomic::{AtomicBool, Ordering};

  use charliebot_core::home::SLACK_AUTO_REPLY_FILE_NAME;

  use super::*;

  /// A model that answers the rewrite with `rule` and the specificity check with `specific`. It records whether the
  /// check ran, so a refusal in code is shown to stop before the second call.
  struct FakeModel {
    rule: Option<String>,
    specific: bool,
    checked: AtomicBool,
  }

  impl RuleModel for FakeModel {
    fn rewrite<'a>(
      &'a self,
      _correction: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<Option<String>>> {
      let rule = self.rule.clone();
      Box::pin(async move { Ok(rule) })
    }

    fn is_specific<'a>(&'a self, _rule: &'a str) -> BoxFuture<'a, anyhow::Result<bool>> {
      self.checked.store(true, Ordering::SeqCst);
      let specific = self.specific;
      Box::pin(async move { Ok(specific) })
    }
  }

  fn model(rule: Option<&str>, specific: bool) -> FakeModel {
    FakeModel { rule: rule.map(str::to_string), specific, checked: AtomicBool::new(false) }
  }

  #[tokio::test]
  async fn a_rule_naming_a_person_and_a_fact_is_refused_and_not_written() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join(SLACK_AUTO_REPLY_FILE_NAME);
    let fake = model(Some("Tell Colleague A that job 4821 stopped."), false);
    let names = vec!["Colleague A".to_string()];
    let outcome =
      learn(&fake, &path, "Colleague A, job 4821 stopped.", &names).await.expect("learn");
    assert!(matches!(outcome, Outcome::Rejected(_)));
    assert!(
      !fake.checked.load(Ordering::SeqCst),
      "a refusal in code does not reach the second call"
    );
    assert!(!path.exists());
  }

  #[tokio::test]
  async fn a_rule_that_states_one_case_is_refused_and_not_written() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join(SLACK_AUTO_REPLY_FILE_NAME);
    let fake = model(Some("Say the build is green today."), true);
    let outcome = learn(&fake, &path, "The build is green.", &[]).await.expect("learn");
    assert!(matches!(outcome, Outcome::Rejected(_)));
    assert!(!path.exists());
  }

  #[tokio::test]
  async fn a_general_rule_is_written() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join(SLACK_AUTO_REPLY_FILE_NAME);
    let fake = model(Some("Say when a follow-up fix is still open."), false);
    let outcome =
      learn(&fake, &path, "It is in main, but wait for the fix.", &[]).await.expect("learn");
    assert_eq!(outcome, Outcome::Written("Say when a follow-up fix is still open.".to_string()));
    assert_eq!(
      rules::read(&path).expect("read"),
      vec!["Say when a follow-up fix is still open.".to_string()]
    );
  }

  #[tokio::test]
  async fn a_rule_already_in_the_file_is_already_there_and_the_file_is_unchanged() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join(SLACK_AUTO_REPLY_FILE_NAME);
    let rule = "Say when a follow-up fix is still open.";
    rules::append(&path, rule).expect("the rule is written first");
    let before = std::fs::read_to_string(&path).expect("read the file before the correction");
    let fake = model(Some(rule), false);
    let outcome =
      learn(&fake, &path, "It is in main, but wait for the fix.", &[]).await.expect("learn");
    assert_eq!(outcome, Outcome::AlreadyThere(rule.to_string()));
    assert_eq!(std::fs::read_to_string(&path).expect("read the file after the correction"), before);
  }

  #[tokio::test]
  async fn a_correction_with_no_general_rule_writes_nothing() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join(SLACK_AUTO_REPLY_FILE_NAME);
    let fake = model(None, false);
    let outcome = learn(&fake, &path, "Thanks, that is right.", &[]).await.expect("learn");
    assert_eq!(outcome, Outcome::NoRule);
    assert!(!path.exists());
  }
}
