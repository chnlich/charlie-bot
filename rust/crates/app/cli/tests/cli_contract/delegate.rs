//! `charliebot delegate`: the spawn request, the readback that names a child after a lost response, and the refusal of
//! an explicit session that differs from the run's own.

use std::path::Path;

use serde_json::{Value, json};

use super::stub::start_stub;
use super::support::{Sandbox, run};

/// The task spec the readback fixtures send. A child's recorded goal is this text, so the readback matches the child.
/// The spec names a host path, because a repo-less implement with no path is refused at dispatch.
const SPEC: &str = "## Goal\nDo work.\n\n## Source Files\n- (none)\n\n## Required Behavior\nImplement the requested \
                    behavior and write its result to `$CHARLIEBOT_HOME/results/readback.md`.\n\n## Expected Outputs\n- \
                    (none)\n\n## Acceptance Tests\nRun focused tests.\n\n## Reviewer \
                    Checklist\nCheck the contract.\n\n## Out of Scope\nDo not change unrelated files.\n";

/// The child that `implement` delegation of `SPEC` from session `s1` binds to, and its work run. Both derive from the
/// spec text (`delegate-<sha256 of session, task type and spec>`), so a change to `SPEC` changes them.
const CHILD: &str = "155a1ec9-370c-558c-bf39-989a4a2cf382";
const WORK_RUN: &str = "94d53faf-6ff2-5b6f-ae9e-b9718968512a";

fn child_metadata(id: &str, name: &str, goal: &str, task_type: &str) -> String {
  json!({
    "id": id,
    "name": name,
    "profile": "worker",
    "task_parent_id": "s1",
    "task": {"goal": goal, "task_type": task_type},
  })
  .to_string()
}

fn path_text(path: &Path) -> &str {
  path.to_str().expect("a UTF-8 path")
}

#[test]
#[ignore = "integration"]
fn test_main_posts_task_spec_file_to_delegate_endpoint() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[json!({"status": 200, "body": {"session_id": "w1", "run_id": "r1"}})]);
  sandbox.configure(stub.port, "");
  let task_spec = SPEC
    .replace("## Expected Outputs\n- (none)", "## Expected Outputs\n- /synthetic/task-output.md");
  sandbox.write("home/task_spec.md", &task_spec);
  let repo = sandbox.directory("home/repo");
  let spec = sandbox.home().join("task_spec.md");

  let finished = run(&mut sandbox.charliebot(&[
    "delegate",
    "--session",
    "s1",
    "--repo",
    path_text(&repo),
    "--base-branch",
    "main",
    "--task-spec-file",
    path_text(&spec),
    "--backend",
    "codex-o3",
    "--keep-worktree",
    "0",
  ]));

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  let answer: Value = serde_json::from_str(&finished.stdout).expect("the answer is JSON");
  assert_eq!(answer["session_id"], "w1");
  assert_eq!(answer["run_id"], "r1");
  assert!(
    finished.stderr.contains("expected outputs: [\"/synthetic/task-output.md\"]"),
    "{}",
    finished.stderr
  );
  assert_eq!(stub.routes(), ["POST /api/internal/delegate"]);
  let sent = stub.sent();
  assert_eq!(sent[0].body["session_id"], "s1");
  assert_eq!(sent[0].body["task_type"], "implement");
  assert_eq!(sent[0].body["backend"], "codex-o3");
  assert_eq!(sent[0].body["base_branch"], "main");
  assert_eq!(sent[0].body["description"], task_spec);
}

#[test]
#[ignore = "integration"]
fn test_main_prints_readback_ids_when_the_response_is_lost() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[json!({"drop_after_request": true})]);
  sandbox.configure(stub.port, "");
  sandbox.write("home/task_spec.md", SPEC);
  sandbox.write(
    &format!("home/sessions/{CHILD}/metadata.json"),
    &child_metadata(CHILD, "worker", SPEC, "implement"),
  );
  sandbox.write(&format!("home/sessions/{CHILD}/data/runs/{WORK_RUN}/metadata.json"), "{}");
  let spec = sandbox.home().join("task_spec.md");

  let finished = run(&mut sandbox.charliebot(&[
    "delegate",
    "--session",
    "s1",
    "--task-spec-file",
    path_text(&spec),
    "--keep-worktree",
    "0",
  ]));

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  let answer: Value = serde_json::from_str(&finished.stdout).expect("the answer is JSON");
  assert_eq!(answer["session_id"], CHILD);
  assert_eq!(answer["run_id"], WORK_RUN);
  assert_eq!(stub.routes(), ["POST /api/internal/delegate"]);
}

#[test]
#[ignore = "integration"]
fn test_readback_returns_none_without_the_bound_child() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[json!({"drop_after_request": true})]);
  sandbox.configure(stub.port, "");
  sandbox.write("home/task_spec.md", "## Goal\nA delegation that never landed\n\n## Source Files\n- (none)\n\n## Required Behavior\nDo work.\n\n## Expected Outputs\n- (none)\n\n## Acceptance Tests\nCheck it.\n\n## Reviewer Checklist\nReview it.\n\n## Out of Scope\nNone.\n");
  // A child of the same session with another goal: the request's own child does not exist.
  sandbox.write(
    "home/sessions/6bfc9146-a6a8-5cf8-893e-193d353340a8/metadata.json",
    &child_metadata(
      "6bfc9146-a6a8-5cf8-893e-193d353340a8",
      "other",
      "a different spec entirely",
      "quick-edit",
    ),
  );
  let spec = sandbox.home().join("task_spec.md");

  let finished = run(&mut sandbox.charliebot(&[
    "delegate",
    "--session",
    "s1",
    "--task-spec-file",
    path_text(&spec),
    "--keep-worktree",
    "0",
    "--request-id",
    "delegate-missing",
    "--task-type",
    "quick-edit",
  ]));

  assert_eq!(finished.code, 1);
  assert!(finished.stdout.is_empty(), "{}", finished.stdout);
  let refusal = finished.stderr_json();
  assert_eq!(refusal["code"], "outcome_unknown");
  assert_eq!(refusal["effect"], "unknown");
  assert_eq!(stub.routes(), ["POST /api/internal/delegate"]);
}

#[test]
#[ignore = "integration"]
fn test_readback_returns_outcome_unknown_without_work_run() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[json!({"drop_after_request": true})]);
  sandbox.configure(stub.port, "");
  sandbox.write("home/task_spec.md", SPEC);
  // The request's own child exists, with the spec as its goal, but has started no work run.
  sandbox.write(
    &format!("home/sessions/{CHILD}/metadata.json"),
    &child_metadata(CHILD, "worker", SPEC, "implement"),
  );
  let spec = sandbox.home().join("task_spec.md");

  let finished = run(&mut sandbox.charliebot(&[
    "delegate",
    "--session",
    "s1",
    "--task-spec-file",
    path_text(&spec),
    "--keep-worktree",
    "0",
  ]));

  assert_eq!(finished.code, 1);
  assert!(finished.stdout.is_empty(), "{}", finished.stdout);
  let refusal = finished.stderr_json();
  assert_eq!(refusal["code"], "outcome_unknown");
  assert_eq!(refusal["effect"], "unknown");
  assert_eq!(stub.routes(), ["POST /api/internal/delegate"]);
}

#[test]
#[ignore = "integration"]
fn test_two_same_spec_siblings_readback_binds_to_request_identity() {
  const SPEC_TWICE: &str = "## Goal\nFix the flaky test the same way twice.\n\n## Source Files\n- (none)\n\n## Required \
                            Behavior\nImplement the requested behavior.\n\n## Expected Outputs\n- (none)\n\n## Acceptance \
                            Tests\nRun focused tests.\n\n## Reviewer Checklist\nCheck the contract.\n\n## Out of Scope\nDo \
                            not change unrelated files.\n";
  const SIBLING_ONE: &str = "6b6fdb0e-f71a-55c7-be16-5b91cd073f49";
  const SIBLING_TWO: &str = "55c36fac-985c-5e7f-8c3c-02cc84552e18";
  const SIBLING_TWO_RUN: &str = "ca6fad83-7657-55fb-8530-cd0ee3596335";

  let sandbox = Sandbox::new();
  let stub = start_stub(&[json!({"drop_after_request": true})]);
  sandbox.configure(stub.port, "");
  sandbox.write("home/task_spec.md", SPEC_TWICE);
  // Both siblings carry the same spec; the request's identity names the second one.
  sandbox.write(
    &format!("home/sessions/{SIBLING_ONE}/metadata.json"),
    &child_metadata(SIBLING_ONE, "sibling one", SPEC_TWICE, "quick-edit"),
  );
  sandbox.write(
    &format!("home/sessions/{SIBLING_TWO}/metadata.json"),
    &child_metadata(SIBLING_TWO, "sibling two", SPEC_TWICE, "quick-edit"),
  );
  sandbox
    .write(&format!("home/sessions/{SIBLING_TWO}/data/runs/{SIBLING_TWO_RUN}/metadata.json"), "{}");
  let spec = sandbox.home().join("task_spec.md");

  let finished = run(&mut sandbox.charliebot(&[
    "delegate",
    "--session",
    "s1",
    "--task-spec-file",
    path_text(&spec),
    "--keep-worktree",
    "0",
    "--request-id",
    "sibling-2",
    "--task-type",
    "quick-edit",
  ]));

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  let answer: Value = serde_json::from_str(&finished.stdout).expect("the answer is JSON");
  assert_eq!(answer["session_id"], SIBLING_TWO);
  assert_eq!(answer["run_id"], SIBLING_TWO_RUN);
  assert_eq!(stub.routes(), ["POST /api/internal/delegate"]);
}

#[test]
#[ignore = "integration"]
fn test_main_rejects_explicit_session_against_session_env() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[]);
  sandbox.configure(stub.port, "");
  sandbox.write("home/task_spec.md", SPEC);
  sandbox.directory("home/repo");
  let live = sandbox.directory("home/sessions/live-session");
  let spec = sandbox.home().join("task_spec.md");
  let repo = sandbox.home().join("repo");

  let finished = run(
    sandbox
      .charliebot(&[
        "delegate",
        "--session",
        "archived-session",
        "--repo",
        path_text(&repo),
        "--base-branch",
        "main",
        "--task-spec-file",
        path_text(&spec),
        "--keep-worktree",
        "0",
      ])
      .current_dir(&live)
      .env("CHARLIEBOT_SESSION_ID", "live-session"),
  );

  assert_eq!(finished.code, 2);
  assert!(finished.stdout.is_empty(), "{}", finished.stdout);
  assert!(stub.sent().is_empty(), "a refused delegation sent {:?}", stub.routes());
}
