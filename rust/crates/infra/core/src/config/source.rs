//! Which file holds a home's host configuration, and the one read of it: `config.star` when the home has one, else
//! `config.yaml`. Every program that reads the file directly goes through here.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Once, OnceLock};

use serde_yaml::Value;

use super::error::ConfigError;
use super::gate::{self, View};
use crate::home::charliebot_home_dir;
use crate::paths;

/// The YAML form of the host configuration.
pub const CONFIG_FILENAME: &str = "config.yaml";
/// The Starlark form of the host configuration. `charliebot-config-star` evaluates it and checks its value.
pub const CONFIG_STAR_FILENAME: &str = "config.star";

/// Evaluates the text of a `config.star` into its checked value: `charliebot_config_star::evaluate`.
pub type ConfigStarEvaluator = fn(&str, String) -> Result<serde_json::Value, String>;

static CONFIG_STAR_EVALUATOR: OnceLock<ConfigStarEvaluator> = OnceLock::new();

/// Gives this process the evaluator of `config.star`. A program that reads a configuration calls this first in `main`.
/// The evaluator comes from the caller so that this crate, and so most test binaries, link no Starlark. A later call
/// changes nothing.
pub fn set_config_star_evaluator(evaluate: ConfigStarEvaluator) {
  CONFIG_STAR_EVALUATOR.get_or_init(|| evaluate);
}

/// The configuration file in use by the profile home `home`. A `config.star` that cannot be examined counts as
/// present, so its read reports why and `config.yaml` never stands in for it. With both files, one warning per process
/// says that `config.yaml` is unused.
pub fn config_path(home: &Path) -> PathBuf {
  static UNUSED_YAML: Once = Once::new();
  let star = home.join(CONFIG_STAR_FILENAME);
  let yaml = home.join(CONFIG_FILENAME);
  if let Some(view) = gate::view(home) {
    // A held home moves between the two files only through the gate.
    if view.accepted.is_none() && (yaml.exists() || matches!(star.try_exists(), Ok(false))) {
      return yaml;
    }
  } else if matches!(star.try_exists(), Ok(false)) {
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

/// [`config_file_name`] of this process's profile home, for an error raised where no home is at hand.
pub fn host_config_file_name() -> &'static str {
  charliebot_home_dir().map_or(CONFIG_FILENAME, |home| config_file_name(&home))
}

/// A load error's `message` as a `config.star` home reads it: it states the file, and a text written for
/// `config.yaml` names `config.star`. A section parser and a cross-reference check see no path, so their reader adds it
/// here. The message of a YAML file stays as written.
pub fn name_config_file(message: String, config_path: &Path) -> String {
  if !is_star(config_path) {
    return message;
  }
  let message = message.replace(CONFIG_FILENAME, CONFIG_STAR_FILENAME);
  // A leading file name gives way to the path below.
  let message = message
    .strip_prefix(CONFIG_STAR_FILENAME)
    .and_then(|rest| rest.strip_prefix(": "))
    .unwrap_or(&message);
  let path_text = paths::display(config_path);
  if message.contains(&path_text) { message.to_string() } else { format!("{path_text}: {message}") }
}

/// The home whose `config.star` `path` names, when this process holds it.
pub(crate) fn held_view(path: &Path) -> Option<View> {
  if path.file_name().is_some_and(|name| name == CONFIG_STAR_FILENAME) {
    gate::view(path.parent()?)
  } else {
    None
  }
}

/// Whether `path` is a Starlark configuration file.
pub fn is_star(path: &Path) -> bool {
  path.extension().is_some_and(|extension| extension == "star")
}

/// The configuration document at `path` as YAML values: a `.star` file is evaluated and checked against
/// `config.proto`, and any other file is read as YAML. A missing file reads as `Null`.
pub fn read_config_document(path: &Path) -> Result<Value, ConfigError> {
  if !is_star(path) {
    return read_yaml_document(path);
  }
  if let Some(view) = held_view(path) {
    return view.accepted.map(|document| (*document).clone()).ok_or_else(|| {
      ConfigError(format!("{}: has not passed the startup check", paths::display(path)))
    });
  }
  match std::fs::read_to_string(path) {
    Ok(text) => evaluate_config_text(path, text),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(Value::Null),
    Err(error) => Err(ConfigError(format!("{}: {error}", paths::display(path)))),
  }
}

/// The value of the `config.star` text `text`, read from `path`.
pub fn evaluate_config_text(path: &Path, text: String) -> Result<Value, ConfigError> {
  let path_text = paths::display(path);
  let evaluate = CONFIG_STAR_EVALUATOR.get().ok_or_else(|| {
    ConfigError(format!(
      "{path_text}: this program cannot evaluate config.star: its main must first call \
       charliebot_core::config::source::set_config_star_evaluator(charliebot_config_star::evaluate)"
    ))
  })?;
  let value = evaluate(&path_text, text).map_err(ConfigError)?;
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
