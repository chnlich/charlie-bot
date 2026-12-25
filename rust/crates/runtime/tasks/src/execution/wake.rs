//! Sequence wake duties, and the native-continuation match that decides whether a run may resume its conversation.

use charliebot_core::config::BackendOption;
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

/// Whether a held native conversation can continue under this snapshot and backend. The backend and the model must
/// match the recorded ones. The prompt hash must match too, unless `reloads_instructions` says the resumed
/// conversation receives this launch's instruction text (`BackendTraits::resume_reloads_instructions` for a manager,
/// `BackendTraits::worker_resume_reloads_instructions` for a worker).
pub fn native_continuation_matches(
  held_id: Option<&str>,
  recorded_hash: Option<&str>,
  recorded_backend: Option<&str>,
  recorded_model: Option<&str>,
  prompt_hash: &str,
  option: &BackendOption,
  reloads_instructions: bool,
) -> bool {
  held_id.is_some()
    && (reloads_instructions || recorded_hash == Some(prompt_hash))
    && recorded_backend == Some(option.id.as_str())
    && recorded_model == Some(option.model.as_str())
}
