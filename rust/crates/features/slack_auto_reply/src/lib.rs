//! `rust/crates/features/slack_auto_reply` holds the list of Slack messages to the operator that the AI answered or
//! held, the Done and correction routes, the correction rule file, and the reminder row. The list is derived from the
//! log of the session that a scheduled task bound to the `slack_auto_reply` handler writes. This package keeps no store
//! of its own.

mod checks;
mod correction;
mod entry;
#[cfg(test)]
mod fixtures;
mod log;
mod page;
mod paths;
mod record;
mod reminder;
mod routes;
mod rules;
mod writer;

pub use correction::{Outcome, RuleModel, learn};
pub use entry::register;
pub use paths::page_link;
pub use record::{Draft, Message, MessageKey, NeedsKind, State, derive};
pub use writer::{BackendRuleModel, RULE_CALL_TIMEOUT};
