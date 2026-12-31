//! The links into the Slack web app: its base address, one channel's link and one message's
//! permalink. The Slack auto-reply page and the chat-threads drafts show them, so the address and
//! the path format have one owner here.

/// The base of the Slack web app, with its trailing slash.
pub const WEB_BASE: &str = "https://slack.com/";

/// The link to one Slack channel.
pub fn channel_link(channel: &str) -> String {
  format!("{WEB_BASE}archives/{channel}")
}

/// The link to one Slack message: `ts` is the message's timestamp as Slack writes it, with its dot, and the link carries
/// it without the dot.
pub fn message_link(channel: &str, ts: &str) -> String {
  format!("{}/p{}", channel_link(channel), ts.replace('.', ""))
}
