//! The `backup:` config section: the restic repository a snapshot goes to and how restic authenticates to it.

use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow, bail};
use charliebot_core::config::{ConfigSection, SectionModel};
use charliebot_core::home::DISPLAY_HOME;
use charliebot_core::paths;
use serde::{Deserialize, Serialize};

/// The name of the registered `backup:` config section.
pub const NAME: &str = "backup";

/// The `backup:` section. The server loads it and starts without any key set.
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
  /// Set this to `true` for a repository with an empty password: restic gets `--insecure-no-password` and no password
  /// file. It defaults to `false`, and an omitted key keeps the password-file mode.
  /// Set together with `backup.password_file`, a run stops before restic starts with an error that names both keys.
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub insecure_no_password: bool,
}

/// How restic authenticates to the repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResticAuth {
  /// The file holding the repository password.
  PasswordFile(PathBuf),
  /// The repository's password is empty.
  InsecureNoPassword,
}

/// The restic settings one run uses: the repository string (any restic transport) and its authentication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResticSettings {
  pub repository: String,
  pub auth: ResticAuth,
}

impl ResticSettings {
  /// A check that the password file, where one is used, is readable: the file is opened and closed, and the error
  /// names its path when the open fails.
  pub fn check_password_file(&self) -> anyhow::Result<()> {
    match &self.auth {
      ResticAuth::PasswordFile(path) => {
        File::open(path)
          .with_context(|| format!("backup.password_file {} is not readable", path.display()))?;
        Ok(())
      }
      ResticAuth::InsecureNoPassword => Ok(()),
    }
  }
}

impl BackupConfig {
  /// The settings a run needs, failing with the config key that is missing or conflicting. `home` expands `$CHARLIEBOT_HOME` and `~`.
  pub fn settings(&self, home: &Path) -> anyhow::Result<ResticSettings> {
    let repository = self
      .repository
      .as_deref()
      .map(str::trim)
      .filter(|value| !value.is_empty())
      .ok_or_else(|| anyhow!("backup.repository is not set"))?;
    let password_file =
      self.password_file.as_deref().map(str::trim).filter(|value| !value.is_empty());
    let auth = match (password_file, self.insecure_no_password) {
      (Some(path), false) => ResticAuth::PasswordFile(PathBuf::from(expand(path, home))),
      (None, true) => ResticAuth::InsecureNoPassword,
      (None, false) => bail!("backup.password_file is not set"),
      (Some(_), true) => {
        bail!("backup.password_file and backup.insecure_no_password cannot both be set")
      }
    };
    Ok(ResticSettings { repository: expand(repository, home), auth })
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
