//! The file transcription behind `charliebot voice transcribe`: one audio file through the online backend.

use std::path::Path;

use charliebot_core::config::CharlieBotConfig;
use charliebot_core::config::source::name_config_file;
use charliebot_core::credentials::Credentials;

use crate::config::{VOICE_SECTION_KEY, VoiceSettings};
use crate::recording::{OnlineBackendFactory, RecordingError};
use crate::{decode, recording};

/// The transcript of one audio file, through `voice.default_backend` with the voice vocabulary and languages.
pub async fn transcribe_file(
  path: &Path,
  cfg: &CharlieBotConfig,
  credentials: &Credentials,
) -> Result<String, String> {
  let pcm = decode::load_pcm(path)?;
  let voice = cfg.section::<VoiceSettings>(VOICE_SECTION_KEY);
  let transcript = recording::transcribe_recording(
    &OnlineBackendFactory,
    &pcm,
    None,
    voice,
    credentials,
    &voice.vocabulary,
    &voice.languages,
  )
  .await
  .map_err(|error| match error {
    RecordingError::BackendSelection(message) => name_config_file(message, &cfg.config_file()),
    RecordingError::TranscriptionFailed(message) => message,
  })?;
  Ok(transcript.text)
}
