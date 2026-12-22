//! A worker's blocked report begins with `BLOCKED:` followed by the action that blocks the run.

use std::path::Path;

/// Read the run conclusion when its first line declares a blocking action.
pub(crate) fn read_report(run_dir: &Path) -> anyhow::Result<Option<String>> {
  let Some(conclusion) = charliebot_store::run_conclusion::read_run_conclusion(run_dir)? else {
    return Ok(None);
  };
  let Some(first_line) = conclusion.lines().next() else { return Ok(None) };
  let Some(action) = first_line.trim_start().strip_prefix("BLOCKED:") else { return Ok(None) };
  if action.trim().is_empty() {
    return Ok(None);
  }
  Ok(Some(conclusion))
}
