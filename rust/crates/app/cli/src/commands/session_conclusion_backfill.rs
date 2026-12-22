//! The `session conclusion-backfill` verb: keep the conclusion of each ended run in the home that has none kept yet.
//!
//! An ended run keeps its conclusion in `conclusion.md` (see `charliebot_store::run_conclusion`). This verb writes that file
//! for runs that ended before the file existed, from the run's report, findings or events log. A run directory with no run
//! record is skipped and named on stderr, and it stays in place. A run whose events log is already gone and that kept no
//! conclusion cannot be recovered; the verb names each one.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::Context;
use charliebot_cli_common::exit::{CliExit, charliebot_home_or_exit};
use charliebot_core::config;
use charliebot_store::layout;
use charliebot_store::run_conclusion::{
  CONCLUSION_FILE_NAME, read_run_conclusion, write_run_conclusion,
};
use charliebot_store::run_logs;
use charliebot_store::run_records::{RUN_EVENTS_NAME, RUN_METADATA_NAME, read_run_record_file};

/// What one backfill pass did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct BackfillReport {
  /// Runs whose conclusion this pass wrote.
  pub written: usize,
  /// Ended runs that already kept a conclusion.
  pub kept: usize,
  /// Run directories with no run record. The pass leaves each one in place.
  pub skipped: Vec<PathBuf>,
  /// Ended runs whose events log is gone and that kept no conclusion.
  pub unrecoverable: Vec<PathBuf>,
}

/// Keep the conclusion of every ended run under the home's sessions.
pub fn backfill_in_home(home: &Path) -> anyhow::Result<BackfillReport> {
  let mut report = BackfillReport::default();
  for session_dir in subdirs(&config::sessions_dir_in(home))? {
    for run_dir in subdirs(&layout::runs_dir(&session_dir))? {
      let has_record = run_dir
        .join(RUN_METADATA_NAME)
        .try_exists()
        .with_context(|| format!("reading the record of run {}", run_dir.display()))?;
      if !has_record {
        eprintln!("skipped run directory with no run record: {}", run_dir.display());
        report.skipped.push(run_dir);
        continue;
      }
      let record = read_run_record_file(&run_dir.join(RUN_METADATA_NAME))
        .with_context(|| format!("reading the record of run {}", run_dir.display()))?;
      if record.ended_at.is_none() {
        continue;
      }
      if run_dir.join(CONCLUSION_FILE_NAME).is_file() {
        report.kept += 1;
        continue;
      }
      // Without an events log, a conclusion survives only as a report or findings file; otherwise nothing is left.
      let events_gone = run_logs::existing_path(&run_dir.join(RUN_EVENTS_NAME)).is_none();
      if events_gone && read_run_conclusion(&run_dir)?.is_none() {
        report.unrecoverable.push(run_dir);
        continue;
      }
      write_run_conclusion(&run_dir)?;
      report.written += 1;
    }
  }
  Ok(report)
}

/// The `session conclusion-backfill` verb: run the pass, then print each unrecoverable run and the counts.
pub fn run() -> Result<(), CliExit> {
  let home = charliebot_home_or_exit()?;
  let report = backfill_in_home(&home).map_err(|error| CliExit::error(format!("{error:#}")))?;
  print!("{}", backfill_output(&report));
  Ok(())
}

/// The verb's stdout for `report`: one line for each unrecoverable run, then the counts of the pass.
pub fn backfill_output(report: &BackfillReport) -> String {
  let mut output = String::new();
  for run_dir in &report.unrecoverable {
    output.push_str(&format!("no conclusion survives for {}\n", run_dir.display()));
  }
  output.push_str(&format!(
    "written {}, already present {}, skipped {}, unrecoverable {}\n",
    report.written,
    report.kept,
    report.skipped.len(),
    report.unrecoverable.len()
  ));
  output
}

/// The subdirectories of `dir`, or none when `dir` does not exist.
fn subdirs(dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
  let entries = match fs::read_dir(dir) {
    Ok(entries) => entries,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
    Err(error) => return Err(error).with_context(|| format!("reading {}", dir.display())),
  };
  let mut found = Vec::new();
  for entry in entries {
    let path = entry.with_context(|| format!("reading {}", dir.display()))?.path();
    if path.is_dir() {
      found.push(path);
    }
  }
  Ok(found)
}

#[cfg(test)]
mod tests {
  use std::fs;

  use charliebot_store::run_conclusion::CONCLUSION_FILE_NAME;
  use charliebot_store::run_records::{RUN_EVENTS_NAME, RUN_METADATA_NAME};

  use super::*;

  fn write_run(home: &Path, run: &str, ended: bool) -> PathBuf {
    let run_dir = layout::runs_dir(&config::sessions_dir_in(home).join("s-1")).join(run);
    fs::create_dir_all(&run_dir).unwrap();
    let ended_at = if ended { r#","ended_at":"2026-08-01T00:00:00+00:00""# } else { "" };
    fs::write(
      run_dir.join(RUN_METADATA_NAME),
      format!(r#"{{"id":"{run}","session_id":"s-1","kind":"work"{ended_at}}}"#),
    )
    .unwrap();
    run_dir
  }

  #[test]
  fn backfill_keeps_recoverable_conclusions_and_names_the_unrecoverable_runs() {
    let home = tempfile::tempdir().unwrap();
    let from_events = write_run(home.path(), "run-events", true);
    let assistant =
      r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Done."}]}}"#;
    fs::write(from_events.join(RUN_EVENTS_NAME), format!("{assistant}\n")).unwrap();
    let gone = write_run(home.path(), "run-gone", true);
    let kept = write_run(home.path(), "run-kept", true);
    fs::write(kept.join(CONCLUSION_FILE_NAME), "Kept.").unwrap();
    write_run(home.path(), "run-live", false);

    let report = backfill_in_home(home.path()).unwrap();

    assert_eq!(
      report,
      BackfillReport { written: 1, kept: 1, skipped: Vec::new(), unrecoverable: vec![gone] }
    );
    assert_eq!(fs::read_to_string(from_events.join(CONCLUSION_FILE_NAME)).unwrap(), "Done.");
  }

  #[test]
  fn backfill_skips_a_run_directory_with_no_record_and_continues_past_it() {
    let home = tempfile::tempdir().unwrap();
    let recoverable = write_run(home.path(), "run-events", true);
    let assistant =
      r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Done."}]}}"#;
    fs::write(recoverable.join(RUN_EVENTS_NAME), format!("{assistant}\n")).unwrap();
    let orphan =
      layout::runs_dir(&config::sessions_dir_in(home.path()).join("s-1")).join("run-orphan");
    fs::create_dir_all(&orphan).unwrap();
    fs::write(orphan.join(RUN_EVENTS_NAME), format!("{assistant}\n")).unwrap();

    let report = backfill_in_home(home.path()).unwrap();

    assert_eq!(report.skipped, vec![orphan.clone()]);
    assert_eq!(report.written, 1, "{report:?}");
    assert_eq!(fs::read_to_string(recoverable.join(CONCLUSION_FILE_NAME)).unwrap(), "Done.");
    assert!(!orphan.join(CONCLUSION_FILE_NAME).exists());
    assert!(orphan.join(RUN_EVENTS_NAME).is_file(), "the record-less directory stays in place");
  }

  #[test]
  fn the_verb_output_names_the_unrecoverable_runs_and_ends_with_the_counts() {
    let home = tempfile::tempdir().unwrap();
    let recoverable = write_run(home.path(), "run-events", true);
    let assistant =
      r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Done."}]}}"#;
    fs::write(recoverable.join(RUN_EVENTS_NAME), format!("{assistant}\n")).unwrap();
    let gone = write_run(home.path(), "run-gone", true);

    let output = backfill_output(&backfill_in_home(home.path()).unwrap());

    let expected_line = format!("no conclusion survives for {}\n", gone.display());
    assert!(output.contains(&expected_line), "{output}");
    assert!(!output.contains(&recoverable.display().to_string()), "{output}");
    assert!(
      output.ends_with("written 1, already present 0, skipped 0, unrecoverable 1\n"),
      "{output}"
    );
    assert_eq!(fs::read_to_string(recoverable.join(CONCLUSION_FILE_NAME)).unwrap(), "Done.");
    assert!(!gone.join(CONCLUSION_FILE_NAME).exists());
  }
}
