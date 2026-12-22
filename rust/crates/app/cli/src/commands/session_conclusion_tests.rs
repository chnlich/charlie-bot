//! The `session conclusion` verb answers for a run whose events log is gone, from the conclusion kept at its end.

use std::fs;

use charliebot_core::config;
use charliebot_store::layout;
use serde_json::json;

use crate::commands::session::{ConclusionArgs, conclusion_in_home};

#[test]
fn session_conclusion_answers_from_the_kept_conclusion_after_the_events_log_is_gone() {
  let home = tempfile::tempdir().expect("a temp home");
  let child_id = "child-session-kept";
  let session_dir = config::sessions_dir_in(home.path()).join(child_id);
  let run = layout::runs_dir(&session_dir).join("run-1");
  fs::create_dir_all(&run).unwrap();
  fs::write(
    run.join(charliebot_store::run_records::RUN_METADATA_NAME),
    json!({ "id": "run-1", "session_id": child_id, "started_at": "2026-11-10T03:00:00Z", "ended_at": "2026-11-10T03:30:00Z" })
      .to_string(),
  )
  .unwrap();
  fs::write(
    run.join(charliebot_store::run_records::RUN_EVENTS_NAME),
    json!({ "type": "result", "result": "Conclusion kept at the run end" }).to_string() + "\n",
  )
  .unwrap();
  charliebot_store::run_conclusion::write_run_conclusion(&run).unwrap();
  fs::remove_file(run.join(charliebot_store::run_records::RUN_EVENTS_NAME)).unwrap();

  let res = conclusion_in_home(
    home.path(),
    &ConclusionArgs { session: child_id.to_string(), run: Some("run-1".to_string()) },
  )
  .unwrap();
  assert_eq!(res, "Conclusion kept at the run end");
  let newest =
    conclusion_in_home(home.path(), &ConclusionArgs { session: child_id.to_string(), run: None })
      .unwrap();
  assert_eq!(newest, "Conclusion kept at the run end");
}
