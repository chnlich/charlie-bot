//! The wording holds of a web reply. A wording hold is a finding of the code check, of the shorthand gloss check or of
//! the language check. A held submission records its findings as one submission of its reply, so the reply's third
//! submission posts with the findings it recorded printed. A boundary refusal, such as a dead link or a taste page that
//! fails its delivery gate, is not a hold: it refuses at any count and records nothing.

use axum::http::StatusCode;
use charliebot_core::off_worker::off_worker;
use charliebot_services::FeatureContext;
use charliebot_tasks::cold_read_advice;
use charliebot_user_text_checks::{
  self as user_text_checks, TextViolation, UserTextChecks, UserTextChecksConfig,
};

use crate::reply_shared::WebReplyError;
use crate::shorthand_gloss;

/// The `backend` that a held submission records: its findings come from the checks in code, not from a model read.
pub(crate) const HELD_BACKEND: &str = "code";
/// The label of a refusal that protects a boundary: a dead link, or a taste page that fails its delivery gate.
pub(crate) const BOUNDARY_REFUSAL: &str = "Boundary refusal: ";
/// The label of a wording finding that holds the reply back and counts toward its third submission.
pub(crate) const WORDING_HOLD: &str = "Wording hold: ";

/// The finding that the language check makes: a reply with almost no Chinese to a Chinese message.
pub(crate) const LANGUAGE_FINDING: &str =
  "the reply has almost no Chinese, and the user's last message is in Chinese";

/// The 409 detail of a reply that only the language check holds. The agent reads it: it rewrites the reply in Chinese, or
/// adds `--keep-language`.
pub(crate) const LANGUAGE_HOLD_DETAIL: &str = concat!(
  "Wording hold, language check: the user's last message is in Chinese.\n",
  "This reply has almost no Chinese.\n",
  "The command posted nothing.\n",
  "Rewrite the reply in Chinese.\n",
  "Then post the reply again.\n",
  "To post the reply as written, add --keep-language \"<reason>\" to the command."
);

/// The wording findings of `text`: the code check's, then the shorthand gloss check's, each finding once.
pub(crate) fn wording_of(
  features: &FeatureContext,
  text: &str,
) -> Result<Vec<String>, WebReplyError> {
  off_worker(|| {
    let config = features.config.get().map_err(|error| WebReplyError::Failed(error.into()))?;
    let checks = UserTextChecks::new(
      config.section::<UserTextChecksConfig>(user_text_checks::CONFIG_SECTION),
      &config.charliebot_home,
    )?;
    let code = code_findings(&checks.check_reply(text)?);
    let gloss = shorthand_gloss::reply_findings(features, text)?;
    Ok(union(code, gloss))
  })
}

/// The code check's findings: one per violation, in the check's order. A bare commit hash and a listed agent-work term
/// keep their own wording; every other violation carries its check's fix.
fn code_findings(violations: &[TextViolation]) -> Vec<String> {
  violations
    .iter()
    .map(|v| match v.check {
      user_text_checks::COMMIT_NAMED => {
        format!("bare commit hash {} stands without a readable name", v.snippet)
      }
      user_text_checks::VOCABULARY_RULE_TERM => agent_work_finding(&v.snippet),
      _ => v.correction(),
    })
    .collect()
}

/// The finding that a reply's listed agent-work term makes: the term stays out of text for the user, whatever its gloss.
fn agent_work_finding(term: &str) -> String {
  cold_read_advice::with_advice(
    &format!("rule-defined agent-work term '{term}'"),
    cold_read_advice::AGENT_WORK_ADVICE,
  )
}

/// `recorded` followed by each finding of `new` that it does not already hold, in order.
pub(crate) fn union(recorded: Vec<String>, new: Vec<String>) -> Vec<String> {
  let mut findings = recorded;
  for finding in new {
    if !findings.contains(&finding) {
      findings.push(finding);
    }
  }
  findings
}

/// The refusal that a held submission returns: 409 with the language detail when the language check alone holds it, and
/// 422 that names each finding otherwise, with the gloss line when `cold_read_advice::gloss_hint` gives one, as the CLI
/// prints it.
pub(crate) fn hold_refusal(findings: &[String]) -> WebReplyError {
  if matches!(findings, [only] if only.as_str() == LANGUAGE_FINDING) {
    return WebReplyError::refused(StatusCode::CONFLICT, LANGUAGE_HOLD_DETAIL);
  }
  let named = findings.join("; ");
  let reason = match cold_read_advice::gloss_hint(findings) {
    Some(hint) => format!("{named}. {hint}"),
    None => named,
  };
  WebReplyError::refused(StatusCode::UNPROCESSABLE_ENTITY, format!("{WORDING_HOLD}{reason}"))
}
