//! The talk's server half. `voice.talk.trial` names the live voice model, its endpoint and the credential that holds its
//! key, and the session that does the work. `trial` opens the page's socket to that model through the server's relay
//! (`live_relay`), so the key never reaches the browser; `facts` writes the page the front answers from, and `look` sends the session what is new in the others.

pub(crate) mod block;
mod facts;
mod gate;
pub(crate) mod judge;
mod live_relay;
pub(crate) mod look;
mod profile;
mod settings;
mod speaker;
pub(crate) mod trial;

pub(crate) use profile::ProfileKeeper;

pub(crate) use settings::judge_without_gate_notice;
pub(crate) use settings::{check_talk_credential, old_keys_notice, talk_trial_global, trial_of};
