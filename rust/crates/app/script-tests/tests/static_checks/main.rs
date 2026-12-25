//! The static-check table: `dev/check-static.sh --coverage` fails when a workflow runs a static
//! step that the table lacks, or runs a guard by path that neither the table nor the after-tests
//! list names. `dev/check-pre-land.sh` runs the same table before a landing, so a step that the
//! table lacks is a step the landing skips.

use std::env;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use charliebot_shell_harness::{self as harness, Env, Run, Sandbox};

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

// The pre-land check: `dev/check-pre-land.sh` runs in a checkout whose static steps and cargo
// runners are stubs. Each stub appends its call to the file that PRE_LAND_CALLS names, so a test
// reads which cargo runner the script chose.

/// A checkout with the pre-land script, a stub `dev/check-static.sh`, a stub
/// `dev/remote-run/cargo-slot.sh`, and a stub `cargo` in the sandbox's stub directory.
fn pre_land_checkout(sandbox: &Sandbox) -> PathBuf {
  let checkout = sandbox.dir("checkout");
  let remote_run = sandbox.dir("checkout/dev/remote-run");
  sandbox.dir("checkout/rust");
  let mut git = harness::command("git", &sandbox.env());
  git.args(["init", "-q"]).current_dir(&checkout);
  let run = harness::run(&mut git);
  assert_eq!(run.code, 0, "{}", run.describe());
  harness::copy_file(
    &harness::repo_root().join("dev/check-pre-land.sh"),
    &checkout.join("dev/check-pre-land.sh"),
  );
  harness::write_executable(
    &checkout.join("dev/check-static.sh"),
    r#"#!/usr/bin/env bash
if [[ $1 == --list ]]; then
  printf 'check-one\n'
fi
"#,
  );
  harness::write_executable(
    &remote_run.join("cargo-slot.sh"),
    r#"#!/usr/bin/env bash
printf 'cargo-slot %s\n' "$*" >> "$PRE_LAND_CALLS"
"#,
  );
  sandbox.stub(
    "cargo",
    r#"printf 'cargo %s\n' "$*" >> "$PRE_LAND_CALLS"
"#,
  );
  checkout
}

/// The file that the stubs of one sandbox append their calls to.
fn calls_file(sandbox: &Sandbox) -> PathBuf {
  sandbox.root().join("calls.log")
}

/// Runs the pre-land script of `checkout` with `env`, and returns the run with the calls its stubs
/// recorded, in order.
fn run_pre_land(sandbox: &Sandbox, checkout: &Path, mut env: Env) -> (Run, Vec<String>) {
  env.insert("PRE_LAND_CALLS".to_string(), calls_file(sandbox).display().to_string());
  let mut command = harness::command("bash", &env);
  command.arg(checkout.join("dev/check-pre-land.sh")).current_dir(checkout);
  let run = harness::run(&mut command);
  let calls_path = calls_file(sandbox);
  let calls = if calls_path.exists() {
    fs::read_to_string(&calls_path)
      .expect("read the recorded calls")
      .lines()
      .map(String::from)
      .collect()
  } else {
    Vec::new()
  };
  (run, calls)
}

/// The cargo calls of a passing pre-land run through `runner`: the format gate, then
/// the structure tests.
fn passing_calls(runner: &str) -> Vec<String> {
  vec![
    format!("{runner} fmt --check"),
    format!("{runner} test -p charliebot-structure --locked -- --include-ignored"),
  ]
}

/// A directory that links the named tools found on the test's PATH and no other program. A PATH of
/// this directory and the stub directory runs the script with no charliebot CLI.
fn link_tools(sandbox: &Sandbox, names: &[&str]) -> PathBuf {
  let dir = sandbox.dir("tools");
  let inherited = env::var_os("PATH").expect("PATH is set");
  for name in names {
    let tool = env::split_paths(&inherited)
      .map(|directory| directory.join(name))
      .find(|candidate| candidate.is_file())
      .unwrap_or_else(|| panic!("{name} is on PATH"));
    symlink(&tool, dir.join(name)).unwrap_or_else(|error| panic!("link {name}: {error}"));
  }
  dir
}

#[test]
#[ignore = "integration"]
fn pre_land_runs_plain_cargo_when_the_charliebot_cli_is_missing() {
  let sandbox = Sandbox::new();
  let checkout = pre_land_checkout(&sandbox);
  let mut env = sandbox.env();
  let tools = link_tools(&sandbox, &["bash", "git", "grep", "mktemp", "rm", "sed", "tee"]);
  env.insert("PATH".to_string(), format!("{}:{}", sandbox.bin().display(), tools.display()));
  let (run, calls) = run_pre_land(&sandbox, &checkout, env);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(calls, passing_calls("cargo"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn pre_land_runs_plain_cargo_when_the_remote_run_key_is_unset() {
  let sandbox = Sandbox::new();
  let checkout = pre_land_checkout(&sandbox);
  sandbox.stub(
    "charliebot",
    r#"printf 'error: config key remote_run.hosts is unset\n' >&2
exit 1
"#,
  );
  let (run, calls) = run_pre_land(&sandbox, &checkout, sandbox.env());
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(calls, passing_calls("cargo"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn pre_land_runs_cargo_slot_when_the_remote_run_hosts_are_set() {
  let sandbox = Sandbox::new();
  let checkout = pre_land_checkout(&sandbox);
  sandbox.stub("charliebot", "printf 'host3\\nhost0\\n'\n");
  let (run, calls) = run_pre_land(&sandbox, &checkout, sandbox.env());
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(calls, passing_calls("cargo-slot"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn pre_land_stops_on_a_remote_run_read_failure_other_than_unset() {
  let sandbox = Sandbox::new();
  let checkout = pre_land_checkout(&sandbox);
  sandbox.stub(
    "charliebot",
    r#"printf 'error: invalid config key remote_run: expected a mapping\n' >&2
exit 1
"#,
  );
  let (run, calls) = run_pre_land(&sandbox, &checkout, sandbox.env());
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains("invalid config key remote_run"), "{}", run.describe());
  assert!(calls.is_empty(), "a cargo group ran after the read failed: {calls:?}");
}
