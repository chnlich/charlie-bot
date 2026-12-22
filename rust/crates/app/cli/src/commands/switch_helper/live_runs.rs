//! The live runs a switch records in its `.runs` file. `runs-missing RUNS_FILE` reads a home scan on stdin and prints
//! each `live` line whose run RUNS_FILE does not hold yet, as the scan wrote it. The switch's second read appends those
//! lines, so the file holds every run live when the old server stops.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read as _};

use charliebot_cli_common::exit::CliExit;

use super::common::{exact, failed};

/// The run id a record names: its third tab-separated field. A line with no tab is its own id, as `cut -f3` prints it.
fn run_id(line: &str) -> &str {
  if line.contains('\t') { line.split('\t').nth(2).unwrap_or("") } else { line }
}

/// `runs-missing RUNS_FILE`: the scan on stdin, filtered to the live lines whose run is not in RUNS_FILE. A run that
/// appears twice in the scan is printed once. Prints nothing when RUNS_FILE holds every live run.
pub fn missing(args: &[OsString]) -> Result<(), CliExit> {
  let [runs_file] = exact::<1>(args)?;
  let runs =
    fs::read_to_string(&runs_file).map_err(|error| failed(format!("read {runs_file}: {error}")))?;
  let mut seen: HashSet<&str> = runs.lines().map(run_id).collect();
  let mut scan = String::new();
  io::stdin()
    .read_to_string(&mut scan)
    .map_err(|error| failed(format!("read the scan: {error}")))?;
  for line in scan.lines() {
    if line.split('\t').next() == Some("live") && seen.insert(run_id(line)) {
      println!("{line}");
    }
  }
  Ok(())
}
