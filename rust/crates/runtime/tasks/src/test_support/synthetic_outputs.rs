//! Shared expected-output and conclusion fixtures for task tests.

use charliebot_store::{Store, run_records};
use serde_json::json;

use charliebot_store::run_conclusion::REPORT_FILE_NAME;

/// A task-spec text whose fixture declares no output files.
pub fn task_spec_markdown(goal: &str) -> String {
  format!("{}\n\n## Expected Outputs\n- (none)\n", goal.trim_end())
}

/// Give a successful run a conclusion when the fixture has no report or events.
pub fn write_synthetic_conclusion(
  store: &Store,
  session_id: &str,
  run_id: &str,
) -> anyhow::Result<()> {
  let run_dir = store.run_dir(session_id, run_id);
  let events = run_dir.join(run_records::RUN_EVENTS_NAME);
  if !run_dir.join(REPORT_FILE_NAME).is_file()
    && (!events.is_file() || std::fs::metadata(&events)?.len() == 0)
  {
    std::fs::create_dir_all(&run_dir)?;
    std::fs::write(
      &events,
      format!("{}\n", json!({"type": "result", "result": "Synthetic run conclusion."})),
    )?;
  }
  Ok(())
}
