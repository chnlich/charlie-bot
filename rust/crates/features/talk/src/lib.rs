//! The talk feature: the Talk tab of the session page, whose script, style and page parts sit in
//! `web/features/talk`. Its live session is opened by `POST /api/voice/talk/trial` in the voice package: the tab's
//! entries show only with a `voice.talk.trial` block.

mod entry;

pub use entry::register;
