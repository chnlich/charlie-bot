//! Narrow provider-error recognition for cold-read probe answers. The refusal classification and the reset-time
//! parsing live in the shared [`charliebot_agents::provider_refusal`] classifier; this module keeps the answer-shape
//! check that decides whether a probe's final answer IS a standalone provider error sentence.

use charliebot_agents::provider_refusal;

const QUOTA_ERROR_SENTENCE: &str = "Individual quota reached";
const UPGRADE_SENTENCE: &str = "Please upgrade your subscription to increase your limits";

pub(super) fn is_standalone_quota_error(answer: &str) -> bool {
  let answer = provider_refusal::strip_warning_prefix(answer.trim());
  let Some(answer) = take_sentence(answer, QUOTA_ERROR_SENTENCE) else {
    return false;
  };
  let Some(answer) = take_sentence(answer, UPGRADE_SENTENCE) else {
    return false;
  };
  let Some((_, trailing)) = provider_refusal::reset_duration_span(answer) else {
    return false;
  };

  matches!(trailing.trim(), "" | "." | "!" | "?" | "。" | "！" | "？")
}

fn take_sentence<'a>(text: &'a str, expected: &str) -> Option<&'a str> {
  let (sentence, remainder) = text.trim_start().split_once('.')?;
  sentence.trim().eq_ignore_ascii_case(expected).then_some(remainder.trim_start())
}
