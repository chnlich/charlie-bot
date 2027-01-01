//! The run-log writer's stored-line filter: thinking-token events are omitted, every other line is written.

use super::*;

#[test]
fn run_event_writer_omits_only_thinking_token_events() {
  let dir = tempfile::tempdir().unwrap();
  let path = dir.path().join("events.jsonl");
  let mut file = File::create(&path).unwrap();
  let thinking = json!({"type": "system", "subtype": "thinking_tokens", "estimated_tokens": 1});
  let assistant = json!({"type": "assistant", "subtype": "thinking_tokens"});
  let other_system = json!({"type": "system", "subtype": "compact_boundary"});

  append_run_event(&mut file, &path, &thinking).unwrap();
  append_run_event(&mut file, &path, &assistant).unwrap();
  append_run_event(&mut file, &path, &other_system).unwrap();

  let mut expected = event_line(&assistant);
  expected.extend(event_line(&other_system));
  assert_eq!(fs::read(path).unwrap(), expected);
  assert_eq!(
    thinking["subtype"], "thinking_tokens",
    "the stored-line filter does not mutate forwarded events"
  );
}
