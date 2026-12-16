//! The places a session holds, read from its listener files: whether it listens to any place of a platform, and the
//! channel it listens to as a whole. A whole-channel place's listener key names a channel and no thread.

use std::path::Path;

use anyhow::Context;
use charliebot_store::listener_files;

use crate::listener::place::split_key;
use crate::thread_base::ThreadPlatform;

/// Whether `session_id` listens to any place of the platform `name`, a thread or a whole channel.
pub fn listens_to_place(home: &Path, name: &str, session_id: &str) -> anyhow::Result<bool> {
  Ok(listener_files::listener_of_session(home, name, session_id)?.is_some())
}

/// The id of the channel `session_id` listens to as a whole on `platform`, or None when it holds no whole-channel
/// place of the platform.
pub fn whole_channel_id(
  home: &Path,
  platform: &ThreadPlatform,
  session_id: &str,
) -> anyhow::Result<Option<String>> {
  let Some((key, _)) = listener_files::listener_of_session(home, platform.name, session_id)? else {
    return Ok(None);
  };
  if (platform.listener.origin_of_key)(&key).is_some() {
    return Ok(None);
  }
  let parts = split_key(&key, 2).with_context(|| {
    format!("the {} whole-channel listener key {key} names no channel", platform.name)
  })?;
  Ok(Some(parts[1].to_string()))
}
