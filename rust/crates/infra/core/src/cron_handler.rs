//! The cron handler names that more than one crate binds or registers. A cron task file names its handler in its
//! `handler` field, and the handler registers under the same name.

/// The Slack auto-reply cron handler's name. The cron task files bind a session to it, and the handler registers
/// under it.
pub const SLACK_AUTO_REPLY: &str = "slack_auto_reply";
