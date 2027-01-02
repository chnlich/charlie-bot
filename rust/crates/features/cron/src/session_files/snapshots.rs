//! The restic steps of the move, each at the lowest best-effort priority: save a file list, fetch a snapshot back,
//! list and forget snapshots.

use std::ffi::OsString;
use std::fs::{DirBuilder, File, Permissions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::backup::config::ResticSettings;
use crate::backup::{RETRY_LOCK, checked, restic_program};

/// The tag every snapshot of the move carries.
pub(super) const TAG: &str = "session-files";
/// The directory in the scratch directory that holds the fetched copy.
const COPY_DIR_NAME: &str = "copy";

#[cfg(test)]
thread_local! {
  /// The restic processes this thread started for the move's repository, and the one at which a test cuts the run.
  pub(super) static RESTIC_STARTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
  pub(super) static CUT_AT_RESTIC_START: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn count_restic_start() {
  RESTIC_STARTS.set(RESTIC_STARTS.get() + 1);
  assert_ne!(RESTIC_STARTS.get(), CUT_AT_RESTIC_START.get(), "the run is cut here");
}

/// The tag that names a snapshot's session.
pub(super) fn session_tag(id: &str) -> String {
  format!("session:{id}")
}

/// One snapshot of the move's repository.
pub(super) struct Snapshot {
  pub id: String,
  pub time: DateTime<Utc>,
}

pub(super) struct Repository {
  settings: ResticSettings,
  program: PathBuf,
}

impl Repository {
  /// The repository, after the asserts of the backup: restic on PATH, a readable password, no stale lock and a
  /// repository that opens.
  pub(super) fn open(settings: ResticSettings) -> Result<Self> {
    let program = restic_program()?;
    settings.check_password_file()?;
    settings.unlock(&program)?;
    settings.check_repository(&program, Some(RETRY_LOCK))?;
    Ok(Self { settings, program })
  }

  fn command(&self) -> Command {
    #[cfg(test)]
    count_restic_start();
    let restic = self.settings.command(&self.program);
    let mut command = Command::new("nice");
    command.args(["-n", "19"]);
    if cfg!(target_os = "linux") {
      command.args(["ionice", "-c", "2", "-n", "7"]);
    }
    command.arg(restic.get_program()).args(restic.get_args()).args(["--retry-lock", RETRY_LOCK]);
    command
  }

  /// `restic backup` of exactly the files in `list` (NUL-separated). Source files restic cannot read are left out of
  /// the snapshot, so their comparison fails and they stay local.
  pub(super) fn save(&self, list: &[PathBuf], scratch: &Path, id: &str) -> Result<String> {
    std::fs::create_dir_all(scratch).with_context(|| format!("creating {}", scratch.display()))?;
    // The move's lock keeps one writer at a time.
    let names = scratch.join("files.list");
    let mut bytes = Vec::new();
    for path in list {
      bytes.extend_from_slice(path.as_os_str().as_bytes());
      bytes.push(0);
    }
    File::create(&names)
      .and_then(|mut file| file.write_all(&bytes))
      .with_context(|| format!("writing {}", names.display()))?;
    let mut command = self.command();
    command
      .args(["backup", "--json", "--tag", TAG, "--tag", &session_tag(id), "--files-from-raw"])
      .arg(&names);
    let output = command.output().context("running restic backup");
    std::fs::remove_file(&names).with_context(|| format!("removing {}", names.display()))?;
    let mut output = output?;
    if output.status.code() != Some(3) {
      output = checked(output, "restic backup")?;
    }
    // The summary is the one JSON line that names the snapshot.
    String::from_utf8_lossy(&output.stdout)
      .lines()
      .filter_map(|line| serde_json::from_str::<Value>(line).ok())
      .find_map(|message| message["snapshot_id"].as_str().map(str::to_string))
      .ok_or_else(|| anyhow!("restic backup reported no snapshot"))
  }

  /// Fetches the snapshot, or only the file or folder `include` of it, into `scratch` and gives `visit` each regular
  /// file as its original absolute path and the path of its copy. `visit` runs only after restic succeeded, and the
  /// copy is removed before the call returns.
  pub(super) fn with_copy<T>(
    &self,
    snapshot: &str,
    include: Option<&Path>,
    scratch: &Path,
    visit: impl FnOnce(&[(PathBuf, PathBuf)]) -> Result<T>,
  ) -> Result<T> {
    discard_copy(scratch)?;
    let copy = scratch.join(COPY_DIR_NAME);
    let result = (|| {
      std::fs::create_dir_all(scratch)
        .and_then(|()| DirBuilder::new().mode(0o700).create(&copy))
        .with_context(|| format!("creating {}", copy.display()))?;
      // restic applies the saved directory modes below its target, so the private directory is one level above it.
      let target = copy.join("tree");
      let mut command = self.command();
      command.args(["restore", snapshot, "--target"]).arg(&target);
      if let Some(include) = include {
        command.arg("--include").arg(literal_pattern(include));
      }
      checked(command.output().context("running restic restore")?, "restic restore")?;
      visit(&regular_files(&target)?)
    })();
    let discarded = discard_copy(scratch);
    let value = result?;
    discarded?;
    Ok(value)
  }

  /// The move's snapshots that carry every one of `tags`.
  pub(super) fn snapshots(&self, tags: &[&str]) -> Result<Vec<Snapshot>> {
    let mut command = self.command();
    command.args(["snapshots", "--json", "--tag", &tags.join(",")]);
    let output =
      checked(command.output().context("running restic snapshots")?, "restic snapshots")?;
    let listed: Vec<Value> =
      serde_json::from_slice(&output.stdout).context("reading restic snapshots")?;
    listed
      .iter()
      .map(|snapshot| {
        let id = snapshot["id"].as_str().context("a restic snapshot has no id")?.to_string();
        let time = snapshot["time"].as_str().context("a restic snapshot has no time")?;
        let time = DateTime::parse_from_rfc3339(time).context("a restic snapshot time")?.to_utc();
        Ok(Snapshot { id, time })
      })
      .collect()
  }

  /// Forgets and prunes the move's snapshots whose own time is before `cutoff`. Returns how many went.
  pub(super) fn expire(&self, cutoff: DateTime<Utc>) -> Result<usize> {
    let old: Vec<String> = self
      .snapshots(&[TAG])?
      .into_iter()
      .filter(|snapshot| snapshot.time < cutoff)
      .map(|snapshot| snapshot.id)
      .collect();
    if !old.is_empty() {
      let mut command = self.command();
      command.args(["forget", "--prune"]).args(&old);
      checked(command.output().context("running restic forget")?, "restic forget")?;
    }
    Ok(old.len())
  }
}

/// `path` as a restic pattern that matches only that path.
fn literal_pattern(path: &Path) -> OsString {
  let mut pattern = Vec::new();
  for &byte in path.as_os_str().as_bytes() {
    if matches!(byte, b'\\' | b'*' | b'?' | b'[') {
      pattern.push(b'\\');
    }
    pattern.push(byte);
  }
  OsString::from_vec(pattern)
}

/// The regular files below `target`, each as the absolute path it was saved from and its path below `target`. No
/// symbolic link is followed.
fn regular_files(target: &Path) -> Result<Vec<(PathBuf, PathBuf)>> {
  let mut files = Vec::new();
  let mut pending = vec![PathBuf::new()];
  while let Some(rel_dir) = pending.pop() {
    let dir = target.join(&rel_dir);
    let listing = || format!("reading {}", dir.display());
    let entries = match std::fs::read_dir(&dir) {
      Ok(entries) => entries,
      // An include that selects nothing leaves no target.
      Err(error) if error.kind() == ErrorKind::NotFound && rel_dir.as_os_str().is_empty() => {
        continue;
      }
      Err(error) => return Err(error).with_context(listing),
    };
    for entry in entries {
      let entry = entry.with_context(listing)?;
      let rel = rel_dir.join(entry.file_name());
      let kind = entry.file_type().with_context(listing)?;
      if kind.is_dir() {
        pending.push(rel);
      } else if kind.is_file() {
        files.push((Path::new("/").join(&rel), target.join(&rel)));
      }
    }
  }
  files.sort();
  Ok(files)
}

/// Removes the fetched copy in `scratch`, also one that a killed run left. The caller holds the session-files lock.
pub(super) fn discard_copy(scratch: &Path) -> Result<()> {
  let copy = scratch.join(COPY_DIR_NAME);
  let removed = (|| -> io::Result<()> {
    // A restored directory has its saved mode, which may forbid removing what it holds. Only real directories are
    // opened up; a symbolic link is removed as a link.
    let mut pending = vec![copy.clone()];
    while let Some(dir) = pending.pop() {
      if !std::fs::symlink_metadata(&dir)?.is_dir() {
        continue;
      }
      std::fs::set_permissions(&dir, Permissions::from_mode(0o700))?;
      for entry in std::fs::read_dir(&dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
          pending.push(entry.path());
        }
      }
    }
    std::fs::remove_dir_all(&copy)
  })();
  match removed {
    Err(error) if error.kind() != ErrorKind::NotFound => {
      Err(error).with_context(|| format!("removing {}", copy.display()))
    }
    _ => Ok(()),
  }
}
