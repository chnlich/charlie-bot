//! The talk page's server half. `voice.talk` names the live model, its endpoint and the credential that holds its key.
//! `POST /api/voice/talk` opens one live session for the page and answers with the session's id and its socket URL. On
//! the token path the answer also holds a token that works for that one session, and the page connects to the live
//! service with it. On the relay path (`voice.talk.use_relay`) the page connects to `/ws/talk/relay`, which holds the
//! key. Either way the key never reaches the browser.
//! `POST /api/voice/talk/speak` speaks a waiting message to the page with `voice.talk.speech_model`.
//! `POST /api/voice/talk/trial/look` sends the trial talk's back what is new in the other sessions (`look`).

pub(crate) mod block;
mod languages;
mod live;
mod live_create;
mod live_relay;
mod live_shared;
pub(crate) mod look;
mod route;
mod settings;
mod speak;
mod transcripts;
pub(crate) mod trial;

pub(crate) use live_relay::{RELAY_PATH, handler as relay_handler};
pub(crate) use route::create_session;
pub(crate) use settings::{
  check_talk_credential, talk_enabled_global, talk_session_global, talk_table_global,
  talk_trial_global, trial_of,
};
pub(crate) use speak::speak;
