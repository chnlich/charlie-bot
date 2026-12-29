//! Sequence wake duties, and the native-continuation match that decides whether a run may resume its conversation.

use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_services::hooks::FeatureContext;
use charliebot_store::ChatEvent;
use charliebot_store::metadata::SessionMetadata;

/// Run the sequence binding's wake duties and return its input prefix.
pub async fn apply_sequence_wake_duties(
  features: &FeatureContext,
  meta: &SessionMetadata,
  input_events: &[ChatEvent],
) -> anyhow::Result<Option<String>> {
  let owned = input_events.iter().map(ChatEvent::to_value).collect::<Vec<_>>();
  match features.hooks.binding_for(&meta.id)? {
    Some(binding) => binding.on_wake(meta, &owned).await,
    None => Ok(None),
  }
}

/// Whether a conversation recorded on backend id `recorded` can continue on `option`: the same id, or a configured entry
/// that shares its conversation (`BackendOption::shares_conversation_with`).
pub(super) fn backend_holds_conversation(
  cfg: &CharlieBotConfig,
  recorded: &str,
  option: &BackendOption,
) -> bool {
  recorded == option.id
    || cfg.get_backend_option(recorded).is_some_and(|entry| option.shares_conversation_with(entry))
}

/// Whether a held native conversation can continue under this snapshot and backend. The recorded backend must hold it
/// for `option` (`backend_holds_conversation`) and the model must match the recorded one. The prompt hash must match too, unless `reloads_instructions` says the resumed
/// conversation receives this launch's instruction text (`BackendTraits::resume_reloads_instructions` for a manager,
/// `BackendTraits::worker_resume_reloads_instructions` for a worker).
#[allow(clippy::too_many_arguments)]
pub fn native_continuation_matches(
  held_id: Option<&str>,
  recorded_hash: Option<&str>,
  recorded_backend: Option<&str>,
  recorded_model: Option<&str>,
  prompt_hash: &str,
  cfg: &CharlieBotConfig,
  option: &BackendOption,
  reloads_instructions: bool,
) -> bool {
  held_id.is_some()
    && (reloads_instructions || recorded_hash == Some(prompt_hash))
    && recorded_backend.is_some_and(|recorded| backend_holds_conversation(cfg, recorded, option))
    && recorded_model == Some(option.model.as_str())
}
