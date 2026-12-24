use std::fs;
use std::path::Path;

use serde_json::Map;

use super::run_usage_ledger;
use crate::test_support::{feature_context_at, registry};

/// A Claude Code run whose one message holds 30 input tokens while its result says 31.
const MISMATCHED_RUN: &str = r#"{"type": "assistant", "message": {"id": "m1", "model": "vendor/claude-model", "usage": {"input_tokens": 30, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 4}}}
{"type": "result", "usage": {"input_tokens": 31, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 4}}
"#;

/// A capture with a run whose messages do not add up to its result fails the usage handler, and the error names the
/// run and the reason. The other runs are recorded before the capture fails. The cron fire records the outermost
/// context of that error for the bound session, which names the run.
#[tokio::test]
async fn a_capture_with_a_mismatched_run_fails_the_handler_and_names_the_run() {
  let home = tempfile::tempdir().unwrap();
  let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
    .ancestors()
    .nth(4)
    .expect("the crate lies under the repo");
  let features = feature_context_at(home.path(), repo_root, registry());
  let directory = home.path().join("sessions/s1/data/runs/run-claude");
  fs::create_dir_all(&directory).unwrap();
  fs::write(
    directory.join("metadata.json"),
    r#"{"backend": "claude-main", "model": "vendor/claude-model", "started_at": "2026-01-10T08:00:00+00:00", "ended_at": "2026-01-10T09:00:00+00:00", "native_session_id": "native-1"}"#,
  )
  .unwrap();
  fs::write(directory.join("agent.raw.ndjson"), MISMATCHED_RUN).unwrap();

  let error = run_usage_ledger(features, Map::new()).await.unwrap_err();
  let text = format!("{error:#}");
  assert!(text.contains("capturing run run-claude"), "{text}");
  assert!(text.contains("run run-claude does not split"), "{text}");
  assert!(text.contains("its results to 31"), "{text}");
}
