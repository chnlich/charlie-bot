//! The registration and the reader of the drafts service, which `features/drafts` registers.

use std::sync::Arc;

use super::contracts::HookError;
use super::runtime_hooks::{DraftOps, RuntimeHooks};

impl RuntimeHooks {
  /// The registration of the drafts service. The drafts package registers it once at startup.
  pub fn register_draft_ops(&mut self, ops: Arc<dyn DraftOps>) -> Result<(), HookError> {
    self.draft_ops.insert_single("draft_ops", ops)
  }

  /// The registered drafts service. A server with none fails rather than letting a draft go nowhere.
  pub fn draft_ops(&self) -> anyhow::Result<Arc<dyn DraftOps>> {
    self
      .draft_ops
      .values()
      .next()
      .cloned()
      .ok_or_else(|| anyhow::anyhow!("no package registers the drafts service"))
  }
}
