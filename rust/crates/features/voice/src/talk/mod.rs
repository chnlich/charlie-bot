//! The talk page's server half. `voice.talk` names the live model, its endpoint and the credential that holds its key.
//! `POST /api/voice/talk` opens one live session for the page and answers with the session's id, a token that works for
//! that one session, and the socket URL. The page connects to the socket itself, so the key never reaches the browser.

pub(crate) mod block;
mod languages;
mod live;
mod route;
mod settings;

pub(crate) use route::create_session;
pub use settings::talk_configured;
pub(crate) use settings::{check_talk_credential, talk_table_global};
