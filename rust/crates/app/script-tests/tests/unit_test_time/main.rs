//! The unit-test time gate, `dev/check-unit-test-time.mjs`, for the rust and node runners. Each
//! case gives the gate a parallel JUnit report with one test at 0.135 s, and a stub in place of
//! the isolated rerun (`cargo nextest` for rust, `node --test` for node) that reports the case's
//! alone time. A shortest alone time above 0.15 s fails the gate. One above 0.1 s and at most
//! 0.15 s is listed by name and time and leaves the gate green. A report that cannot back a
//! verdict (missing, cut off, without a testcase, or written before the run it names) fails the
//! gate and names its path. A rust rerun of many suspects runs them in chunks, one nextest run per
//! chunk with its own report; the cases of that are at the end of the file.
//!
//! On a pull request the gate gets `--touched-base <sha>`: a test whose definition the diff from
//! that commit touches is judged at 0.1 s alone, and the other tests at 0.15 s. The last two cases
//! of the file run the gate on a repository with one edited test and one untouched test.
//!
//! With `--handoff` an untouched test that is only slow does not fail the gate: it is written to the
//! handoff file, and `--recheck` on that file, which CI runs on a second machine, fails it when it
//! is slow there too.
//!
//! The gate runs under the host's node, found on the PATH the test process started with. The
//! sandbox's PATH puts the stubs first, and the node stub must replace only the gate's own rerun.
//! Each test launches the gate, so each is an integration test.

use std::env;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;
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
/// for `runner` on the PATH. `cargo_target_dir` sets CARGO_TARGET_DIR for the run when given, and
/// `touched_base` passes `--touched-base` with that commit when given. The gate runs in the
/// workspace, the repository of the touched cases.
fn run_gate_on(
  sandbox: &Sandbox,
  runner: &str,
  rerun: &str,
  parallel: &Path,
  cargo_target_dir: Option<&Path>,
  touched_base: Option<&str>,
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
    .arg(&workspace)
    .current_dir(&workspace);
  if let Some(base) = touched_base {
    command.args(["--touched-base", base]);
  }
  harness::run(&mut command)
}

fn run_gate(runner: &str, alone: &str) -> Run {
  let sandbox = Sandbox::new();
  let parallel = write_parallel(&sandbox, &parallel_report(runner));
  run_gate_on(&sandbox, runner, &rerun_stub(runner, alone), &parallel, None, None)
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
  let run = run_gate_on(sandbox, "rust", &rerun_stub("rust", "0.120"), parallel, None, None);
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
  let run = run_gate_on(&sandbox, "rust", "exit 0\n", &parallel, None, None);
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
  let run =
    run_gate_on(&sandbox, "rust", &rerun_stub("rust", "0.120"), &parallel, Some(&target), None);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(lists_test_at(&run, "0.120"), "the gate does not list the test: {}", run.describe());
}

/// Suspects in a many-suspect run. Their filter, as the gate builds it, is over 128 KiB, the most
/// one argument may hold on Linux, so a single nextest run cannot take all of them.
const MANY_SUSPECTS: usize = 1000;
const MANY_PREFIX: &str = "many_case";

/// The names of a many-suspect run, in report order. The last one ends in `_slow` when `slow_last`.
fn many_names(slow_last: bool) -> Vec<String> {
  let padding = "p".repeat(120);
  (0..MANY_SUSPECTS)
    .map(|index| {
      let suffix = if slow_last && index + 1 == MANY_SUSPECTS { "_slow" } else { "" };
      format!("{MANY_PREFIX}_{index:04}_{padding}{suffix}")
    })
    .collect()
}

/// A rust parallel report with one testcase for each of `names`, each at PARALLEL_TIME, in order.
fn rust_parallel_report(names: &[String]) -> String {
  let rows: String = names
    .iter()
    .map(|name| {
      format!(
        "    <testcase name=\"{name}\" classname=\"{RUST_BINARY}\" time=\"{PARALLEL_TIME}\"/>\n"
      )
    })
    .collect();
  format!(
    "<testsuites timestamp=\"{RUN_STARTED}\">\n  <testsuite name=\"{RUST_BINARY}\">\n{rows}  \
     </testsuite>\n</testsuites>\n"
  )
}

/// The rust rerun of one chunk. The chunk's filter is the last argument, and the report holds one
/// testcase for each `test(=name)` term of it: 0.160 s for a name ending in `_slow`, else 0.120 s.
const RUST_CHUNK_STUB: &str = r##"filter="${@: -1}"
names=$(printf '%s\n' "$filter" | grep -o 'test(=[^)]*)' | sed -e 's/^test(=//' -e 's/)$//')
mkdir -p target/nextest/check
{
  printf '<testsuites timestamp="RUN_STARTED">\n  <testsuite name="RUST_BINARY">\n'
  printf '%s\n' "$names" | while IFS= read -r name; do
    case "$name" in
      *_slow) time=0.160 ;;
      *) time=0.120 ;;
    esac
    printf '    <testcase name="%s" classname="RUST_BINARY" time="%s"/>\n' "$name" "$time"
  done
  printf '  </testsuite>\n</testsuites>\n'
} > target/nextest/check/junit.xml
"##;

fn rust_chunk_stub() -> String {
  RUST_CHUNK_STUB.replace("RUN_STARTED", RUN_STARTED).replace("RUST_BINARY", RUST_BINARY)
}

/// Runs the gate on a parallel report of `names`, with `rerun` as the rust rerun.
fn run_many_gate(sandbox: &Sandbox, names: &[String], rerun: &str) -> Run {
  let parallel = write_parallel(sandbox, &rust_parallel_report(names));
  run_gate_on(sandbox, "rust", rerun, &parallel, None, None)
}

/// The number of lines of `run`'s output that name a test with `prefix`: one for each judged
/// suspect.
fn judged_count(run: &Run, prefix: &str) -> usize {
  run.stdout.lines().filter(|line| line.contains(prefix)).count()
}

fn assert_filter_over_argument_limit(names: &[String]) {
  let filter: Vec<String> =
    names.iter().map(|name| format!("(test(={name}) and binary_id(={RUST_BINARY}))")).collect();
  let bytes = filter.join(" or ").len();
  assert!(bytes > 128 * 1024, "the fixture's filter is {bytes} bytes, under one argument's limit");
}

/// A filter over 128 KiB runs in chunks, and every suspect of every chunk is judged: each one is
/// listed and the gate passes.
#[test]
#[ignore = "integration"]
fn many_suspects_whose_filter_exceeds_128_kib_pass_the_gate_in_chunks_when_all_are_fast() {
  let sandbox = Sandbox::new();
  let names = many_names(false);
  assert_filter_over_argument_limit(&names);
  let run = run_many_gate(&sandbox, &names, &rust_chunk_stub());
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(judged_count(&run, MANY_PREFIX), MANY_SUSPECTS, "{}", run.describe());
}

/// The slow suspect is the last of the report, so the last chunk holds it. It fails the gate, and
/// the other suspects are still judged.
#[test]
#[ignore = "integration"]
fn a_slow_suspect_in_the_last_chunk_fails_the_gate_among_many_suspects() {
  let sandbox = Sandbox::new();
  let names = many_names(true);
  assert_filter_over_argument_limit(&names);
  let slow = names.last().expect("the report has a last suspect");
  let run = run_many_gate(&sandbox, &names, &rust_chunk_stub());
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    run.stdout.lines().any(|line| line.contains(slow.as_str()) && line.contains("0.160 s")),
    "the gate does not name the slow suspect at 0.160 s: {}",
    run.describe()
  );
  assert_eq!(judged_count(&run, MANY_PREFIX), MANY_SUSPECTS, "{}", run.describe());
}

/// The first chunk writes its report, and the second chunk's run writes none. The report of the
/// first chunk is removed before the second chunk runs, so the gate does not read it again: the
/// second chunk fails the gate and the gate names the report path.
#[test]
#[ignore = "integration"]
fn a_later_chunk_without_a_junit_report_fails_the_gate_and_names_its_path() {
  let sandbox = Sandbox::new();
  let names = many_names(false);
  assert_filter_over_argument_limit(&names);
  let first_chunk_ran = sandbox.root().join("first-chunk-ran");
  let stub = format!(
    "if [ -e '{marker}' ]; then exit 0; fi\ntouch '{marker}'\n{chunk}",
    marker = first_chunk_ran.display(),
    chunk = rust_chunk_stub(),
  );
  let run = run_many_gate(&sandbox, &names, &stub);
  let expected = sandbox.dir("workspace").join("target/nextest/check/junit.xml");
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    run.stdout.contains(&expected.display().to_string()),
    "the gate does not name the chunk's report: {}",
    run.describe()
  );
}

/// The file of the touched cases, relative to the repository that holds them.
const TOUCHED_RUST_FILE: &str = "src/lib.rs";
const TOUCHED_NODE_FILE: &str = "dev/example.test.mjs";

/// Runs git in `repo` with a fixed identity and returns its trimmed stdout.
fn git(repo: &Path, args: &[&str]) -> String {
  let output = Command::new("git")
    .args(["-c", "user.name=gate-test", "-c", "user.email=gate-test@example.invalid"])
    .args(["-c", "commit.gpgsign=false"])
    .args(args)
    .current_dir(repo)
    .output()
    .expect("run git");
  assert!(
    output.status.success(),
    "git {args:?} failed: {}",
    String::from_utf8_lossy(&output.stderr)
  );
  String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn write_file(workspace: &Path, relative: &str, body: &str) {
  let path = workspace.join(relative);
  fs::create_dir_all(path.parent().expect("a file under the workspace"))
    .expect("create the directory");
  fs::write(&path, body).expect("write the file");
}

/// Makes `workspace` a repository whose base commit holds `slow_case` in the runner's file. A second
/// commit edits that test when `edit_test` is set, and adds an unrelated file otherwise. Returns the
/// base commit.
fn touched_repo(workspace: &Path, runner: &str, edit_test: bool) -> String {
  let (file, unrelated, base, edited) = match runner {
    "rust" => (
      TOUCHED_RUST_FILE,
      "src/unrelated.rs",
      "#[test]\nfn slow_case() {\n  assert!(true);\n}\n",
      "#[test]\nfn slow_case() {\n  assert!(true);\n  // edited by the change\n}\n",
    ),
    "node" => (
      TOUCHED_NODE_FILE,
      "dev/unrelated.mjs",
      "test('slow_case', () => {\n  assert.ok(true);\n});\n",
      "test('slow_case', () => {\n  assert.ok(true);\n  // edited by the change\n});\n",
    ),
    other => panic!("the gate has no runner {other}"),
  };
  git(workspace, &["init", "-q"]);
  if runner == "rust" {
    write_file(
      workspace,
      "Cargo.toml",
      "[package]\nname = \"charliebot-example\"\nversion = \"0.1.0\"\n",
    );
  }
  write_file(workspace, file, base);
  git(workspace, &["add", "-A"]);
  git(workspace, &["commit", "-q", "-m", "base"]);
  let base_commit = git(workspace, &["rev-parse", "HEAD"]);
  if edit_test {
    write_file(workspace, file, edited);
  } else {
    write_file(workspace, unrelated, "// not a test\n");
  }
  git(workspace, &["add", "-A"]);
  git(workspace, &["commit", "-q", "-m", "change"]);
  base_commit
}

/// The parallel report of the touched cases: `slow_case` at PARALLEL_TIME, named the way the runner's
/// report names it in `workspace`.
fn touched_parallel_report(runner: &str, workspace: &Path) -> String {
  match runner {
    "rust" => parallel_report("rust"),
    "node" => {
      let file = workspace.join(TOUCHED_NODE_FILE).display().to_string();
      format!(
        "<testsuites>\n  <testsuite name=\"{file}\">\n    <testcase name=\"{TEST_NAME}\" \
         classname=\"{file}\" file=\"{file}\" time=\"{PARALLEL_TIME}\"/>\n  </testsuite>\n</testsuites>\n"
      )
    }
    other => panic!("the gate has no runner {other}"),
  }
}

/// Runs the gate on the touched cases, judging the change from the base commit: `slow_case` is
/// edited by the change when `edit_test` is set, and alone at `alone` seconds in the rerun.
fn run_touched_gate(runner: &str, edit_test: bool, alone: &str) -> Run {
  let sandbox = Sandbox::new();
  let workspace = sandbox.dir("workspace");
  let base = touched_repo(&workspace, runner, edit_test);
  let parallel = write_parallel(&sandbox, &touched_parallel_report(runner, &workspace));
  run_gate_on(&sandbox, runner, &rerun_stub(runner, alone), &parallel, None, Some(&base))
}

/// A test the pull request edits is judged at 0.1 s alone: at 0.12 s it fails the gate, on both
/// runners, and the gate names it.
#[test]
#[ignore = "integration"]
fn a_test_the_change_edits_alone_at_0_12_s_fails_the_gate_on_both_runners() {
  for runner in ["rust", "node"] {
    let run = run_touched_gate(runner, true, "0.120");
    assert_eq!(run.code, 1, "{runner}: {}", run.describe());
    assert!(
      lists_test_at(&run, "0.120"),
      "{runner}: the gate does not name the test: {}",
      run.describe()
    );
  }
}

/// A test the pull request leaves alone keeps the 0.15 s limit: at 0.12 s it is listed and the gate
/// passes, on both runners.
#[test]
#[ignore = "integration"]
fn a_test_the_change_leaves_alone_at_0_12_s_is_listed_and_the_gate_passes_on_both_runners() {
  for runner in ["rust", "node"] {
    let run = run_touched_gate(runner, false, "0.120");
    assert_eq!(run.code, 0, "{runner}: {}", run.describe());
    assert!(
      lists_test_at(&run, "0.120"),
      "{runner}: the gate does not list the test: {}",
      run.describe()
    );
  }
}

/// The file the gate writes beside the parallel report, which CI uploads for the landing gate. The
/// gate's parser tests read the same two fixtures (`land/main_verdict_tests.rs`).
const FAILURES_FILE: &str = "unit-test-time.xml";

fn failures_fixture(name: &str) -> String {
  let path = harness::repo_root().join("rust/crates/runtime/tasks/tests/fixtures").join(name);
  fs::read_to_string(path).expect("read the fixture")
}

/// A parallel report and a rerun of `slow_case`, slow alone, and `broken <&> case`, which fails
/// alone. Returns the run and the file the gate wrote.
fn run_two_failures(runner: &str) -> (Run, String) {
  let binary = binary_of(runner);
  let testcase = |name: &str, time: &str, body: &str| {
    format!(
      "<testcase name=\"{name}\" classname=\"{binary}\" file=\"{binary}\" time=\"{time}\">{body}</testcase>"
    )
  };
  let report = |slow: &str, broken: &str| {
    format!("<testsuites><testsuite name=\"{binary}\">{slow}{broken}</testsuite></testsuites>")
  };
  let broken_name = "broken &lt;&amp;&gt; case";
  let parallel_xml = report(&testcase(TEST_NAME, "0.135", ""), &testcase(broken_name, "0.120", ""));
  let alone_xml = report(
    &testcase(TEST_NAME, "0.160", ""),
    &testcase(broken_name, "0.050", "<failure message=\"boom\"/>"),
  );
  let stub = match runner {
    "rust" => format!(
      "mkdir -p target/nextest/check\ncat > target/nextest/check/junit.xml <<'XML'\n{alone_xml}\nXML\n"
    ),
    "node" => format!(
      "for arg in \"$@\"; do\n  case \"$arg\" in\n    --test-reporter-destination=*) dest=\"${{arg#*=}}\" ;;\n  \
       esac\ndone\ncat > \"$dest\" <<'XML'\n{alone_xml}\nXML\n"
    ),
    other => panic!("the gate has no runner {other}"),
  };
  let sandbox = Sandbox::new();
  let parallel = write_parallel(&sandbox, &parallel_xml);
  let run = run_gate_on(&sandbox, runner, &stub, &parallel, None, None);
  let written = fs::read_to_string(sandbox.root().join(FAILURES_FILE)).expect("the failures file");
  (run, written)
}

#[test]
#[ignore = "integration"]
fn the_gate_writes_each_slow_and_each_failed_test_on_both_runners() {
  for runner in ["rust", "node"] {
    let (run, written) = run_two_failures(runner);
    assert_eq!(run.code, 1, "{runner}: {}", run.describe());
    let expected = failures_fixture("unit-test-time.xml").replace(RUST_BINARY, binary_of(runner));
    assert_eq!(written, expected, "{runner}");
  }
}

/// A run without a failure writes a file that names none, and a run that cannot measure writes no
/// file.
#[test]
#[ignore = "integration"]
fn the_gate_writes_an_empty_file_when_no_test_fails_and_none_when_it_cannot_measure() {
  let sandbox = Sandbox::new();
  let parallel = write_parallel(&sandbox, &parallel_report("rust"));
  let written = sandbox.root().join(FAILURES_FILE);
  let run = run_gate_on(&sandbox, "rust", &rerun_stub("rust", "0.120"), &parallel, None, None);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(
    fs::read_to_string(&written).expect("the failures file"),
    failures_fixture("unit-test-time-none.xml")
  );
  let run = run_gate_on(&sandbox, "rust", "exit 0\n", &parallel, None, None);
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(!written.exists(), "a run that cannot measure left the file: {}", run.describe());
}

/// Runs the gate in `sandbox` with `args`, on the rerun stub of `runner` reporting `alone`.
fn run_with_args(sandbox: &Sandbox, runner: &str, alone: &str, args: &[&Path]) -> Run {
  let workspace = sandbox.dir("workspace");
  sandbox.stub(if runner == "rust" { "cargo" } else { "node" }, &rerun_stub(runner, alone));
  let mut env = sandbox.env();
  env.remove("GITHUB_STEP_SUMMARY");
  let mut command = harness::command(host_node(), &env);
  command.arg(gate()).args(["--runner", runner]).args(args).current_dir(&workspace);
  command.arg("--workspace-dir").arg(&workspace);
  harness::run(&mut command)
}

/// The first measurement of `slow_case` at `alone` with `--handoff`, in `sandbox`. Returns the run and
/// the handoff file's path.
fn run_first_measurement(sandbox: &Sandbox, runner: &str, alone: &str) -> (Run, PathBuf) {
  let parallel = write_parallel(sandbox, &parallel_report(runner));
  let handoff = sandbox.root().join("handoff.json");
  let args = [Path::new("--junit"), &parallel, Path::new("--handoff"), &handoff];
  (run_with_args(sandbox, runner, alone, &args), handoff)
}

#[test]
#[ignore = "integration"]
fn an_untouched_slow_test_is_handed_on_and_fails_only_when_the_second_machine_finds_it_slow() {
  for runner in ["rust", "node"] {
    let sandbox = Sandbox::new();
    let (first, handoff) = run_first_measurement(&sandbox, runner, "0.160");
    assert_eq!(first.code, 0, "{runner}: {}", first.describe());
    assert_eq!(
      fs::read_to_string(sandbox.root().join(FAILURES_FILE)).expect("the failures file"),
      failures_fixture("unit-test-time-none.xml")
    );

    let recheck = [Path::new("--recheck"), handoff.as_path()];
    let fast = run_with_args(&sandbox, runner, "0.120", &recheck);
    assert_eq!(fast.code, 0, "{runner}: {}", fast.describe());
    let slow = run_with_args(&sandbox, runner, "0.170", &recheck);
    assert_eq!(slow.code, 1, "{runner}: {}", slow.describe());
    // One line names the test with both machines' times.
    assert!(
      slow.stdout.lines().any(|line| line.contains(TEST_NAME)
        && line.contains("0.170 s")
        && line.contains("0.160 s")),
      "{runner}: {}",
      slow.describe()
    );
    let written =
      fs::read_to_string(sandbox.root().join(FAILURES_FILE)).expect("the failures file");
    assert!(written.contains(TEST_NAME), "{runner}: {written}");
  }
}

/// A test under the limit is not handed on, so the second job does not start.
#[test]
#[ignore = "integration"]
fn a_test_within_the_limit_writes_no_handoff() {
  let sandbox = Sandbox::new();
  let (run, handoff) = run_first_measurement(&sandbox, "rust", "0.120");
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(!handoff.exists(), "{}", run.describe());
}

/// A second measurement without a usable list is red.
#[test]
#[ignore = "integration"]
fn a_recheck_without_a_list_of_tests_fails() {
  let sandbox = Sandbox::new();
  let handoff = sandbox.root().join("handoff.json");
  let recheck = [Path::new("--recheck"), handoff.as_path()];
  assert_eq!(run_with_args(&sandbox, "rust", "0.120", &recheck).code, 2);
  for content in ["", "[]"] {
    fs::write(&handoff, content).expect("write the handoff file");
    assert_eq!(run_with_args(&sandbox, "rust", "0.120", &recheck).code, 2, "{content:?}");
  }
}

/// A touched test over 0.1 s and a test that fails alone are not handed on.
#[test]
#[ignore = "integration"]
fn a_touched_slow_test_and_a_failed_test_fail_at_once_with_a_handoff() {
  let sandbox = Sandbox::new();
  let workspace = sandbox.dir("workspace");
  let base = touched_repo(&workspace, "rust", true);
  let parallel = write_parallel(&sandbox, &parallel_report("rust"));
  let handoff = sandbox.root().join("handoff.json");
  let args = [
    Path::new("--junit"),
    &parallel,
    Path::new("--handoff"),
    &handoff,
    Path::new("--touched-base"),
    Path::new(&base),
  ];
  let touched = run_with_args(&sandbox, "rust", "0.120", &args);
  assert_eq!(touched.code, 1, "{}", touched.describe());
  assert!(!handoff.exists(), "{}", touched.describe());

  let report = "<testsuites><testsuite name=\"b\"><testcase name=\"slow_case\" classname=\"b\" \
                time=\"0.160\"><failure message=\"boom\"/></testcase></testsuite></testsuites>";
  sandbox.stub(
    "cargo",
    &format!(
      "mkdir -p target/nextest/check\ncat > target/nextest/check/junit.xml <<'XML'\n{report}\nXML\n"
    ),
  );
  let parallel = write_parallel(&sandbox, &report.replace("<failure message=\"boom\"/>", ""));
  let mut command = harness::command(host_node(), &sandbox.env());
  command
    .arg(gate())
    .args(["--runner", "rust", "--junit"])
    .arg(&parallel)
    .arg("--handoff")
    .arg(&handoff)
    .arg("--workspace-dir")
    .arg(&workspace)
    .current_dir(&workspace);
  let failed = harness::run(&mut command);
  assert_eq!(failed.code, 1, "{}", failed.describe());
  assert!(!handoff.exists(), "{}", failed.describe());
}

/// A test the change touches is judged at 0.1 s and an untouched test at 0.15 s. The file is the
/// same for both, so a test that main holds over the limit stays inherited when a change edits it.
#[test]
#[ignore = "integration"]
fn the_file_of_a_slow_test_is_the_same_whether_the_change_touches_it() {
  let written: Vec<String> = [true, false]
    .into_iter()
    .map(|edit_test| {
      let sandbox = Sandbox::new();
      let workspace = sandbox.dir("workspace");
      let base = touched_repo(&workspace, "rust", edit_test);
      let parallel = write_parallel(&sandbox, &parallel_report("rust"));
      let run =
        run_gate_on(&sandbox, "rust", &rerun_stub("rust", "0.160"), &parallel, None, Some(&base));
      assert_eq!(run.code, 1, "{}", run.describe());
      fs::read_to_string(sandbox.root().join(FAILURES_FILE)).expect("the failures file")
    })
    .collect();
  assert_eq!(written[0], written[1]);
}
