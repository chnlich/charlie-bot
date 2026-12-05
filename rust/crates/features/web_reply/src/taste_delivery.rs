//! The taste gate of a web reply: a reply that links a page of its session with an unchecked choice precedent is
//! refused before anything is recorded. The judgment lives in `features/taste`; this module asks the registry's taste
//! hooks for the reason, and `reply.rs` maps that reason to the reply's HTTP status.

use std::path::Path;

use charliebot_registry::FeatureContext;

/// The reason `text` may not be recorded because a page it links fails the taste gate of `session_id`, or `None` when
/// every page it links may go out.
pub fn unchecked_taste_reason(
  features: &FeatureContext,
  home: &Path,
  session_id: &str,
  text: &str,
) -> anyhow::Result<Option<String>> {
  features.registry.taste_hooks()?.check_delivery_text(
    &*features.registry,
    Some(features.store.as_ref()),
    home,
    session_id,
    text,
  )
}
