//! The page-answer close: the page-answer rule `features/web_reply` owns, which `runtime/tasks` calls at the
//! admission of a user message so a complete page answer closes the session's takeoff items. The signatures name only
//! the feature context and strings, so this module depends on no feature type. A registry with no registration answers
//! `None`, and the caller closes nothing: a server without the web reply has no Waiting on you items to close.

use crate::hooks::{HookError, PageAnswerClose, RuntimeHooks};

impl RuntimeHooks {
  /// The registration of the page-answer close, which `features/web_reply` makes once at startup.
  pub fn register_page_answer_close(&mut self, close: PageAnswerClose) -> Result<(), HookError> {
    self.page_answer_close.insert_single("page_answer_close", close)
  }

  /// The registered page-answer close, or `None` when no package registers one.
  pub fn page_answer_close(&self) -> Option<PageAnswerClose> {
    self.page_answer_close.values().next().copied()
  }
}
