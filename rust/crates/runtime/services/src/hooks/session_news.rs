//! The registration and the reader of the sessions' news.

use super::contracts::HookError;
use super::runtime_hooks::{RuntimeHooks, SessionNewsFn};

impl RuntimeHooks {
  /// The registration of the one reader of the sessions' news.
  pub fn session_news(&mut self, read: SessionNewsFn) -> Result<(), HookError> {
    self.session_news.insert_single("session_news", read)
  }

  /// The registered news reader. A server with none fails rather than following no session.
  pub fn session_news_reader(&self) -> anyhow::Result<SessionNewsFn> {
    self
      .session_news
      .values()
      .next()
      .cloned()
      .ok_or_else(|| anyhow::anyhow!("the static wiring registers no session news reader"))
  }
}
