//! Persist the Claude account that a lifecycle launch selected.

use charliebot_registry::backend::LaunchContext;

use crate::drivers::claude_code::claude_metadata;

/// Keep the selected login on the session and in its persisted metadata.
pub async fn record_selected_account(ctx: &LaunchContext, label: &str) -> anyhow::Result<()> {
  claude_metadata::set_account(
    &mut ctx.session_meta.lock().expect("launch metadata mutex is not poisoned"),
    Some(label),
  );
  (ctx.record_account)(label.to_string()).await
}
