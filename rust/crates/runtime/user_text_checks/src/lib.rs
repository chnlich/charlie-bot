//! The shared checks for user-facing page and reply text.

mod api;
mod checks;
mod links;
mod markup;
mod page;
mod sessions;
#[cfg(test)]
mod tests;
mod text;

pub use api::{
  CHECK_NAMES, COMMIT_NAMED, LINK_RENDERABLE, PROSE_DASH, RULE_DEFINED_TERMS, SESSION_LINKED,
  TextViolation, UserTextChecks, VOCABULARY_RULE_TERM, page_failure_detail,
};
pub use links::{PageLinkTarget, check_page_link};
pub use markup::{code_and_link_ranges, markdown_link_targets};
