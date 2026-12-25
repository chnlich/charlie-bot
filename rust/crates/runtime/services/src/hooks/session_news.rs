//! The registration and the reader of the sessions' news.

use super::contracts::HookError;
use super::runtime_hooks::{OpenItemsFn, RuntimeHooks, SessionNewsFn};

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

  /// The registration of the one reader of every open Waiting on you item.
  pub fn open_items(&mut self, read: OpenItemsFn) -> Result<(), HookError> {
    self.open_items.insert_single("open_items", read)
  }

  /// The registered open-items reader.
  pub fn open_items_reader(&self) -> anyhow::Result<OpenItemsFn> {
    self
      .open_items
      .values()
      .next()
      .copied()
      .ok_or_else(|| anyhow::anyhow!("the static wiring registers no open items reader"))
  }
}
