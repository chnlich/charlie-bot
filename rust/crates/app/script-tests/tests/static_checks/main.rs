//! The static-check table: `dev/check-static.sh --coverage` fails when a workflow runs a static
//! step that the table lacks, or runs a guard by path that neither the table nor the after-tests
//! list names. `dev/check-pre-land.sh` runs the same table before a landing, so a step that the
//! table lacks is a step the landing skips.

use std::path::{Path, PathBuf};

use charliebot_shell_harness::{self as harness, Run, Sandbox};

fn table() -> PathBuf {
  harness::repo_root().join("dev/check-static.sh")
}

/// Runs the coverage check on the workflow at `workflow`.
fn coverage(sandbox: &Sandbox, workflow: &Path) -> Run {
  let mut command = harness::command(table(), &sandbox.env());
  command.arg("--coverage").arg(workflow);
  harness::run(&mut command)
}

/// A workflow file with `body`, in the sandbox.
fn workflow(sandbox: &Sandbox, body: &str) -> PathBuf {
  let path = sandbox.dir("fixture").join("ci.yml");
  std::fs::write(&path, body).unwrap();
  path
}

fn fails_naming(run: &Run, name: &str) {
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains(name), "{}: the output does not name {name}", run.describe());
}

#[test]
#[ignore = "integration"]
fn the_repository_workflow_runs_only_table_steps_and_after_tests_guards() {
  let sandbox = Sandbox::new();
  let run = coverage(&sandbox, &harness::repo_root().join(".github/workflows/ci.yml"));
  assert_eq!(run.code, 0, "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_static_step_the_table_lacks_fails_naming_it() {
  let sandbox = Sandbox::new();
  let file = workflow(&sandbox, "steps:\n  - run: dev/check-static.sh check-missing\n");
  fails_naming(&coverage(&sandbox, &file), "check-missing");
}

#[test]
#[ignore = "integration"]
fn a_guard_run_by_path_fails_naming_it() {
  let sandbox = Sandbox::new();
  let file = workflow(&sandbox, "steps:\n  - run: dev/check-new-guard.sh\n");
  fails_naming(&coverage(&sandbox, &file), "check-new-guard.sh");
}

#[test]
#[ignore = "integration"]
fn an_after_tests_guard_and_a_commented_line_pass() {
  let sandbox = Sandbox::new();
  let file = workflow(
    &sandbox,
    concat!(
      "steps:\n",
      "  - run: dev/check-unit-test-time.mjs --runner node\n",
      "  # run: dev/check-new-guard.sh\n",
    ),
  );
  let run = coverage(&sandbox, &file);
  assert_eq!(run.code, 0, "{}", run.describe());
}
