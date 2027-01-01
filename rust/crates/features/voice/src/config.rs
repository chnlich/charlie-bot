use std::collections::BTreeMap;

use charliebot_core::config::{
  CREDENTIAL_KEY, ConfigSection, SectionModel, VOICE_BACKENDS_PATH, VOICE_DEFAULT_BACKEND_PATH,
};
use charliebot_core::credentials::Credentials;
use charliebot_core::text_repr;
use charliebot_services::FeatureContext;
use minijinja::Value;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::talk::block::{RawTalkSettings, TalkSettings};
use crate::transcription::{self, BackendEntry, CredentialRef};
use crate::transcription_session;

/// The `voice` section. Each `voice.backends` entry in it is complete and names a transcription protocol.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(try_from = "RawVoiceSettings")]
pub(crate) struct VoiceSettings {
  /// The id a request names none of; unset, such a request fails with the key named.
  pub(crate) default_backend: Option<String>,
  /// Words the recognizer should favor, such as names and product terms. Gemini receives them as its custom vocabulary,
  /// Muse as keywords, and `openai_realtime` as its transcription prompt. An empty list sends no words.
  pub(crate) vocabulary: Vec<String>,
  /// The transcript languages, by code: `zh` (Mandarin Chinese) and `en` (English). Any other code fails the section's
  /// parse, and the error names it with those codes. An empty list gives the service no language hint. `openai_realtime`
  /// sends a language only when exactly one code is listed: its transcription language takes one code.
  pub(crate) languages: Vec<String>,
  /// One entry per backend id, `gemini`, `muse` or `openai_realtime`; an entry's fields are described on
  /// [`BackendEntry`]. A backend with no entry gets no row in the voice menu, and a choice that names it fails at use
  /// with its `voice.backends` key named. An entry that lacks a field fails the section's parse, and the error names
  /// that field.
  pub(crate) backends: BTreeMap<String, BackendEntry>,
  /// The `voice.talk` block, or `None` when the config holds none.
  pub(crate) talk: Option<TalkSettings>,
}

/// The section as the file writes it. `try_from` checks it into `VoiceSettings`, so a loaded section is whole.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawVoiceSettings {
  /// The `voice.default_backend` key; its effect is on [`VoiceSettings::default_backend`].
  default_backend: Option<String>,
  /// The `voice.vocabulary` key; its effect is on [`VoiceSettings::vocabulary`].
  #[serde(default)]
  vocabulary: Vec<String>,
  /// The `voice.languages` key; its effect is on [`VoiceSettings::languages`].
  #[serde(default)]
  languages: Vec<String>,
  /// The `voice.backends` key; its effect is on [`VoiceSettings::backends`].
  #[serde(default)]
  backends: BTreeMap<String, RawBackendEntry>,
  /// The `voice.talk` key; its effect is on [`VoiceSettings::talk`].
  #[serde(default)]
  talk: Option<RawTalkSettings>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBackendEntry {
  /// The `voice.backends.<id>.label` key; its effect is on [`BackendEntry::label`].
  label: Option<String>,
  /// The `voice.backends.<id>.model` key; its effect is on [`BackendEntry::model`].
  model: Option<String>,
  /// The `voice.backends.<id>.endpoint` key; its effect is on [`BackendEntry::endpoint`].
  endpoint: Option<String>,
  /// The `voice.backends.<id>.credential` key; its effect is on [`BackendEntry::credential`].
  credential: Option<String>,
}

impl TryFrom<RawVoiceSettings> for VoiceSettings {
  type Error = String;

  fn try_from(raw: RawVoiceSettings) -> Result<Self, String> {
    if let Some(id) =
      raw.default_backend.as_deref().filter(|id| transcription::protocol_spec(id).is_none())
    {
      return Err(format!(
        "{VOICE_DEFAULT_BACKEND_PATH} {} is not a transcription backend; known: {}",
        text_repr::str_repr(id),
        transcription::known_ids()
      ));
    }
    if let Some(code) =
      raw.languages.iter().find(|code| transcription_session::language_spec(code).is_none())
    {
      return Err(format!(
        "voice.languages {} is not a transcription language; known: {}",
        text_repr::str_repr(code),
        transcription_session::known_language_codes()
      ));
    }
    let backends = raw
      .backends
      .into_iter()
      .map(|(id, entry)| backend_entry(&id, entry).map(|entry| (id, entry)))
      .collect::<Result<_, _>>()?;
    let talk = raw.talk.map(TalkSettings::try_from).transpose()?;
    Ok(Self {
      default_backend: raw.default_backend,
      vocabulary: raw.vocabulary,
      languages: raw.languages,
      backends,
      talk,
    })
  }
}

/// The entry a `voice.backends` key holds, once the key names a protocol and every field is set.
fn backend_entry(id: &str, raw: RawBackendEntry) -> Result<BackendEntry, String> {
  let protocol = transcription::protocol_spec(id).ok_or_else(|| {
    format!(
      "{VOICE_BACKENDS_PATH}.{id} is not a transcription backend; known: {}",
      transcription::known_ids()
    )
  })?;
  let required = |field: &str, value: Option<String>| {
    value.ok_or_else(|| format!("{VOICE_BACKENDS_PATH}.{id}.{field} is not set in config.yaml"))
  };
  let label = required("label", raw.label)?;
  let model = required("model", raw.model)?;
  let endpoint = required("endpoint", raw.endpoint)?;
  let credential = required(CREDENTIAL_KEY, raw.credential)?;
  let credential = CredentialRef::parse(&credential).ok_or_else(|| {
    format!(
      "{VOICE_BACKENDS_PATH}.{id}.credential must be section.field, got {}",
      text_repr::str_repr(&credential)
    )
  })?;
  Ok(BackendEntry { label, protocol, model, endpoint, credential })
}

impl VoiceSettings {
  /// The entry a backend id names. An id the config does not list fails with its key named.
  pub(crate) fn backend(&self, id: &str) -> Result<&BackendEntry, String> {
    self
      .backends
      .get(id)
      .ok_or_else(|| format!("{VOICE_BACKENDS_PATH}.{id} is not configured in config.yaml"))
  }

  /// The id a request names none of. Unset, the request fails with the key named.
  pub(crate) fn default_backend_id(&self) -> Result<&str, String> {
    self
      .default_backend
      .as_deref()
      .ok_or_else(|| format!("{VOICE_DEFAULT_BACKEND_PATH} is not set in config.yaml"))
  }

  /// One row per configured backend, in catalog order: the rows the chat page's voice menu reads. A protocol with no
  /// entry gives no row, so the menu lists only what this host configured. A row whose credential is missing keeps
  /// its reason.
  fn backend_rows(&self, credentials: &Credentials) -> serde_json::Value {
    serde_json::Value::Array(
      transcription::BACKENDS
        .iter()
        .filter_map(|spec| {
          let entry = self.backends.get(spec.id)?;
          Some(json!({
            "id": spec.id,
            "label": entry.label,
            "live_partials": spec.live_partials,
            "unavailable_reason": transcription::unavailable_reason(entry, credentials),
          }))
        })
        .collect(),
    )
  }
}

/// The `config.yaml` key of the voice section. Every reader of the section names it through this constant.
pub(crate) const VOICE_SECTION_KEY: &str = "voice";

pub(crate) fn section() -> ConfigSection {
  ConfigSection::of::<VoiceSettings>(&[])
}

impl SectionModel for VoiceSettings {
  const KEY: &'static str = VOICE_SECTION_KEY;
}

pub(crate) fn voice_backends(features: &FeatureContext) -> Result<Value, String> {
  let cfg = features.config.get().map_err(|error| error.to_string())?;
  let credentials = features.credentials.get().map_err(|error| error.to_string())?;
  Ok(Value::from_serialize(
    cfg.section::<VoiceSettings>(VOICE_SECTION_KEY).backend_rows(&credentials),
  ))
}

pub(crate) fn voice_default_backend(features: &FeatureContext) -> Result<Value, String> {
  let cfg = features.config.get().map_err(|error| error.to_string())?;
  Ok(Value::from_serialize(&cfg.section::<VoiceSettings>(VOICE_SECTION_KEY).default_backend))
}

pub(crate) fn voice_config_file_name(features: &FeatureContext) -> Result<Value, String> {
  let cfg = features.config.get().map_err(|error| error.to_string())?;
  Ok(Value::from(cfg.config_file_name()))
}

#[cfg(test)]
mod tests {
  use charliebot_services::RuntimeHooks;

  use super::*;

  const GEMINI_ENTRY: &str = "    label: Synthetic Gemini
    model: models/synthetic-live
    endpoint: wss://synthetic.invalid/gemini
    credential: gemini.api_key
";

  const MUSE_ENTRY: &str = "    label: Synthetic Muse
    model: synthetic-muse
    endpoint: wss://synthetic.invalid/muse
    credential: meta.model_api_key
";

  #[test]
  fn an_unset_backend_key_fails_the_load_and_names_the_key() {
    let without_model = GEMINI_ENTRY.replace("    model: models/synthetic-live\n", "");
    let error = serde_yaml::from_str::<VoiceSettings>(&format!(
      "default_backend: gemini\nbackends:\n  gemini:\n{without_model}"
    ))
    .expect_err("an entry without its model must fail the load");
    assert!(error.to_string().contains("voice.backends.gemini.model is not set"), "{error}");
  }

  #[test]
  fn a_backend_with_no_entry_fails_at_use_and_names_its_key() {
    let settings: VoiceSettings =
      serde_yaml::from_str("default_backend: muse\n").expect("the section parses");
    assert_eq!(
      settings.backend("muse").unwrap_err(),
      "voice.backends.muse is not configured in config.yaml"
    );
    assert_eq!(settings.default_backend_id(), Ok("muse"));
    let unset: VoiceSettings =
      serde_yaml::from_str("vocabulary: [Ada]\n").expect("the section parses");
    assert_eq!(
      unset.default_backend_id().unwrap_err(),
      "voice.default_backend is not set in config.yaml"
    );
  }

  #[test]
  fn default_backend_and_backend_keys_must_name_a_protocol() {
    let error = serde_yaml::from_str::<VoiceSettings>("default_backend: \"unknown\\\\backend\"\n")
      .expect_err("an unknown default must fail the load");
    assert!(
      error
        .to_string()
        .contains("voice.default_backend 'unknown\\\\backend' is not a transcription backend; known: gemini, muse, openai_realtime"),
      "{error}"
    );
    let error =
      serde_yaml::from_str::<VoiceSettings>(&format!("backends:\n  whisper:\n{GEMINI_ENTRY}"))
        .expect_err("an entry under an unknown key must fail the load");
    assert!(
      error.to_string().contains("voice.backends.whisper is not a transcription backend"),
      "{error}"
    );
  }

  /// The synthetic credentials: `gemini.api_key` is set, `meta.model_api_key` is not.
  fn synthetic_credentials() -> Credentials {
    let home = tempfile::tempdir().expect("create a synthetic credentials home");
    std::fs::write(home.path().join("credentials.yaml"), "gemini:\n  api_key: synthetic-key\n")
      .expect("write synthetic credentials");
    charliebot_core::credentials::load_credentials(home.path()).expect("load credentials")
  }

  #[test]
  fn backend_rows_list_exactly_the_configured_backends() {
    let both = format!("backends:\n  gemini:\n{GEMINI_ENTRY}  muse:\n{MUSE_ENTRY}");
    let settings: VoiceSettings = serde_yaml::from_str(&both).expect("both entries parse");
    let rows = settings.backend_rows(&synthetic_credentials());
    assert_eq!(rows.as_array().map(Vec::len), Some(2));
    assert_eq!(rows[0]["id"], "gemini");
    assert_eq!(rows[0]["label"], "Synthetic Gemini");
    assert_eq!(rows[0]["unavailable_reason"], serde_json::Value::Null);
    assert_eq!(rows[1]["id"], "muse");
    assert_eq!(rows[1]["label"], "Synthetic Muse");
  }

  #[test]
  fn backend_rows_are_empty_without_entries() {
    let settings: VoiceSettings =
      serde_yaml::from_str("default_backend: gemini\n").expect("the section parses");
    assert_eq!(settings.backend_rows(&synthetic_credentials()), json!([]));
  }

  #[test]
  fn a_configured_backend_without_its_credential_keeps_its_row_and_reason() {
    let muse_only: VoiceSettings =
      serde_yaml::from_str(&format!("backends:\n  muse:\n{MUSE_ENTRY}")).expect("one entry parses");
    let rows = muse_only.backend_rows(&synthetic_credentials());
    assert_eq!(rows.as_array().map(Vec::len), Some(1));
    assert_eq!(rows[0]["id"], "muse");
    assert_eq!(rows[0]["label"], "Synthetic Muse");
    assert_eq!(rows[0]["unavailable_reason"], "needs meta.model_api_key");
  }

  #[test]
  fn a_language_code_the_feature_does_not_map_fails_the_parse_and_names_the_codes() {
    let error = serde_yaml::from_str::<VoiceSettings>("languages: [fr]\n")
      .expect_err("a code outside the language catalog must fail the load");
    assert!(
      error
        .to_string()
        .contains("voice.languages 'fr' is not a transcription language; known: zh, en"),
      "{error}"
    );
  }

  #[test]
  fn the_mapped_language_lists_load() {
    for list in ["[zh, en]", "[zh]", "[]"] {
      serde_yaml::from_str::<VoiceSettings>(&format!("languages: {list}\n"))
        .unwrap_or_else(|error| panic!("languages {list} must load: {error}"));
    }
  }

  #[test]
  fn an_unmapped_language_fails_the_config_load_that_the_server_runs() {
    let home = tempfile::tempdir().expect("make a synthetic home");
    std::fs::write(home.path().join("config.yaml"), "voice:\n  languages: [fr]\n")
      .expect("write the synthetic config");
    let mut hooks = RuntimeHooks::new();
    hooks
      .install_package("features.voice", crate::entry::register_alone)
      .expect("register the voice section");
    let error = hooks.load_config(home.path()).expect_err("the load must fail on the code");
    assert!(
      error.to_string().contains("voice.languages 'fr' is not a transcription language"),
      "{error}"
    );
  }

  /// `value` as Starlark text: the JSON literals `true`, `false` and `null` are `True`, `False` and `None` there.
  fn starlark(value: &serde_json::Value) -> String {
    match value {
      serde_json::Value::Null => "None".to_string(),
      serde_json::Value::Bool(true) => "True".to_string(),
      serde_json::Value::Bool(false) => "False".to_string(),
      serde_json::Value::Number(number) => number.to_string(),
      serde_json::Value::String(text) => serde_json::to_string(text).expect("a string serializes"),
      serde_json::Value::Array(items) => {
        format!("[{}]", items.iter().map(starlark).collect::<Vec<_>>().join(", "))
      }
      serde_json::Value::Object(map) => format!(
        "{{{}}}",
        map
          .iter()
          .map(|(key, item)| {
            format!("{}: {}", serde_json::to_string(key).expect("a key serializes"), starlark(item))
          })
          .collect::<Vec<_>>()
          .join(", ")
      ),
    }
  }

  /// A `config.star` that sets every key the voice reader knows goes through the server's own load: the evaluation
  /// refuses a key `config.proto` lacks, so a field the reader takes and the schema does not names itself here.
  #[test]
  fn every_voice_key_the_reader_knows_passes_the_config_star_schema() {
    charliebot_core::config::source::set_config_star_evaluator(charliebot_config_star::evaluate);
    let voice: VoiceSettings = serde_yaml::from_str(
      "default_backend: gemini
languages: [en]
vocabulary: [Harbor]
backends:
  gemini:
    label: Synthetic Gemini
    model: models/synthetic-live
    endpoint: wss://synthetic.invalid/gemini
    credential: gemini.api_key
talk:
  trial:
    session: s-1
    model: m
    endpoint: wss://synthetic.invalid/live
    credential: gemini.api_key
    enable_speaker_gate: true
",
    )
    .expect("the voice section parses");
    let document =
      json!({ "voice": serde_json::to_value(&voice).expect("the section serializes") });
    let home = tempfile::tempdir().expect("make a synthetic home");
    std::fs::write(home.path().join("config.star"), starlark(&document))
      .expect("write the synthetic config.star");
    let mut hooks = RuntimeHooks::new();
    hooks
      .install_package("features.voice", crate::entry::register_alone)
      .expect("register the voice section");
    let cfg = hooks.load_config(home.path()).expect("the server's config load takes the file");
    assert!(
      crate::talk::trial_of(&cfg).expect("a trial is configured").enable_speaker_gate,
      "voice.talk.trial.enable_speaker_gate did not reach the trial settings"
    );
  }

  #[test]
  fn removed_engine_fields_are_unknown_voice_keys() {
    for field in ["engine", "model_id"] {
      let error = serde_yaml::from_str::<VoiceSettings>(&format!("{field}: synthetic\n"))
        .expect_err("the removed local-engine setting must fail config loading");
      assert!(error.to_string().contains("unknown field"), "{error}");
    }
  }
}
