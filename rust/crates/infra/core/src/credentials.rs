//! `credentials.yaml`: the profile's secrets, `section -> key -> scalar`.
//!
//! A text that starts with [`REFERENCE_PREFIX`] is a 1Password reference; every other value is the secret itself.
//! The server fetches referenced values ([`serve`]) and holds them in memory; a command gets them from the server
//! over a socket. A reference that cannot be read is [`Unreadable`], which is not the same as unset.

mod channel;
mod document;
mod onepassword;
mod store;

use std::collections::{BTreeMap, HashMap};
use std::fmt::{Display, Formatter};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde_yaml::Value;

use crate::config::{CREDENTIALS_FILENAME, ConfigError};
use crate::yaml_scalar::dump_scalar;
use crate::{fsutil, paths};

use channel::FetchError;
pub use channel::SOCKET_NAME;
pub use document::{
  ACCESS_KEY_FIELD, API_KEY_FIELD, BOT_TOKEN_FIELD, CredentialValue, REDACTED, REFERENCE_PREFIX,
};
use document::{CHARLIEBOT_SECTION, Document, read_document, reference_of};
pub use store::{SecretStore, generation, serve, serve_with};

/// Why a referenced value is not here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cause {
  /// `op` could not read it; the text is its reason.
  OnePassword(String),
  /// This process is a command and no server answers for the home.
  ServerNotRunning,
  /// The server's socket failed.
  Server(String),
}

/// A referenced entry without a value. Its text names the entry and the reference, never a value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unreadable {
  pub section: String,
  pub key: String,
  pub reference: String,
  pub cause: Cause,
}

impl Display for Unreadable {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
    let Unreadable { section, key, reference, cause } = self;
    write!(formatter, "credentials.{section}.{key}: ")?;
    match cause {
      Cause::OnePassword(reason) => {
        write!(formatter, "cannot read {reference} from 1Password: {reason}")
      }
      Cause::ServerNotRunning => {
        write!(formatter, "{reference} needs the CharlieBot server, which is not running")
      }
      Cause::Server(reason) => {
        write!(formatter, "cannot read {reference} from the CharlieBot server: {reason}")
      }
    }
  }
}

impl std::error::Error for Unreadable {}

impl From<Unreadable> for ConfigError {
  fn from(unreadable: Unreadable) -> ConfigError {
    ConfigError(unreadable.to_string())
  }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Entry {
  Raw(CredentialValue),
  Fetched { reference: String, value: CredentialValue },
  Unreadable(Unreadable),
}

impl Entry {
  fn value(&self) -> Result<&CredentialValue, &Unreadable> {
    match self {
      Entry::Raw(value) | Entry::Fetched { value, .. } => Ok(value),
      Entry::Unreadable(unreadable) => Err(unreadable),
    }
  }
}

/// One profile's loaded `credentials.yaml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Credentials {
  /// The file the sections were read from.
  pub path: PathBuf,
  sections: BTreeMap<String, BTreeMap<String, Entry>>,
}

impl Credentials {
  fn entry(&self, section: &str, key: &str) -> Option<&Entry> {
    self.sections.get(section).and_then(|keys| keys.get(key))
  }

  /// The value under `section`/`key`: `Ok(None)` when unset, an error when it is a reference without a value.
  pub fn get(&self, section: &str, key: &str) -> Result<Option<&CredentialValue>, Unreadable> {
    match self.entry(section, key).map(Entry::value) {
      None => Ok(None),
      Some(Ok(value)) => Ok(Some(value)),
      Some(Err(unreadable)) => Err(unreadable.clone()),
    }
  }

  /// Whether the file gives `section`/`key` a value to use: a truthy one, or a reference, readable or not yet.
  pub fn is_configured(&self, section: &str, key: &str) -> bool {
    match self.get(section, key) {
      Ok(value) => value.is_some_and(CredentialValue::is_truthy),
      Err(_) => true,
    }
  }

  /// Whether the file writes `section`/`key` as a 1Password reference. A writer refuses to replace such an entry.
  pub fn is_reference(&self, section: &str, key: &str) -> bool {
    matches!(self.entry(section, key), Some(Entry::Fetched { .. } | Entry::Unreadable(_)))
  }

  /// The `charliebot.access_key` credential, or `None` when it is unset or falsy. `None` means every access-key gate
  /// lets unauthenticated readers through, so a key that cannot be read is an error and never `None`.
  pub fn access_key(&self) -> Result<Option<String>, Unreadable> {
    Ok(
      self
        .get(CHARLIEBOT_SECTION, ACCESS_KEY_FIELD)?
        .filter(|value| value.is_truthy())
        .map(CredentialValue::value_str),
    )
  }

  /// Every readable text value with its section and key.
  pub fn text_entries(&self) -> impl Iterator<Item = (&str, &str, &str)> {
    self.sections.iter().flat_map(|(section, keys)| {
      keys.iter().filter_map(move |(key, entry)| match entry.value() {
        Ok(CredentialValue::Text(text)) => Some((section.as_str(), key.as_str(), text.as_str())),
        _ => None,
      })
    })
  }

  /// Every readable text value in the file, for a redaction that replaces each one wherever it appears. Flags and
  /// integers are not replaced, and an empty text is no value to replace.
  pub fn text_values(&self) -> impl Iterator<Item = &str> {
    self.text_entries().map(|(_, _, text)| text).filter(|text| !text.is_empty())
  }

  /// Every referenced entry that has no value.
  pub fn unreadable(&self) -> impl Iterator<Item = &Unreadable> {
    self.sections.values().flat_map(|keys| keys.values()).filter_map(|entry| entry.value().err())
  }

  /// The `charliebot.access_key` credential, or the error naming it and the file when it is unset. A falsy value such
  /// as `""` is set, so a caller that must authenticate refuses a missing key here and an empty one at its own gate.
  pub fn require_access_key(&self) -> Result<String, ConfigError> {
    self.require(CHARLIEBOT_SECTION, ACCESS_KEY_FIELD)
  }

  /// The value under `section`/`key` as text, or an error naming the key and the file
  /// when it is unset. A falsy value such as `""` or `False` is set.
  pub fn require(&self, section: &str, key: &str) -> Result<String, ConfigError> {
    self.get(section, key)?.map(CredentialValue::value_str).ok_or_else(|| {
      ConfigError(format!(
        "credentials.{section}.{key} is not set in {}",
        paths::display(&self.path)
      ))
    })
  }

  /// The non-empty `api_key` of `section`: the one section-to-key path for the backend factories. A missing
  /// section, a missing key and an empty value are three errors, each naming the item and the file. The key
  /// itself never enters the error text.
  pub fn require_api_key(&self, section: &str) -> Result<String, ConfigError> {
    let path = paths::display(&self.path);
    if !self.sections.contains_key(section) {
      return Err(ConfigError(format!("credentials.{section} is not set in {path}")));
    }
    let value = self.get(section, API_KEY_FIELD)?.ok_or_else(|| {
      ConfigError(format!("credentials.{section}.{API_KEY_FIELD} is not set in {path}"))
    })?;
    if !value.is_truthy() {
      return Err(ConfigError(format!("credentials.{section}.{API_KEY_FIELD} is empty in {path}")));
    }
    Ok(value.value_str())
  }
}

/// Pair each reference of `document` with what `value` gives for it.
fn resolve(document: Document, value: impl Fn(&str) -> Result<String, Cause>) -> Credentials {
  let sections = document
    .sections
    .into_iter()
    .map(|(section, keys)| {
      let keys = keys
        .into_iter()
        .map(|(key, written)| {
          let entry = match reference_of(&written).map(str::to_string) {
            None => Entry::Raw(written),
            Some(reference) => match value(&reference) {
              Ok(text) => Entry::Fetched { reference, value: CredentialValue::Text(text) },
              Err(cause) => Entry::Unreadable(Unreadable {
                section: section.clone(),
                key: key.clone(),
                reference,
                cause,
              }),
            },
          };
          (key, entry)
        })
        .collect();
      (section, keys)
    })
    .collect();
  Credentials { path: document.path, sections }
}

/// Load `<home>/credentials.yaml` with its values. A file with no reference is read and nothing else happens. A
/// reference takes the value this process holds when it serves the home, and otherwise the server's, over its socket.
/// A reference without a value is that entry's [`Unreadable`]; the other entries load as written.
pub fn load_credentials(home: &Path) -> Result<Credentials, ConfigError> {
  let document = read_document(home)?;
  if document.references().is_empty() {
    return Ok(resolve(document, |_| unreachable!("the file has no reference")));
  }
  if let Some(store) = store::served(home) {
    return Ok(resolve(document, |reference| store.value(reference).map_err(Cause::OnePassword)));
  }
  let (document, values) = from_server(home, document)?;
  Ok(resolve(document, |reference| match &values {
    Ok(values) => match values.get(reference) {
      Some(value) => value.clone().map_err(Cause::OnePassword),
      None => Err(Cause::Server("the file changed during the read; run it again".to_string())),
    },
    Err(cause) => Err(cause.clone()),
  }))
}

type ServerValues = Result<HashMap<String, Result<String, String>>, Cause>;

/// The server's values for `document`. A reply that misses a reference means the file changed after the read, so
/// both are read once more.
fn from_server(
  home: &Path,
  mut document: Document,
) -> Result<(Document, ServerValues), ConfigError> {
  let mut again = true;
  loop {
    let values = match channel::fetch(home) {
      Ok(reply) => reply.values,
      Err(FetchError::NotRunning) => return Ok((document, Err(Cause::ServerNotRunning))),
      Err(FetchError::Failed(reason)) => {
        return Ok((document, Err(Cause::Server(reason))));
      }
    };
    if again && document.references().iter().any(|reference| !values.contains_key(*reference)) {
      again = false;
      document = read_document(home)?;
      continue;
    }
    return Ok((document, Ok(values)));
  }
}

/// Load the file's form without any value: each reference is [`Unreadable`]. For a check of the file, which runs no
/// `op` and asks no server.
pub fn load_credentials_form(home: &Path) -> Result<Credentials, ConfigError> {
  let document = read_document(home)?;
  Ok(resolve(document, |_| Err(Cause::OnePassword("not fetched by a form check".to_string()))))
}

/// `charliebot.access_key`, running `op` here when it is a reference. The release switch needs the key while no
/// server runs, and a 1Password fault must show before it stops one.
pub fn access_key_without_server(home: &Path) -> Result<Option<String>, ConfigError> {
  access_key_read_with(home, Path::new("op"))
}

fn access_key_read_with(home: &Path, op: &Path) -> Result<Option<String>, ConfigError> {
  let document = read_document(home)?;
  let token = document.token();
  let written =
    document.sections.get(CHARLIEBOT_SECTION).and_then(|keys| keys.get(ACCESS_KEY_FIELD));
  let Some(reference) = written.and_then(reference_of) else {
    return Ok(written.filter(|value| value.is_truthy()).map(CredentialValue::value_str));
  };
  let value = onepassword::read_all(op, token.as_deref(), onepassword::OP_TIMEOUT, [reference])
    .remove(reference)
    .expect("every reference gets a result");
  value.map(Some).map_err(|reason| {
    ConfigError::from(Unreadable {
      section: CHARLIEBOT_SECTION.to_string(),
      key: ACCESS_KEY_FIELD.to_string(),
      reference: reference.to_string(),
      cause: Cause::OnePassword(reason),
    })
  })
}

/// Write `bytes` over `<home>/credentials.yaml` in one rename. The file keeps its original mode; a new file is `0600`.
pub fn write_credentials(home: &Path, bytes: &[u8]) -> Result<(), ConfigError> {
  let path = home.join(CREDENTIALS_FILENAME);
  let mode = std::fs::metadata(&path)
    .map(|metadata| metadata.permissions().mode() & 0o7777)
    .unwrap_or(0o600);
  fsutil::atomic_write_mode(&path, bytes, mode)
    .map_err(|error| ConfigError(format!("{}: {error}", paths::display(&path))))
}

/// The refusal of a write over a referenced entry: the value would replace the reference in the file.
pub fn reference_write_refusal(section: &str, key: &str) -> ConfigError {
  ConfigError(format!(
    "credentials.{section}.{key} is a 1Password reference, and this command writes that entry: \
     keep it a raw value"
  ))
}

/// The YAML text with `section`'s `key` value lines replaced by `values`, keeping every other byte:
/// a token refresh rewrites only the two value lines it changes.
pub fn with_credential_values(
  text: &str,
  section: &str,
  values: &[(&str, &str)],
) -> Result<String, ConfigError> {
  let written: Value = serde_yaml::from_str(text)
    .map_err(|_| ConfigError("credentials.yaml is not valid YAML".to_string()))?;
  for (key, _) in values {
    let current = written.get(section).and_then(|keys| keys.get(*key)).and_then(Value::as_str);
    if current.is_some_and(|current| current.starts_with(REFERENCE_PREFIX)) {
      return Err(reference_write_refusal(section, key));
    }
  }
  let mut lines: Vec<String> = text.split_inclusive('\n').map(str::to_string).collect();
  let Some(start) = section_start(&lines, section) else {
    return Err(ConfigError(format!("credentials.{section} is not set")));
  };
  let end = section_end(&lines, start);
  let mut missing: Vec<(&str, &str)> = Vec::new();
  for (key, value) in values {
    match (start + 1..end).find(|index| is_value_line(&lines[*index], key)) {
      Some(index) => {
        let body = trim_line_end(&lines[index]);
        let indent = &body[..body.len() - body.trim_start_matches([' ', '\t']).len()];
        let newline = &lines[index][body.len()..];
        lines[index] = format!("{indent}{key}: {}{newline}", dump_scalar(value, 0, false, None));
      }
      None => missing.push((key, value)),
    }
  }
  if !missing.is_empty() {
    let mut added: Vec<String> = Vec::new();
    if end == lines.len() && lines.last().is_some_and(|line| !line.ends_with('\n')) {
      added.push("\n".to_string());
    }
    for (key, value) in missing {
      added.push(format!("  {key}: {}\n", dump_scalar(value, 0, false, None)));
    }
    lines.splice(end..end, added);
  }
  Ok(lines.concat())
}

/// The index of the top-level `section:` line.
fn section_start(lines: &[String], section: &str) -> Option<usize> {
  lines.iter().position(|line| {
    let body = trim_line_end(line);
    if body.is_empty() || body.starts_with([' ', '\t', '#']) {
      return false;
    }
    match body.split_once(':') {
      Some((key, rest)) => {
        key == section && (rest.is_empty() || rest.starts_with([' ', '\t', '#']))
      }
      None => false,
    }
  })
}

/// The first top-level line after the section: the next section header or a top-level key.
fn section_end(lines: &[String], start: usize) -> usize {
  (start + 1..lines.len())
    .find(|index| {
      let body = trim_line_end(&lines[*index]);
      !body.is_empty() && !body.starts_with([' ', '\t', '#'])
    })
    .unwrap_or(lines.len())
}

/// Whether the line sets the indented `key` of its section.
fn is_value_line(line: &str, key: &str) -> bool {
  let body = trim_line_end(line);
  let trimmed = body.trim_start_matches([' ', '\t']);
  if !body.starts_with([' ', '\t']) {
    return false;
  }
  match trimmed.strip_prefix(key) {
    Some(rest) => {
      rest.starts_with(':') && (rest[1..].is_empty() || rest[1..].starts_with([' ', '\t', '#']))
    }
    None => false,
  }
}

fn trim_line_end(line: &str) -> &str {
  line.trim_end_matches(['\r', '\n'])
}

#[cfg(test)]
mod reference_tests;

#[cfg(test)]
mod tests {
  use super::*;
  use std::fs::Permissions;

  fn load(text: &str) -> Result<Credentials, ConfigError> {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join(CREDENTIALS_FILENAME), text).unwrap();
    load_credentials(home.path())
  }

  #[test]
  fn the_access_key_follows_truthiness() {
    assert_eq!(
      load("charliebot:\n  access_key: k-1\n").unwrap().access_key().unwrap(),
      Some("k-1".to_string())
    );
    assert_eq!(
      load("charliebot:\n  access_key: 42\n").unwrap().access_key().unwrap(),
      Some("42".to_string())
    );
    assert_eq!(load("charliebot:\n  access_key: \"\"\n").unwrap().access_key().unwrap(), None);
    assert_eq!(load("charliebot:\n  access_key: null\n").unwrap().access_key().unwrap(), None);
    assert_eq!(load("").unwrap().access_key().unwrap(), None);
  }

  #[test]
  fn require_access_key_names_the_credential_when_it_is_unset() {
    assert_eq!(
      load("charliebot:\n  access_key: k-1\n").unwrap().require_access_key().unwrap(),
      "k-1"
    );
    let credentials = load("").unwrap();
    let error = credentials.require_access_key().unwrap_err().to_string();
    assert!(error.contains("credentials.charliebot.access_key"), "{error}");
  }

  #[test]
  fn malformed_shapes_name_the_key() {
    let error = load("charliebot:\n  access_key: [1]\n").unwrap_err().to_string();
    assert!(
      error.starts_with("credentials.charliebot.access_key must be a string or integer: "),
      "{error}"
    );
    let error = load("charliebot: 3\n").unwrap_err().to_string();
    assert!(error.starts_with("credentials.charliebot must be a mapping of keys: "), "{error}");
    let error = load("- a\n").unwrap_err().to_string();
    assert!(error.starts_with("credentials must be a mapping of sections: "), "{error}");
  }

  #[test]
  fn require_names_a_missing_section_or_key_and_the_file() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join(CREDENTIALS_FILENAME), "upstream:\n  api_key: k\n").unwrap();
    let credentials = load_credentials(home.path()).unwrap();
    let path = home.path().join(CREDENTIALS_FILENAME).display().to_string();

    let error = credentials.require("missing", "api_key").unwrap_err().to_string();
    assert_eq!(error, format!("credentials.missing.api_key is not set in {path}"));
    let error = credentials.require("upstream", "token").unwrap_err().to_string();
    assert_eq!(error, format!("credentials.upstream.token is not set in {path}"));
    assert_eq!(credentials.require("upstream", "api_key").unwrap(), "k");
  }

  #[test]
  fn require_returns_a_non_string_value_as_str() {
    let credentials = load("upstream:\n  count: 42\n  flag: false\n  empty: \"\"\n").unwrap();
    assert_eq!(credentials.require("upstream", "count").unwrap(), "42");
    assert_eq!(credentials.require("upstream", "flag").unwrap(), "False");
    assert_eq!(credentials.require("upstream", "empty").unwrap(), "");
  }

  #[test]
  fn require_api_key_resolves_a_non_empty_key_and_refuses_the_rest() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
      home.path().join(CREDENTIALS_FILENAME),
      "upstream:\n  api_key: k-1\nempty:\n  api_key: \"\"\nflag:\n  api_key: false\n",
    )
    .unwrap();
    let credentials = load_credentials(home.path()).unwrap();
    let path = home.path().join(CREDENTIALS_FILENAME).display().to_string();

    assert_eq!(credentials.require_api_key("upstream").unwrap(), "k-1");
    let error = credentials.require_api_key("missing").unwrap_err().to_string();
    assert_eq!(error, format!("credentials.missing is not set in {path}"));
    let error = credentials.require_api_key("empty").unwrap_err().to_string();
    assert_eq!(error, format!("credentials.empty.api_key is empty in {path}"));
    let error = credentials.require_api_key("flag").unwrap_err().to_string();
    assert_eq!(error, format!("credentials.flag.api_key is empty in {path}"));
  }

  #[test]
  fn a_missing_file_loads_as_no_sections() {
    let home = tempfile::tempdir().unwrap();
    assert_eq!(load_credentials(home.path()).unwrap().access_key().unwrap(), None);
  }

  const TOKENS: &str = "# profile secrets\n\
       charliebot:\n  access_key: k\n\
       feishu:\n  app_id: a\n  app_secret: s\n  user_access_token: old-access\n  refresh_token: old-refresh\n\
       linear:\n  api_key: l\n";

  #[test]
  fn replacing_values_changes_only_those_two_lines() {
    let updated = with_credential_values(
      TOKENS,
      "feishu",
      &[("user_access_token", "new-access"), ("refresh_token", "new-refresh")],
    )
    .unwrap();

    assert_eq!(
      updated,
      TOKENS.replace("old-access", "new-access").replace("old-refresh", "new-refresh")
    );
    assert_eq!(updated.lines().count(), TOKENS.lines().count());
  }

  #[test]
  fn a_missing_value_line_is_added_inside_its_section() {
    let text = "feishu:\n  app_id: a\nlinear:\n  api_key: l\n";
    let updated =
      with_credential_values(text, "feishu", &[("user_access_token", "new-access")]).unwrap();
    assert_eq!(
      updated,
      "feishu:\n  app_id: a\n  user_access_token: new-access\nlinear:\n  api_key: l\n"
    );
  }

  #[test]
  fn a_replaced_value_on_the_last_line_keeps_its_missing_newline() {
    let text = "feishu:\n  user_access_token: old-access";
    let updated =
      with_credential_values(text, "feishu", &[("user_access_token", "new-access")]).unwrap();
    assert_eq!(updated, "feishu:\n  user_access_token: new-access");
  }

  #[test]
  fn values_that_plain_yaml_would_change_read_back_unchanged() {
    for value in ["two words", "123456", "yes"] {
      let home = tempfile::tempdir().unwrap();
      let updated = with_credential_values(TOKENS, "feishu", &[("refresh_token", value)]).unwrap();
      std::fs::write(home.path().join(CREDENTIALS_FILENAME), &updated).unwrap();
      assert_eq!(
        load_credentials(home.path()).unwrap().require("feishu", "refresh_token").unwrap(),
        value
      );
    }
  }

  #[test]
  fn writing_keeps_the_original_mode_and_leaves_no_temp_file() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join(CREDENTIALS_FILENAME);
    std::fs::write(&path, TOKENS).unwrap();
    std::fs::set_permissions(&path, Permissions::from_mode(0o640)).unwrap();

    write_credentials(home.path(), b"feishu:\n  user_access_token: new-access\n").unwrap();

    assert_eq!(
      std::fs::read_to_string(&path).unwrap(),
      "feishu:\n  user_access_token: new-access\n"
    );
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777, 0o640);
    let names: Vec<String> = std::fs::read_dir(home.path())
      .unwrap()
      .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
      .collect();
    assert_eq!(names, vec![CREDENTIALS_FILENAME.to_string()]);
  }
}
