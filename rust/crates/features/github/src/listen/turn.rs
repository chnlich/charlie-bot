//! What a session that listens to a pull request reads: the GitHub part and the shared listener rules in its
//! instructions, and the line that opens each GitHub message in the turn prompt.

use anyhow::{Result, anyhow};
use charliebot_chat_threads::listener::sender_role::{SENDER_ROLE, SenderRole, role_line};
use charliebot_chat_threads::thread_entry::shared_reply_segment;
use charliebot_core::RepoRoot;
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types;
use charliebot_core::run_kind::RunKind;
use charliebot_core::text_repr::one_line_text;
use charliebot_services::Late;
use charliebot_services::turn::{
  DELIVERY_FULL, PromptSource, RuleSegment, SCOPE_BASE, TurnContribution,
};
use charliebot_session_api::Handles;
use charliebot_store::compact::CompactValue;
use charliebot_store::listener_files;
use charliebot_store::metadata::SessionMetadata;
use charliebot_tasks::prompts::prompt_doc_path;
use charliebot_tasks::spawner_prompt::read_text;
use serde_json::Value;

use super::NAME;

/// The prompt that holds the GitHub part.
const PART_DOC: &str = "github_listener.md";

pub struct GithubTurn {
  pub(crate) handles: Late<Handles>,
}

impl GithubTurn {
  /// Whether the session listens to a pull request, or holds a GitHub message it has not finished with.
  fn reads_github(&self, session_id: &str) -> Result<bool> {
    let store = &self.handles.get().features.store;
    let home = &store.config().charliebot_home;
    if !listener_files::listeners_of_session(home, NAME, session_id)?.is_empty() {
      return Ok(true);
    }
    let facts = store.node_facts(session_id)?;
    let task = facts.task()?;
    Ok(task.input_candidates.iter().any(|event| {
      event.get(NAME).is_some()
        && !event
          .get("id")
          .and_then(CompactValue::as_str)
          .is_some_and(|id| task.confirmed_input_ids.contains(id))
    }))
  }
}

impl TurnContribution for GithubTurn {
  fn instruction_segments(
    &self,
    meta: &SessionMetadata,
    kind: &str,
    _cfg: &CharlieBotConfig,
    repo: &RepoRoot,
  ) -> Result<Vec<RuleSegment>> {
    if kind != RunKind::ManagerTurn.as_str() || !self.reads_github(&meta.id)? {
      return Ok(Vec::new());
    }
    let source = PromptSource {
      scope: SCOPE_BASE.to_string(),
      source_ref: prompt_doc_path(PART_DOC),
      source_session_id: None,
    };
    let part = RuleSegment {
      text: read_text(&repo.served_path(&prompt_doc_path(PART_DOC)))
        .map_err(|error| anyhow!("{PART_DOC}: {error:?}"))?
        .trim_end()
        .to_string(),
      sources: vec![source],
      delivery: DELIVERY_FULL.to_string(),
    };
    Ok(vec![part, shared_reply_segment(repo)?])
  }

  fn input_preamble(&self, _meta: &SessionMetadata, input_event: &Value) -> Option<String> {
    role_line(input_event, NAME)
  }

  fn agent_message_source(&self, _meta: &SessionMetadata, input_event: &Value) -> Option<String> {
    let block = input_event.get(NAME)?;
    let writer = one_line_text(input_event.get(event_types::FROM_SESSION_NAME)?.as_str()?);
    let kind = if block.get(SENDER_ROLE).is_some_and(|role| role == SenderRole::Bot.as_str()) {
      "GitHub bot message"
    } else {
      "GitHub message"
    };
    Some(format!("{kind} from {writer}"))
  }
}
