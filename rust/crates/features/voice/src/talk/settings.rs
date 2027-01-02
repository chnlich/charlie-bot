//! What the server reads from the `voice.talk` block: the `trial` block, the startup check of its credential, the
//! template global that shows the Talk tab, and the line that names the keys of the block that nothing reads.

use charliebot_core::config::{CharlieBotConfig, VOICE_TALK_TRIAL_CREDENTIAL_PATH};
use charliebot_core::credentials::load_credentials_form;
use charliebot_services::{FeatureContext, RuntimeHooks};
use minijinja::Value;

use super::block::TrialSettings;
use crate::config::{VOICE_SECTION_KEY, VoiceSettings};

/// The startup check of the trial's credential: the named credential must be set in `credentials.yaml`, so a block
/// that names a missing key stops the start and names the field.
pub(crate) fn check_talk_credential(
  _registry: &RuntimeHooks,
  cfg: &CharlieBotConfig,
) -> Result<(), String> {
  let Some(TrialSettings { credential, judge, .. }) = trial_of(cfg) else { return Ok(()) };
  if judge.is_some_and(|judge| judge.enable_passenger_words) {
    let voice = cfg.section::<VoiceSettings>(VOICE_SECTION_KEY);
    voice.default_backend_id().and_then(|id| voice.backend(id)).map_err(|error| {
      format!(
        "voice.talk.trial.judge.enable_passenger_words needs the default voice backend: {error}"
      )
    })?;
  }
  // The form alone: a config check asks for no value.
  let credentials =
    load_credentials_form(&cfg.charliebot_home).map_err(|error| error.to_string())?;
  let set = credentials.is_configured(&credential.section, &credential.field);
  if !set {
    return Err(format!(
      "{VOICE_TALK_TRIAL_CREDENTIAL_PATH} names {}.{}, which is not set in {}",
      credential.section,
      credential.field,
      credentials.path.display()
    ));
  }
  Ok(())
}

/// One line that says the judge block does nothing, or `None` when it works or is absent.
pub(crate) fn judge_without_gate_notice(cfg: &CharlieBotConfig) -> Option<String> {
  let trial = trial_of(cfg)?;
  (trial.judge.is_some() && !trial.enable_speaker_gate).then(|| {
    format!(
      "{}: voice.talk.trial.judge is off: it needs voice.talk.trial.enable_speaker_gate",
      cfg.config_file_name()
    )
  })
}

/// One line that names the keys of `voice.talk` to remove, or `None` when the block holds `trial` alone.
pub(crate) fn old_keys_notice(cfg: &CharlieBotConfig) -> Option<String> {
  let talk = cfg.section::<VoiceSettings>(VOICE_SECTION_KEY).talk.as_ref()?;
  if talk.unread_keys.is_empty() {
    return None;
  }
  let keys: Vec<String> = talk.unread_keys.iter().map(|key| format!("voice.talk.{key}")).collect();
  let mut line = format!("{}: remove the unread keys {}", cfg.config_file_name(), keys.join(", "));
  if talk.trial.is_none() {
    line.push_str("; Talk needs voice.talk.trial with session, model, endpoint and credential");
  }
  Some(line)
}

/// The template global that carries the trial's session id to the page, or nothing without a `voice.talk.trial` block.
/// The Talk tab shows exactly when it is set.
pub(crate) fn talk_trial_global(features: &FeatureContext) -> Result<Value, String> {
  let cfg = features.config.get().map_err(|error| error.to_string())?;
  Ok(Value::from_serialize(trial_of(&cfg).map(|trial| trial.session)))
}

/// The `voice.talk.trial` block, or `None`.
pub(crate) fn trial_of(cfg: &CharlieBotConfig) -> Option<TrialSettings> {
  cfg.section::<VoiceSettings>(VOICE_SECTION_KEY).talk.as_ref().and_then(|talk| talk.trial.clone())
}
