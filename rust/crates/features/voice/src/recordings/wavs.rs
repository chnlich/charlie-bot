//! The stored recordings' WAVs with the day and microphone of each, for the speaker gate's profile (`talk/profile.rs`).

use std::io::{self, ErrorKind};
use std::path::PathBuf;

use charliebot_core::config::CharlieBotConfig;
use serde_json::Map;

use super::{newest_stems, read_parts, recorded_at, with_kind};

/// A stored recording's WAV.
pub(crate) struct RecordedWav {
  pub(crate) path: PathBuf,
  /// The day of its stamp.
  pub(crate) day: String,
  /// The input device the browser named.
  pub(crate) microphone: Option<String>,
}

/// The newest `limit` recordings that hold audio, newest first.
pub(crate) fn recorded_wavs(cfg: &CharlieBotConfig, limit: usize) -> io::Result<Vec<RecordedWav>> {
  let sessions_dir = cfg.sessions_dir();
  let mut wavs = Vec::new();
  for (stamp, session_id, stem) in newest_stems(cfg)? {
    if wavs.len() == limit {
      break;
    }
    let stem_path = charliebot_store::layout::voice_dir(&sessions_dir.join(session_id)).join(stem);
    let path = with_kind(&stem_path, "wav");
    if !path.try_exists()? {
      continue;
    }
    let parts = match read_parts(&stem_path) {
      Ok(parts) => parts,
      Err(error) if error.kind() == ErrorKind::NotFound => Map::new(),
      Err(error) => return Err(error),
    };
    let microphone = parts
      .get("audio")
      .and_then(|audio| audio["devices"]["input_device"].as_str())
      .filter(|name| !name.is_empty())
      .map(str::to_string);
    wavs.push(RecordedWav {
      path,
      day: recorded_at(&stamp).chars().take(10).collect(),
      microphone,
    });
  }
  Ok(wavs)
}
