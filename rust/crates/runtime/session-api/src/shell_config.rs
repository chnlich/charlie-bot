//! The config values the chat page's document renders, and their fingerprint.
//!
//! A config or credentials reload moves these values without a release. The page and the status answer take the model
//! tables from here, and the fingerprint tells the offline shell worker and an open page that the copy they hold is
//! behind. It covers the model tables, the access-key switch, the sessions root and every stable template global (a
//! global registered stable reads only the config and the credentials). It stores nothing.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use charliebot_core::config::CharlieBotConfig;
use charliebot_core::credentials::Credentials;
use charliebot_core::paths;
use charliebot_services::{FeatureContext, RuntimeHooks};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

/// The header that names the fingerprint a preload answer's server holds and a chat page's document renders.
pub const SHELL_CONFIG_HEADER: &str = "x-shell-config";

/// The fingerprint's hex length. It only tells one version of one server's config from another.
const FINGERPRINT_LENGTH: usize = 16;

pub struct ShellConfig {
  pub fingerprint: String,
  /// The model tables, keyed as the chat page's template context and `js/model-tables.js` read them.
  pub tables: Value,
  /// The document's other config values, keyed as the chat page's template context reads them: the access-key switch
  /// and the sessions root.
  pub document: Map<String, Value>,
}

struct Memo {
  config: Arc<CharlieBotConfig>,
  credentials: Arc<Credentials>,
  hooks: Arc<RuntimeHooks>,
  value: Arc<ShellConfig>,
}

static MEMO: Mutex<Option<Memo>> = Mutex::new(None);

/// The current shell config, built once per config and credentials version.
pub fn shell_config(features: &FeatureContext) -> Result<Arc<ShellConfig>, String> {
  let globals =
    features.services.templating.stable_globals(features).map_err(|error| error.to_string())?;
  let mut memo = MEMO.lock().expect("the shell config memo mutex is not poisoned");
  if let Some(held) = memo.as_ref().filter(|held| {
    Arc::ptr_eq(&held.config, &globals.config)
      && Arc::ptr_eq(&held.credentials, &globals.credentials)
      && Arc::ptr_eq(&held.hooks, &features.hooks)
  }) {
    return Ok(Arc::clone(&held.value));
  }
  let tables = model_tables(&globals.config, &features.hooks)?;
  let by_name: BTreeMap<_, _> = globals.values.iter().collect();
  let document = Map::from_iter([
    ("auth_enabled".to_string(), Value::Bool(globals.credentials.access_key().is_some())),
    ("sessions_root".to_string(), Value::String(paths::display(&globals.config.sessions_dir()))),
  ]);
  let mut rendered = json!({
    "tables": tables,
    "globals": serde_json::to_value(by_name).map_err(|error| error.to_string())?,
  });
  rendered
    .as_object_mut()
    .expect("the fingerprinted values are an object")
    .extend(document.clone());
  let value = Arc::new(ShellConfig { fingerprint: fingerprint(rendered), tables, document });
  *memo = Some(Memo {
    config: globals.config,
    credentials: globals.credentials,
    hooks: Arc::clone(&features.hooks),
    value: Arc::clone(&value),
  });
  Ok(value)
}

/// The current shell config when `held` names another fingerprint, for the status answer; `None` when the page holds
/// the current one or names none.
pub fn newer_than(
  features: &FeatureContext,
  held: Option<&str>,
) -> Result<Option<Arc<ShellConfig>>, String> {
  let Some(held) = held else { return Ok(None) };
  let current = shell_config(features)?;
  Ok((current.fingerprint != held).then_some(current))
}

/// The hash of `value` with every object's keys sorted, so a map's iteration order never moves it.
fn fingerprint(mut value: Value) -> String {
  value.sort_all_objects();
  let digest = Sha256::digest(value.to_string().as_bytes());
  let mut hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
  hex.truncate(FINGERPRINT_LENGTH);
  hex
}

fn model_tables(cfg: &CharlieBotConfig, hooks: &RuntimeHooks) -> Result<Value, String> {
  let backends = &cfg.backends;
  // Per configured backend type, whether manual compaction runs and the hint.
  let mut compact = Map::new();
  for option in &backends.options {
    let registration = hooks
      .backend_type_of(&option.backend_type)
      .ok_or_else(|| format!("backend type {:?} is not registered", option.backend_type))?;
    let traits = registration.traits;
    compact.insert(
      option.backend_type.clone(),
      json!({"manual": traits.manual_compact, "hint": traits.compact_hint}),
    );
  }
  Ok(json!({
    "backend_options": backends.options
      .iter()
      .map(|option| json!({"id": option.id, "label": option.label, "type": option.backend_type}))
      .collect::<Vec<_>>(),
    "backend_pools": backends.pools
      .iter()
      .map(|pool| json!({"id": pool.id, "label": pool.label}))
      .collect::<Vec<_>>(),
    "labels": backends.session_labels(),
    "picker_entries": backends
      .picker_entries()
      .into_iter()
      .map(|(id, label)| json!({"id": id, "label": label}))
      .collect::<Vec<_>>(),
    "default_backend_id": backends.new_session_backend(),
    "backend_compact": compact,
  }))
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::test_support::feature_context_with_config;

  fn config(label: &str, unrelated: &str) -> String {
    format!(
      "{unrelated}backends:\n  options:\n    - {{id: synthetic-a, label: {label}, type: synthetic, model: model-a, \
       billing: payg}}\n"
    )
  }

  #[test]
  fn the_fingerprint_moves_with_a_model_label_and_stays_through_an_unrelated_edit() {
    let (_home, handles) = feature_context_with_config(&config("Model A", ""));
    let features = &handles.features;
    let path = features.config.get().expect("the config").charliebot_home.join("config.yaml");
    let current = || shell_config(features).expect("the shell config builds");
    let first = current();

    std::fs::write(&path, config("Model A", "server:\n  port: 18001\n"))
      .expect("an unrelated edit");
    assert_eq!(features.config.get().expect("the config").server.port, 18001);
    assert_eq!(current().fingerprint, first.fingerprint);

    std::fs::write(&path, config("Model A renamed", "")).expect("a label edit");
    let renamed = current();
    assert_ne!(renamed.fingerprint, first.fingerprint);
    assert_eq!(renamed.tables["labels"]["synthetic-a"][""][0], "Model A renamed");
  }
}
