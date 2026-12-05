//! Tests for the renderer close, and the hook a test runs between the scan of a profile's renderer processes and the
//! kill of their matches.

use super::tests::read_record;
use super::*;

/// A profile and the action a test runs between the scan of its renderer processes and the kill of their matches.
type AfterScanAction = (PathBuf, Box<dyn FnOnce() + Send>);

/// The action that runs once, on the first scan of the profile it names, so a test can change a matched process's argv
/// in that window.
static TEST_AFTER_SCAN: Mutex<Option<AfterScanAction>> = Mutex::new(None);

/// Sets the action that runs after the next scan of `profile`'s renderer processes.
fn set_test_after_scan(profile: &Path, action: impl FnOnce() + Send + 'static) {
  let action: Box<dyn FnOnce() + Send> = Box::new(action);
  *TEST_AFTER_SCAN.lock().expect("the test scan hook is not poisoned") = Some((profile.to_path_buf(), action));
}

/// Runs the action a test set for `profile`, once, right after `end_renderer_processes` scans it.
pub(super) fn run_test_after_scan(profile: &Path) {
  let action = TEST_AFTER_SCAN
    .lock()
    .expect("the test scan hook is not poisoned")
    .take_if(|(path, _)| path.as_path() == profile)
    .map(|(_, action)| action);
  if let Some(action) = action {
    action();
  }
}

/// A shell whose argv names `profile` until its `read` returns, then `exec`s `sleep`. The exec keeps the pid and the
/// start tick, so only the argv changes, as it does for a forked child that execs after a scan.
fn spawn_shell_that_execs(profile: &Path) -> Child {
  Command::new("sh")
    .arg("-c")
    .arg("read _; exec sleep 60")
    .arg("sh")
    .arg(format!("--user-data-dir={}", profile.display()))
    .stdin(Stdio::piped())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn()
    .expect("the shell that runs exec starts")
}

#[test]
fn close_leaves_a_process_that_no_longer_names_the_profile_alone() {
  use std::io::Write;

  let profile = Builder::new().prefix(RENDERER_TEMP_PREFIX).tempdir().expect("the profile exists");
  let mut child = spawn_shell_that_execs(profile.path());
  let pid = child.id();
  let mut stdin = child.stdin.take().expect("the shell's stdin is piped");
  let profile_path = profile.path().to_path_buf();
  let shell_profile = profile_path.clone();
  // The close scans the profile's processes first. Once that scan has matched the shell, the shell execs `sleep`,
  // so the kill reads an argv that no longer names the profile under the same pid and start tick.
  set_test_after_scan(&profile_path, move || {
    stdin.write_all(b"\n").expect("the shell reads its line");
    let deadline = Instant::now() + Duration::from_secs(5);
    while read_record(pid).is_some_and(|process| process_uses_renderer_profile(&process, &shell_profile)) {
      assert!(Instant::now() < deadline, "the shell did not exec");
      thread::sleep(Duration::from_millis(10));
    }
  });
  let mut renderer = WarmRenderer::new(PathBuf::from("unused-chrome"));
  renderer.user_data_dir = Some(profile);

  let closed = renderer.close();
  let still_running = child.try_wait().expect("the process status reads").is_none();
  child.kill().expect("the test stops the process it left alone");
  child.wait().expect("the test reaps the process");
  closed.expect("the close leaves a process that no longer names the profile alone");
  assert!(still_running, "the close signaled a process that no longer names the profile");
}

#[test]
#[ignore = "integration"]
fn close_still_kills_a_process_that_names_the_profile() {
  use std::os::unix::process::ExitStatusExt;

  let profile = Builder::new().prefix(RENDERER_TEMP_PREFIX).tempdir().expect("the profile exists");
  let mut child = Command::new("sh")
    .arg("-c")
    .arg("read _")
    .arg("sh")
    .arg(format!("--user-data-dir={}", profile.path().display()))
    .stdin(Stdio::piped())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn()
    .expect("the shell that names the profile starts");
  // Held open, so the shell keeps running until the close signals it.
  let _stdin = child.stdin.take().expect("the shell's stdin is piped");
  let mut renderer = WarmRenderer::new(PathBuf::from("unused-chrome"));
  renderer.user_data_dir = Some(profile);

  renderer.close().expect("the close ends the renderer process");
  let status = child.wait().expect("the killed process is reaped");
  assert_eq!(status.signal(), Some(libc::SIGKILL), "the close kills the process that names the profile");
}
