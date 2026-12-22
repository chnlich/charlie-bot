//! The talk feature: the Talk tab of the session page, whose script, style and page parts sit in
//! `web/features/talk`. Its live session is opened by `POST /api/voice/talk` in the voice package, which also
//! answers whether `voice.talk` names a default session and a speech model: the tab's entries show only then.

mod entry;

pub use entry::register;
