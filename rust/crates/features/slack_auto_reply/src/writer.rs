//! The production [`RuleModel`]: the rewrite and the specificity check, each one tool-less call on the
//! `backends.calls.thread` target through the shared `tool_less_text`. A target that selects no backend, or a backend
//! without a native one-shot, fails the call; no tool-capable call stands in for it.

use std::sync::Arc;
use std::time::Duration;

use anyhow::bail;
use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::tool_less_pool::{ToolLessCall, tool_less_text};
use charliebot_core::config::{CallClass, CharlieBotConfig};
use charliebot_services::RuntimeHooks;
use charliebot_services::backend::Env;
use futures_util::future::BoxFuture;

use crate::correction::RuleModel;

/// The cap on one rule call.
pub const RULE_CALL_TIMEOUT: Duration = Duration::from_secs(60);

const REWRITE_SYSTEM: &str = "You write one general rule for an assistant that answers Slack messages for an operator. \
You are given the operator's correction of one reply. Write the rule that the correction teaches, as one imperative \
sentence that applies to any later message of the same kind. Do not name a person, a link, a number, a date or any \
fact about this one case. If the correction teaches no general rule, answer NONE. Answer with the rule sentence or NONE \
only.";

const SPECIFIC_SYSTEM: &str = "You check one rule for an assistant that answers Slack messages. Answer SPECIFIC when \
the rule states a fact about one case, such as a date, a figure, a status, the state of a project or one person's \
situation. Answer GENERAL when it tells how to reply to a kind of message. Answer with SPECIFIC or GENERAL only.";

/// The rule model over the pool and the registry of the server.
pub struct BackendRuleModel<'a> {
  pub cfg: &'a CharlieBotConfig,
  pub registry: Arc<RuntimeHooks>,
  pub base_env: &'a Env,
  pub pool: Arc<BackendPool>,
}

impl RuleModel for BackendRuleModel<'_> {
  fn rewrite<'a>(&'a self, correction: &'a str) -> BoxFuture<'a, anyhow::Result<Option<String>>> {
    Box::pin(async move {
      let prompt = format!("Correction of one reply:\n{correction}");
      let answer = call(self, &prompt, REWRITE_SYSTEM).await?;
      parse_rewrite(&answer)
    })
  }

  fn is_specific<'a>(&'a self, rule: &'a str) -> BoxFuture<'a, anyhow::Result<bool>> {
    Box::pin(async move {
      let prompt = format!("Rule:\n{rule}");
      let answer = call(self, &prompt, SPECIFIC_SYSTEM).await?;
      parse_specific(&answer)
    })
  }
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

/// One tool-less call on the thread target: its members run their native one-shot in turn under
/// [`RULE_CALL_TIMEOUT`], the same call the pipeline's classifier, writer and checker make.
async fn call(model: &BackendRuleModel<'_>, prompt: &str, system: &str) -> anyhow::Result<String> {
  let call = ToolLessCall {
    cfg: model.cfg,
    registry: Arc::clone(&model.registry),
    base_env: model.base_env,
    pool: Arc::clone(&model.pool),
    class: CallClass::Thread,
    timeout: RULE_CALL_TIMEOUT,
  };
  Ok(tool_less_text(&call, prompt, system).await?.text)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_rewrite_answers_none_or_one_sentence() {
    assert_eq!(parse_rewrite("NONE").expect("none"), None);
    assert_eq!(
      parse_rewrite(" Say when a fix is open. ").expect("rule"),
      Some("Say when a fix is open.".into())
    );
    assert!(parse_rewrite("First.\nSecond.").is_err());
    assert!(parse_rewrite("  ").is_err());
  }

  #[test]
  fn the_check_answers_specific_or_general_only() {
    assert!(parse_specific("SPECIFIC").expect("specific"));
    assert!(!parse_specific("GENERAL").expect("general"));
    assert!(parse_specific("maybe").is_err());
  }
}
