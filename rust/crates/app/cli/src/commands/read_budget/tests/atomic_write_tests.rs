use std::io::Cursor;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

use charliebot_core::secret_mask::SecretMask;

use super::super::{OUTPUT_LIMIT_CHARS, STATE_FILE_NAME, run};
use super::{RunHome, bash_event, run_event};

/// A failed state write (disk full, modeled as a file-size limit of 0) keeps the previous complete state. The write
/// runs in a child process, because the limit applies to the whole process.
#[test]
#[ignore = "integration"]
fn a_failed_state_write_keeps_the_previous_state() {
  const CHILD_RUN_DIR: &str = "CHARLIEBOT_TEST_READ_BUDGET_RUN_DIR";
  if let Some(run_dir) = std::env::var_os(CHILD_RUN_DIR) {
    let event = bash_event("withheld", "x".repeat(OUTPUT_LIMIT_CHARS + 1));
    let mut output = Vec::new();
    let result = run(
      &mut Cursor::new(serde_json::to_string(&event).unwrap().into_bytes()),
      Path::new(&run_dir),
      false,
      false,
      &SecretMask::default(),
      &mut output,
    );
    let error = result.expect_err("the state write must fail under the size limit");
    let state_path = Path::new(&run_dir).join(STATE_FILE_NAME);
    assert!(format!("{error:?}").contains(&state_path.to_string_lossy().into_owned()));
    return;
  }
  let home = RunHome::new();
  // The first withheld output writes the state, so the child's write below changes a state that exists.
  let (result, _) = run_event(&home, &bash_event("first", "x".repeat(OUTPUT_LIMIT_CHARS + 1)));
  result.unwrap();
  let state_path = home.run_dir.join(STATE_FILE_NAME);
  let before = std::fs::read(&state_path).unwrap();
  let mut command = Command::new(std::env::current_exe().unwrap());
  command
    .args([
      "--exact",
      "commands::read_budget::tests::atomic_write_tests::a_failed_state_write_keeps_the_previous_state",
      "--ignored",
      "--nocapture",
    ])
    .env(CHILD_RUN_DIR, &home.run_dir);
  // SAFETY: the closure runs in the forked child before exec, captures nothing, and calls only
  // setrlimit and signal, which allocate nothing.
  unsafe {
    CommandExt::pre_exec(&mut command, || {
      let limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
      if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0 {
        return Err(std::io::Error::last_os_error());
      }
      if libc::signal(libc::SIGXFSZ, libc::SIG_IGN) == libc::SIG_ERR {
        return Err(std::io::Error::last_os_error());
      }
      Ok(())
    });
  }
  // `output` gives the child pipes. An inherited stdout can be a regular file, where the limit fails the child's first
  // write.
  let child = command.output().unwrap();
  assert!(
    child.status.success(),
    "child failed: {}\nstdout:\n{}\nstderr:\n{}",
    child.status,
    String::from_utf8_lossy(&child.stdout),
    String::from_utf8_lossy(&child.stderr)
  );
  assert_eq!(std::fs::read(&state_path).unwrap(), before);
  let temporary_prefix = format!(".{STATE_FILE_NAME}.");
  for entry in std::fs::read_dir(&home.run_dir).unwrap() {
    let name = entry.unwrap().file_name();
    let name = name.to_string_lossy();
    assert!(
      !name.starts_with(&temporary_prefix) || !name.ends_with(".tmp"),
      "atomic write left a temporary file: {name}"
    );
  }
}

#[test]
fn an_empty_or_corrupt_state_file_is_a_read_error_naming_the_path() {
  for content in ["", "{\"counted\": "] {
    let home = RunHome::new();
    let state_path = home.run_dir.join(STATE_FILE_NAME);
    std::fs::write(&state_path, content).unwrap();
    let (result, _) = run_event(&home, &bash_event("after-damage", "x"));
    let error = result.expect_err("a damaged state file must fail the call");
    assert!(format!("{error:?}").contains(&state_path.to_string_lossy().into_owned()));
    assert_eq!(std::fs::read(&state_path).unwrap(), content.as_bytes());
  }
}
