//! The texts that open the click messages the web pages send. The server's readers recognize the
//! messages by them. The artifact comment tray's header is
//! `page_answer_message::HEADER_PREFIX`, which its reader owns.

/// The first text of a diff comment batch's header, as
/// `web/features/diff_view/static/diff_comments.js` writes it.
pub const DIFF_COMMENTS_PREFIX: &str = "[Diff comments";

/// The whole header line of a status click message, `CLICK_HEADER` in
/// `web/static/js/chat/status-shortcuts.js`.
pub const STATUS_CLICK: &str = "[Status · Waiting on you]";
