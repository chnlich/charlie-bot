//! Removes one entry of an ended run's directory for the disk sweep's `run_files` class, once the run's usage is captured.
//! The run's metadata and its kept conclusion stay, so the run's record and conclusion remain readable after its events
//! log, prompt snapshot and raw log are gone. It also removes a session's pre-land checkout, unless a check or a
//! landing's removal holds its lock.

use std::fs;
use std::fs::{File, TryLockError};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use charliebot_core::config::sessions_dir_in;
use charliebot_core::paths;
use charliebot_services::session_path_removal::{RemovalGuard, SessionPathRemoval};
use charliebot_store::layout;
use charliebot_store::run_conclusion::CONCLUSION_FILE_NAME;
use charliebot_store::run_logs::RAW_LOG_NAME;
use charliebot_store::run_records::{RUN_METADATA_NAME, read_run_record_file};

use crate::capture::host_name;
use crate::ledger::{UsageLedger, default_ledger_path};
use crate::run_stamp::RunStamp;

/// The run entries the removal never takes: the record the guards read, and the conclusion that stays after the files go.
const KEPT_RUN_ENTRY_NAMES: [&str; 2] = [RUN_METADATA_NAME, CONCLUSION_FILE_NAME];

/// Removes `path`, one entry of an ended run's directory under the profile home `home`, or names the guard that keeps it.
/// This is the session path removal hook the server registers. The run must have ended, keep its conclusion, and, when
/// it has a raw log, have that log's usage captured for this host: the capture is what reads the usage out of the log.
pub fn remove_session_path(home: &Path, path: &Path) -> anyhow::Result<SessionPathRemoval> {
  if is_pre_land_tree(home, path) {
    return remove_pre_land_tree(path);
  }
  let run_dir = run_dir_of(home, path)?;
  let ledger = UsageLedger::open_read_only(default_ledger_path(home))?;
  remove_run_entry(&ledger, &host_name()?, run_dir, path)
}

/// Whether `path` is the pre-land checkout of a session directly under the sessions directory of `home`.
fn is_pre_land_tree(home: &Path, path: &Path) -> bool {
  let sessions = paths::realpath(&sessions_dir_in(home));
  path.parent().is_some_and(|session| {
    session.parent() == Some(sessions.as_path()) && layout::pre_land_tree_dir(session) == path
  })
}

/// Removes the checkout at `tree`, or keeps it while the pre-land check's run has not ended: the run holds the lock
/// beside the checkout, which this never waits for. A session with no lock file has no run.
fn remove_pre_land_tree(tree: &Path) -> anyhow::Result<SessionPathRemoval> {
  let lock_path = layout::pre_land_lock_path(
    tree.parent().with_context(|| format!("{} is not inside a session", tree.display()))?,
  );
  let _held = match File::open(&lock_path) {
    Ok(lock) => match lock.try_lock() {
      Ok(()) => Some(lock),
      Err(TryLockError::WouldBlock) => {
        return Ok(SessionPathRemoval::Kept(RemovalGuard::RunNotEnded));
      }
      Err(TryLockError::Error(error)) => {
        return Err(error).with_context(|| format!("locking {}", lock_path.display()));
      }
    },
    Err(error) if error.kind() == ErrorKind::NotFound => None,
    Err(error) => {
      return Err(error).with_context(|| format!("opening {}", lock_path.display()));
    }
  };
  fs::remove_dir_all(tree).with_context(|| format!("deleting {}", tree.display()))?;
  Ok(SessionPathRemoval::Removed)
}

/// The run directory that holds `path`. `path` must be an entry of `<sessions>/<session>/data/runs/<run>`, where
/// `<sessions>` is the sessions directory of `home`, resolved the way the disk sweep resolves its candidates.
fn run_dir_of<'a>(home: &Path, path: &'a Path) -> anyhow::Result<&'a Path> {
  let sessions = paths::realpath(&sessions_dir_in(home));
  let run_dir = path.parent().with_context(|| format!("{} is not inside a run", path.display()))?;
  let runs_dir =
    run_dir.parent().with_context(|| format!("{} is not inside a run", path.display()))?;
  let session_dir = runs_dir
    .parent()
    .and_then(Path::parent)
    .with_context(|| format!("{} is not inside a run", path.display()))?;
  if session_dir.parent() != Some(sessions.as_path())
    || layout::runs_dir(session_dir).as_path() != runs_dir
  {
    bail!("{} is not an entry of a run under {}", path.display(), sessions.display());
  }
  Ok(run_dir)
}

/// Removes `path`, an entry of the ended run in `run_dir`, once the guards pass for `host`. A file or a directory tree
/// is removed as one entry; a symbolic link is removed as a link.
fn remove_run_entry(
  ledger: &UsageLedger,
  host: &str,
  run_dir: &Path,
  path: &Path,
) -> anyhow::Result<SessionPathRemoval> {
  let name = path.file_name().and_then(|name| name.to_str());
  if name.is_some_and(|name| KEPT_RUN_ENTRY_NAMES.contains(&name)) {
    bail!("{} is a kept run file, so it stays", path.display());
  }
  let record = match read_run_record_file(&layout::run_metadata_path(run_dir)) {
    Ok(record) => record,
    Err(error) if error.kind() == ErrorKind::NotFound => {
      return Ok(SessionPathRemoval::Kept(RemovalGuard::NoRunRecord));
    }
    Err(error) => {
      return Err(error)
        .with_context(|| format!("reading the record of run {}", run_dir.display()));
    }
  };
  if record.ended_at.is_none() {
    return Ok(SessionPathRemoval::Kept(RemovalGuard::RunNotEnded));
  }
  if !run_dir.join(CONCLUSION_FILE_NAME).is_file() {
    return Ok(SessionPathRemoval::Kept(RemovalGuard::NoConclusion));
  }
  if !is_usage_captured(ledger, host, run_dir)? {
    return Ok(SessionPathRemoval::Kept(RemovalGuard::UsageNotCaptured));
  }
  let metadata =
    fs::symlink_metadata(path).with_context(|| format!("reading {}", path.display()))?;
  if metadata.is_dir() {
    fs::remove_dir_all(path).with_context(|| format!("deleting {}", path.display()))?;
  } else {
    fs::remove_file(path).with_context(|| format!("deleting {}", path.display()))?;
  }
  Ok(SessionPathRemoval::Removed)
}

/// Whether the ledger has captured the run's raw log in its current state for `host`. A run with no raw log has no usage
/// to capture, so it counts as captured.
fn is_usage_captured(ledger: &UsageLedger, host: &str, run_dir: &Path) -> anyhow::Result<bool> {
  let plain_raw_log: PathBuf = run_dir.join(RAW_LOG_NAME);
  let Some(stamp) = RunStamp::read(&plain_raw_log)? else {
    return Ok(true);
  };
  let key = paths::utf8(&plain_raw_log)
    .ok_or_else(|| anyhow::anyhow!("path is not valid UTF-8: {}", plain_raw_log.display()))?;
  let state = ledger.captured_sig(host, key)?;
  Ok(state.is_some_and(|sig| sig == stamp.signature() || stamp.matches_old_format(&sig)))
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::fs::File;
  use std::path::{Path, PathBuf};

  use charliebot_store::layout;
  use charliebot_store::run_conclusion::CONCLUSION_FILE_NAME;
  use charliebot_store::run_logs::RAW_LOG_NAME;
  use charliebot_store::run_records::{RUN_EVENTS_NAME, RUN_METADATA_NAME};

  use charliebot_services::session_path_removal::{RemovalGuard, SessionPathRemoval};

  use super::{remove_run_entry, remove_session_path};
  use crate::capture::host_name;
  use crate::ledger::{UsageLedger, default_ledger_path};
  use crate::run_stamp::RunStamp;

  const HOST: &str = "test-host";

  /// An ended run with its raw log, events log, conclusion and metadata.
  fn ended_run(root: &Path) -> PathBuf {
    let run = root.join("run-1");
    fs::create_dir_all(&run).unwrap();
    fs::write(
      run.join(RUN_METADATA_NAME),
      r#"{"id":"run-1","session_id":"s-1","kind":"work","ended_at":"2026-08-01T00:00:00+00:00"}"#,
    )
    .unwrap();
    fs::write(run.join(RAW_LOG_NAME), b"{\"type\":\"usage\"}\n").unwrap();
    fs::write(run.join(RUN_EVENTS_NAME), b"{}\n").unwrap();
    fs::write(run.join(CONCLUSION_FILE_NAME), b"Done.").unwrap();
    run
  }

  /// Removes each entry of `run` that the disk sweep selects (every entry but the record and the conclusion), and
  /// returns each removal's result.
  fn remove_selected(
    ledger: &UsageLedger,
    host: &str,
    run: &Path,
  ) -> anyhow::Result<Vec<SessionPathRemoval>> {
    let mut results = Vec::new();
    for entry in fs::read_dir(run)? {
      let path = entry?.path();
      let name = path.file_name().unwrap().to_str().unwrap();
      if name == RUN_METADATA_NAME || name == CONCLUSION_FILE_NAME {
        continue;
      }
      results.push(remove_run_entry(ledger, host, run, &path)?);
    }
    Ok(results)
  }

  #[test]
  fn a_run_whose_raw_log_is_not_captured_keeps_its_files() {
    let root = tempfile::tempdir().unwrap();
    let ledger = UsageLedger::open(root.path().join("ledger.sqlite")).unwrap();
    let run = ended_run(root.path());
    assert_eq!(
      remove_selected(&ledger, HOST, &run).unwrap(),
      [SessionPathRemoval::Kept(RemovalGuard::UsageNotCaptured); 2]
    );
    assert!(run.join(RAW_LOG_NAME).is_file());
    assert!(run.join(RUN_EVENTS_NAME).is_file());
  }

  /// Record the run's raw log as captured, as the usage capture does once it has read the log.
  fn capture(ledger: &mut UsageLedger, host: &str, run: &Path) {
    let raw_log = run.join(RAW_LOG_NAME);
    let stamp = RunStamp::read(&raw_log).unwrap().unwrap();
    ledger
      .record_stored_file(
        host,
        raw_log.to_str().unwrap(),
        &stamp.signature(),
        &[],
        "2026-08-02T00:00:00Z",
      )
      .unwrap();
  }

  #[test]
  fn sweep_waits_for_the_compressed_signature() {
    let root = tempfile::tempdir().unwrap();
    let mut ledger = UsageLedger::open(root.path().join("ledger.sqlite")).unwrap();
    let run = ended_run(root.path());
    capture(&mut ledger, HOST, &run);
    let plain = run.join(RAW_LOG_NAME);
    let archive = charliebot_store::run_logs::compressed_path(&plain);
    fs::write(&archive, zstd::stream::encode_all(File::open(&plain).unwrap(), 1).unwrap()).unwrap();
    fs::remove_file(plain).unwrap();
    assert_eq!(
      remove_run_entry(&ledger, HOST, &run, &archive).unwrap(),
      SessionPathRemoval::Kept(RemovalGuard::UsageNotCaptured)
    );
    capture(&mut ledger, HOST, &run);
    assert_eq!(
      remove_run_entry(&ledger, HOST, &run, &archive).unwrap(),
      SessionPathRemoval::Removed
    );
  }

  #[test]
  fn a_run_without_a_kept_conclusion_keeps_its_files_even_when_its_usage_is_captured() {
    let root = tempfile::tempdir().unwrap();
    let mut ledger = UsageLedger::open(root.path().join("ledger.sqlite")).unwrap();
    let run = ended_run(root.path());
    fs::remove_file(run.join(CONCLUSION_FILE_NAME)).unwrap();
    capture(&mut ledger, HOST, &run);
    assert_eq!(
      remove_selected(&ledger, HOST, &run).unwrap(),
      [SessionPathRemoval::Kept(RemovalGuard::NoConclusion); 2]
    );
    assert!(run.join(RAW_LOG_NAME).is_file());
    assert!(run.join(RUN_EVENTS_NAME).is_file());
  }

  #[test]
  fn a_captured_run_loses_its_files_and_keeps_its_metadata_and_conclusion() {
    let root = tempfile::tempdir().unwrap();
    let mut ledger = UsageLedger::open(root.path().join("ledger.sqlite")).unwrap();
    let run = ended_run(root.path());
    let raw_log = run.join(RAW_LOG_NAME);
    capture(&mut ledger, HOST, &run);
    assert_eq!(remove_selected(&ledger, HOST, &run).unwrap(), [SessionPathRemoval::Removed; 2]);
    assert!(!raw_log.exists());
    assert!(!run.join(RUN_EVENTS_NAME).exists());
    assert!(run.join(RUN_METADATA_NAME).is_file());
    assert_eq!(fs::read_to_string(run.join(CONCLUSION_FILE_NAME)).unwrap(), "Done.");
  }

  #[test]
  fn a_run_that_has_not_ended_keeps_its_files() {
    let root = tempfile::tempdir().unwrap();
    let ledger = UsageLedger::open(root.path().join("ledger.sqlite")).unwrap();
    let run = ended_run(root.path());
    fs::write(run.join(RUN_METADATA_NAME), r#"{"id":"run-1","session_id":"s-1","kind":"work"}"#)
      .unwrap();
    assert_eq!(
      remove_selected(&ledger, HOST, &run).unwrap(),
      [SessionPathRemoval::Kept(RemovalGuard::RunNotEnded); 2]
    );
    assert!(run.join(RAW_LOG_NAME).is_file());
  }

  #[test]
  fn a_run_record_that_holds_invalid_json_is_a_failure() {
    let root = tempfile::tempdir().unwrap();
    let ledger = UsageLedger::open(root.path().join("ledger.sqlite")).unwrap();
    let run = ended_run(root.path());
    fs::write(run.join(RUN_METADATA_NAME), "{not json").unwrap();
    assert!(remove_selected(&ledger, HOST, &run).is_err());
    assert!(run.join(RAW_LOG_NAME).is_file() && run.join(RUN_EVENTS_NAME).is_file());
  }

  #[test]
  fn the_record_and_the_conclusion_are_never_removed() {
    let root = tempfile::tempdir().unwrap();
    let mut ledger = UsageLedger::open(root.path().join("ledger.sqlite")).unwrap();
    let run = ended_run(root.path());
    capture(&mut ledger, HOST, &run);
    assert!(remove_run_entry(&ledger, HOST, &run, &run.join(RUN_METADATA_NAME)).is_err());
    assert!(remove_run_entry(&ledger, HOST, &run, &run.join(CONCLUSION_FILE_NAME)).is_err());
    assert!(run.join(RUN_METADATA_NAME).is_file() && run.join(CONCLUSION_FILE_NAME).is_file());
  }

  #[test]
  fn the_hook_keeps_a_pre_land_checkout_while_its_lock_is_held_and_removes_it_after() {
    let home = tempfile::tempdir().unwrap();
    let home_path = charliebot_core::paths::realpath(home.path());
    let session = home_path.join("sessions").join("s-1");
    let tree = layout::pre_land_tree_dir(&session);
    fs::create_dir_all(&tree).unwrap();
    let lock = File::create(layout::pre_land_lock_path(&session)).unwrap();
    lock.lock().unwrap();
    assert_eq!(
      remove_session_path(&home_path, &tree).unwrap(),
      SessionPathRemoval::Kept(RemovalGuard::RunNotEnded)
    );
    assert!(tree.is_dir());
    drop(lock);
    assert_eq!(remove_session_path(&home_path, &tree).unwrap(), SessionPathRemoval::Removed);
    assert!(!tree.exists());
  }

  #[test]
  fn the_hook_removes_a_captured_entry_of_a_run_under_the_home_and_refuses_a_path_outside_it() {
    let home = tempfile::tempdir().unwrap();
    let home_path = charliebot_core::paths::realpath(home.path());
    let run = home_path.join("sessions").join("s-1").join("data").join("runs").join("run-1");
    fs::create_dir_all(&run).unwrap();
    fs::write(
      run.join(RUN_METADATA_NAME),
      r#"{"id":"run-1","session_id":"s-1","kind":"work","ended_at":"2026-08-01T00:00:00+00:00"}"#,
    )
    .unwrap();
    fs::write(run.join(RAW_LOG_NAME), b"{\"type\":\"usage\"}\n").unwrap();
    fs::write(run.join(RUN_EVENTS_NAME), b"{}\n").unwrap();
    fs::write(run.join(CONCLUSION_FILE_NAME), b"Done.").unwrap();
    let mut ledger = UsageLedger::open(default_ledger_path(&home_path)).unwrap();
    capture(&mut ledger, &host_name().unwrap(), &run);
    ledger.close().unwrap();

    remove_session_path(&home_path, &run.join(RUN_EVENTS_NAME)).unwrap();
    assert!(!run.join(RUN_EVENTS_NAME).exists());
    let outside = home_path.join("sessions").join("s-1").join("chat.jsonl");
    fs::write(&outside, b"{}\n").unwrap();
    assert!(remove_session_path(&home_path, &outside).is_err());
    assert!(outside.is_file());
  }
}
