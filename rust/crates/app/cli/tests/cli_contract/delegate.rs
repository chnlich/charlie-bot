//! `charliebot delegate`: the spawn request, the readback that names a child after a lost response, and the refusal of
//! an explicit session that differs from the run's own.

use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::{Value, json};

use super::stub::start_stub;
use super::support::{CHECKOUT, Finished, Sandbox, run};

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

/// A script-run spec whose `## Test Conditions` section is `section`.
fn script_spec(section: &str) -> String {
  format!(
    "## Goal\nRun the synthetic scripts.\n\n## Source Files\n- (none)\n\n## Test Conditions\n\n{section}\n\n## Required \
     Behavior\nRun each script.\n\n## Expected Outputs\n- (none)\n\n## Acceptance Tests\nCheck it.\n\n## Reviewer \
     Checklist\nReview it.\n\n## Out of Scope\nNone.\n"
  )
}

/// Write a config that routes each call through the `reader` option, a `cc-claude` member, and the worker's call
/// through `worker`: `blind`, a member that cannot read images, or `reader`.
pub(super) fn configure_reader(sandbox: &Sandbox, port: u16, worker: &str) {
  let mut extra = String::from(
    "backends:\n  pools:\n    - {id: reader-pool, label: Reader, members: [reader]}\n  calls:\n",
  );
  extra += &format!("    worker: {worker}\n");
  for call in ["improve", "verify", "review", "cold_read", "judge", "probe", "autoname", "triage"] {
    extra += &format!("    {call}: reader-pool\n");
  }
  extra += "  options:\n    - {id: reader, label: reader, type: cc-claude, billing: payg, model: reader-test}\n    - {id: blind, \
            label: blind, type: charlie-code, model: blind-test}\n";
  sandbox.configure(port, &extra);
}

/// The stub agent CLI that answers the cold read with `answer`, one plain line on stdout.
pub(super) fn write_reader(sandbox: &Sandbox, answer: &str) {
  sandbox.write_executable(
    "bin/claude",
    &format!("#!/bin/sh\n/bin/cat > /dev/null\nprintf '%s\\n' '{answer}'\n"),
  );
}

/// Run `charliebot` with the sandbox's `bin/` as its whole `PATH`, so the stub agent CLI answers the read, and the
/// checkout as its prompt tree.
pub(super) fn reader_command(sandbox: &Sandbox, args: &[&str]) -> Command {
  let mut command = sandbox.charliebot(args);
  command.env("PATH", sandbox.root().join("bin")).env("CHARLIEBOT_REPO_ROOT", CHECKOUT);
  command
}

/// The `delegate` arguments of a script-run dispatch of the spec at `spec`, in session `s1`.
fn script_delegate(spec: &Path) -> Vec<String> {
  [
    "delegate",
    "--session",
    "s1",
    "--task-type",
    "script-run",
    "--task-spec-file",
    path_text(spec),
    "--keep-worktree",
    "0",
  ]
  .into_iter()
  .map(str::to_string)
  .collect()
}

fn run_delegate(sandbox: &Sandbox, args: &[String]) -> Finished {
  let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
  run(&mut reader_command(sandbox, &borrowed))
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
fn test_main_refuses_an_expected_ref_the_worker_cannot_push_before_posting() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[]);
  sandbox.configure(stub.port, "");
  let origin = sandbox.directory("home/origin.git");
  let repo = sandbox.directory("home/repo");
  for args in [
    &["-C", path_text(&origin), "init", "-q", "--bare"][..],
    &["-C", path_text(&repo), "init", "-q"],
    &["-C", path_text(&repo), "remote", "add", "origin", path_text(&origin)],
  ] {
    assert!(Command::new("git").args(args).status().expect("git runs").success());
  }
  let task_spec =
    SPEC.replace("## Expected Outputs\n- (none)", "## Expected Outputs\n- ref:refs/heads/ci-check");
  sandbox.write("home/task_spec.md", &task_spec);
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
    "--keep-worktree",
    "0",
  ]));

  assert_eq!(finished.code, 2, "{}", finished.stderr);
  assert!(finished.stderr.contains("ref:refs/heads/ci-check"), "{}", finished.stderr);
  assert!(finished.stderr.contains("- (none)"), "{}", finished.stderr);
  assert!(stub.routes().is_empty());
}

#[test]
#[ignore = "integration"]
fn test_main_refuses_a_grant_on_the_default_branch_of_an_unlisted_repository() {
  let spawned = json!({"status": 200, "body": {"session_id": "w1", "run_id": "r1"}});
  let stub = start_stub(&[spawned.clone(), spawned.clone(), spawned]);
  let github = "https://github.com/acme/widget.git";
  let delegate = |field: &str, branch: &str| {
    let sandbox = Sandbox::new();
    sandbox.configure(stub.port, field);
    let origin = sandbox.directory("home/origin.git");
    let repo = sandbox.directory("home/repo");
    let instead_of = format!("url.{}.insteadOf", origin.display());
    for args in [
      &["-C", path_text(&origin), "init", "-q", "--bare", "-b", "trunk"][..],
      &["-C", path_text(&repo), "init", "-q"],
      &["-C", path_text(&repo), "config", &instead_of, github],
      &["-C", path_text(&repo), "remote", "add", "origin", github],
      &[
        "-C",
        path_text(&repo),
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.test",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "seed",
      ],
      &["-C", path_text(&repo), "push", "-q", "origin", "HEAD:trunk"],
    ] {
      assert!(Command::new("git").args(args).status().expect("git runs").success(), "{args:?}");
    }
    sandbox.write("home/task_spec.md", SPEC);
    let spec = sandbox.home().join("task_spec.md");
    run(&mut sandbox.charliebot(&[
      "delegate",
      "--session",
      "s1",
      "--repo",
      path_text(&repo),
      "--base-branch",
      "trunk",
      "--task-type",
      "quick-edit",
      "--task-spec-file",
      path_text(&spec),
      "--keep-worktree",
      "0",
      "--force-push-branch",
      branch,
    ]))
  };
  let unlisted = "github:\n  direct_land_repos: []\n";

  let refused = delegate(unlisted, "trunk");
  assert_eq!(refused.code, 2, "{}", refused.stderr);
  assert!(refused.stderr.contains("github.direct_land_repos"), "{}", refused.stderr);
  assert!(stub.routes().is_empty());

  for (field, branch) in
    [(unlisted, "main"), ("github:\n  direct_land_repos: [acme/widget]\n", "trunk"), ("", "trunk")]
  {
    let accepted = delegate(field, branch);
    assert_eq!(accepted.code, 0, "{field:?} {branch}: {}", accepted.stderr);
  }
  assert_eq!(stub.routes().len(), 3);
}

#[test]
#[ignore = "integration"]
fn a_retired_base_branch_is_refused_before_the_request_is_sent() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[json!({})]);
  sandbox.write("home/task_spec.md", SPEC);
  let spec = sandbox.home().join("task_spec.md");
  let repo = sandbox.home().join("repo");
  std::fs::create_dir_all(&repo).expect("repo directory");
  for args in
    [&["init", "-q"][..], &["config", "remote.origin.url", "git@github.com:acme/widget.git"]]
  {
    let status = Command::new("git").args(args).current_dir(&repo).status();
    assert!(status.expect("git runs").success());
  }
  sandbox.configure(
    stub.port,
    "github:\n  retired_branches:\n    acme/widget:\n      old/main: new/main\n",
  );

  let refused = run(&mut sandbox.charliebot(&[
    "delegate",
    "--session",
    "s1",
    "--repo",
    path_text(&repo),
    "--base-branch",
    "origin/old/main",
    "--task-type",
    "quick-edit",
    "--task-spec-file",
    path_text(&spec),
    "--keep-worktree",
    "0",
  ]));

  assert_eq!(refused.code, 2, "{}", refused.stderr);
  assert!(refused.stderr.contains("new/main"), "{}", refused.stderr);
  assert!(stub.routes().is_empty());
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
    "--needs-images",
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
    "--needs-images",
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

#[test]
#[ignore = "integration"]
fn test_a_reader_finding_holds_the_dispatch_with_exit_three_and_one_recorded_read() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[
    json!({"status": 200, "body": {"read": true, "findings": []}}),
    json!({"status": 200, "body": {}}),
  ]);
  configure_reader(&sandbox, stub.port, "blind");
  write_reader(&sandbox, "(1) the page timeout is 60 seconds\n(2) Inspect the layout");
  let spec_text = script_spec("- timeout of 30 seconds | own");
  sandbox.write("home/spec.md", &spec_text);
  let spec = sandbox.home().join("spec.md");

  let finished = run_delegate(&sandbox, &script_delegate(&spec));

  assert_eq!(finished.code, 3, "{}", finished.stderr);
  assert!(finished.stdout.contains("FAIL: the page timeout is 60 seconds"), "{}", finished.stdout);
  assert!(finished.stdout.contains("--needs-images"));
  assert!(finished.stdout.contains("Inspect the layout"));
  assert_eq!(
    stub.routes(),
    ["POST /api/internal/task-conditions/round", "POST /api/internal/web/cold-read-check"]
  );
  let sent = stub.sent();
  let target = fs::canonicalize(&spec).expect("the spec file resolves");
  assert_eq!(sent[0].body["target"], path_text(&target));
  assert_eq!(sent[1].body["name"], "task_conditions");
  assert_eq!(sent[1].body["target"], path_text(&target));
  assert_eq!(sent[1].body["backend"], "reader");
}

#[test]
#[ignore = "integration"]
fn test_a_picture_finding_with_needs_images_dispatches() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[
    json!({"status": 200, "body": {"read": true, "findings": []}}),
    json!({"status": 200, "body": {"session_id": "w1", "run_id": "r1"}}),
  ]);
  configure_reader(&sandbox, stub.port, "blind");
  write_reader(&sandbox, "(1) none\n(2) Inspect the layout");
  let spec_text = script_spec("- (none)");
  sandbox.write("home/spec.md", &spec_text);
  let spec = sandbox.home().join("spec.md");
  let mut args = script_delegate(&spec);
  args.push("--needs-images".to_string());

  let finished = run_delegate(&sandbox, &args);

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  assert_eq!(
    stub.routes(),
    ["POST /api/internal/task-conditions/round", "POST /api/internal/delegate"]
  );
}

#[test]
#[ignore = "integration"]
fn test_a_verify_spec_naming_a_page_with_pictures_dispatches_with_the_flag_and_no_read() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[json!({"status": 400, "body": {"detail": "cannot read images"}})]);
  configure_reader(&sandbox, stub.port, "blind");
  sandbox.write("home/page.html", "<img src=a.png>");
  let page = sandbox.home().join("page.html");
  let entry = format!("## Source Files\n- {}\n", path_text(&page));
  sandbox
    .write("home/spec.md", &script_spec("- (none)").replace("## Source Files\n- (none)\n", &entry));
  let spec = sandbox.home().join("spec.md");

  let finished = run(&mut sandbox.charliebot(&[
    "delegate",
    "--session",
    "s1",
    "--task-spec-file",
    path_text(&spec),
    "--keep-worktree",
    "0",
    "--task-type",
    "verify",
  ]));

  // The first request is the dispatch itself: no read round goes ahead of it.
  assert_eq!(stub.routes()[0], "POST /api/internal/delegate", "{}", finished.stderr);
  assert_eq!(stub.sent()[0].body["needs_images"], true);
  assert!(
    finished.stderr.contains(&format!("because {}", path_text(&page))),
    "{}",
    finished.stderr
  );
}

#[test]
#[ignore = "integration"]
fn test_a_spec_file_held_twice_dispatches_on_its_third_submission_with_the_findings() {
  let sandbox = Sandbox::new();
  let finding = "the page timeout is 60 seconds";
  let stub = start_stub(&[
    json!({"status": 200, "body": {"read": true, "findings": []}}),
    json!({"status": 200, "body": {}}),
    json!({"status": 200, "body": {"read": true, "findings": []}}),
    json!({"status": 200, "body": {}}),
    json!({"status": 200, "body": {"read": false, "findings": [finding]}}),
    json!({"status": 200, "body": {"session_id": "w1", "run_id": "r1"}}),
  ]);
  configure_reader(&sandbox, stub.port, "blind");
  write_reader(&sandbox, &format!("(1) {finding}\n(2) none"));
  let spec_text = script_spec("- timeout of 30 seconds | own");
  sandbox.write("home/spec.md", &spec_text);
  let spec = sandbox.home().join("spec.md");
  let args = script_delegate(&spec);

  let first = run_delegate(&sandbox, &args);
  write_reader(&sandbox, "(1) none\n(2) Inspect the layout");
  let second = run_delegate(&sandbox, &args);
  let third = run_delegate(&sandbox, &args);

  assert_eq!(first.code, 3, "{}", first.stderr);
  assert_eq!(second.code, 3, "{}", second.stderr);
  assert!(second.stdout.contains("--needs-images"));
  assert_eq!(third.code, 0, "{}", third.stderr);
  assert!(
    third.stderr.contains(&format!("recorded finding, dispatching anyway: {finding}")),
    "{}",
    third.stderr
  );
  assert_eq!(
    stub.routes(),
    [
      "POST /api/internal/task-conditions/round",
      "POST /api/internal/web/cold-read-check",
      "POST /api/internal/task-conditions/round",
      "POST /api/internal/web/cold-read-check",
      "POST /api/internal/task-conditions/round",
      "POST /api/internal/delegate",
    ]
  );
}

#[test]
#[ignore = "integration"]
fn test_a_reader_that_fails_exits_one_with_its_reason_and_records_one_round() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[
    json!({"status": 200, "body": {"read": true, "findings": []}}),
    json!({"status": 200, "body": {}}),
  ]);
  configure_reader(&sandbox, stub.port, "blind");
  sandbox
    .write_executable("bin/claude", "#!/bin/sh\n/bin/cat > /dev/null\necho boom >&2\nexit 1\n");
  let spec_text = script_spec("- timeout of 30 seconds | own");
  sandbox.write("home/spec.md", &spec_text);
  let spec = sandbox.home().join("spec.md");

  let finished = run_delegate(&sandbox, &script_delegate(&spec));

  assert_eq!(finished.code, 1);
  assert!(finished.stdout.is_empty(), "{}", finished.stdout);
  let refusal = finished.stderr_json();
  let message = refusal["error"].as_str().expect("the failure names its error");
  assert!(message.contains("the cold read of the task spec gave no answer"), "{message}");
  assert!(message.contains("no cold-read backend answered"), "{message}");
  assert_eq!(
    stub.routes(),
    ["POST /api/internal/task-conditions/round", "POST /api/internal/web/cold-read-check"]
  );
  let sent = stub.sent();
  assert_eq!(sent[1].body["name"], "task_conditions");
  assert_eq!(sent[1].body["backend"], "none");
}

#[test]
#[ignore = "integration"]
fn test_a_replayed_request_starts_no_read() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[json!({"status": 200, "body": {"session_id": "w1", "run_id": "r1"}})]);
  configure_reader(&sandbox, stub.port, "blind");
  let spec_text = script_spec("- timeout of 30 seconds | own");
  sandbox.write("home/spec.md", &spec_text);
  let spec = sandbox.home().join("spec.md");
  let request_id =
    charliebot_store::control_events::derived_delegate_request_id("s1", "script-run", &spec_text);
  let child = charliebot_store::control_events::stable_task_id(Some("s1"), &request_id);
  let work_run =
    charliebot_store::control_events::stable_run_id(&child, &format!("{request_id}:work"));
  sandbox.write(
    &format!("home/sessions/{child}/metadata.json"),
    &child_metadata(&child, "worker", &spec_text, "script-run"),
  );
  sandbox.write(&format!("home/sessions/{child}/data/runs/{work_run}/metadata.json"), "{}");

  let finished = run_delegate(&sandbox, &script_delegate(&spec));

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  assert_eq!(stub.routes(), ["POST /api/internal/delegate"]);
}

#[test]
#[ignore = "integration"]
fn test_none_with_a_clean_read_dispatches() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[
    json!({"status": 200, "body": {"read": true, "findings": []}}),
    json!({"status": 200, "body": {"session_id": "w1", "run_id": "r1"}}),
  ]);
  configure_reader(&sandbox, stub.port, "blind");
  write_reader(&sandbox, "(1) none\n(2) no");
  let spec_text = script_spec("- (none)");
  sandbox.write("home/spec.md", &spec_text);
  let spec = sandbox.home().join("spec.md");

  let finished = run_delegate(&sandbox, &script_delegate(&spec));

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  assert_eq!(
    stub.routes(),
    ["POST /api/internal/task-conditions/round", "POST /api/internal/delegate"]
  );
}

#[test]
#[ignore = "integration"]
fn test_an_implement_spec_without_the_section_dispatches_with_no_read() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[json!({"status": 200, "body": {"session_id": "w1", "run_id": "r1"}})]);
  sandbox.configure(stub.port, "");
  let repo = sandbox.directory("home/repo");
  sandbox.write("home/spec.md", SPEC);
  let spec = sandbox.home().join("spec.md");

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
    "--keep-worktree",
    "0",
  ]));

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  assert_eq!(stub.routes(), ["POST /api/internal/delegate"]);
}

#[test]
#[ignore = "integration"]
fn test_an_implement_spec_with_the_section_has_its_sources_checked() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[]);
  sandbox.configure(stub.port, "");
  let repo = sandbox.directory("home/repo");
  let missing = sandbox.home().join("missing.py");
  let spec_text = script_spec(&format!("- three runs per page | current: {}", missing.display()));
  sandbox.write("home/spec.md", &spec_text);
  let spec = sandbox.home().join("spec.md");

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
    "--keep-worktree",
    "0",
  ]));

  assert_eq!(finished.code, 2);
  assert!(finished.stdout.is_empty(), "{}", finished.stdout);
  let refusal = finished.stderr_json();
  let message = refusal["error"].as_str().expect("the refusal names its error");
  assert!(message.contains("line 9"), "{message}");
  assert!(message.contains("does not exist"), "{message}");
  assert!(stub.sent().is_empty(), "a refused delegation sent {:?}", stub.routes());
}

/// An implement delegation of `SPEC` with a repository.
fn implement_delegate(sandbox: &Sandbox, spec: &Path) -> Vec<String> {
  let repo = sandbox.directory("home/repo");
  let mut args = script_delegate(spec);
  args[4] = "implement".to_string();
  args.extend(["--repo", path_text(&repo), "--base-branch", "main"].map(str::to_string));
  args
}

#[test]
#[ignore = "integration"]
fn test_an_implement_spec_with_pictures_is_held_until_the_flag_is_set() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[
    json!({"status": 200, "body": {"read": true, "findings": []}}),
    json!({"status": 200, "body": {}}),
    json!({"status": 200, "body": {"session_id": "w1", "run_id": "r1"}}),
  ]);
  configure_reader(&sandbox, stub.port, "blind");
  write_reader(&sandbox, "(1) Inspect the layout");
  sandbox.write("home/spec.md", SPEC);
  let mut args = implement_delegate(&sandbox, &sandbox.home().join("spec.md"));

  let held = run_delegate(&sandbox, &args);
  args.push("--needs-images".to_string());
  let flagged = run_delegate(&sandbox, &args);

  assert_eq!(held.code, 3, "{}", held.stderr);
  assert!(held.stdout.contains("--needs-images") && held.stdout.contains("Inspect the layout"));
  assert_eq!(flagged.code, 0, "{}", flagged.stderr);
  assert_eq!(
    stub.routes(),
    [
      "POST /api/internal/task-conditions/round",
      "POST /api/internal/web/cold-read-check",
      "POST /api/internal/delegate",
    ]
  );
}

#[test]
#[ignore = "integration"]
fn test_an_implement_spec_dispatches_with_a_warning_when_the_read_fails() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[
    json!({"status": 200, "body": {"read": true, "findings": []}}),
    json!({"status": 200, "body": {"session_id": "w1", "run_id": "r1"}}),
  ]);
  configure_reader(&sandbox, stub.port, "blind");
  sandbox.write_executable("bin/claude", "#!/bin/sh\n/bin/cat > /dev/null\nexit 1\n");
  sandbox.write("home/spec.md", SPEC);
  let args = implement_delegate(&sandbox, &sandbox.home().join("spec.md"));

  let finished = run_delegate(&sandbox, &args);

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  assert!(finished.stderr.contains("warning: dispatching without asking"), "{}", finished.stderr);
  assert_eq!(
    stub.routes(),
    ["POST /api/internal/task-conditions/round", "POST /api/internal/delegate"]
  );
}

#[test]
#[ignore = "integration"]
fn test_an_implement_spec_for_a_model_that_reads_images_starts_no_read() {
  let sandbox = Sandbox::new();
  let stub = start_stub(&[json!({"status": 200, "body": {"session_id": "w1", "run_id": "r1"}})]);
  configure_reader(&sandbox, stub.port, "reader");
  sandbox.write("home/spec.md", SPEC);
  let args = implement_delegate(&sandbox, &sandbox.home().join("spec.md"));

  let finished = run_delegate(&sandbox, &args);

  assert_eq!(finished.code, 0, "{}", finished.stderr);
  assert_eq!(stub.routes(), ["POST /api/internal/delegate"]);
}
