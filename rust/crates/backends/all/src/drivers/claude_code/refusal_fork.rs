//! The Claude Code driver's refusal-retry support: which models take the retry loop, which model a refusal's
//! category continues on, and the transcript fork the second retry runs on.
//!
//! The environment variable the retry processes carry lives here too, so the one place that names it is the driver
//! that reads it. `prepare_env` and `insert_request_env` never see it: only a turn or worker process whose
//! lifecycle answers [`BackendLifecycle::supports_refusal_retry`] carries it, so one-shots, lookups and idle
//! compactions keep the CLI's own fallback behavior.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;
use charliebot_core::accounts::CONFIG_DIR_FIELD;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::event_types as ET;
use charliebot_core::model_id;
use charliebot_services::backend::CLAUDE_ACCOUNT_KWARG;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::claude_accounts;
use super::login_dirs;

/// The environment variable a refusal-retry process sets so the CLI reports the refusal without substituting its
/// own fallback model.
pub const DISABLE_REFUSAL_FALLBACK_ENV: &str = "CLAUDE_CODE_DISABLE_REFUSAL_FALLBACK";

/// Only the configured release takes the retry loop. Later releases keep the CLI's own fallback.
pub(super) fn supports_model(model: &str) -> bool {
  let Some(key) = model_id::model_key(model) else { return false };
  let Some(rest) = model_id::after_claude_prefix(key) else { return false };
  model_id::family(Some(key)) == model_id::CLAUDE_FAMILIES[0]
    && rest.split_once('-').is_some_and(|(_, version)| version == "5-6")
}

/// The fallback model of one refusal category, built from the family constant and the version segment the plan
/// fixes, so no model id literal sits in the tree: cyber keeps the previous opus, bio the first opus 5, and the
/// frontier, cryptanalysis and uncategorized refusals the previous minor. Categories without an official target
/// return `None`.
pub(super) fn category_fallback_model(category: Option<&str>) -> Option<String> {
  let version = match category {
    Some("cyber") => "4-8",
    Some("bio") => "5",
    Some("cryptanalysis" | "frontier_llm" | "null") | None => "5-5",
    _ => return None,
  };
  Some(format!("claude-{}-{version}", model_id::CLAUDE_FAMILIES[0]))
}

/// The config directory the launch's account kwargs name, or the default login's.
fn launch_config_dir(backend_kwargs: &Map<String, Value>) -> anyhow::Result<PathBuf> {
  if let Some(config_dir) = backend_kwargs
    .get(CLAUDE_ACCOUNT_KWARG)
    .and_then(|account| account.get(CONFIG_DIR_FIELD))
    .and_then(Value::as_str)
    .filter(|config_dir| !config_dir.is_empty())
  {
    return Ok(PathBuf::from(config_dir));
  }
  login_dirs::claude_config_dir()
}

/// Copies the transcript of `session_id` up to the record that carries `refused_user_uuid` into a new session
/// file under a fresh id, rewriting each record's session id. Returns the fork's session id, or `None` when the
/// transcript is missing or holds no record before the refused message — the caller then starts fresh.
pub fn fork_transcript(
  config_dir: &Path,
  session_id: &str,
  refused_user_uuid: &str,
) -> anyhow::Result<Option<String>> {
  let Some(source) = claude_accounts::transcript_path(config_dir, session_id)
    .with_context(|| format!("locating the transcript of session {session_id}"))?
  else {
    return Ok(None);
  };
  let text = fs::read_to_string(&source)
    .with_context(|| format!("reading transcript {}", source.display()))?;
  let mut kept: Vec<String> = Vec::new();
  let mut cut = false;
  for line in text.lines() {
    if line.contains(refused_user_uuid) {
      cut = true;
      break;
    }
    kept.push(line.to_string());
  }
  // The CLI opens a transcript with metadata records; a fork of those alone is a conversation it cannot resume.
  if !cut || !kept.iter().any(|line| is_conversation_record(line)) {
    return Ok(None);
  }
  let fork_id = Uuid::new_v4().to_string();
  let destination = source.with_file_name(format!("{fork_id}.jsonl"));
  let mut out = String::with_capacity(text.len());
  for line in kept {
    out.push_str(&rewrite_session_id(&line, session_id, &fork_id));
    out.push('\n');
  }
  fs::write(&destination, out)
    .with_context(|| format!("writing fork transcript {}", destination.display()))?;
  Ok(Some(fork_id))
}

/// The lifecycle-facing fork: resolves the launch's config directory, then [`fork_transcript`].
pub async fn fork_for_launch(
  _cfg: &CharlieBotConfig,
  option: &BackendOption,
  backend_kwargs: &Map<String, Value>,
  session_id: &str,
  refused_user_uuid: &str,
) -> anyhow::Result<Option<String>> {
  let config_dir = launch_config_dir(backend_kwargs)?;
  fork_transcript(&config_dir, session_id, refused_user_uuid)
    .with_context(|| format!("forking the transcript of {}", option.id))
}

/// Whether a transcript line is a user or assistant message, the records that make a transcript resumable.
fn is_conversation_record(line: &str) -> bool {
  serde_json::from_str::<Value>(line).is_ok_and(|record| {
    matches!(record.get("type").and_then(Value::as_str), Some(ET::USER | ET::ASSISTANT))
  })
}

/// One transcript line with its session id fields pointed at the fork. A line that is no JSON object, or whose
/// fields name another session, passes through verbatim.
fn rewrite_session_id(line: &str, session_id: &str, fork_id: &str) -> String {
  let Ok(mut value) = serde_json::from_str::<Value>(line) else { return line.to_string() };
  let Some(object) = value.as_object_mut() else { return line.to_string() };
  let mut changed = false;
  for key in ["sessionId", "session_id"] {
    if object.get(key).and_then(Value::as_str) == Some(session_id) {
      object.insert(key.to_string(), Value::String(fork_id.to_string()));
      changed = true;
    }
  }
  if changed {
    serde_json::to_string(&value).unwrap_or_else(|_| line.to_string())
  } else {
    line.to_string()
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn only_the_retry_family_version_takes_the_loop() {
    for model in ["claude-opus-5-6-20260101", "claude-opus-5-6", "claude-opus-5-6[1m]"] {
      assert!(supports_model(model), "{model}");
    }
    for model in
      ["claude-opus-9-9", "claude-opus-5-5", "claude-opus-4-8", "claude-sonnet-5-6", "gpt-5"]
    {
      assert!(!supports_model(model), "{model}");
    }
  }

  #[test]
  fn category_fallbacks_route_by_version_segment() {
    assert_eq!(category_fallback_model(Some("cyber")).as_deref(), Some("claude-opus-4-8"));
    assert_eq!(category_fallback_model(Some("bio")).as_deref(), Some("claude-opus-5"));
    for category in [Some("cryptanalysis"), Some("frontier_llm"), Some("null"), None] {
      assert_eq!(
        category_fallback_model(category).as_deref(),
        Some("claude-opus-5-5"),
        "{category:?}"
      );
    }
    assert_eq!(category_fallback_model(Some("reasoning_extraction")), None);
    assert_eq!(category_fallback_model(Some("general_harms")), None);
  }

  #[test]
  fn the_fork_truncates_before_the_refused_record_and_rewrites_session_ids() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    let transcript = config.join("projects").join("slug");
    fs::create_dir_all(&transcript).unwrap();
    let session = "sess-1";
    let file = transcript.join(format!("{session}.jsonl"));
    let lines = [
      serde_json::json!({"type":"user","sessionId":session,"uuid":"u-keep-1","message":{"content":"old"}}),
      serde_json::json!({"type":"assistant","sessionId":session,"uuid":"a-keep","message":{"model":"m"}}),
      serde_json::json!({"type":"user","sessionId":session,"uuid":"refused-uuid","message":{"content":"refused"}}),
      serde_json::json!({"type":"system","sessionId":session,"subtype":"model_refusal_no_fallback"}),
    ];
    fs::write(&file, lines.iter().map(|l| l.to_string()).collect::<Vec<_>>().join("\n") + "\n")
      .unwrap();

    let fork = fork_transcript(&config, session, "refused-uuid").unwrap().expect("a fork exists");
    assert_ne!(fork, session);
    let fork_file = transcript.join(format!("{fork}.jsonl"));
    let text = fs::read_to_string(&fork_file).unwrap();
    assert_eq!(text.lines().count(), 2, "only the clean predecessor records survive");
    assert!(!text.contains("refused"), "the refused record is cut");
    assert!(text.contains(&format!("\"{fork}\"")), "session ids point at the fork");
    assert!(!text.contains(&format!("\"{session}\"")), "no record names the old session");
  }

  #[test]
  fn the_fork_returns_none_without_a_clean_predecessor() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    let transcript = config.join("projects").join("slug");
    fs::create_dir_all(&transcript).unwrap();
    let session = "sess-2";
    let file = transcript.join(format!("{session}.jsonl"));
    fs::write(
      &file,
      format!(
        "{}\n{}\n",
        serde_json::json!({"type":"queue-operation","sessionId":session,"operation":"enqueue"}),
        serde_json::json!({"type":"user","sessionId":session,"uuid":"refused-uuid","message":{"content":"x"}})
      ),
    )
    .unwrap();
    assert_eq!(fork_transcript(&config, session, "refused-uuid").unwrap(), None);
    assert_eq!(fork_transcript(&config, "missing-session", "uuid").unwrap(), None);
  }
}
