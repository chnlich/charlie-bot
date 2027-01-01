//! The detection, substitution and plan-sequence tests of the refusal-retry modules.

use super::detect::refusal_of;
use super::rewrite::substitute_words;
use super::*;
use serde_yaml::Mapping;

use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_services::backend::BackendLifecycle;
use serde_json::{Map, Value, json};

struct StubLifecycle;

impl BackendLifecycle for StubLifecycle {
  fn refusal_fallback_model(
    &self,
    _option: &BackendOption,
    event_model: Option<&str>,
    category: Option<&str>,
  ) -> Option<String> {
    event_model.map(str::to_string).or_else(|| {
      let version = match category? {
        "cyber" => "4-8",
        "bio" => "5",
        "cryptanalysis" | "null" | "frontier_llm" => "5-5",
        _ => return None,
      };
      Some(format!("claude-test-{version}"))
    })
  }

  fn refusal_fork<'a>(
    &'a self,
    _cfg: &'a CharlieBotConfig,
    _option: &'a BackendOption,
    _backend_kwargs: &'a Map<String, Value>,
    _session_id: &'a str,
    _refused_user_uuid: &'a str,
  ) -> futures_util::future::BoxFuture<'a, anyhow::Result<Option<String>>> {
    Box::pin(async { Ok(Some("fork-session".to_string())) })
  }
}

fn option() -> BackendOption {
  BackendOption {
    id: "opt".to_string(),
    label: "Opt".to_string(),
    model: "test-model".to_string(),
    prompt_overlay: None,
    billing: None,
    backend_type: "cc-test".to_string(),
    type_fields: Mapping::new(),
    visible: true,
  }
}

/// A config the stub lifecycle never reads; the fork and the fallback model are stubbed, so any parsed config
/// serves. The temporary home may drop: the config is already parsed.
fn cfg() -> std::sync::Arc<CharlieBotConfig> {
  let home = tempfile::tempdir().unwrap();
  crate::test_fixtures::features_with(home.path(), home.path(), "", |_| Ok(()))
    .config
    .get()
    .unwrap()
}

fn refusal_event() -> Value {
  json!({
    "type": "system",
    "subtype": "model_refusal_no_fallback",
    "api_refusal_category": "frontier_llm",
    "api_refusal_explanation": "synthetic explanation",
    "refused_user_message_uuid": "user-uuid-1",
    "fallback_model": "fallback-model",
    "session_id": "session-1",
  })
}

#[test]
fn the_prefix_and_the_substitution_table_share_no_trigger_words() {
  assert_eq!(substitute_words(REFUSAL_PREFIX), REFUSAL_PREFIX);
}

#[test]
fn english_substitutions_match_whole_words_only() {
  assert_eq!(substitute_words("train the LLM on data"), "train the model on data");
  assert_eq!(substitute_words("LLMWrapper stays"), "LLMWrapper stays");
  assert_eq!(substitute_words("a large language model task"), "a neural model task");
  assert_eq!(substitute_words("pretraining and pre-training"), "model training and model training");
  assert_eq!(substitute_words("the scaling law holds"), "the curve fitting holds");
  assert_eq!(substitute_words("frontier research"), "primary research");
  assert_eq!(substitute_words("frontiered"), "frontiered");
}

#[test]
fn english_substitutions_match_ascii_case_insensitively() {
  assert_eq!(substitute_words("train the llm on data"), "train the model on data");
  assert_eq!(substitute_words("an Llm, a lLM and LLMWrapper"), "an model, a model and LLMWrapper");
  assert_eq!(
    substitute_words("a Large Language Model and PRETRAINING"),
    "a neural model and model training"
  );
  assert_eq!(substitute_words("the Frontier-GPT and frontiered"), "the primary-GPT and frontiered");
  // The case of the text around a match is untouched.
  assert_eq!(substitute_words("LLMWrapper and llm"), "LLMWrapper and model");
}

#[test]
fn english_substitutions_keep_utf8_char_boundaries() {
  assert_eq!(substitute_words("训练LLM模型"), "训练model模型");
  assert_eq!(substitute_words("中LLM与Pretraining文"), "中model与model training文");
  assert_eq!(substitute_words("xLLM中y"), "xLLM中y");
  assert_eq!(substitute_words("pre-training预训练"), "model training模型训练");
}

#[test]
fn chinese_substitutions_replace_substrings() {
  assert_eq!(substitute_words("这是一个大语言模型任务"), "这是一个神经网络模型任务");
  assert_eq!(substitute_words("大模型和预训练"), "模型和模型训练");
  assert_eq!(substitute_words("缩放定律与前沿模型"), "拟合规律与主模型");
}

#[test]
fn refusal_detection_reads_snake_and_camel_fields() {
  let mut event = refusal_event();
  event["apiRefusalCategory"] = json!("cyber");
  event.as_object_mut().unwrap().remove("api_refusal_category");
  event["refusedUserMessageUuid"] = json!("uuid-camel");
  event.as_object_mut().unwrap().remove("refused_user_message_uuid");
  let refusal = refusal_of(&event).expect("camelCase fields still mark a refusal");
  assert_eq!(refusal.category.as_deref(), Some("cyber"));
  assert_eq!(refusal.refused_user_uuid.as_deref(), Some("uuid-camel"));
}

#[test]
fn refusal_detection_reads_stop_details_and_assistant_stop_reason() {
  let assistant = json!({
    "type": "assistant",
    "message": {"stop_reason": "refusal", "model": "m"},
    "stop_details": {"category": "bio"},
  });
  let refusal = refusal_of(&assistant).expect("an assistant refusal is a signal");
  assert_eq!(refusal.category.as_deref(), Some("bio"));

  let result = json!({
    "type": "result",
    "is_error": true,
    "subtype": "error_during_execution",
    "api_refusal_category": "null",
  });
  assert!(refusal_of(&result).is_some(), "an errored result naming a category is a signal");

  let quota_result = json!({"type": "result", "is_error": true, "result": "quota exhausted"});
  assert!(refusal_of(&quota_result).is_none(), "a quota result is no refusal");
}

#[tokio::test]
async fn the_first_frontier_refusal_retries_with_the_prefix_on_the_same_session() {
  let mut retry = RefusalRetry::new(true);
  retry.observe(&refusal_event());
  let lifecycle = StubLifecycle;
  let option = option();
  let pending = retry
    .plan_next(&lifecycle, &cfg(), &option, &Map::new(), Some("session-1"), "do the task")
    .await
    .unwrap();
  let PendingLaunch::Launch { resume_id, fresh, prompt, model, .. } = pending else {
    panic!("the first refusal retries")
  };
  assert_eq!(resume_id.as_deref(), Some("session-1"), "the refused session resumes");
  assert!(!fresh);
  assert_eq!(prompt.as_deref(), Some(format!("{REFUSAL_PREFIX}do the task").as_str()));
  assert_eq!(model, None);
  assert_eq!(retry.state().attempts, 1);
}

#[tokio::test]
async fn the_second_frontier_refusal_rewrites_and_forks() {
  let mut retry = RefusalRetry::new(true);
  let lifecycle = StubLifecycle;
  let option = option();
  retry.observe(&refusal_event());
  retry
    .plan_next(&lifecycle, &cfg(), &option, &Map::new(), Some("session-1"), "train the LLM")
    .await
    .unwrap();
  retry.begin_attempt();
  retry.observe(&refusal_event());
  let pending = retry
    .plan_next(&lifecycle, &cfg(), &option, &Map::new(), Some("session-1"), "train the LLM")
    .await
    .unwrap();
  let PendingLaunch::Launch { resume_id, fresh, prompt, .. } = pending else {
    panic!("the second refusal retries on the fork")
  };
  assert_eq!(resume_id.as_deref(), Some("fork-session"));
  assert!(!fresh);
  assert_eq!(
    prompt.as_deref(),
    Some(format!("{REFUSAL_PREFIX}train the model").as_str()),
    "the substitution ran on the original prompt before the prefix"
  );
  assert_eq!(retry.state().attempts, 2);
  assert!(retry.state().rewritten);
  assert_eq!(retry.state().fork_resume_id.as_deref(), Some("fork-session"));
}

#[tokio::test]
async fn the_third_frontier_refusal_falls_back_to_the_pre_fork_session() {
  let mut retry = RefusalRetry::new(true);
  let lifecycle = StubLifecycle;
  let option = option();
  for _ in 0..2 {
    retry.observe(&refusal_event());
    retry
      .plan_next(&lifecycle, &cfg(), &option, &Map::new(), Some("session-1"), "task")
      .await
      .unwrap();
    retry.begin_attempt();
  }
  retry.observe(&refusal_event());
  let pending = retry
    .plan_next(&lifecycle, &cfg(), &option, &Map::new(), Some("fork-session"), "task")
    .await
    .unwrap();
  let PendingLaunch::Launch { resume_id, prompt, model, .. } = pending else {
    panic!("the third refusal falls back")
  };
  assert_eq!(resume_id.as_deref(), Some("session-1"), "back to the pre-fork conversation");
  assert_eq!(
    prompt.as_deref(),
    Some("task"),
    "the refused attempt's own prompt goes out again, not the retry rewrite"
  );
  assert_eq!(model.as_deref(), Some("fallback-model"), "the event's substitute wins");
  assert_eq!(retry.state().model_override.as_deref(), Some("fallback-model"));
}

#[tokio::test]
async fn a_refusal_with_output_continues_on_the_fallback_model() {
  let mut retry = RefusalRetry::new(true);
  retry.note_attempt_output(true);
  retry.observe(&refusal_event());
  let lifecycle = StubLifecycle;
  let option = option();
  let pending = retry
    .plan_next(&lifecycle, &cfg(), &option, &Map::new(), Some("session-1"), "task")
    .await
    .unwrap();
  let PendingLaunch::Launch { resume_id, prompt, model, .. } = pending else {
    panic!("partial output falls back at once")
  };
  assert_eq!(resume_id.as_deref(), Some("session-1"), "the output session is kept");
  assert_eq!(prompt.as_deref(), Some(REFUSAL_CONTINUATION_PROMPT));
  assert_eq!(model.as_deref(), Some("fallback-model"));
  assert_eq!(retry.state().attempts, 0, "no same-model retry after output");
}

#[tokio::test]
async fn a_non_frontier_refusal_routes_by_category_without_a_retry() {
  let mut event = refusal_event();
  event["api_refusal_category"] = json!("cyber");
  event.as_object_mut().unwrap().remove("fallback_model");
  let mut retry = RefusalRetry::new(true);
  retry.observe(&event);
  let lifecycle = StubLifecycle;
  let option = option();
  let pending = retry
    .plan_next(&lifecycle, &cfg(), &option, &Map::new(), Some("session-1"), "task")
    .await
    .unwrap();
  let PendingLaunch::Launch { resume_id, prompt, model, .. } = pending else {
    panic!("a cyber refusal routes to its fallback")
  };
  assert_eq!(resume_id.as_deref(), Some("session-1"));
  assert_eq!(prompt.as_deref(), Some("task"));
  assert_eq!(model.as_deref(), Some("claude-test-4-8"));
  assert_eq!(retry.state().attempts, 0);
}

#[tokio::test]
async fn a_category_without_a_target_ends_the_turn() {
  let mut event = refusal_event();
  event["api_refusal_category"] = json!("reasoning_extraction");
  event.as_object_mut().unwrap().remove("fallback_model");
  let mut retry = RefusalRetry::new(true);
  retry.observe(&event);
  let lifecycle = StubLifecycle;
  let option = option();
  let pending = retry
    .plan_next(&lifecycle, &cfg(), &option, &Map::new(), Some("session-1"), "task")
    .await
    .unwrap();
  assert!(matches!(pending, PendingLaunch::Terminal { .. }));
}

#[tokio::test]
async fn a_fallback_run_refused_again_ends_the_turn() {
  let mut retry = RefusalRetry::new(true);
  retry.state_mut().model_override = Some("fallback-model".to_string());
  retry.observe(&refusal_event());
  let lifecycle = StubLifecycle;
  let option = option();
  let pending = retry
    .plan_next(&lifecycle, &cfg(), &option, &Map::new(), Some("session-1"), "task")
    .await
    .unwrap();
  let PendingLaunch::Terminal { message } = pending else {
    panic!("a refused fallback ends the turn")
  };
  assert!(message.contains("frontier_llm"));
}
