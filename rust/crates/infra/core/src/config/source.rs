//! Which file holds a home's host configuration, and the one read of it: `config.star` when the home has one, else
//! `config.yaml`. Every program that reads the file directly goes through here.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Once;

use serde_yaml::Value;

use super::error::ConfigError;
use crate::paths;

/// The YAML form of the host configuration.
pub const CONFIG_FILENAME: &str = "config.yaml";
/// The Starlark form of the host configuration. `charliebot-config-star` evaluates it and checks its value.
pub const CONFIG_STAR_FILENAME: &str = "config.star";

/// The configuration file in use by the profile home `home`. A `config.star` that cannot be examined counts as
/// present, so its read reports why and `config.yaml` never stands in for it. With both files, one warning per process
/// says that `config.yaml` is unused.
pub fn config_path(home: &Path) -> PathBuf {
  static UNUSED_YAML: Once = Once::new();
  let star = home.join(CONFIG_STAR_FILENAME);
  let yaml = home.join(CONFIG_FILENAME);
  if matches!(star.try_exists(), Ok(false)) {
    return yaml;
  }
  if yaml.exists() {
    UNUSED_YAML.call_once(|| {
      tracing::warn!(
        "{} is unused: {} is the configuration",
        paths::display(&yaml),
        paths::display(&star)
      );
    });
  }
  star
}

/// The name of the file in use by `home`, for a message that tells a person which file to edit.
pub fn config_file_name(home: &Path) -> &'static str {
  if is_star(&config_path(home)) { CONFIG_STAR_FILENAME } else { CONFIG_FILENAME }
}

/// A load error's `message` as a `config.star` home reads it: it states the file, and a text written for
/// `config.yaml` names `config.star`. A section parser and a cross-reference check see no path, so their reader adds it
/// here. The message of a YAML file stays as written.
pub fn name_config_file(message: String, config_path: &Path) -> String {
  if !is_star(config_path) {
    return message;
  }
  // A leading `config.yaml: ` gives way to the path below.
  let message = message
    .strip_prefix("config.yaml: ")
    .unwrap_or(&message)
    .replace(CONFIG_FILENAME, CONFIG_STAR_FILENAME);
  let path_text = paths::display(config_path);
  if message.contains(&path_text) { message } else { format!("{path_text}: {message}") }
}

/// Whether `path` is a Starlark configuration file, which [`evaluate_config_text`] reads.
pub fn is_star(path: &Path) -> bool {
  path.extension().is_some_and(|extension| extension == "star")
}

/// The configuration document at `path` as YAML values: a `.star` file is evaluated and checked against
/// `config.proto`, and any other file is read as YAML. A missing file reads as `Null`.
pub fn read_config_document(path: &Path) -> Result<Value, ConfigError> {
  if !is_star(path) {
    return read_yaml_document(path);
  }
  match std::fs::read_to_string(path) {
    Ok(text) => evaluate_config_text(path, text),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(Value::Null),
    Err(error) => Err(ConfigError(format!("{}: {error}", paths::display(path)))),
  }
}

/// The value of the `config.star` text `text`, read from `path`, for a reader that reads the file itself.
pub fn evaluate_config_text(path: &Path, text: String) -> Result<Value, ConfigError> {
  let path_text = paths::display(path);
  let value = charliebot_config_star::evaluate(&path_text, text).map_err(ConfigError)?;
  serde_yaml::to_value(value).map_err(|error| ConfigError(format!("{path_text}: {error}")))
}

/// The YAML document at `path`; a missing or empty file reads as `Null`.
pub fn read_yaml_document(path: &Path) -> Result<Value, ConfigError> {
  let path_text = paths::display(path);
  let text = match std::fs::read_to_string(path) {
    Ok(text) => text,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Value::Null),
    Err(error) => return Err(ConfigError(format!("{path_text}: {error}"))),
  };
  serde_yaml::from_str(&text).map_err(|error| ConfigError(format!("{path_text}: {error}")))
}
