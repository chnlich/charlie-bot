//! The leak scanner stage the outbound checks share: the scanner script and its pattern loader, embedded in the
//! binary so an installed release and a repository without `dev/` run the same check. One private directory holds
//! the two scripts and the values file of a check, and is removed when the check ends.

use std::fs::DirBuilder;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use charliebot_core::home::CHARLIEBOT_HOME_ENV;
use time::OffsetDateTime;
use tokio::process::Command;

/// The scanner that the checks run: `dev/check-skills-host-leak.sh`, with the pattern loader it sources.
const SCANNER_SCRIPT: &str = include_str!("../../../../../dev/check-skills-host-leak.sh");
const PATTERNS_SCRIPT: &str = include_str!("../../../../../dev/leak-patterns.sh");
/// The scanner's exit code for a credential hit (`dev/check-skills-host-leak.sh`).
pub const CREDENTIAL_HIT_EXIT: i32 = 3;
/// The longest one scanner process may run before it is killed.
const SCAN_TIMEOUT: Duration = Duration::from_secs(60);

/// A private directory that holds the scanner, its pattern loader and the files of one check. The directory is
/// removed when the stage drops, so the values never outlive the check.
pub struct Stage {
  dir: PathBuf,
  home: PathBuf,
}

impl Stage {
  /// Creates the directory, mode 0700, and writes both scanner files into it. Any failure names the path it failed on.
  pub fn create(home: &Path) -> anyhow::Result<Self> {
    let dir = std::env::temp_dir().join(format!(
      "charliebot-leak-check-{}-{}",
      std::process::id(),
      OffsetDateTime::now_utc().unix_timestamp_nanos()
    ));
    DirBuilder::new().mode(0o700).create(&dir).map_err(|error| {
      anyhow::anyhow!("cannot create the leak check directory {}: {error}", dir.display())
    })?;
    let stage = Stage { dir, home: home.to_path_buf() };
    for (name, text) in
      [("check-skills-host-leak.sh", SCANNER_SCRIPT), ("leak-patterns.sh", PATTERNS_SCRIPT)]
    {
      let path = stage.dir.join(name);
      std::fs::write(&path, text).map_err(|error| {
        anyhow::anyhow!("cannot write the leak scanner {}: {error}", path.display())
      })?;
    }
    Ok(stage)
  }

  pub async fn collect_credentials(&self) -> anyhow::Result<PathBuf> {
    let values_path = self.dir().join("credential-values");
    let (code, values, stderr) = run(self, &["--credential-values"]).await?;
    if code != 0 {
      anyhow::bail!(
        "the leak scanner could not read the credential values under {}: {stderr}",
        self.home().display()
      );
    }
    std::fs::write(&values_path, values).map_err(|error| {
      anyhow::anyhow!("cannot write the credential values {}: {error}", values_path.display())
    })?;
    Ok(values_path)
  }

  /// The stage directory the check's own files live in.
  pub fn dir(&self) -> &Path {
    &self.dir
  }

  /// The profile home the scanner reads its pattern file and credentials under.
  pub fn home(&self) -> &Path {
    &self.home
  }

  /// The scanner script inside the stage.
  pub fn scanner(&self) -> PathBuf {
    self.dir.join("check-skills-host-leak.sh")
  }
}

impl Drop for Stage {
  fn drop(&mut self) {
    if let Err(error) = std::fs::remove_dir_all(&self.dir) {
      tracing::warn!(target: "charliebot_tasks", dir = %self.dir.display(), error = %error, "leak_check_stage_remove_failed");
    }
  }
}

/// Run the embedded scanner and capture both streams so the caller can redact failures.
pub async fn run(stage: &Stage, args: &[&str]) -> anyhow::Result<(i32, Vec<u8>, String)> {
  let scanner = stage.scanner();
  let mut command = Command::new("bash");
  command.arg(&scanner).args(args).env(CHARLIEBOT_HOME_ENV, stage.home()).kill_on_drop(true);
  let output = tokio::time::timeout(SCAN_TIMEOUT, command.output())
    .await
    .map_err(|_| {
      anyhow::anyhow!(
        "the leak scanner {} timed out after {}s",
        scanner.display(),
        SCAN_TIMEOUT.as_secs()
      )
    })?
    .map_err(|error| {
      anyhow::anyhow!("cannot run the leak scanner {} with bash: {error}", scanner.display())
    })?;
  let code = output.status.code().ok_or_else(|| {
    anyhow::anyhow!("the leak scanner {} was killed by a signal", scanner.display())
  })?;
  Ok((code, output.stdout, String::from_utf8_lossy(&output.stderr).trim().to_string()))
}
