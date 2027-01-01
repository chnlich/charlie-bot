//! The launch-application and log-recovery tests of the refusal-retry modules.

use super::detect::Refusal;
use super::plan::refusal_message;
use super::*;

use charliebot_services::backend::{CLAUDE_SESSION_ID_FIELD, EXTRA_FLAGS_BACKEND_KWARG, Launch};
use charliebot_store::run_logs::{RAW_LOG_NAME, RunLogKind};
use serde_json::{Map, json};

#[test]
fn apply_pending_moves_a_preassigned_session_to_resume_and_sets_the_model_flag() {
  let mut launch = Launch {
    backend_kwargs: Map::from_iter([(CLAUDE_SESSION_ID_FIELD.to_string(), json!("preassigned"))]),
    resume_id: None,
    prompt: None,
    account_label: None,
    login_record: None,
    private: None,
  };
  RefusalRetry::apply_pending(
    &mut launch,
    &PendingLaunch::Launch {
      resume_id: None,
      fresh: false,
      prompt: Some("p".to_string()),
      model: Some("fb".to_string()),
      notice: String::new(),
    },
  );
  assert_eq!(launch.resume_id.as_deref(), Some("preassigned"));
  assert!(!launch.backend_kwargs.contains_key(CLAUDE_SESSION_ID_FIELD));
  assert_eq!(launch.prompt.as_deref(), Some("p"));
  assert_eq!(launch.backend_kwargs[EXTRA_FLAGS_BACKEND_KWARG], json!(["--model", "fb"]));
}

#[test]
fn the_terminal_message_stays_clear_of_failure_patterns() {
  let message = refusal_message(Some(&Refusal {
    category: Some("frontier_llm".to_string()),
    ..Default::default()
  }));
  for pattern in ["quota", "rate limit", "terms of use", "banned", "authenticate"] {
    assert!(!message.to_lowercase().contains(pattern), "{pattern} in {message}");
  }
}

#[test]
fn recovery_rebuilds_attempts_uuid_and_fork_from_rotated_logs() {
  let dir = tempfile::tempdir().unwrap();
  let refusal = |uuid: &str, session: &str| {
    json!({
      "type": "system", "subtype": "model_refusal_no_fallback",
      "api_refusal_category": "frontier_llm",
      "refused_user_message_uuid": uuid,
      "session_id": session,
    })
  };
  // .1 is the first retry, .2 the fork retry, .3 the fallback; the live log is the dead fallback attempt.
  for (suffix, session, uuid, model) in [
    (1, "session-a", "uuid-0", "test-model"),
    (2, "session-a", "uuid-1", "test-model"),
    (3, "fork-b", "uuid-2", "test-model"),
  ] {
    std::fs::write(
      dir.path().join(RunLogKind::RawRotated(suffix).file_name()),
      format!(
        "{}\n{}\n",
        json!({"type":"system","subtype":"init","session_id":session,"model":model}),
        refusal(uuid, session)
      ),
    )
    .unwrap();
  }
  std::fs::write(
    dir.path().join(RAW_LOG_NAME),
    format!(
      "{}\n{}\n",
      json!({"type":"system","subtype":"init","session_id":"session-a","model":"fallback-model"}),
      refusal("uuid-3", "session-a")
    ),
  )
  .unwrap();

  let recovered = recover(dir.path(), "test-model").unwrap();
  assert!(recovered.refused_now);
  assert_eq!(recovered.state.attempts, 2);
  assert_eq!(recovered.state.first_refused_user_uuid.as_deref(), Some("uuid-0"));
  assert!(recovered.state.rewritten);
  assert_eq!(recovered.state.fork_resume_id.as_deref(), Some("fork-b"));
  assert_eq!(recovered.pre_fork_session_id.as_deref(), Some("session-a"));
  assert_eq!(recovered.state.model_override.as_deref(), Some("fallback-model"));
  assert_eq!(recovered.dead_session_id.as_deref(), Some("session-a"));
}

#[test]
fn recovery_of_a_clean_process_recovers_nothing() {
  let dir = tempfile::tempdir().unwrap();
  std::fs::write(
    dir.path().join(RAW_LOG_NAME),
    format!(
      "{}\n",
      json!({"type":"assistant","message":{"model":"test-model","content":[{"type":"text","text":"done"}]}})
    ),
  )
  .unwrap();
  let recovered = recover(dir.path(), "test-model").unwrap();
  assert!(!recovered.refused_now);
  assert_eq!(recovered.state.attempts, 0);
  assert!(recovered.state.model_override.is_none());
}

#[test]
fn recovery_counts_a_retry_still_running_when_the_process_died() {
  let dir = tempfile::tempdir().unwrap();
  // The original attempt refused; the retry it launched was still running clean when the server died.
  std::fs::write(
    dir.path().join(RunLogKind::RawRotated(1).file_name()),
    format!(
      "{}\n{}\n",
      json!({"type":"system","subtype":"init","session_id":"session-a","model":"test-model"}),
      json!({"type":"system","subtype":"model_refusal_no_fallback","api_refusal_category":"frontier_llm","refused_user_message_uuid":"uuid-0","session_id":"session-a"})
    ),
  )
  .unwrap();
  std::fs::write(
    dir.path().join(RAW_LOG_NAME),
    format!(
      "{}\n",
      json!({"type":"system","subtype":"init","session_id":"session-a","model":"test-model"})
    ),
  )
  .unwrap();
  let recovered = recover(dir.path(), "test-model").unwrap();
  assert!(!recovered.refused_now, "the dead attempt did not refuse");
  assert_eq!(recovered.state.attempts, 1, "the launched retry still counts");
  assert!(!recovered.state.rewritten);
  assert_eq!(recovered.state.first_refused_user_uuid.as_deref(), Some("uuid-0"));
}
