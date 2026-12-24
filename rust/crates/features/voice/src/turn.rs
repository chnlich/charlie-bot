//! The voice turn contribution: the note that the model reads before a turn whose input was dictated, and, for the
//! trial talk's session, the rules of that session in place of the web-reply surface.

use charliebot_core::RepoRoot;
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types;
use charliebot_core::run_kind::RunKind;
use charliebot_services::turn::{
  DELIVERY_FULL, PromptSource, RuleSegment, SCOPE_BASE, TurnContribution,
};
use charliebot_store::metadata::SessionMetadata;
use charliebot_tasks::prompts::prompt_doc_path;
use serde_json::Value;

use crate::talk;

const VOICE_INPUT_MODE: &str = "voice";
const VOICE_NOTE: &str = "[Voice input: this message was dictated via speech transcription and may contain recognition errors. Interpret unclear words from context; ask only when the intent is genuinely ambiguous.]";
/// The rules of the trial session.
const SESSION_RULES: &str = "talk_session.md";

/// Whether `meta`'s session is the one `voice.talk.trial.session` names.
fn is_trial_session(cfg: &CharlieBotConfig, meta: &SessionMetadata) -> bool {
  talk::trial_of(cfg).is_some_and(|trial| trial.session == meta.id)
}

pub(crate) struct VoiceTurnContribution;

impl TurnContribution for VoiceTurnContribution {
  fn instruction_segments(
    &self,
    meta: &SessionMetadata,
    kind: &str,
    cfg: &CharlieBotConfig,
    repo: &RepoRoot,
  ) -> anyhow::Result<Vec<RuleSegment>> {
    if kind != RunKind::ManagerTurn.as_str() || !is_trial_session(cfg, meta) {
      return Ok(Vec::new());
    }
    let rules = prompt_doc_path(SESSION_RULES);
    let path = repo.served_path(&rules);
    let text = std::fs::read_to_string(&path)
      .map_err(|error| anyhow::anyhow!("read {}: {error}", path.display()))?;
    let source =
      PromptSource { scope: SCOPE_BASE.to_string(), source_ref: rules, source_session_id: None };
    Ok(vec![RuleSegment {
      text: text.trim().to_string(),
      sources: vec![source],
      delivery: DELIVERY_FULL.to_string(),
    }])
  }

  fn replaces(&self, cfg: &CharlieBotConfig, meta: &SessionMetadata) -> &'static [&'static str] {
    if is_trial_session(cfg, meta) { &[event_types::WEB_REPLY] } else { &[] }
  }

  fn input_preamble(&self, _meta: &SessionMetadata, input_event: &Value) -> Option<String> {
    (input_event.get(event_types::INPUT_MODE).and_then(Value::as_str) == Some(VOICE_INPUT_MODE))
      .then(|| VOICE_NOTE.to_string())
  }
}

#[cfg(test)]
mod tests {
  use std::path::Path;

  use charliebot_services::RuntimeHooks;

  use super::*;

  fn meta(id: &str) -> SessionMetadata {
    let mut meta = serde_json::from_value::<SessionMetadata>(
      serde_json::json!({ "name": "synthetic", "profile": "manager" }),
    )
    .expect("session metadata defaults parse");
    meta.id = id.to_string();
    meta
  }

  #[test]
  fn voice_input_gets_the_preamble_byte_for_byte() {
    let contribution = VoiceTurnContribution;
    assert_eq!(
      contribution.input_preamble(&meta("a"), &serde_json::json!({ "input_mode": "voice" })),
      Some(VOICE_NOTE.to_string())
    );
    assert_eq!(contribution.input_preamble(&meta("a"), &serde_json::json!({})), None);
  }

  #[test]
  fn only_the_configured_session_gets_the_talk_rules_and_loses_the_web_reply_surface() {
    let home = tempfile::tempdir().expect("make a synthetic home");
    std::fs::write(
      home.path().join("config.yaml"),
      "voice:\n  talk:\n    model: m\n    endpoint: https://synthetic.invalid/v1\n    credential: a.b\n    trial:\n      session: talk-session\n      model: m\n      endpoint: wss://synthetic.invalid/live\n      credential: a.b\n",
    )
    .expect("write the synthetic config");
    let mut hooks = RuntimeHooks::new();
    hooks.install_package("features.voice", crate::entry::register_alone).expect("register voice");
    let cfg = hooks.load_config(home.path()).expect("the config loads");
    let repo = RepoRoot::new(Some(
      Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../..").into_os_string(),
    ))
    .expect("the checkout");
    let contribution = VoiceTurnContribution;
    let kind = RunKind::ManagerTurn.as_str();
    let segments =
      contribution.instruction_segments(&meta("talk-session"), kind, &cfg, &repo).expect("rules");
    assert_eq!(segments.len(), 1);
    assert_eq!(contribution.replaces(&cfg, &meta("talk-session")), [event_types::WEB_REPLY]);
    assert!(
      contribution
        .instruction_segments(&meta("other"), kind, &cfg, &repo)
        .expect("none")
        .is_empty()
    );
    assert!(contribution.replaces(&cfg, &meta("other")).is_empty());
    assert!(
      contribution
        .instruction_segments(&meta("talk-session"), RunKind::Work.as_str(), &cfg, &repo)
        .expect("none")
        .is_empty()
    );
  }
}
