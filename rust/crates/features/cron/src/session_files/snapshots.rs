//! The restic steps of the move, each at the lowest best-effort priority: save a file list, stream a snapshot back,
//! list and forget snapshots.

use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use serde_json::Value;
use tar::{Archive, Header};

use crate::backup::config::ResticSettings;
use crate::backup::{RETRY_LOCK, checked, restic_program};

/// The tag every snapshot of the move carries.
pub(super) const TAG: &str = "session-files";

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

  /// Streams the snapshot as a tar archive and gives each regular file's absolute path and content to `visit`. An
  /// error of restic or of the stream fails the call, whatever `visit` saw before it.
  pub(super) fn dump(
    &self,
    snapshot: &str,
    mut visit: impl FnMut(PathBuf, &Header, &mut dyn Read) -> Result<()>,
  ) -> Result<()> {
    let mut command = self.command();
    command.args(["dump", "--archive", "tar", snapshot, "/"]);
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().context("running restic dump")?;
    let stdout = child.stdout.take().expect("stdout is piped");
    let mut stderr = child.stderr.take().expect("stderr is piped");
    let reasons = std::thread::spawn(move || {
      let mut text = String::new();
      stderr.read_to_string(&mut text).map(|_| text)
    });
    let read = (|| -> Result<()> {
      let mut archive = Archive::new(stdout);
      for entry in archive.entries().context("reading the restic dump")? {
        let mut entry = entry.context("reading the restic dump")?;
        if !entry.header().entry_type().is_file() && !entry.header().entry_type().is_gnu_sparse() {
          continue;
        }
        let mut name = entry.path_bytes().into_owned();
        if !name.starts_with(b"/") {
          name.insert(0, b'/');
        }
        let header = entry.header().clone();
        visit(PathBuf::from(OsString::from_vec(name)), &header, &mut entry)?;
      }
      // The archive ends before the stream does; drain it so restic can finish.
      std::io::copy(&mut archive.into_inner(), &mut std::io::sink())?;
      Ok(())
    })();
    if read.is_err() {
      // The stream is abandoned; the error below is the one to report.
      let _ = child.kill();
    }
    let status = child.wait().context("waiting for restic dump")?;
    let reason = reasons.join().expect("the stderr reader does not panic").unwrap_or_default();
    read?;
    if !status.success() {
      bail!("restic dump failed: {}", reason.trim());
    }
    Ok(())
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
