//! Deletes an ended run's files once the run's usage is captured. The run's metadata and its kept conclusion stay, so the
//! run's record and conclusion remain readable after its events log, prompt snapshot and raw log are gone.

use std::fs;
use std::path::Path;

use anyhow::{Context, bail};
use charliebot_core::paths;
use charliebot_services::usage::file_signature;
use charliebot_store::run_conclusion::CONCLUSION_FILE_NAME;
use charliebot_store::run_logs::{self, RAW_LOG_NAME};
use charliebot_store::run_records::{RUN_METADATA_NAME, read_run_record_file};

use crate::ledger::UsageLedger;

/// Delete every entry of the ended run in `run_dir` except its metadata and its kept conclusion, and return how many
/// entries it removed. Refuses a run that has not ended, a run that keeps no conclusion file (its conclusion would be
/// lost with the events log), and a run whose raw log the ledger has not captured in its current state for `host`: the
/// capture is what reads the usage out of that log.
pub fn delete_run_files(ledger: &UsageLedger, host: &str, run_dir: &Path) -> anyhow::Result<usize> {
  let record = read_run_record_file(&run_dir.join(RUN_METADATA_NAME))
    .with_context(|| format!("reading the record of run {}", run_dir.display()))?;
  if record.ended_at.is_none() {
    bail!("run {} has not ended, so its files stay", record.id);
  }
  if !run_dir.join(CONCLUSION_FILE_NAME).is_file() {
    bail!("the conclusion of run {} is not kept, so its files stay", record.id);
  }
  let plain_raw_log = run_dir.join(RAW_LOG_NAME);
  if let Some(metadata) = run_logs::stored_metadata(&plain_raw_log)? {
    let key = paths::utf8(&plain_raw_log)
      .ok_or_else(|| anyhow::anyhow!("path is not valid UTF-8: {}", plain_raw_log.display()))?;
    let stat = file_signature(&metadata);
    let captured = ledger.captured_sigs(host)?;
    let state = captured.get(key);
    if state != Some(&stat) && state != Some(&format!("p2:{stat}")) {
      bail!("the usage of run {} is not captured, so its files stay", record.id);
    }
  }
  let mut removed = 0;
  for entry in fs::read_dir(run_dir).with_context(|| format!("reading {}", run_dir.display()))? {
    let entry = entry.with_context(|| format!("reading {}", run_dir.display()))?;
    let name = entry.file_name();
    if name == RUN_METADATA_NAME || name == CONCLUSION_FILE_NAME {
      continue;
    }
    let path = entry.path();
    if entry.file_type()?.is_dir() {
      fs::remove_dir_all(&path).with_context(|| format!("deleting {}", path.display()))?;
    } else {
      fs::remove_file(&path).with_context(|| format!("deleting {}", path.display()))?;
    }
    removed += 1;
  }
  Ok(removed)
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::path::Path;

  use charliebot_store::run_conclusion::CONCLUSION_FILE_NAME;
  use charliebot_store::run_logs::RAW_LOG_NAME;
  use charliebot_store::run_records::{RUN_EVENTS_NAME, RUN_METADATA_NAME};

  use super::delete_run_files;
  use crate::ledger::UsageLedger;

  const HOST: &str = "test-host";

  /// An ended run with its raw log, events log, conclusion and metadata.
  fn ended_run(root: &Path) -> std::path::PathBuf {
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

  #[test]
  fn a_run_whose_raw_log_is_not_captured_keeps_its_files() {
    let root = tempfile::tempdir().unwrap();
    let ledger = UsageLedger::open(root.path().join("ledger.sqlite")).unwrap();
    let run = ended_run(root.path());
    assert!(delete_run_files(&ledger, HOST, &run).is_err());
    assert!(run.join(RAW_LOG_NAME).is_file());
    assert!(run.join(RUN_EVENTS_NAME).is_file());
  }

  /// Record the run's raw log as captured, as the usage capture does once it has read the log.
  fn capture(ledger: &mut UsageLedger, run: &Path) {
    let raw_log = run.join(RAW_LOG_NAME);
    let stat = charliebot_services::usage::file_signature(&fs::metadata(&raw_log).unwrap());
    ledger
      .record_stored_file(
        HOST,
        raw_log.to_str().unwrap(),
        &format!("p2:{stat}"),
        &[],
        "2026-08-02T00:00:00Z",
      )
      .unwrap();
  }

  #[test]
  fn a_run_without_a_kept_conclusion_keeps_its_files_even_when_its_usage_is_captured() {
    let root = tempfile::tempdir().unwrap();
    let mut ledger = UsageLedger::open(root.path().join("ledger.sqlite")).unwrap();
    let run = ended_run(root.path());
    fs::remove_file(run.join(CONCLUSION_FILE_NAME)).unwrap();
    capture(&mut ledger, &run);
    assert!(delete_run_files(&ledger, HOST, &run).is_err());
    assert!(run.join(RAW_LOG_NAME).is_file());
    assert!(run.join(RUN_EVENTS_NAME).is_file());
  }

  #[test]
  fn a_captured_run_loses_its_files_and_keeps_its_metadata_and_conclusion() {
    let root = tempfile::tempdir().unwrap();
    let mut ledger = UsageLedger::open(root.path().join("ledger.sqlite")).unwrap();
    let run = ended_run(root.path());
    let raw_log = run.join(RAW_LOG_NAME);
    capture(&mut ledger, &run);
    assert_eq!(delete_run_files(&ledger, HOST, &run).unwrap(), 2);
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
    assert!(delete_run_files(&ledger, HOST, &run).is_err());
    assert!(run.join(RAW_LOG_NAME).is_file());
  }
}
