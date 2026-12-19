//! The Slack permalink of one message: the link that the Slack auto-reply page and the chat-threads drafts show for it.
//! Both features build the link from its channel and timestamp, so the format has one owner here.

/// The link to one Slack message: `ts` is the message's timestamp as Slack writes it, with its dot, and the link carries
/// it without the dot.
pub fn message_link(channel: &str, ts: &str) -> String {
  format!("https://slack.com/archives/{channel}/p{}", ts.replace('.', ""))
}
