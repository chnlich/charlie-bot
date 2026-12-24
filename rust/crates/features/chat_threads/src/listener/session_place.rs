//! The places a session holds on one platform, read from its listener files. A session holds any number of them. A place
//! is a thread, or a whole channel, whose listener key names a channel and no thread.

use std::path::Path;

use anyhow::Context;
use charliebot_core::text_repr::one_line_text;
use charliebot_store::listener_files::{self, ListenerFile};
use serde_json::Value;

use crate::listener::place::split_key;
use crate::thread_base::ThreadPlatform;

/// One place a session holds: its listener file, and the origin its key names when the place is a thread.
#[derive(Clone, Debug)]
pub struct HeldPlace {
  pub key: String,
  pub file: ListenerFile,
  /// The thread origin the key names; None for a whole channel.
  pub origin: Option<Value>,
}

impl HeldPlace {
  /// The id of the thread this place is, or None for a whole channel.
  pub fn thread_id(&self, platform: &ThreadPlatform) -> Option<String> {
    self.origin.as_ref().and_then(|origin| (platform.listener.thread_of)(origin))
  }

  /// The channel id of a whole-channel place.
  pub fn channel_id(&self, platform: &ThreadPlatform) -> anyhow::Result<String> {
    let parts = split_key(&self.key, 2).with_context(|| {
      format!("the {} whole-channel listener key {} names no channel", platform.name, self.key)
    })?;
    Ok(parts[1].to_string())
  }

  /// The place's label on one line, so a platform's name text cannot open a second line or bracket.
  pub fn label_line(&self) -> String {
    one_line_text(&self.file.label)
  }
}

/// Every place `session_id` holds on the platform, by place key in name order.
pub fn places_of(
  home: &Path,
  platform: &ThreadPlatform,
  session_id: &str,
) -> anyhow::Result<Vec<HeldPlace>> {
  Ok(
    listener_files::listeners_of_session(home, platform.name, session_id)?
      .into_iter()
      .map(|(key, file)| {
        let origin = (platform.listener.origin_of_key)(&key);
        HeldPlace { key, file, origin }
      })
      .collect(),
  )
}

/// Whether a session other than `session_id` listens to the thread `origin` names, through the thread's own file.
pub fn held_by_another(
  home: &Path,
  platform: &ThreadPlatform,
  session_id: &str,
  origin: &Value,
) -> anyhow::Result<bool> {
  let Some(key) = (platform.listener.key_of)(origin) else { return Ok(false) };
  Ok(
    listener_files::read_listener(home, platform.name, &key)?
      .is_some_and(|file| file.session_id != session_id),
  )
}

/// The thread id of the stored summons origin when a call may mean it as well as a held place: no held place is that
/// thread and no other session listens to it.
pub fn open_summons(
  home: &Path,
  platform: &ThreadPlatform,
  session_id: &str,
  stored: Option<&Value>,
  places: &[HeldPlace],
) -> anyhow::Result<Option<String>> {
  let Some(origin) = stored else { return Ok(None) };
  let key = (platform.listener.key_of)(origin);
  if places.iter().any(|place| key.as_deref() == Some(place.key.as_str()))
    || held_by_another(home, platform, session_id, origin)?
  {
    return Ok(None);
  }
  Ok((platform.listener.thread_of)(origin))
}

/// Whether `session_id` listens to any place of the platform `name`, a thread or a whole channel.
pub fn listens_to_place(home: &Path, name: &str, session_id: &str) -> anyhow::Result<bool> {
  Ok(!listener_files::listeners_of_session(home, name, session_id)?.is_empty())
}
