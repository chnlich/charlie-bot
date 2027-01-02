//! The `session_files` config section: where moved session files go and the bounds of the daily move.

use std::path::Path;

use anyhow::anyhow;
use charliebot_core::config::{ConfigSection, SectionModel};
use charliebot_core::home::DISPLAY_HOME;
use charliebot_core::paths;
use serde::{Deserialize, Serialize};

/// The name of the registered `session_files` config section.
pub const NAME: &str = "session_files";

/// The `session_files:` section. Every key is required: without the section, or with a key unset, the move handler
/// refuses to run with an error that names the key.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionFilesConfig {
  /// Set this to the restic repository that moved session files go to (a path or `sftp:`; create it with `restic init`),
  /// not the backup's. `~` and
  /// `$CHARLIEBOT_HOME` expand. Authentication is that of the `backup` section.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub repository: Option<String>,
  /// Set this to the days a session's task must have been closed before its files may move.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub days_after_close: Option<u64>,
  /// Set this to the days a moved copy stays in the repository before it is forgotten.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub days_copy_stays: Option<u64>,
  /// Set this to the floor of free space, in GB, on the filesystem that holds the repository. A run that reads less
  /// free space moves nothing.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub free_space_floor_gb: Option<u64>,
}

/// The validated settings one move run or restore uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionFilesSettings {
  /// The restic repository string, expanded.
  pub repository: String,
  /// The days after close a session must sit before its files move.
  pub days_after_close: u64,
  /// The days a moved copy stays in the repository.
  pub days_copy_stays: u64,
  /// The free-space floor on the repository's filesystem, in GB.
  pub free_space_floor_gb: u64,
}

impl SessionFilesConfig {
  /// The settings a run needs, failing with the config key that is missing. `home` expands `$CHARLIEBOT_HOME` and `~`.
  pub fn settings(&self, home: &Path) -> anyhow::Result<SessionFilesSettings> {
    let repository = required(&self.repository, "repository")?;
    let days_after_close =
      self.days_after_close.ok_or_else(|| anyhow!("session_files.days_after_close is not set"))?;
    let days_copy_stays =
      self.days_copy_stays.ok_or_else(|| anyhow!("session_files.days_copy_stays is not set"))?;
    let free_space_floor_gb = self
      .free_space_floor_gb
      .ok_or_else(|| anyhow!("session_files.free_space_floor_gb is not set"))?;
    Ok(SessionFilesSettings {
      repository: expand(repository, home),
      days_after_close,
      days_copy_stays,
      free_space_floor_gb,
    })
  }
}

fn required<'a>(value: &'a Option<String>, key: &str) -> anyhow::Result<&'a str> {
  value
    .as_deref()
    .map(str::trim)
    .filter(|value| !value.is_empty())
    .ok_or_else(|| anyhow!("session_files.{key} is not set"))
}

impl SectionModel for SessionFilesConfig {
  const KEY: &'static str = NAME;
}

/// The registered `session_files:` config section.
pub fn section() -> ConfigSection {
  ConfigSection::of::<SessionFilesConfig>(&[])
}

/// `value` with `~` and `$CHARLIEBOT_HOME` expanded.
fn expand(value: &str, home: &Path) -> String {
  paths::expanduser(value).replace(DISPLAY_HOME, &home.to_string_lossy())
}
