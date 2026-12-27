//! The `voice.talk` block: the live voice model the talk page opens, the endpoint it is opened under, the credential
//! that names its key, the default main session the page opens and sends to, and the speech model. A block that lacks
//! `model`, `endpoint` or `credential`, or names no https endpoint, fails the section's parse, and so does an empty
//! `session` or `speech_model`. A block whose credential is absent fails the startup check.

use charliebot_core::config::{
  CharlieBotConfig, VOICE_TALK_CREDENTIAL_PATH, VOICE_TALK_TRIAL_CREDENTIAL_PATH,
};
use charliebot_core::credentials::load_credentials;
use charliebot_services::{FeatureContext, RuntimeHooks};
use minijinja::Value;

use super::block::TrialSettings;
use super::languages;
use crate::config::{VOICE_SECTION_KEY, VoiceSettings};

/// Whether the config gives the talk page its default session (`voice.talk.session`) and the model that speaks a
/// waiting message back (`voice.talk.speech_model`). The Talk tab shows only with both, so no page
/// is offered that cannot read a message back; a `voice.talk` block without them still serves `POST /api/voice/talk`.
fn talk_configured(cfg: &CharlieBotConfig) -> bool {
  cfg
    .section::<VoiceSettings>(VOICE_SECTION_KEY)
    .talk
    .as_ref()
    .is_some_and(|talk| talk.session.is_some() && talk.speech_model.is_some())
}

/// The template global that shows the Talk tab.
pub(crate) fn talk_enabled_global(features: &FeatureContext) -> Result<Value, String> {
  let cfg = features.config.get().map_err(|error| error.to_string())?;
  Ok(Value::from(talk_configured(&cfg)))
}

/// The template global that carries the talk page's words to its document: the parts of the set that `voice.languages`
/// picks which the page uses. The model's rules stay on the server.
pub(crate) fn talk_table_global(features: &FeatureContext) -> Result<Value, String> {
  let cfg = features.config.get().map_err(|error| error.to_string())?;
  let settings = cfg.section::<VoiceSettings>(VOICE_SECTION_KEY);
  Ok(Value::from_serialize(languages::page_table(&settings.languages)))
}

/// The template global that carries the configured default session's id to the page: `voice.talk.session`. The Talk
/// tab shows only when it is set, so inside its gate it is always the id.
pub(crate) fn talk_session_global(features: &FeatureContext) -> Result<Value, String> {
  let cfg = features.config.get().map_err(|error| error.to_string())?;
  let settings = cfg.section::<VoiceSettings>(VOICE_SECTION_KEY);
  Ok(Value::from_serialize(settings.talk.as_ref().and_then(|talk| talk.session.as_deref())))
}

/// The startup check of the `voice.talk` credential: the named credential must be set in `credentials.yaml`, so a block
/// that names a missing key stops the start and names the field.
pub(crate) fn check_talk_credential(
  _registry: &RuntimeHooks,
  cfg: &CharlieBotConfig,
) -> Result<(), String> {
  let Some(talk) = &cfg.section::<VoiceSettings>(VOICE_SECTION_KEY).talk else {
    return Ok(());
  };
  let credentials = load_credentials(&cfg.charliebot_home).map_err(|error| error.to_string())?;
  let named = [
    (VOICE_TALK_CREDENTIAL_PATH, Some(&talk.credential)),
    (VOICE_TALK_TRIAL_CREDENTIAL_PATH, talk.trial.as_ref().map(|trial| &trial.credential)),
  ];
  for (key, credential) in named {
    let Some(credential) = credential else { continue };
    let set = credentials
      .get(&credential.section, &credential.field)
      .is_some_and(|value| value.is_truthy());
    if !set {
      return Err(format!(
        "{key} names {}.{}, which is not set in {}",
        credential.section,
        credential.field,
        credentials.path.display()
      ));
    }
  }
  Ok(())
}

/// The template global that carries the trial's session id to the page, or nothing without a `voice.talk.trial` block.
pub(crate) fn talk_trial_global(features: &FeatureContext) -> Result<Value, String> {
  let cfg = features.config.get().map_err(|error| error.to_string())?;
  Ok(Value::from_serialize(trial_of(&cfg).map(|trial| trial.session.clone())))
}

/// The `voice.talk.trial` block, or `None`.
pub(crate) fn trial_of(cfg: &CharlieBotConfig) -> Option<TrialSettings> {
  cfg.section::<VoiceSettings>(VOICE_SECTION_KEY).talk.as_ref().and_then(|talk| talk.trial.clone())
}

#[cfg(test)]
mod tests {
  use tempfile::TempDir;

  use super::*;
  use crate::talk::block::{RawTalkSettings, TalkSettings};

  const WHOLE: &str = "model: synthetic-live\nendpoint: https://synthetic.invalid/v1beta\ncredential: gemini.api_key\n";

  fn parse(block: &str) -> Result<TalkSettings, String> {
    let raw: RawTalkSettings = serde_yaml::from_str(block).map_err(|error| error.to_string())?;
    TalkSettings::try_from(raw)
  }

  #[test]
  fn a_whole_block_parses_with_its_credential_reference() {
    let talk = parse(WHOLE).expect("a whole block parses");
    assert_eq!(talk.model, "synthetic-live");
    assert_eq!(talk.endpoint, "https://synthetic.invalid/v1beta");
    assert_eq!(talk.credential.section, "gemini");
    assert_eq!(talk.credential.field, "api_key");
    assert!(talk.session.is_none());
    assert!(talk.speech_model.is_none());
  }

  #[test]
  fn the_optional_names_parse_and_an_empty_one_fails_naming_the_field() {
    let talk = parse(&format!("{WHOLE}session: session-1\nspeech_model: synthetic-speech\n"))
      .expect("both names parse");
    assert_eq!(talk.session.as_deref(), Some("session-1"));
    assert_eq!(talk.speech_model.as_deref(), Some("synthetic-speech"));
    for field in ["session", "speech_model"] {
      for empty in [" \"\"", " \"   \"", ""] {
        let error =
          parse(&format!("{WHOLE}{field}:{empty}\n")).expect_err("an empty name must fail");
        assert!(error.contains(&format!("voice.talk.{field}")), "{error} for {empty:?}");
      }
    }
  }

  #[test]
  fn a_block_missing_a_field_names_that_field() {
    for field in ["model", "endpoint", "credential"] {
      let without: String = WHOLE
        .lines()
        .filter(|line| !line.starts_with(field))
        .map(|line| format!("{line}\n"))
        .collect();
      let error = parse(&without).expect_err("a block missing a field must fail");
      assert_eq!(error, format!("voice.talk.{field} is not set in config.yaml"));
    }
  }

  #[test]
  fn an_endpoint_that_is_not_https_fails_the_parse() {
    let error = parse(&WHOLE.replace("https://", "http://")).expect_err("plain http must fail");
    assert!(error.starts_with("voice.talk.endpoint must be an https:// URL"), "{error}");
  }

  #[test]
  fn a_credential_without_a_section_fails_the_parse() {
    let error = parse(&WHOLE.replace("gemini.api_key", "gemini")).expect_err("no field must fail");
    assert!(error.starts_with("voice.talk.credential must be section.field"), "{error}");
  }

  #[test]
  fn an_unknown_talk_field_fails_the_parse() {
    let error = parse(&format!("{WHOLE}voice: x\n")).expect_err("an unknown field must fail");
    assert!(error.contains("unknown field"), "{error}");
  }

  #[test]
  fn the_section_parse_carries_the_block_and_keeps_hosts_without_it_whole() {
    let with: VoiceSettings =
      serde_yaml::from_str(&format!("talk:\n  {}", WHOLE.replace('\n', "\n  ")))
        .expect("the section parses");
    assert!(with.talk.is_some());
    let without: VoiceSettings =
      serde_yaml::from_str("languages: [en]\n").expect("the section parses");
    assert!(without.talk.is_none());
  }

  /// A synthetic home whose `config.yaml` holds `config` and whose `credentials.yaml` holds `credentials`, loaded.
  fn loaded_home(config: &str, credentials: &str) -> (TempDir, RuntimeHooks, CharlieBotConfig) {
    let home = tempfile::tempdir().expect("make a synthetic home");
    std::fs::write(home.path().join("config.yaml"), config).expect("write the synthetic config");
    std::fs::write(home.path().join("credentials.yaml"), credentials)
      .expect("write the synthetic credentials");
    let mut hooks = RuntimeHooks::new();
    hooks
      .install_package("features.voice", crate::entry::register_alone)
      .expect("register the voice package");
    let cfg = hooks.load_config(home.path()).expect("the synthetic config loads");
    (home, hooks, cfg)
  }

  const TALK_CONFIG: &str = "voice:\n  talk:\n    model: synthetic-live\n    endpoint: https://synthetic.invalid/v1beta\n    credential: gemini.api_key\n    session: session-1\n    speech_model: synthetic-speech\n";

  #[test]
  fn a_talk_block_whose_credential_is_absent_fails_the_startup_check_and_names_it() {
    let (_home, hooks, cfg) = loaded_home(TALK_CONFIG, "meta:\n  other: synthetic\n");
    let error =
      check_talk_credential(&hooks, &cfg).expect_err("the absent credential must fail the check");
    assert!(
      error.starts_with("voice.talk.credential names gemini.api_key, which is not set in"),
      "{error}"
    );
  }

  #[test]
  fn a_talk_block_whose_credential_is_set_passes_the_startup_check() {
    let (_home, hooks, cfg) = loaded_home(TALK_CONFIG, "gemini:\n  api_key: synthetic-key\n");
    check_talk_credential(&hooks, &cfg).expect("a set credential passes");
    assert!(talk_configured(&cfg));
  }

  #[test]
  fn a_host_without_the_talk_block_passes_the_startup_check_and_shows_no_talk() {
    let (_home, hooks, cfg) = loaded_home("voice:\n  languages: [en]\n", "");
    check_talk_credential(&hooks, &cfg).expect("no block needs no credential");
    assert!(!talk_configured(&cfg));
  }

  #[test]
  fn the_talk_gate_is_on_only_with_a_default_session_and_a_speech_model() {
    for line in ["    session: session-1\n", "    speech_model: synthetic-speech\n"] {
      let without = TALK_CONFIG.replace(line, "");
      let (_home, _hooks, cfg) = loaded_home(&without, "gemini:\n  api_key: synthetic-key\n");
      assert!(!talk_configured(&cfg), "{line}");
    }
    let (_home, _hooks, cfg) = loaded_home(TALK_CONFIG, "gemini:\n  api_key: synthetic-key\n");
    assert!(talk_configured(&cfg));
  }
}
