//! The profile backup: a restic snapshot of the CharlieBot home in the configured repository, pruned by the module's
//! retention policy. The snapshot holds a consistent copy of each live SQLite database — the usage ledger and the
//! state database — in place of their live files, and the memory store's git history, while `.git` directories
//! under `sessions/` and `state/` stay out.

pub mod config;
mod entry;
mod memory_store;
mod sqlite;
pub use entry::register;
pub(crate) use entry::{HANDLER_NAME, notify_cut};
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::fmt::{self, Display, Formatter};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{Context, anyhow, bail};
use charliebot_core::config::{CREDENTIALS_DIR_NAME, CREDENTIALS_FILENAME, SESSIONS_DIR_NAME};
use charliebot_core::git::GIT_DIR_NAME;
use charliebot_core::home::{
  CLAUDE_CONFIG_DIR_NAME, OPENCODE_DIR_NAME, PUBLISH_DIR_NAME, RELEASE_LOCK_FILE_NAME,
  RELEASE_LOGS_DIR_NAME, REMOTE_RUNS_DIR_NAME, RUN_STATE_DIR_NAME, STATE_DIR_NAME,
};
use charliebot_core::paths::PYCACHE_DIR_NAME;
use charliebot_services::FeatureContext;
use charliebot_store::run_records::THREADS_DIR_NAME;
use serde_json::{Deserializer, Value};

use crate::backup::config::{BackupConfig, ResticAuth, ResticSettings};

/// A run that saved its snapshot and then has problems to report, each named. It fails the run.
#[derive(Debug)]
pub(crate) struct PartialSnapshot(Vec<String>);

impl Display for PartialSnapshot {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
    write!(formatter, "the snapshot was saved, but {}", self.0.join("; "))
  }
}

impl std::error::Error for PartialSnapshot {}

/// The retention policy every run applies after its snapshot: three daily snapshots plus the last snapshot of each
/// week within 15 days, relative to the newest snapshot.
pub const RETENTION_ARGS: &[&str] =
  &["--keep-daily", "3", "--keep-within-weekly", "15d", "--prune"];

/// The `--retry-lock` value every lock-taking step of a backup uses: a live lock is waited on for at most this
/// long before the step fails with restic's reason.
pub(crate) const RETRY_LOCK: &str = "1h";

/// The snapshot's exclusions, as restic patterns. A pattern without a slash matches that name at any depth, so the
/// secrets file and its copies, `.claude`, bytecode and caches are left out wherever they sit. `.git` is left out only below
/// `sessions/` and `state/`: the memory store's `.git` is the store's only history and rides the snapshot, as does a
/// worktree's `.git` pointer file. The live database files are left out for the staged copies `sqlite` writes.
pub fn exclude_patterns(home: &Path) -> Vec<String> {
  let home_text = home.to_string_lossy();
  let mut patterns = vec![
    // The profile's opencode store is the top-level directory only. A deeper part with the same name stays.
    format!("{home_text}/{OPENCODE_DIR_NAME}"),
    format!("{home_text}/{SESSIONS_DIR_NAME}/**/{GIT_DIR_NAME}"),
    format!("{home_text}/{STATE_DIR_NAME}/**/{GIT_DIR_NAME}"),
    CLAUDE_CONFIG_DIR_NAME.to_string(),
    // CREDENTIALS_FILENAME is the profile's secrets file. It must never ride a snapshot.
    CREDENTIALS_FILENAME.to_string(),
    // Backup and rotated copies of the secrets file, and the per-service secret files, hold secrets too.
    format!("{CREDENTIALS_FILENAME}.*"),
    format!("{home_text}/{CREDENTIALS_DIR_NAME}"),
    PYCACHE_DIR_NAME.to_string(),
    "*.pyc".to_string(),
    // Every session's thread directory and everything under it.
    format!("{home_text}/{SESSIONS_DIR_NAME}/*/{THREADS_DIR_NAME}"),
    // These paths were outside the profile home before they moved, so the profile snapshot leaves them out.
    format!("{home_text}/{RELEASE_LOGS_DIR_NAME}"),
    format!("{home_text}/{PUBLISH_DIR_NAME}"),
    format!("{home_text}/{REMOTE_RUNS_DIR_NAME}"),
    // The lock is ephemeral; other run/ contents, including migration evidence, remain in the snapshot.
    format!("{home_text}/{RUN_STATE_DIR_NAME}/{RELEASE_LOCK_FILE_NAME}"),
    format!("{home_text}/{RUN_STATE_DIR_NAME}/{RELEASE_LOCK_FILE_NAME}.holder"),
  ];
  for db in sqlite::databases(home) {
    patterns.extend(db.live_file_patterns());
  }
  patterns
}

/// The restic executable on PATH.
pub fn restic_program() -> anyhow::Result<PathBuf> {
  let path = charliebot_core::paths::process_path()
    .ok_or_else(|| anyhow!("PATH is unset, so restic cannot be found"))?;
  charliebot_core::paths::executable_on_path("restic", &path)
    .ok_or_else(|| anyhow!("restic is not on PATH"))
}

#[derive(Debug, serde::Deserialize)]
pub struct RestoredSnapshot {
  pub id: String,
  pub time: String,
}

/// What a backup run reports besides its snapshot: the problems it hit that did not stop it, each worded so the
/// run's failure can name them to the operator.
#[derive(Debug, Default)]
pub struct BackupReport {
  pub warnings: Vec<String>,
}

impl ResticSettings {
  /// The restic executable, after a preflight that asserts restic on PATH, a readable password file where one is
  /// used and a reachable repository. Nothing here writes a snapshot.
  pub fn preflight(&self) -> anyhow::Result<PathBuf> {
    let program = restic_program()?;
    self.check_password_file()?;
    self.check_repository(&program, None)?;
    Ok(program)
  }

  /// A preflight, the staged database copies, `restic backup` with [`exclude_patterns`], and the retention pass.
  /// A copy that fails is a warning on the report and does not stop the backup: the snapshot of everything else
  /// still runs, and the staged file is kept out of it. Source files that restic cannot read are a warning too: the
  /// snapshot is saved without them and the retention pass still runs. If that pass fails, its error names them.
  pub fn backup(&self, home: &Path) -> anyhow::Result<BackupReport> {
    let program = self.backup_preflight()?;
    let mut warnings = Vec::new();
    let mut patterns = exclude_patterns(home);
    // A copy that failed and could not remove its partial file stays out of this snapshot: a restore would
    // otherwise install the torn file as the database.
    let mut staged = Vec::new();
    for db in sqlite::databases(home) {
      match db.stage() {
        Ok(true) => staged.push(db),
        Ok(false) => {}
        Err(error) => {
          warnings.push(format!("{} copy failed: {error:#}", db.label));
          let staged_path = db.staged_path();
          patterns.push(staged_path.to_string_lossy().into_owned());
        }
      }
    }
    // What the latest snapshot could not read: each attempt replaces the one before it.
    let mut unread_sources = None;
    // A store git cannot read reads as no history: it must not stop the backup of everything else.
    let mut unreadable = None;
    let result = memory_store::until_still(
      || {
        Ok(memory_store::state(home).unwrap_or_else(|error| {
          unreadable = Some(format!("the memory store's history could not be read: {error:#}"));
          None
        }))
      },
      || {
        unread_sources = self.snapshot(&program, home, &patterns)?;
        Ok(())
      },
    )
    .and_then(|still| {
      warnings.extend(unreadable);
      if !still {
        warnings.push(
          "the memory store changed during every snapshot attempt; its history in the latest snapshot may not open"
            .to_string(),
        );
      }
      self.forget()
    });
    let result = match (result, unread_sources) {
      (Err(error), Some(unread)) => Err(anyhow!("{error:#}; {unread}")),
      (result, unread) => {
        warnings.extend(unread);
        result
      }
    };
    for db in &staged {
      if let Err(error) = db.cleanup() {
        warnings.push(format!("the staged copy of {} could not be removed: {error:#}", db.label));
      }
    }
    result?;
    Ok(BackupReport { warnings })
  }

  /// `restic backup` of `home` with `patterns` as its exclusions. An `Ok` means the snapshot was saved; it holds a
  /// warning when restic could not read some source files.
  fn snapshot(
    &self,
    program: &Path,
    home: &Path,
    patterns: &[String],
  ) -> anyhow::Result<Option<String>> {
    let mut command = self.command(program);
    command.arg("--retry-lock").arg(RETRY_LOCK).arg("backup").arg(home);
    for pattern in patterns {
      command.arg("--exclude").arg(pattern);
    }
    let output = command.output().with_context(|| format!("running {}", program.display()))?;
    // restic exit 3 of `backup`: the snapshot is saved, and stderr names each source it could not read.
    let unread = if output.status.code() == Some(3) {
      let reason = String::from_utf8_lossy(&output.stderr);
      // The warning reaches the log and the owner's message, and a repository address may carry a credential.
      let reason = reason.trim().replace(&self.repository, "[repository]");
      let warning = format!("some source files could not be read (restic exit 3): {reason}");
      tracing::warn!(warning = %warning, "backup_sources_unreadable");
      Some(warning)
    } else {
      checked(output, "restic backup")?;
      None
    };
    tracing::info!(repository = %self.repository, "backup_snapshot_created");
    Ok(unread)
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
  pub fn restore(
    &self,
    home: &Path,
    snapshot: &str,
    target: &Path,
  ) -> anyhow::Result<RestoredSnapshot> {
    self.restore_paths(home, snapshot, target, &[])
  }

  /// [`Self::restore`] narrowed to `paths`: each value names a file or directory relative to `home`, and the
  /// target receives only those, at the same relative places as in the home. A value that is absolute, empty or
  /// holds a `..` part is refused before the repository opens, and a value the snapshot does not hold fails
  /// before the restore writes, so the target stays empty.
  pub fn restore_paths(
    &self,
    home: &Path,
    snapshot: &str,
    target: &Path,
    paths: &[String],
  ) -> anyhow::Result<RestoredSnapshot> {
    let selections = paths
      .iter()
      .map(|given| SelectedPath::new(home, given))
      .collect::<anyhow::Result<Vec<_>>>()?;
    let program = self.preflight()?;
    if !target.is_dir() {
      bail!("the restore target {} is not a directory", target.display());
    }
    let mut entries = fs::read_dir(target)
      .with_context(|| format!("reading the restore target {}", target.display()))?;
    if entries.next().is_some() {
      bail!("the restore target {} is not empty", target.display());
    }
    let resolved = self.check_selected(&program, snapshot, &selections)?;
    let selection = format!("{}:{}", resolved.id, home.display());
    let mut command = self.command(&program);
    command.arg("restore").arg(&selection).arg("--target").arg(target);
    // A selection naming `home` itself has no pattern: the include-less restore of the `home` subfolder is
    // already the whole home, which `--path .` asks for.
    if selections.iter().all(|selected| !selected.pattern.is_empty()) {
      for selected in &selections {
        command.arg("--include").arg(&selected.pattern);
      }
    }
    let output = command.output().with_context(|| format!("running {}", program.display()))?;
    checked(output, "restic restore")?;
    for db in sqlite::databases(home) {
      db.adopt(home, target)?;
    }
    Ok(resolved)
  }

  /// Restic succeeds on unmatched includes. Check all names first and pin the snapshot in case
  /// another backup changes `latest` before restore starts.
  fn check_selected(
    &self,
    program: &Path,
    snapshot: &str,
    selections: &[SelectedPath],
  ) -> anyhow::Result<RestoredSnapshot> {
    let mut command = self.command(program);
    command.args(["ls", "--json", snapshot]);
    if selections.is_empty() {
      command.arg("/");
    }
    for selected in selections {
      command.arg(&selected.absolute);
    }
    let output = command.output().with_context(|| format!("running {}", program.display()))?;
    let output = checked(output, "restic ls")?;
    let mut records = Deserializer::from_slice(&output.stdout).into_iter::<Value>();
    let header = records.next().context("restic ls omitted the snapshot")??;
    let resolved = serde_json::from_value(header).context("invalid restic ls snapshot header")?;
    let mut missing: HashSet<_> =
      selections.iter().map(|selected| selected.absolute.as_path()).collect();
    for record in records {
      if let Some(path) = record?["path"].as_str() {
        missing.remove(Path::new(path));
      }
    }
    for selected in selections {
      if missing.contains(selected.absolute.as_path()) {
        bail!("--path {} is not in snapshot {snapshot}", selected.given);
      }
    }
    Ok(resolved)
  }

  /// `restic cat config` as the repository check. `retry_lock` is the `--retry-lock` value: a backup's check waits
  /// on a live lock, restore's passes `None` and fails on a locked repository as before.
  pub(crate) fn check_repository(
    &self,
    program: &Path,
    retry_lock: Option<&str>,
  ) -> anyhow::Result<()> {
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
  pub(crate) fn unlock(&self, program: &Path) -> anyhow::Result<()> {
    let output = self
      .command(program)
      .arg("unlock")
      .output()
      .with_context(|| format!("running {}", program.display()))?;
    checked(output, "restic unlock")?;
    Ok(())
  }

  /// A restic command against the configured repository, authenticated as [`ResticAuth`] says.
  pub(crate) fn command(&self, program: &Path) -> Command {
    let mut command = Command::new(program);
    command.arg("--repo").arg(&self.repository);
    match &self.auth {
      ResticAuth::PasswordFile(path) => command.arg("--password-file").arg(path),
      ResticAuth::InsecureNoPassword => command.arg("--insecure-no-password"),
    };
    command
  }
}

pub(crate) fn run_snapshot(features: &FeatureContext) -> anyhow::Result<String> {
  let cfg = features.config.get()?;
  let settings = cfg.section::<BackupConfig>(config::NAME).settings(&cfg.charliebot_home)?;
  let report = settings.backup(&cfg.charliebot_home).map_err(|error| {
    anyhow::Error::msg(format!("{error:#}").replace(&settings.repository, "[repository]"))
  })?;
  // The failure names no setting: a repository address may carry a credential.
  if !report.warnings.is_empty() {
    return Err(PartialSnapshot(report.warnings).into());
  }
  Ok(format!("restic backup of {} completed", cfg.charliebot_home.display()))
}

/// One `--path` value after validation: `given` is the value as passed, `absolute` the snapshot path it names
/// below `home`, and `pattern` the `--include` pattern that selects exactly it — empty when the value names
/// `home` itself, which selects the whole subfolder.
struct SelectedPath {
  given: String,
  absolute: PathBuf,
  pattern: String,
}

impl SelectedPath {
  fn new(home: &Path, given: &str) -> anyhow::Result<SelectedPath> {
    if given.is_empty() {
      bail!("--path is empty; name a file or directory relative to the profile home");
    }
    if Path::new(given).is_absolute() {
      bail!("--path {given} is absolute; name a path relative to the profile home");
    }
    let mut parts = Vec::new();
    for part in given.split('/') {
      match part {
        "" | "." => {}
        ".." => {
          bail!("--path {given} contains a '..' part; name a path relative to the profile home")
        }
        name => parts.push(name),
      }
    }
    // `components` drops a trailing separator or `.` segments, so `absolute` has the cleaned form `restic ls`
    // prints.
    let mut absolute: PathBuf = home.components().map(|part| part.as_os_str()).collect();
    for &part in &parts {
      absolute.push(part);
    }
    let pattern = if parts.is_empty() {
      String::new()
    } else {
      format!(
        "/{}",
        parts.iter().map(|part| escape_include_pattern(part)).collect::<Vec<_>>().join("/")
      )
    };
    Ok(SelectedPath { given: given.to_string(), absolute, pattern })
  }
}

/// `name` as one component of a restic include pattern that matches only that literal name: `filepath.Match`
/// gives `*`, `?`, `[` and `\` a meaning, so each is preceded by `\`. `]` is escaped too, which matches the same
/// literal `]`.
fn escape_include_pattern(name: &str) -> String {
  let mut escaped = String::with_capacity(name.len());
  for ch in name.chars() {
    if matches!(ch, '*' | '?' | '[' | ']' | '\\') {
      escaped.push('\\');
    }
    escaped.push(ch);
  }
  escaped
}

/// The output of a restic call, or the reason restic gave for failing.
pub(crate) fn checked(output: Output, action: &str) -> anyhow::Result<Output> {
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
