//! The header's Debug dropdown on /host-auth: the backends a Debug click's session can take, and the one a new session takes
//! by default.
//!
//! The dropdown lists the entries the web pickers list. When the new-session default is a hidden entry, the dropdown lists
//! that entry too, so the page shows the backend the click takes and the page still renders.

use anyhow::Context;
use charliebot_core::config::CharlieBotConfig;
use serde_json::{Value, json};

/// The dropdown's entries as `{id, label}` objects, and the id of the entry a new session takes.
#[derive(Default)]
pub(crate) struct DebugBackends {
  pub(crate) entries: Vec<Value>,
  pub(crate) default: String,
}

/// The dropdown's choices for `cfg`: the picker's visible entries in config order, then the default when the picker hides it.
pub(crate) fn choices(cfg: &CharlieBotConfig) -> anyhow::Result<DebugBackends> {
  let default =
    cfg.backends.new_session_backend().context("backends.calls.new_session is unset")?;
  let mut entries = cfg.backends.picker_entries();
  if !entries.iter().any(|(id, _)| id == &default) {
    entries.push((default.clone(), hidden_label(cfg, &default)));
  }
  let entries = entries.into_iter().map(|(id, label)| json!({"id": id, "label": label})).collect();
  Ok(DebugBackends { entries, default })
}

/// The label of the hidden entry that the new-session default names. The config loader refuses a `backends.calls` target
/// that names neither a `backends.options` entry nor a `backends.pools` entry.
fn hidden_label(cfg: &CharlieBotConfig, id: &str) -> String {
  let backends = &cfg.backends;
  backends
    .options
    .iter()
    .find(|option| option.id == id)
    .map(|option| option.label.clone())
    .or_else(|| backends.pools.iter().find(|pool| pool.id == id).map(|pool| pool.label.clone()))
    .unwrap_or_else(|| {
      unreachable!("the config loader names an option or pool for backends.calls.new_session")
    })
}

#[cfg(test)]
mod tests {
  use std::fs;

  use charliebot_core::config::{CONFIG_FILENAME, ConfigSchema, load_config};
  use serde_json::json;

  use super::*;

  const VISIBLE_DEFAULT: &str = r#"backends:
  options:
    - {id: codex-a, label: Codex A, type: codex, model: m}
    - {id: codex-b, label: Codex B, type: codex, model: m}
  calls:
    new_session: codex-b
"#;

  const HIDDEN_DEFAULT: &str = r#"backends:
  options:
    - {id: codex-a, label: Codex A, type: codex, model: m}
    - {id: codex-hidden, label: Codex Hidden, type: codex, model: m, visible: false}
  calls:
    new_session: codex-hidden
"#;

  /// The config of a home written with `yaml`. The schema registers the codex backend type the entries name; the choices
  /// read only the entries and the default, so no backend option model runs here.
  fn config(yaml: &str) -> CharlieBotConfig {
    let dir = tempfile::tempdir().expect("a temporary home is available");
    fs::write(dir.path().join(CONFIG_FILENAME), yaml).expect("the config writes");
    let schema =
      ConfigSchema { sections: Vec::new(), legacy_keys: Vec::new(), backend_types: vec!["codex"] };
    load_config(dir.path(), &schema).expect("the config loads")
  }

  #[test]
  fn the_dropdown_lists_the_visible_entries_and_selects_the_default() {
    let choices = choices(&config(VISIBLE_DEFAULT)).expect("the choices build");
    assert_eq!(choices.default, "codex-b");
    assert_eq!(
      choices.entries,
      vec![
        json!({"id": "codex-a", "label": "Codex A"}),
        json!({"id": "codex-b", "label": "Codex B"})
      ]
    );
  }

  #[test]
  fn a_hidden_default_is_listed_after_the_visible_entries() {
    let choices =
      choices(&config(HIDDEN_DEFAULT)).expect("the choices build with a hidden default");
    assert_eq!(choices.default, "codex-hidden");
    assert_eq!(
      choices.entries,
      vec![
        json!({"id": "codex-a", "label": "Codex A"}),
        json!({"id": "codex-hidden", "label": "Codex Hidden"})
      ]
    );
  }
}
