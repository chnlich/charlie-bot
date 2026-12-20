//! The cron turn contribution: it renders a skipped scheduled run as a system message in the transcript, and it carries
//! the default manager's instructions into the manager's own turns.

use charliebot_core::RepoRoot;
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::run_kind::RunKind;
use charliebot_core::text_repr;
use charliebot_services::turn::{
  DELIVERY_FULL, EventRenderer, PromptSource, RuleSegment, SCOPE_NODE, TurnContribution,
};
use charliebot_store::metadata::{SessionMetadata, TaskProfile};
use charliebot_tasks::prompts::prompt_doc_path;
use charliebot_tasks::spawner_prompt::read_prompt_text;
use serde_json::{Value, json};

use crate::default_manager::{self, DEFAULT_MANAGER_PROMPT_REL};

pub(crate) struct CronTurnContribution;

fn render_scheduled_run_skipped(event: &Value) -> Value {
  let field = |name: &str| event.get(name).map(text_repr::value_str).unwrap_or_default();
  json!({"role":"system", "content":format!("Scheduled run of '{}' skipped at {}: {}", field("task"), field("skipped_at"), field("reason"))})
}

impl TurnContribution for CronTurnContribution {
  fn event_renderers(&self) -> Vec<(&'static str, EventRenderer)> {
    vec![(charliebot_core::event_types::SCHEDULED_RUN_SKIPPED, render_scheduled_run_skipped)]
  }

  /// The default manager's instructions, read live from the served repo in the manager's own turns. No other session
  /// gets them, its child cron sessions included.
  fn instruction_segments(
    &self,
    meta: &SessionMetadata,
    kind: &str,
    _cfg: &CharlieBotConfig,
    repo: &RepoRoot,
  ) -> anyhow::Result<Vec<RuleSegment>> {
    if kind != RunKind::ManagerTurn.as_str()
      || meta.profile != TaskProfile::Manager
      || meta.id != default_manager::default_manager_session_id()
    {
      return Ok(Vec::new());
    }
    let source_ref = prompt_doc_path(DEFAULT_MANAGER_PROMPT_REL);
    let text = read_prompt_text(repo, &source_ref)
      .map_err(|error| anyhow::anyhow!("read {source_ref}: {error:?}"))?;
    let source = PromptSource {
      scope: SCOPE_NODE.to_string(),
      source_ref,
      source_session_id: Some(meta.id.clone()),
    };
    Ok(vec![RuleSegment { text, sources: vec![source], delivery: DELIVERY_FULL.to_string() }])
  }
}
