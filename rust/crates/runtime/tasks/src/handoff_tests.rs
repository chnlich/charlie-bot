use std::fs;
use std::sync::Arc;

use charliebot_services::RuntimeHooks;
use charliebot_services::test_home::features_over;
use charliebot_store::layout;
use charliebot_store::metadata::{SessionMetadata, TaskProfile};
use charliebot_store::run_conclusion::CONCLUSION_FILE_NAME;
use charliebot_store::run_records::{RUN_EVENTS_NAME, RunKind};
use serde_json::{Value, json};

use super::{
  FullListLog, HandoffSource, MAX_SUMMARY_PART_BYTES, RunWork, kept_conclusion_summary, summary,
  worker_summary,
};
use crate::test_support::recovery_support::synthetic_run;

#[test]
fn a_run_refused_before_its_first_call_shows_the_earlier_runs_finished_steps() {
  let home = tempfile::tempdir().unwrap();
  let features = features_over(home.path(), Arc::new(RuntimeHooks::new()));
  let meta = SessionMetadata::new("s", "task", TaskProfile::Worker);
  let write = |id: &str, events: &[Value]| {
    let run = synthetic_run(&meta.id, id, RunKind::Work);
    let dir = features.store.run_dir(&meta.id, id);
    fs::create_dir_all(&dir).unwrap();
    fs::write(features.store.run_metadata_path(&meta.id, id), serde_json::to_vec(&run).unwrap())
      .unwrap();
    let lines: String = events.iter().map(|event| format!("{event}\n")).collect();
    fs::write(dir.join(RUN_EVENTS_NAME), lines).unwrap();
    run
  };
  write(
    "run-1",
    &[
      json!({"type": "tool_use", "id": "c1", "name": "exec", "input": {"command": "cargo test"}}),
      json!({"type": "tool_result", "tool_use_id": "c1", "content": "ok"}),
    ],
  );
  let refused = write("run-2", &[]);

  let text = worker_summary(&features, &meta, &refused).unwrap();

  assert!(
    text.contains("done (1):\n- $ exec {\"command\": \"cargo test\"}\nin progress: none"),
    "{text}"
  );
  assert!(text.contains("from run run-1"), "{text}");
}

#[test]
fn a_worker_run_whose_events_log_is_gone_summarizes_its_kept_conclusion() {
  let run_dir = tempfile::tempdir().unwrap();
  fs::write(run_dir.path().join(CONCLUSION_FILE_NAME), "The fix landed.\n").unwrap();

  let summary = kept_conclusion_summary(run_dir.path()).unwrap();

  assert_eq!(summary, "The previous run's conclusion:\n\nThe fix landed.\n");
}

#[test]
fn a_run_with_neither_an_events_log_nor_a_kept_conclusion_cannot_be_summarized() {
  let run_dir = tempfile::tempdir().unwrap();

  assert!(kept_conclusion_summary(run_dir.path()).is_err());
}

#[test]
fn the_done_list_marks_a_failed_step_in_both_result_forms() {
  let call =
    |id: &str| json!({"type": "tool_use", "id": id, "name": "exec", "input": {"command": id}});
  let standalone = [
    call("ok-step"),
    call("bad-step"),
    json!({"type": "tool_result", "tool_use_id": "ok-step", "content": "ok"}),
    json!({"type": "tool_result", "tool_use_id": "bad-step", "content": "no", "is_error": true}),
  ];
  let wrapped = [
    call("ok-step"),
    call("bad-step"),
    json!({"type": "user", "message": {"content": [
      {"type": "tool_result", "tool_use_id": "ok-step", "content": "ok", "is_error": false},
      {"type": "tool_result", "tool_use_id": "bad-step", "content": "no", "is_error": true},
    ]}}),
  ];

  for events in [&standalone[..], &wrapped[..]] {
    let text = RunWork::collect(events).render(None);

    assert!(
      text.contains(
        "done (2):\n- $ exec {\"command\": \"ok-step\"}\n- $ exec {\"command\": \"bad-step\"} (ended with an error, check what took effect)\n"
      ),
      "{text}"
    );
  }
}

#[test]
fn a_hook_event_is_neither_a_step_nor_the_step_in_progress() {
  let events = [
    json!({"type": "tool_use", "id": "cut", "name": "exec", "input": {"command": "cargo test"}}),
    json!({"type": "tool_use", "id": "ba87ad88-b615-4179-828b-f680dcb79859",
      "name": "Hook block: charliebot scan-guard (pre_tool)", "input": null,
      "timestamp": "2026-12-25T07:29:57.887763+00:00"}),
    json!({"type": "tool_use", "id": "ran", "name": "Ran hook: charliebot scan-guard (pre_tool)", "input": null}),
    json!({"type": "tool_use", "id": "replaced", "name": "Hook replaced tool input: charliebot foreground-cap (pre_tool)",
      "input": null}),
    json!({"type": "tool_use", "id": "failed", "name": "Hook failed: charliebot scan-guard (pre_tool)", "input": null}),
  ];

  let text = RunWork::collect(&events).render(None);

  assert!(
    text.contains("in progress: $ exec {\"command\": \"cargo test\"} (no result yet)"),
    "{text}"
  );
  assert!(!text.to_lowercase().contains("hook"), "{text}");
}

#[test]
fn a_message_in_the_middle_of_a_turn_keeps_the_steps_before_it() {
  let home = tempfile::tempdir().unwrap();
  let features = features_over(home.path(), Arc::new(RuntimeHooks::new()));
  let meta = SessionMetadata::new("s", "task", TaskProfile::Manager);
  let chat_log = layout::chat_events_path(&features.store.session_dir(&meta.id));
  fs::create_dir_all(chat_log.parent().unwrap()).unwrap();
  let input = |id: &str| json!({"type": "user", "id": id, "content": id});
  let call =
    |id: &str| json!({"type": "tool_use", "id": id, "name": "exec", "input": {"command": id}});
  let done = |id: &str| json!({"type": "tool_result", "tool_use_id": id, "content": "ok"});
  let delivered = json!({"type": "input_delivered", "run_id": "run-1", "input_event_id": "late"});
  let events = [
    input("first"),
    input("second"),
    call("before"),
    done("before"),
    input("late"),
    delivered,
    call("after"),
    done("after"),
  ];
  let lines: String = events.iter().map(|event| format!("{event}\n")).collect();
  fs::write(chat_log, lines).unwrap();
  let mut run = synthetic_run(&meta.id, "run-1", RunKind::ManagerTurn);
  run.input_event_ids = ["first", "second", "late"].map(String::from).to_vec();

  let text = summary(&features, &meta, &HandoffSource::ManagerTurnStart { run: &run }).unwrap();

  assert!(
    text.contains(
      "done (2):\n- $ exec {\"command\": \"before\"}\n- $ exec {\"command\": \"after\"}\n"
    ),
    "{text}"
  );
}

#[test]
fn the_summary_pairs_standalone_tool_lines_by_order() {
  let events = vec![
    json!({"type": "tool_use", "name": "Bash", "input": {"command": "cargo test"}}),
    json!({"type": "tool_result", "tool_name": "Bash", "content": "ok"}),
    json!({"type": "tool_use", "name": "Read", "input": {"file_path": "/synthetic/a.rs"}}),
  ];

  let text = RunWork::collect(&events).render(Some("fix the failing test"));

  assert_eq!(
    text,
    "Handoff summary:\ngoal: fix the failing test\ndone (1):\n- $ Bash cargo test\nin progress: $ Read \
     {\"file_path\": \"/synthetic/a.rs\"} (no result yet)\nfiles: /synthetic/a.rs"
  );
}

#[test]
fn the_summary_pairs_standalone_tool_lines_by_their_ids() {
  let events = vec![
    json!({"type": "tool_use", "id": "call-1", "name": "exec", "input": {"command": "cargo test"}}),
    json!({"type": "tool_use", "id": "call-2", "name": "exec", "input": {"command": "cargo fmt"}}),
    json!({"type": "tool_use", "id": "call-3", "name": "exec", "input": {"command": "cargo clippy"}}),
    json!({"type": "tool_result", "tool_use_id": "call-3", "tool_name": "exec", "content": "ok"}),
    json!({"type": "tool_result", "tool_use_id": "call-9", "tool_name": "exec", "content": "orphan"}),
    json!({"type": "tool_result", "tool_use_id": "call-1", "tool_name": "exec", "content": "ok"}),
  ];

  let text = RunWork::collect(&events).render(Some("fix the lint"));

  assert_eq!(
    text,
    "Handoff summary:\ngoal: fix the lint\ndone (2):\n- $ exec {\"command\": \"cargo test\"}\n- $ exec \
     {\"command\": \"cargo clippy\"}\nin progress: $ exec {\"command\": \"cargo fmt\"} (no result yet)\nfiles: none"
  );
}

#[test]
fn the_summary_without_a_goal_names_none() {
  let events =
    vec![json!({"type": "tool_use", "name": "Bash", "input": {"command": "cargo test"}})];

  let text = RunWork::collect(&events).render(None);

  assert!(text.starts_with("Handoff summary:\ndone (0):"), "{text}");
  assert!(!text.contains("goal:"), "{text}");
}

#[test]
fn the_summary_goal_line_skips_blank_lines_and_markdown_headings() {
  let events =
    vec![json!({"type": "tool_use", "name": "Bash", "input": {"command": "cargo test"}})];

  let spec = "## Goal\n\nFix the failing test.\n\n## Expected Outputs\n\n- (none)";
  let text = RunWork::collect(&events).render(Some(spec));
  assert!(text.contains("goal: Fix the failing test.\n"), "{text}");

  let text = RunWork::collect(&events).render(Some("Fix the failing test."));
  assert!(text.contains("goal: Fix the failing test.\n"), "{text}");

  let headings_only = "## Goal\n## Scope";
  let text = RunWork::collect(&events).render(Some(headings_only));
  assert!(text.contains("goal: ## Goal\n"), "{text}");
}

#[test]
fn the_summary_pairs_assistant_blocks_by_tool_use_id() {
  let events = vec![
    json!({"type": "assistant", "message": {"content": [
      {"type": "text", "text": "Two reads."},
      {"type": "tool_use", "id": "call-1", "name": "Read", "input": {"file_path": "/synthetic/a.rs"}},
      {"type": "tool_use", "id": "call-2", "name": "Read", "input": {"file_path": "/synthetic/b.rs"}},
    ]}}),
    json!({"type": "user", "message": {"content": [
      {"type": "tool_result", "tool_use_id": "call-2", "content": "b"},
    ]}}),
  ];

  let text = RunWork::collect(&events).render(Some("read both"));

  assert!(text.contains("done (1):\n- $ Read {\"file_path\": \"/synthetic/b.rs\"}"), "{text}");
  assert!(
    text.contains("in progress: $ Read {\"file_path\": \"/synthetic/a.rs\"} (no result yet)"),
    "{text}"
  );
  assert!(text.contains("files: /synthetic/a.rs, /synthetic/b.rs"), "{text}");
}

#[test]
fn a_900_command_run_summary_keeps_its_newest_steps_within_the_part_bound() {
  let mut events = Vec::new();
  for index in 0..900 {
    let id = format!("call-{index}");
    // Each command runs past the line cap and touches its own file, so both list parts exceed the bound.
    let command = format!("cargo test --package synthetic-{index:04} -- {}", "x".repeat(320));
    let path = format!("/synthetic/crates/module_{index:04}/src/lib.rs");
    events.push(json!({"type": "assistant", "message": {"content": [
      {"type": "tool_use", "id": id, "name": "Bash", "input": {"command": command, "file_path": path}},
    ]}}));
    events.push(json!({"type": "user", "message": {"content": [
      {"type": "tool_result", "tool_use_id": id, "content": "ok", "is_error": index == 899},
    ]}}));
  }
  let in_progress = "cargo clippy --package synthetic-in-progress";
  events.push(json!({"type": "assistant", "message": {"content": [
    {"type": "tool_use", "id": "call-900", "name": "Bash", "input": {"command": in_progress}},
  ]}}));

  let text =
    RunWork::collect(&events).located_in(FullListLog::RunEvents).render(Some("synthetic goal"));

  assert!(text.len() <= 4 * MAX_SUMMARY_PART_BYTES, "{text}");
  let done_part = &text[text.find("done (").unwrap()..text.find("\nin progress: ").unwrap()];
  let files_part = &text[text.rfind("\nfiles").unwrap() + 1..];
  assert!(done_part.len() <= MAX_SUMMARY_PART_BYTES, "{done_part}");
  assert!(files_part.len() <= MAX_SUMMARY_PART_BYTES, "{files_part}");

  let kept_steps = done_part.matches("- $ Bash cargo test --package synthetic-").count();
  let omitted_steps = 900 - kept_steps;
  assert!(kept_steps > 0 && omitted_steps > 0, "{done_part}");
  let done_label = done_part.lines().next().unwrap();
  assert!(
    states_number(done_label, 900) && states_number(done_label, omitted_steps),
    "{done_label}"
  );
  assert!(done_label.contains(FullListLog::RunEvents.name()), "{done_label}");
  assert!(done_part.contains("synthetic-0899"), "the newest finished step stays: {done_part}");
  assert!(
    done_part.ends_with("… (ended with an error, check what took effect)"),
    "a cut step keeps its error mark: {done_part}"
  );
  assert!(!text.contains("synthetic-0000"), "the oldest finished step is cut: {text}");
  assert!(
    text
      .contains("in progress: $ Bash cargo clippy --package synthetic-in-progress (no result yet)"),
    "{text}"
  );

  let kept_files = files_part.matches("/synthetic/crates/module_").count();
  let omitted_files = 900 - kept_files;
  assert!(kept_files > 0 && omitted_files > 0, "{files_part}");
  assert!(
    states_number(files_part, 900) && states_number(files_part, omitted_files),
    "{files_part}"
  );
  assert!(files_part.contains(FullListLog::RunEvents.name()), "{files_part}");
  assert!(files_part.contains("module_0899"), "the newest touched file stays: {files_part}");
  assert!(!files_part.contains("module_0000"), "the oldest touched file is cut: {files_part}");
}

/// Whether `text` states `number` as a whole number, so `90` does not match `900`.
fn states_number(text: &str, number: usize) -> bool {
  text.split(|c: char| !c.is_ascii_digit()).any(|token| token == number.to_string())
}

#[test]
fn the_summary_joins_a_continued_row() {
  let events = [
    json!({"type": "assistant", "timestamp": "t1", "message": {"content": [{"type": "text", "text": "First sentence."}]}}),
    json!({"type": "assistant", "timestamp": "t2", "continues_text": true,
    "message": {"content": [{"type": "text", "text": " The rest."}]}}),
  ];
  let text = RunWork::collect(&events).render(None);
  assert!(text.contains("First sentence. The rest."), "{text}");
}
