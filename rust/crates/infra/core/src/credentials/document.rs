//! `credentials.yaml` as written: its shape, its values and which of them are 1Password references. The parts of
//! `credentials` that read the file share these definitions.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_yaml::{Mapping, Value};

use crate::config::{self, CREDENTIALS_FILENAME, ConfigError};
use crate::paths;

/// The text a redacted secret becomes. Every crate that replaces a secret before it reaches a log, a transcript or an
/// error message writes this marker.
pub const REDACTED: &str = "[redacted]";

/// The `charliebot` section that holds the access key.
pub(super) const CHARLIEBOT_SECTION: &str = "charliebot";

/// The `access_key` field of the `charliebot` section: the secret a client presents to the server, and the auth token
/// a backend presents to the server's proxy.
pub const ACCESS_KEY_FIELD: &str = "access_key";

/// The start of a text value that names a 1Password item.
pub const REFERENCE_PREFIX: &str = "op://";

/// The section and key of the token the server signs in to 1Password with. It is always the token itself.
pub(super) const ONEPASSWORD_SECTION: &str = "onepassword";
pub(super) const SERVICE_ACCOUNT_TOKEN_FIELD: &str = "service_account_token";

/// The key, under a credentials section, that holds the section's API key.
pub const API_KEY_FIELD: &str = "api_key";

/// The key, under a chat platform's credentials section, that holds the bot's own API token.
pub const BOT_TOKEN_FIELD: &str = "bot_token";

/// One credential value: text, an integer, or a flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialValue {
  Text(String),
  Integer(i64),
  Flag(bool),
}

impl CredentialValue {
  /// The truth value of a credential: `""`, `0` and `False` are unset.
  pub fn is_truthy(&self) -> bool {
    match self {
      CredentialValue::Text(text) => !text.is_empty(),
      CredentialValue::Integer(number) => *number != 0,
      CredentialValue::Flag(flag) => *flag,
    }
  }

  /// The value's text: text as is, an integer in decimal, a flag as `True` or `False`.
  pub fn value_str(&self) -> String {
    match self {
      CredentialValue::Text(text) => text.clone(),
      CredentialValue::Integer(number) => number.to_string(),
      CredentialValue::Flag(true) => "True".to_string(),
      CredentialValue::Flag(false) => "False".to_string(),
    }
  }
}

/// The file as written: references stay references.
pub(super) struct Document {
  pub(super) path: PathBuf,
  pub(super) sections: BTreeMap<String, BTreeMap<String, CredentialValue>>,
}

pub(super) fn reference_of(value: &CredentialValue) -> Option<&str> {
  match value {
    CredentialValue::Text(text) if text.starts_with(REFERENCE_PREFIX) => Some(text),
    _ => None,
  }
}

impl Document {
  pub(super) fn references(&self) -> BTreeSet<&str> {
    self.sections.values().flat_map(|keys| keys.values()).filter_map(reference_of).collect()
  }

  pub(super) fn token(&self) -> Option<String> {
    self
      .sections
      .get(ONEPASSWORD_SECTION)
      .and_then(|keys| keys.get(SERVICE_ACCOUNT_TOKEN_FIELD))
      .map(CredentialValue::value_str)
  }
}

/// Read `<home>/credentials.yaml` as written. A missing or empty file reads as no sections; a `null` value counts
/// as unset. Any other shape is an error naming `credentials.<section>[.<key>]` and the file.
pub(super) fn read_document(home: &Path) -> Result<Document, ConfigError> {
  let path = home.join(CREDENTIALS_FILENAME);
  let path_text = paths::display(&path);
  let document = match config::read_yaml_document(&path)? {
    Value::Null => Mapping::new(),
    Value::Mapping(mapping) => mapping,
    _ => {
      return Err(ConfigError(format!("credentials must be a mapping of sections: {path_text}")));
    }
  };
  let mut sections = BTreeMap::new();
  for (section, keys) in &document {
    let section_name = key_text(section);
    let Value::Mapping(keys) = keys else {
      return Err(ConfigError(format!(
        "credentials.{section_name} must be a mapping of keys: {path_text}"
      )));
    };
    let mut entry = BTreeMap::new();
    for (key, value) in keys {
      let key_name = key_text(key);
      let parsed = match value {
        Value::Null => continue,
        Value::String(text) => CredentialValue::Text(text.clone()),
        Value::Bool(flag) => CredentialValue::Flag(*flag),
        Value::Number(number) if number.is_i64() => {
          CredentialValue::Integer(number.as_i64().expect("is_i64 checked"))
        }
        _ => {
          return Err(ConfigError(format!(
            "credentials.{section_name}.{key_name} must be a string or integer: {path_text}"
          )));
        }
      };
      if section_name == ONEPASSWORD_SECTION
        && key_name == SERVICE_ACCOUNT_TOKEN_FIELD
        && reference_of(&parsed).is_some()
      {
        return Err(ConfigError(format!(
          "credentials.{section_name}.{key_name} must be the token itself, not an {REFERENCE_PREFIX} reference: \
           {path_text}"
        )));
      }
      entry.insert(key_name, parsed);
    }
    sections.insert(section_name, entry);
  }
  Ok(Document { path, sections })
}

/// A mapping key as its text form prints the value loaded for it.
fn key_text(key: &Value) -> String {
  match key {
    Value::String(text) => text.clone(),
    other => config::yaml_key_repr(other),
  }
}
