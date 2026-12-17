//! The unit-test time gate, `dev/check-unit-test-time.mjs`, for the rust and node runners. Each
//! case gives the gate a parallel JUnit report with one test at 0.135 s, and a stub in place of
//! the isolated rerun (`cargo nextest` for rust, `node --test` for node) that reports the case's
//! alone time. A shortest alone time above 0.15 s fails the gate. One above 0.1 s and at most
//! 0.15 s is listed by name and time and leaves the gate green. A report that cannot back a
//! verdict (missing, cut off, without a testcase, or written before the run it names) fails the
//! gate and names its path.
//!
//! The gate runs under the host's node, found on the PATH the test process started with. The
//! sandbox's PATH puts the stubs first, and the node stub must replace only the gate's own rerun.
//! Each test launches the gate, so each is an integration test.

use std::env;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use charliebot_shell_harness::{self as harness, Run, Sandbox};

const TEST_NAME: &str = "slow_case";
const RUST_BINARY: &str = "charliebot-example::unit";
const NODE_FILE: &str = "dev/example.test.mjs";
const PARALLEL_TIME: &str = "0.135";
/// The run start that the rust fixtures name: 2020-01-02T00:00:00Z. A report written now is later.
const RUN_STARTED: &str = "2020-01-02T00:00:00.000+00:00";
/// 2019-12-31T00:00:00Z: a file dated this early is written before `RUN_STARTED`, so it is stale.
const WRITTEN_BEFORE_RUN: u64 = 1_577_750_400;

/// The rust rerun: `cargo nextest run` writes its JUnit report under the workspace's target
/// directory, and the report names the run it made.
const RUST_RERUN_STUB: &str = r#"mkdir -p target/nextest/check
cat > target/nextest/check/junit.xml <<XML
<testsuites timestamp="RUN_STARTED">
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

fn binary_of(runner: &str) -> &'static str {
  match runner {
    "rust" => RUST_BINARY,
    "node" => NODE_FILE,
    other => panic!("the gate has no runner {other}"),
  }
}

/// The rerun stub of `runner` reporting `alone` seconds.
fn rerun_stub(runner: &str, alone: &str) -> String {
  match runner {
    "rust" => RUST_RERUN_STUB.replace("RUN_STARTED", RUN_STARTED).replace("ALONE", alone),
    "node" => NODE_RERUN_STUB.replace("ALONE", alone),
    other => panic!("the gate has no runner {other}"),
  }
}

/// The parallel report of `runner`, with one test at PARALLEL_TIME. nextest's report names the run
/// it came from; node's does not.
fn parallel_report(runner: &str) -> String {
  let binary = binary_of(runner);
  let started =
    if runner == "rust" { format!(" timestamp=\"{RUN_STARTED}\"") } else { String::new() };
  format!(
    r#"<testsuites{started}>
  <testsuite name="{binary}">
    <testcase name="{TEST_NAME}" classname="{binary}" file="{binary}" time="{PARALLEL_TIME}"/>
  </testsuite>
</testsuites>
"#
  )
}

/// Writes `report` as the parallel report of `sandbox` and returns its path.
fn write_parallel(sandbox: &Sandbox, report: &str) -> PathBuf {
  let path = sandbox.root().join("parallel.xml");
  fs::write(&path, report).expect("write the parallel report");
  path
}

/// Runs the gate in `sandbox` on the parallel report at `parallel`, with the rerun stub `rerun`
/// for `runner` on the PATH. `cargo_target_dir` sets CARGO_TARGET_DIR for the run when given.
fn run_gate_on(
  sandbox: &Sandbox,
  runner: &str,
  rerun: &str,
  parallel: &Path,
  cargo_target_dir: Option<&Path>,
) -> Run {
  let workspace = sandbox.dir("workspace");
  let program = if runner == "rust" { "cargo" } else { "node" };
  sandbox.stub(program, rerun);
  let mut env = sandbox.env();
  env.remove("GITHUB_STEP_SUMMARY");
  env.remove("CARGO_TARGET_DIR");
  if let Some(dir) = cargo_target_dir {
    env.insert("CARGO_TARGET_DIR".to_string(), dir.display().to_string());
  }
  let mut command = harness::command(host_node(), &env);
  command
    .arg(gate())
    .args(["--runner", runner, "--junit"])
    .arg(parallel)
    .arg("--workspace-dir")
    .arg(&workspace);
  harness::run(&mut command)
}

fn run_gate(runner: &str, alone: &str) -> Run {
  let sandbox = Sandbox::new();
  let parallel = write_parallel(&sandbox, &parallel_report(runner));
  run_gate_on(&sandbox, runner, &rerun_stub(runner, alone), &parallel, None)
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

/// A parallel report that cannot back a verdict fails the gate with exit 2, and the gate names its
/// path on stderr.
fn assert_unusable_parallel_report(sandbox: &Sandbox, parallel: &Path) {
  let run = run_gate_on(sandbox, "rust", &rerun_stub("rust", "0.120"), parallel, None);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.contains(&parallel.display().to_string()),
    "the gate does not name the report: {}",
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

#[test]
#[ignore = "integration"]
fn a_missing_junit_report_fails_the_gate_and_names_it() {
  let sandbox = Sandbox::new();
  let parallel = sandbox.root().join("parallel.xml");
  assert_unusable_parallel_report(&sandbox, &parallel);
}

#[test]
#[ignore = "integration"]
fn a_junit_report_with_no_testcase_fails_the_gate_and_names_it() {
  let sandbox = Sandbox::new();
  let report = format!("<testsuites timestamp=\"{RUN_STARTED}\">\n</testsuites>\n");
  let parallel = write_parallel(&sandbox, &report);
  assert_unusable_parallel_report(&sandbox, &parallel);
}

#[test]
#[ignore = "integration"]
fn a_truncated_junit_report_fails_the_gate_and_names_it() {
  let sandbox = Sandbox::new();
  let report = format!(
    "<testsuites timestamp=\"{RUN_STARTED}\">\n  <testsuite name=\"{RUST_BINARY}\">\n    \
     <testcase name=\"{TEST_NAME}\" classname=\"{RUST_BINARY}\" time=\"{PARALLEL_TIME}\"/>\n"
  );
  let parallel = write_parallel(&sandbox, &report);
  assert_unusable_parallel_report(&sandbox, &parallel);
}

#[test]
#[ignore = "integration"]
fn a_stale_junit_report_fails_the_gate_and_names_it() {
  let sandbox = Sandbox::new();
  let parallel = write_parallel(&sandbox, &parallel_report("rust"));
  File::options()
    .write(true)
    .open(&parallel)
    .expect("open the parallel report")
    .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(WRITTEN_BEFORE_RUN))
    .expect("date the parallel report");
  assert_unusable_parallel_report(&sandbox, &parallel);
}

#[test]
#[ignore = "integration"]
fn a_rust_rerun_that_writes_no_junit_report_fails_the_gate_and_names_its_path() {
  let sandbox = Sandbox::new();
  let parallel = write_parallel(&sandbox, &parallel_report("rust"));
  let run = run_gate_on(&sandbox, "rust", "exit 0\n", &parallel, None);
  let expected = sandbox.dir("workspace").join("target/nextest/check/junit.xml");
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    run.stdout.contains(&expected.display().to_string()),
    "the gate does not name the rerun report: {}",
    run.describe()
  );
}

/// nextest writes its report under the workspace even when CARGO_TARGET_DIR moves the build
/// directory, so the rerun's report is read there and the gate passes.
#[test]
#[ignore = "integration"]
fn a_rust_rerun_reads_its_report_in_the_workspace_when_cargo_target_dir_is_set() {
  let sandbox = Sandbox::new();
  let parallel = write_parallel(&sandbox, &parallel_report("rust"));
  let target = sandbox.dir("target-alt");
  let run = run_gate_on(&sandbox, "rust", &rerun_stub("rust", "0.120"), &parallel, Some(&target));
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(lists_test_at(&run, "0.120"), "the gate does not list the test: {}", run.describe());
}
