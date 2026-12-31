//! `charliebot compile-run` as processes: two compiles never overlap, a leftover background process holds no lock,
//! and the command's streams, signals and exit codes pass through.

use std::fs::{self, Permissions};
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use charliebot_cli::commands::compile_run::TEST_FREE_BYTES_ENV;
use charliebot_core::compile_queue::FULL_COMPILE_NEED_BYTES;

/// `compile-run` of a shell script under the synthetic home `home`, in `cwd`, with both output streams piped.
fn compile(home: &Path, cwd: &Path, script: &str) -> Child {
  Command::new(env!("CARGO_BIN_EXE_charliebot"))
    .args(["compile-run", "--", "sh", "-c", script])
    .env("CHARLIEBOT_HOME", home)
    .env(TEST_FREE_BYTES_ENV, FULL_COMPILE_NEED_BYTES.to_string())
    .current_dir(cwd)
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .expect("charliebot starts")
}

fn first_line(child: &mut Child) -> String {
  let mut line = String::new();
  BufReader::new(child.stdout.as_mut().expect("stdout is piped")).read_line(&mut line).unwrap();
  line.trim().to_string()
}

#[test]
#[ignore = "integration"]
fn a_second_compile_starts_after_the_first_ends_also_when_the_first_is_killed() {
  let home = tempfile::tempdir().unwrap();
  let work = tempfile::tempdir().unwrap();
  let log = work.path().join("order");
  let command_pid_path = work.path().join("command.pid");
  let mut first = compile(
    home.path(),
    work.path(),
    &format!("echo $$ > {}; echo held; sleep 30", command_pid_path.display()),
  );
  assert_eq!(first_line(&mut first), "held");
  let mut second =
    compile(home.path(), work.path(), &format!("echo second >> {}; exit 7", log.display()));
  std::thread::sleep(Duration::from_secs(1));
  assert!(second.try_wait().unwrap().is_none(), "the second compile waits for the first");
  assert!(!log.exists(), "the second command has not started");
  first.kill().unwrap();
  first.wait().unwrap();
  assert_eq!(second.wait().unwrap().code(), Some(7), "the command's exit code passes through");
  assert_eq!(fs::read_to_string(log).unwrap(), "second\n");
  let command_pid: i32 = fs::read_to_string(command_pid_path).unwrap().trim().parse().unwrap();
  for _ in 0..100 {
    // SAFETY: the test probes only the command process it started above.
    if unsafe { libc::kill(command_pid, 0) } != 0 {
      break;
    }
    std::thread::sleep(Duration::from_millis(10));
  }
  // SAFETY: as above; the process must be gone after the kernel delivered its parent-death signal.
  assert_ne!(unsafe { libc::kill(command_pid, 0) }, 0, "the killed compile-run's command ended");
}

#[test]
#[ignore = "integration"]
fn concurrent_compile_runs_show_no_overlap() {
  let home = tempfile::tempdir().unwrap();
  let work = tempfile::tempdir().unwrap();
  let log = work.path().join("order");
  let script = |name: &str| {
    format!("echo start-{name} >> {0}; sleep 1; echo end-{name} >> {0}", log.display())
  };
  let mut first = compile(home.path(), work.path(), &script("one"));
  let mut second = compile(home.path(), work.path(), &script("two"));
  assert!(first.wait().unwrap().success());
  assert!(second.wait().unwrap().success());
  let lines: Vec<String> = fs::read_to_string(log).unwrap().lines().map(str::to_string).collect();
  let position = |line| lines.iter().position(|candidate| candidate == line).unwrap();
  let one_before_two = position("end-one") < position("start-two");
  let two_before_one = position("end-two") < position("start-one");
  assert!(one_before_two || two_before_one, "the runs overlap: {lines:?}");
}

#[test]
#[ignore = "integration"]
fn a_command_that_leaves_a_background_process_behind_frees_the_lock_when_it_ends() {
  let home = tempfile::tempdir().unwrap();
  let work = tempfile::tempdir().unwrap();
  let log = work.path().join("order");
  let first =
    compile(home.path(), work.path(), "sleep 3 </dev/null >/dev/null 2>&1 & echo first-done")
      .wait_with_output()
      .unwrap();
  assert!(first.status.success(), "{}", String::from_utf8_lossy(&first.stderr));
  let second = compile(home.path(), work.path(), &format!("echo second >> {}", log.display()))
    .wait_with_output()
    .unwrap();
  assert!(second.status.success(), "{}", String::from_utf8_lossy(&second.stderr));
  assert_eq!(fs::read_to_string(log).unwrap(), "second\n");
}

#[test]
#[ignore = "integration"]
fn output_streams_exit_codes_and_a_command_signal_pass_through() {
  let home = tempfile::tempdir().unwrap();
  let work = tempfile::tempdir().unwrap();
  let output = compile(home.path(), work.path(), "echo out; echo err >&2; exit 23")
    .wait_with_output()
    .unwrap();
  assert_eq!(output.status.code(), Some(23));
  assert_eq!(String::from_utf8_lossy(&output.stdout), "out\n");
  assert_eq!(String::from_utf8_lossy(&output.stderr), "err\n");

  let signaled = compile(home.path(), work.path(), "kill -TERM $$").wait_with_output().unwrap();
  assert_eq!(signaled.status.code(), Some(143), "128 plus SIGTERM");
}

#[test]
#[ignore = "integration"]
fn a_signal_to_compile_run_reaches_the_command_and_the_commands_exit_code_passes_through() {
  let home = tempfile::tempdir().unwrap();
  let work = tempfile::tempdir().unwrap();
  let script = "trap 'echo term-seen; exit 42' TERM; echo ready; while :; do sleep 1; done";
  let mut child = compile(home.path(), work.path(), script);
  assert_eq!(first_line(&mut child), "ready");
  // SAFETY: the test signals only the compile-run process it started above.
  assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
  let output = child.wait_with_output().unwrap();
  assert_eq!(output.status.code(), Some(42));
  assert!(String::from_utf8_lossy(&output.stdout).contains("term-seen"));
}

#[test]
#[ignore = "integration"]
fn a_missing_command_is_127_and_a_command_that_cannot_run_is_126() {
  let home = tempfile::tempdir().unwrap();
  let work = tempfile::tempdir().unwrap();
  for (program, wanted) in
    [(PathBuf::from("compile-run-missing-command"), 127), (work.path().join("not-executable"), 126)]
  {
    if wanted == 126 {
      fs::write(&program, "not a program\n").unwrap();
      fs::set_permissions(&program, Permissions::from_mode(0o644)).unwrap();
    }
    let status = Command::new(env!("CARGO_BIN_EXE_charliebot"))
      .args(["compile-run", "--"])
      .arg(&program)
      .env("CHARLIEBOT_HOME", home.path())
      .env(TEST_FREE_BYTES_ENV, FULL_COMPILE_NEED_BYTES.to_string())
      .current_dir(work.path())
      .status()
      .expect("charliebot starts");
    assert_eq!(status.code(), Some(wanted));
  }
}
