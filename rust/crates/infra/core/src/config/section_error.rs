//! Why a section of `config.yaml` is refused, and the typed parse of a section's raw YAML.

use serde::de::DeserializeOwned;
use serde_yaml::Value;

/// A refusal of one section. The reader that knows the section key names it through [`SectionError::at`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SectionError {
  /// The path inside the section, joined straight onto the section key: empty, `[0]...` or `.name...`.
  path: String,
  message: String,
}

impl SectionError {
  /// The refusal of the section `key`, naming the full path of the value at fault.
  pub fn at(&self, key: &str) -> String {
    format!("invalid config key {key}{}: {}", self.path, self.message)
  }
}

/// A rule's refusal of the section as a whole; its message names any row or field itself.
impl From<String> for SectionError {
  fn from(message: String) -> SectionError {
    SectionError { path: String::new(), message }
  }
}

/// Deserialize a section's raw YAML; a failure keeps the path inside the section.
pub fn parse_section_value<T: DeserializeOwned>(value: Value) -> Result<T, SectionError> {
  serde_path_to_error::deserialize(value).map_err(|error| {
    let location = error.path().to_string();
    let path = match location.as_str() {
      "." => String::new(),
      indexed if indexed.starts_with('[') => location,
      nested => format!(".{nested}"),
    };
    SectionError { path, message: error.into_inner().to_string() }
  })
}

#[cfg(test)]
mod tests {
  use serde::{Deserialize, Serialize};

  use crate::config::{ConfigSection, SectionModel};
  use crate::config_section::load_section;

  #[derive(Deserialize, Serialize)]
  struct Probe {
    #[serde(default)]
    rows: Vec<Row>,
  }

  #[derive(Deserialize, Serialize)]
  #[serde(deny_unknown_fields)]
  struct Row {
    command: Vec<String>,
  }

  impl SectionModel for Probe {
    const KEY: &'static str = "probe";
  }

  #[test]
  fn a_section_refusal_names_the_path_inside_it_and_its_key_once() {
    let section = ConfigSection::of::<Probe>(&[]);
    for (yaml, key) in [
      ("probe:\n  rows:\n    - {command: [a, 20]}\n", "probe.rows[0].command[1]: invalid type"),
      ("probe:\n  rows:\n    - {command: [], bogus: 1}\n", "probe.rows[0].bogus: unknown field"),
      ("probe: 20\n", "probe: invalid type"),
    ] {
      let home = tempfile::tempdir().unwrap();
      std::fs::write(home.path().join("config.yaml"), yaml).unwrap();
      let Err(error) = load_section(home.path(), &section) else {
        panic!("{yaml} must be refused")
      };
      let error = error.to_string();
      assert!(error.contains(&format!("invalid config key {key}")), "{error}");
      assert_eq!(error.matches("probe").count(), 1, "{error}");
    }
  }
}
