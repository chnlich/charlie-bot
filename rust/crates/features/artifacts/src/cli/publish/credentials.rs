//! Refuses to publish a file that carries this host's credentials.
//!
//! A secret value is one that `charliebot_core::secret_mask` masks: its key name marks a secret and it has 16
//! characters or more. A token of a well-known shape is refused the same way. Other entries (folder and client
//! ids, model names, descriptions) and shorter values are ordinary text that a clean page can hold.

use std::fs;
use std::path::Path;
use std::sync::LazyLock;

use charliebot_cli_common::exit::CliExit;
use charliebot_core::config::{CREDENTIALS_DIR_NAME, CREDENTIALS_FILENAME};
use charliebot_core::paths::realpath;
use charliebot_core::secret_mask::SecretMask;
use regex::bytes::Regex;

static PRIVATE_KEY: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r"-----BEGIN (?:[A-Za-z0-9_-]+ )*PRIVATE KEY-----").unwrap());

pub(super) fn check(home: &Path, artifact: &Path, resolved: &Path) -> Result<(), CliExit> {
  let mask = SecretMask::load(home).map_err(|error| {
    let artifact = artifact.display();
    CliExit::error(format!(
      "cannot publish {artifact}: a secrets file is unreadable or malformed: {error}"
    ))
  })?;
  if let Some(entry) = mask.uncovered().first() {
    return Err(CliExit::error(format!(
      "cannot publish {}: its value is unknown, so the file cannot be checked for it: {entry}",
      artifact.display()
    )));
  }
  let name = artifact.to_string_lossy();
  let refuse = |reason: &str| {
    let message = format!("cannot publish {name}: {reason}");
    CliExit::error(mask.mask_str(&message).unwrap_or(message))
  };
  if resolved == realpath(&home.join(CREDENTIALS_FILENAME))
    || resolved.starts_with(realpath(&home.join(CREDENTIALS_DIR_NAME)))
  {
    return Err(refuse("protected credential path"));
  }
  let bytes =
    fs::read(resolved).map_err(|error| refuse(&format!("cannot read artifact: {error}")))?;
  if let Some(entry) = mask.entry_in(name.as_bytes()).or_else(|| mask.entry_in(&bytes)) {
    return Err(refuse(&format!("contains {entry}")));
  }
  if PRIVATE_KEY.is_match(&bytes) {
    return Err(refuse("contains a PEM private key header"));
  }
  Ok(())
}
