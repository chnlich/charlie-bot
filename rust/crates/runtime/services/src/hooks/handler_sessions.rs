//! The registration and the reader of the sessions that scheduled tasks bind to a named handler.

use super::contracts::HookError;
use super::runtime_hooks::{HandlerSessionsFn, RuntimeHooks};

impl RuntimeHooks {
  /// The registration of the reader of the sessions that enabled scheduled tasks bind to a named handler.
  pub fn handler_sessions(&mut self, read: HandlerSessionsFn) -> Result<(), HookError> {
    self.handler_sessions.insert_single("handler_sessions", read)
  }

  /// The registered handler-sessions reader. A server with none fails rather than letting a handler's rows go without
  /// their sessions.
  pub fn handler_sessions_reader(&self) -> anyhow::Result<HandlerSessionsFn> {
    self
      .handler_sessions
      .values()
      .next()
      .copied()
      .ok_or_else(|| anyhow::anyhow!("the static wiring registers no handler sessions reader"))
  }
}
