//! The profile backup: a restic snapshot of the CharlieBot home in the configured repository, pruned by the module's
//! retention policy.

pub mod config;
mod entry;
pub use entry::register;
#[cfg(test)]
mod tests;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{Context, anyhow, bail};
use charliebot_core::config::{CREDENTIALS_FILENAME, SESSIONS_DIR_NAME};
use charliebot_core::git::GIT_DIR_NAME;
use charliebot_core::home::{
  CLAUDE_CONFIG_DIR_NAME, OPENCODE_DIR_NAME, PUBLISH_DIR_NAME, RELEASE_LOCK_FILE_NAME,
  RELEASE_LOGS_DIR_NAME, REMOTE_RUNS_DIR_NAME, RUN_STATE_DIR_NAME,
};
use charliebot_core::paths::PYCACHE_DIR_NAME;
use charliebot_services::FeatureContext;
use charliebot_store::run_records::THREADS_DIR_NAME;

use crate::backup::config::{BackupConfig, ResticSettings};

/// The retention policy every run applies after its snapshot: three daily snapshots plus the last snapshot of each
/// week within 15 days, relative to the newest snapshot.
pub const RETENTION_ARGS: &[&str] =
  &["--keep-daily", "3", "--keep-within-weekly", "15d", "--prune"];

/// The `--retry-lock` value every lock-taking step of a backup uses: a live lock is waited on for at most this
/// long before the step fails with restic's reason.
const RETRY_LOCK: &str = "1h";

/// The snapshot's exclusions, as restic patterns. A pattern without a slash matches that name at any depth, so the
/// secrets file, `.git`, `.claude`, bytecode and caches are left out wherever they sit.
pub fn exclude_patterns(home: &Path) -> Vec<String> {
  let home = home.to_string_lossy();
  vec![
    // The profile's opencode store is the top-level directory only. A deeper part with the same name stays.
    format!("{home}/{OPENCODE_DIR_NAME}"),
    GIT_DIR_NAME.to_string(),
    CLAUDE_CONFIG_DIR_NAME.to_string(),
    // CREDENTIALS_FILENAME is the profile's secrets file. It must never ride a snapshot.
    CREDENTIALS_FILENAME.to_string(),
    PYCACHE_DIR_NAME.to_string(),
    "*.pyc".to_string(),
    // Every session's thread directory and everything under it.
    format!("{home}/{SESSIONS_DIR_NAME}/*/{THREADS_DIR_NAME}"),
    // These paths were outside the profile home before they moved, so the profile snapshot leaves them out.
    format!("{home}/{RELEASE_LOGS_DIR_NAME}"),
    format!("{home}/{PUBLISH_DIR_NAME}"),
    format!("{home}/{REMOTE_RUNS_DIR_NAME}"),
    // The lock is ephemeral; other run/ contents, including migration evidence, remain in the snapshot.
    format!("{home}/{RUN_STATE_DIR_NAME}/{RELEASE_LOCK_FILE_NAME}"),
    format!("{home}/{RUN_STATE_DIR_NAME}/{RELEASE_LOCK_FILE_NAME}.holder"),
  ]
}

/// The restic executable on PATH.
pub fn restic_program() -> anyhow::Result<PathBuf> {
  let path = charliebot_core::paths::process_path()
    .ok_or_else(|| anyhow!("PATH is unset, so restic cannot be found"))?;
  charliebot_core::paths::executable_on_path("restic", &path)
    .ok_or_else(|| anyhow!("restic is not on PATH"))
}

impl ResticSettings {
  /// The restic executable, after a preflight that asserts restic on PATH, a readable password file and a reachable
  /// repository. Nothing here writes a snapshot.
  pub fn preflight(&self) -> anyhow::Result<PathBuf> {
    let program = restic_program()?;
    self.check_password_file()?;
    self.check_repository(&program, None)?;
    Ok(program)
  }

  /// A preflight, then `restic backup` with [`exclude_patterns`], then the retention pass.
  pub fn backup(&self, home: &Path) -> anyhow::Result<()> {
    let program = self.backup_preflight()?;
    let mut command = self.command(&program);
    command.arg("--retry-lock").arg(RETRY_LOCK).arg("backup").arg(home);
    for pattern in exclude_patterns(home) {
      command.arg("--exclude").arg(pattern);
    }
    checked(
      command.output().with_context(|| format!("running {}", program.display()))?,
      "restic backup",
    )?;
    tracing::info!(repository = %self.repository, "backup_snapshot_created");
    self.forget()
  }

  /// The backup's preflight: [`Self::preflight`]'s asserts, plus a sweep of stale locks before the first command
  /// that takes one, and a repository check that waits on a live lock. A dead restic leaves a lock that every later
  /// command trips on; plain `unlock` removes only dead processes' locks, so a live one's stays.
  fn backup_preflight(&self) -> anyhow::Result<PathBuf> {
    let program = restic_program()?;
    self.check_password_file()?;
    self.unlock(&program)?;
    self.check_repository(&program, Some(RETRY_LOCK))?;
    Ok(program)
  }

  /// The retention pass: forget by [`RETENTION_ARGS`] and prune the repository.
  pub fn forget(&self) -> anyhow::Result<()> {
    let program = restic_program()?;
    // Retrying alone leaves stale locks in place. Plain unlock preserves live backups.
    self.unlock(&program)?;

    let mut command = self.command(&program);
    command.args(["--retry-lock", RETRY_LOCK, "forget"]).args(RETENTION_ARGS);
    checked(
      command.output().with_context(|| format!("running {}", program.display()))?,
      "restic forget",
    )?;
    tracing::info!(repository = %self.repository, "backup_retention_applied");
    Ok(())
  }

  /// A preflight, then `restic restore` of `snapshot` into the empty directory `target`. The selection is the
  /// snapshot's subtree of `home`, so the target holds the home's contents rather than the home path.
  pub fn restore(&self, home: &Path, snapshot: &str, target: &Path) -> anyhow::Result<()> {
    let program = self.preflight()?;
    if !target.is_dir() {
      bail!("the restore target {} is not a directory", target.display());
    }
    let mut entries = fs::read_dir(target)
      .with_context(|| format!("reading the restore target {}", target.display()))?;
    if entries.next().is_some() {
      bail!("the restore target {} is not empty", target.display());
    }
    let selection = format!("{snapshot}:{}", home.display());
    let output = self
      .command(&program)
      .arg("restore")
      .arg(&selection)
      .arg("--target")
      .arg(target)
      .output()
      .with_context(|| format!("running {}", program.display()))?;
    checked(output, "restic restore")?;
    Ok(())
  }

  /// `restic cat config` as the repository check. `retry_lock` is the `--retry-lock` value: a backup's check waits
  /// on a live lock, restore's passes `None` and fails on a locked repository as before.
  fn check_repository(&self, program: &Path, retry_lock: Option<&str>) -> anyhow::Result<()> {
    let mut command = self.command(program);
    if let Some(wait) = retry_lock {
      command.arg("--retry-lock").arg(wait);
    }
    let output = command
      .arg("cat")
      .arg("config")
      .arg("--no-cache")
      .output()
      .with_context(|| format!("running {}", program.display()))?;
    checked(output, &format!("opening the restic repository {}", self.repository))?;
    Ok(())
  }

  /// `restic unlock` without `--remove-all`: it removes the locks of dead processes and leaves a live one's.
  fn unlock(&self, program: &Path) -> anyhow::Result<()> {
    let output = self
      .command(program)
      .arg("unlock")
      .output()
      .with_context(|| format!("running {}", program.display()))?;
    checked(output, "restic unlock")?;
    Ok(())
  }

  /// A restic command against the configured repository, authenticated by its password file.
  fn command(&self, program: &Path) -> Command {
    let mut command = Command::new(program);
    command.arg("--repo").arg(&self.repository).arg("--password-file").arg(&self.password_file);
    command
  }
}

pub(crate) fn run_snapshot(features: &FeatureContext) -> anyhow::Result<String> {
  let cfg = features.config.get()?;
  let settings = cfg.section::<BackupConfig>(config::NAME).settings(&cfg.charliebot_home)?;
  settings.backup(&cfg.charliebot_home)?;
  Ok(format!(
    "restic backup of {} to {} completed",
    cfg.charliebot_home.display(),
    settings.repository
  ))
}

/// The output of a restic call, or the reason restic gave for failing.
fn checked(output: Output, action: &str) -> anyhow::Result<Output> {
  if output.status.success() {
    return Ok(output);
  }
  let reason = String::from_utf8_lossy(&output.stderr);
  let reason = reason.trim();
  match output.status.code() {
    Some(code) => bail!("{action} failed (restic exit {code}): {reason}"),
    None => bail!("{action} failed (restic terminated by a signal): {reason}"),
  }
}
