//! The in-process claim on a burst. Two runs in one server process never work on the same burst at once: the second run
//! skips the burst while the first holds it. The claim is the handler's only state outside the session log and the
//! config, and it lives only as long as the process.

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use super::super::ts::SlackTs;

type Key = (String, String, SlackTs);

fn claimed() -> &'static Mutex<HashSet<Key>> {
  static CLAIMED: OnceLock<Mutex<HashSet<Key>>> = OnceLock::new();
  CLAIMED.get_or_init(|| Mutex::new(HashSet::new()))
}

/// A burst that one run works on. The claim ends when it drops.
pub struct Claim {
  key: Key,
}

/// Claims the burst of `channel` in `session` whose key time is `at`, or returns None when a run in this process holds
/// it. The session is part of the key, so two sessions' bursts never block each other.
pub fn claim(session: &str, channel: &str, at: SlackTs) -> Option<Claim> {
  let key = (session.to_string(), channel.to_string(), at);
  let inserted = claimed().lock().expect("the claim set is not poisoned").insert(key.clone());
  inserted.then_some(Claim { key })
}

impl Drop for Claim {
  fn drop(&mut self) {
    claimed().lock().expect("the claim set is not poisoned").remove(&self.key);
  }
}
