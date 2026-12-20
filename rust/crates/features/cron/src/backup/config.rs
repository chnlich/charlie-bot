//! The `backup:` config section: the restic repository a snapshot goes to and the file holding its password.

use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow};
use charliebot_core::config::{ConfigSection, SectionModel};
use charliebot_core::home::DISPLAY_HOME;
use charliebot_core::paths;
use serde::{Deserialize, Serialize};

/// The name of the registered `backup:` config section.
pub const NAME: &str = "backup";

/// The `backup:` section. The server loads it and starts without either key set.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BackupConfig {
  /// Set this to the restic repository that snapshots go to, in the form restic's `--repo` takes: a local path or a
  /// restic transport such as `s3:` or `sftp:`. `~` and `$CHARLIEBOT_HOME` expand.
  /// Unset or blank, a run stops before restic starts with an error that names `backup.repository`. A scheduled run
  /// also sends the host owner a DM with that error.
  /// A repository that restic cannot open fails the run with restic's error text, and no snapshot is written.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub repository: Option<String>,
  /// Set this to the file that holds the restic repository password, in the form restic's `--password-file` takes.
  /// `~` and `$CHARLIEBOT_HOME` expand.
  /// Unset or blank, a run stops before restic starts with an error that names `backup.password_file`. A scheduled run
  /// also sends the host owner a DM with that error.
  /// Before each backup or restore run, the file must be readable. When it is not, the run stops with an error that
  /// names the path.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub password_file: Option<String>,
}

/// The restic settings one run uses: the repository string (any restic transport) and the file holding its password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResticSettings {
  pub repository: String,
  pub password_file: PathBuf,
}

impl ResticSettings {
  /// A check that the password file is readable: the file is opened and closed, and the error names its path when the
  /// open fails.
  pub fn check_password_file(&self) -> anyhow::Result<()> {
    let file = File::open(&self.password_file).with_context(|| {
      format!("backup.password_file {} is not readable", self.password_file.display())
    })?;
    drop(file);
    Ok(())
  }
}

impl BackupConfig {
  /// The settings a run needs, failing with the config key that is missing. `home` expands `$CHARLIEBOT_HOME` and `~`.
  pub fn settings(&self, home: &Path) -> anyhow::Result<ResticSettings> {
    let repository = self
      .repository
      .as_deref()
      .map(str::trim)
      .filter(|value| !value.is_empty())
      .ok_or_else(|| anyhow!("backup.repository is not set"))?;
    let password_file = self
      .password_file
      .as_deref()
      .map(str::trim)
      .filter(|value| !value.is_empty())
      .ok_or_else(|| anyhow!("backup.password_file is not set"))?;
    Ok(ResticSettings {
      repository: expand(repository, home),
      password_file: PathBuf::from(expand(password_file, home)),
    })
  }
}

impl SectionModel for BackupConfig {
  const KEY: &'static str = NAME;
}

/// The registered `backup:` config section.
pub fn section() -> ConfigSection {
  ConfigSection::of::<BackupConfig>(&[])
}

/// `value` with `~` and `$CHARLIEBOT_HOME` expanded.
fn expand(value: &str, home: &Path) -> String {
  paths::expanduser(value).replace(DISPLAY_HOME, &home.to_string_lossy())
}
