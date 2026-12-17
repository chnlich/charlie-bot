//! The talk page: `GET /talk`, the phone page that listens to one chief session and reads every session's replies
//! aloud. The page's script and style sit in `web/features/talk`. Its live session is opened by `POST /api/voice/talk`
//! in the voice package, which also answers whether `voice.talk` is configured: the home card shows only then.

mod api;
mod entry;

pub use entry::register;
