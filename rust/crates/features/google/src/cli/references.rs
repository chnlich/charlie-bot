//! The accounts table's 1Password references: fetched values replace them in the values that calls send, an unreadable
//! one stops the call that needs it, and no write replaces one.

use std::path::Path;

use charliebot_cli_common::credentials::unreadable;
use charliebot_cli_common::exit::CliExit;
use charliebot_core::credentials::{
  Credentials, REFERENCE_PREFIX, Unreadable, load_credentials, reference_write_refusal,
};
use charliebot_core::oauth::{CLIENT_ID_FIELD, REFRESH_TOKEN_FIELD};
use serde_yaml::{Mapping, Value as Yaml};

/// The referenced values that cannot be read; the table still holds their references.
#[derive(Debug)]
pub(super) struct Unreadables(pub(super) Vec<Unreadable>);

impl Unreadables {
  /// Refuse the use of `section.key` when it is a reference without a value, which must never be sent as one.
  pub(super) fn readable(&self, section: &str, key: &str) -> Result<(), CliExit> {
    match self.0.iter().find(|entry| entry.section == section && entry.key == key) {
      Some(entry) => Err(unreadable(entry)),
      None => Ok(()),
    }
  }
}

/// The keys whose unreadable reference stops only the call that needs them.
const SECRET_FIELDS: [&str; 3] = [CLIENT_ID_FIELD, "client_secret", REFRESH_TOKEN_FIELD];

/// The credentials of the file at `path` when `text` holds a reference. A file with none needs no lookup.
pub(super) fn referenced_values(path: &Path, text: &str) -> Result<Option<Credentials>, CliExit> {
  if !text.contains(REFERENCE_PREFIX) {
    return Ok(None);
  }
  let home = path.parent().expect("a credentials path always names a parent directory");
  load_credentials(home).map(Some).map_err(|error| CliExit::error(error.to_string()))
}

/// Put each readable reference's value in place of the reference, and keep the unreadable ones.
pub(super) fn resolve_section(
  resolved: Option<&Credentials>,
  section: &str,
  values: &mut Mapping,
  missing: &mut Vec<Unreadable>,
) -> Result<(), CliExit> {
  let Some(resolved) = resolved else { return Ok(()) };
  for (key, value) in values.iter_mut() {
    let Some(key) = key.as_str() else { continue };
    if !resolved.is_reference(section, key) {
      continue;
    }
    match resolved.get(section, key) {
      Ok(Some(fetched)) => *value = Yaml::String(fetched.value_str()),
      Ok(None) => {}
      Err(error) if SECRET_FIELDS.contains(&key) => missing.push(error),
      Err(error) => return Err(unreadable(&error)),
    }
  }
  Ok(())
}

/// Refuse a write of `values` into `section` when one of their keys is written as a reference: the write would replace
/// it. It runs before the consent code is spent.
pub(super) fn refuse_written_references(
  document: &Mapping,
  section: &str,
  values: &[(&str, &str)],
) -> Result<(), CliExit> {
  for (key, _) in values {
    let written = document.get(section).and_then(|entries| entries.get(*key));
    if written.and_then(Yaml::as_str).is_some_and(|value| value.starts_with(REFERENCE_PREFIX)) {
      return Err(CliExit::error(reference_write_refusal(section, key).to_string()));
    }
  }
  Ok(())
}
