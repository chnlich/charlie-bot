//! The registration and the reader of the Slack auto-reply's automatic-send state.

use std::sync::Arc;

use super::contracts::HookError;
use super::runtime_hooks::{AutoReplyStatus, RuntimeHooks};

impl RuntimeHooks {
  /// The registration of the automatic-send state reader. `features/chat_threads` registers it once at startup.
  pub fn register_auto_reply_status(
    &mut self,
    status: Arc<dyn AutoReplyStatus>,
  ) -> Result<(), HookError> {
    self.auto_reply_status.insert_single("auto_reply_status", status)
  }

  /// The registered automatic-send state reader. A server with none fails rather than showing the list page a header
  /// it cannot state.
  pub fn auto_reply_status(&self) -> anyhow::Result<Arc<dyn AutoReplyStatus>> {
    self
      .auto_reply_status
      .values()
      .next()
      .cloned()
      .ok_or_else(|| anyhow::anyhow!("no package registers the auto-reply status"))
  }
}
