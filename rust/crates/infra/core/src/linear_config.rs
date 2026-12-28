//! The `linear:` section of `config.yaml`: the Linear write language that the instance's host config sets.
//!
//! The section is absent on a default install, and an absent section applies no language check. The CLI resolves the
//! language of each `charliebot linear request` from this value and a subtree's `Linear-Language` directive.

use serde::{Deserialize, Deserializer, Serialize};

/// The `config.yaml` key of the `linear:` section.
pub const LINEAR_KEY: &str = "linear";

/// `linear:` section: the Linear write language of this instance.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LinearConfig {
  /// The language that Linear text of this instance follows. `en` makes `charliebot linear request` refuse a title,
  /// description or comment body with CJK characters, unless a subtree's `Linear-Language` directive overrides it.
  /// Absent, the CLI applies no language check; a present key must name a language.
  #[serde(default, deserialize_with = "present_language")]
  pub write_language: Option<LinearWriteLanguage>,
}

/// A language that the host config can require for Linear text. Its only value is `en`; a host that needs no language
/// restriction omits `write_language`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LinearWriteLanguage {
  En,
}

/// Reads a present `write_language` as a language. A null value names no language, so it fails the load; serde's
/// `Option` impl would read it as `None`, the same as an absent key.
fn present_language<'de, D>(deserializer: D) -> Result<Option<LinearWriteLanguage>, D::Error>
where
  D: Deserializer<'de>,
{
  LinearWriteLanguage::deserialize(deserializer).map(Some)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::config::{CharlieBotConfig, ConfigSchema, load_config};

  fn load(linear_yaml: &str) -> Result<CharlieBotConfig, String> {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join(crate::config::CONFIG_FILENAME), linear_yaml).unwrap();
    let schema =
      ConfigSchema { sections: Vec::new(), legacy_keys: Vec::new(), backend_types: Vec::new() };
    load_config(home.path(), &schema).map_err(|error| error.to_string())
  }

  #[test]
  fn an_absent_section_applies_no_language() {
    let cfg = load("").unwrap();
    assert_eq!(cfg.linear, LinearConfig::default());
    assert_eq!(cfg.linear.write_language, None);
  }

  #[test]
  fn english_is_the_only_accepted_write_language() {
    let cfg = load("linear:\n  write_language: en\n").unwrap();
    assert_eq!(cfg.linear.write_language, Some(LinearWriteLanguage::En));
  }

  #[test]
  fn an_unknown_write_language_fails_the_load_naming_the_key() {
    for value in ["fr", "zh", "English"] {
      let error = load(&format!("linear:\n  write_language: {value}\n")).unwrap_err();
      assert!(error.contains("linear.write_language"), "{error}");
    }
  }

  #[test]
  fn a_present_but_null_write_language_fails_the_load_naming_the_key() {
    for yaml in ["linear:\n  write_language:\n", "linear:\n  write_language: ~\n"] {
      let error = load(yaml).unwrap_err();
      assert!(error.contains("linear.write_language"), "{error}");
    }
  }
}
