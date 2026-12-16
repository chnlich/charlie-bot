//! The unit-test time gate, `dev/check-unit-test-time.mjs`, for the rust and node runners. Each
//! case gives the gate a parallel JUnit report with one test at 0.135 s, and a stub in place of
//! the isolated rerun (`cargo nextest` for rust, `node --test` for node) that reports the case's
//! alone time. A shortest alone time above 0.15 s fails the gate. One above 0.1 s and at most
//! 0.15 s is listed by name and time and leaves the gate green.
//!
//! The gate runs under the host's node, found on the PATH the test process started with. The
//! sandbox's PATH puts the stubs first, and the node stub must replace only the gate's own rerun.
//! Each test launches the gate, so each is an integration test.

use std::env;
use std::fs;
use std::path::PathBuf;

use charliebot_shell_harness::{self as harness, Run, Sandbox};

const TEST_NAME: &str = "slow_case";
const RUST_BINARY: &str = "charliebot-example::unit";
const NODE_FILE: &str = "dev/example.test.mjs";
const PARALLEL_TIME: &str = "0.135";

/// The rust rerun: `cargo nextest run` writes its JUnit report under the workspace's target
/// directory.
const RUST_RERUN_STUB: &str = r#"mkdir -p target/nextest/check
cat > target/nextest/check/junit.xml <<XML
<testsuites>
  <testsuite name="charliebot-example::unit">
    <testcase name="slow_case" classname="charliebot-example::unit" time="ALONE"/>
  </testsuite>
</testsuites>
XML
"#;

/// The node rerun: `node --test` writes its JUnit report to the destination the gate names, and the
/// file the gate passes last is the test's file.
const NODE_RERUN_STUB: &str = r##"dest=""
for arg in "$@"; do
  case "$arg" in
    --test-reporter-destination=*) dest="${arg#--test-reporter-destination=}" ;;
  esac
done
file="${@: -1}"
cat > "$dest" <<XML
<testsuites>
  <testsuite name="$file">
    <testcase name="slow_case" classname="$file" file="$file" time="ALONE"/>
  </testsuite>
</testsuites>
XML
"##;

/// The node on the PATH the test process started with, for the gate itself.
fn host_node() -> PathBuf {
  env::var_os("PATH")
    .and_then(|path| {
      env::split_paths(&path).map(|dir| dir.join("node")).find(|candidate| candidate.is_file())
    })
    .expect("node on PATH")
}

fn gate() -> PathBuf {
  harness::repo_root().join("dev/check-unit-test-time.mjs")
}

/// Runs the gate on the parallel report of one test, with the rerun stub of `runner` reporting
/// `alone` seconds.
fn run_gate(runner: &str, alone: &str) -> Run {
  let sandbox = Sandbox::new();
  let workspace = sandbox.dir("workspace");
  let (binary, program, stub) = match runner {
    "rust" => (RUST_BINARY, "cargo", RUST_RERUN_STUB),
    "node" => (NODE_FILE, "node", NODE_RERUN_STUB),
    other => panic!("the gate has no runner {other}"),
  };
  sandbox.stub(program, &stub.replace("ALONE", alone));
  let parallel = sandbox.root().join("parallel.xml");
  let xml = format!(
    r#"<testsuites>
  <testsuite name="{binary}">
    <testcase name="{TEST_NAME}" classname="{binary}" file="{binary}" time="{PARALLEL_TIME}"/>
  </testsuite>
</testsuites>
"#
  );
  fs::write(&parallel, xml).expect("write the parallel report");
  let mut env = sandbox.env();
  env.remove("GITHUB_STEP_SUMMARY");
  let mut command = harness::command(host_node(), &env);
  command
    .arg(gate())
    .args(["--runner", runner, "--junit"])
    .arg(&parallel)
    .arg("--workspace-dir")
    .arg(&workspace);
  harness::run(&mut command)
}

/// The gate names the test on one line with its alone time.
fn lists_test_at(run: &Run, alone: &str) -> bool {
  let time = format!("{alone} s");
  run.stdout.lines().any(|line| line.contains(TEST_NAME) && line.contains(&time))
}

/// A test alone in the reminder band is listed and leaves the gate green.
fn assert_reminder(runner: &str, alone: &str) {
  let run = run_gate(runner, alone);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    lists_test_at(&run, alone),
    "the gate does not list the test at {alone} s: {}",
    run.describe()
  );
}

/// A test alone above the alone limit fails the gate and is named.
fn assert_failure(runner: &str, alone: &str) {
  let run = run_gate(runner, alone);
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    lists_test_at(&run, alone),
    "the gate does not name the test at {alone} s: {}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_rust_test_alone_at_0_12_s_is_listed_and_the_gate_passes() {
  assert_reminder("rust", "0.120");
}

#[test]
#[ignore = "integration"]
fn a_rust_test_alone_at_0_15_s_is_listed_and_the_gate_passes() {
  assert_reminder("rust", "0.150");
}

#[test]
#[ignore = "integration"]
fn a_rust_test_alone_at_0_16_s_fails_the_gate() {
  assert_failure("rust", "0.160");
}

#[test]
#[ignore = "integration"]
fn a_node_test_alone_at_0_12_s_is_listed_and_the_gate_passes() {
  assert_reminder("node", "0.120");
}

#[test]
#[ignore = "integration"]
fn a_node_test_alone_at_0_15_s_is_listed_and_the_gate_passes() {
  assert_reminder("node", "0.150");
}

#[test]
#[ignore = "integration"]
fn a_node_test_alone_at_0_16_s_fails_the_gate() {
  assert_failure("node", "0.160");
}
