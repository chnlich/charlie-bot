//! `charliebot compaction-context` for a session with no log: the command exits non-zero and names the missing log.

use super::support::{Sandbox, run};

#[test]
#[ignore = "integration"]
fn test_missing_session_log_exits_nonzero_with_stderr_reason() {
  let sandbox = Sandbox::new();

  let finished = run(&mut sandbox.charliebot(&[
    "compaction-context",
    "--session",
    "missing-session",
    "--slot",
    "1",
  ]));

  assert_eq!(finished.code, 1, "{}", finished.stderr);
  assert!(finished.stdout.is_empty(), "{}", finished.stdout);
  assert!(finished.stderr.contains("chat_events.jsonl"), "{}", finished.stderr);
}
