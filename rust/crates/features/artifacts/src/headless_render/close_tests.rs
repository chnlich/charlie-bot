//! Tests for the renderer close. The hook they set runs once, between the scan of a profile's renderer processes and
//! the kill of their matches.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tracing::field::{Field, Visit};
use tracing::span;

use super::after_scan_hook::set_test_after_scan;
use super::tests::read_record;
use super::*;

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

/// Waits until `/proc` shows `child` with `profile` in its argv. `spawn` can return while the child is still inside
/// `execve`, where its command line reads empty and a close does not find it. A missed deadline ends `child`.
fn wait_until_argv_names(child: &mut Child, profile: &Path) {
  let deadline = Instant::now() + Duration::from_secs(5);
  while !read_record(child.id())
    .is_some_and(|process| process_uses_renderer_profile(&process, profile))
  {
    if Instant::now() >= deadline {
      child.kill().expect("the test stops the shell");
      child.wait().expect("the test reaps the shell");
      panic!("/proc did not show the shell with the profile in its argv within 5s");
    }
    thread::sleep(Duration::from_millis(1));
  }
}

/// Records whether the close logged that it left `pid` alone because its argv no longer names the profile. The close
/// writes that record only for a process that its scan matched.
struct SkipLog {
  pid: u32,
  seen: Arc<AtomicBool>,
}

#[derive(Default)]
struct SkipFields {
  pid: Option<u64>,
  skipped: bool,
}

impl Visit for SkipFields {
  fn record_u64(&mut self, field: &Field, value: u64) {
    if field.name() == "pid" {
      self.pid = Some(value);
    }
  }

  fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
    if field.name() == "message" {
      self.skipped = format!("{value:?}") == "headless_renderer_kill_skipped_profile_unnamed";
    }
  }
}

impl tracing::Subscriber for SkipLog {
  fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
    true
  }

  fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
    span::Id::from_u64(1)
  }

  fn record(&self, _: &span::Id, _: &span::Record<'_>) {}

  fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}

  fn event(&self, event: &tracing::Event<'_>) {
    let mut fields = SkipFields::default();
    event.record(&mut fields);
    if fields.skipped && fields.pid == Some(u64::from(self.pid)) {
      self.seen.store(true, Ordering::SeqCst);
    }
  }

  fn enter(&self, _: &span::Id) {}

  fn exit(&self, _: &span::Id) {}
}

#[test]
fn close_leaves_a_process_that_no_longer_names_the_profile_alone() {
  use std::io::Write;

  let profile = Builder::new().prefix(RENDERER_TEMP_PREFIX).tempdir().expect("the profile exists");
  let mut child = spawn_shell_that_execs(profile.path());
  wait_until_argv_names(&mut child, profile.path());
  let pid = child.id();
  let mut stdin = child.stdin.take().expect("the shell's stdin is piped");
  let profile_path = profile.path().to_path_buf();
  let shell_profile = profile_path.clone();
  // The close scans the profile's processes first. Once that scan has matched the shell, the shell execs `sleep`,
  // so the kill reads an argv that no longer names the profile under the same pid and start tick.
  let hook_ran = Arc::new(AtomicBool::new(false));
  let hook_flag = Arc::clone(&hook_ran);
  set_test_after_scan(&profile_path, move || {
    hook_flag.store(true, Ordering::SeqCst);
    stdin.write_all(b"\n").expect("the shell reads its line");
    let deadline = Instant::now() + Duration::from_secs(5);
    // The command line reads empty during the exec, so wait for the record that shows the new argv.
    while read_record(pid)
      .is_none_or(|process| process_uses_renderer_profile(&process, &shell_profile))
    {
      assert!(Instant::now() < deadline, "the shell did not exec");
      thread::sleep(Duration::from_millis(1));
    }
  });
  let mut renderer = WarmRenderer::new(PathBuf::from("unused-chrome"));
  renderer.user_data_dir = Some(profile);

  let left_alone = Arc::new(AtomicBool::new(false));
  let log = SkipLog { pid, seen: Arc::clone(&left_alone) };
  let closed = tracing::subscriber::with_default(log, || renderer.close());
  let still_running = child.try_wait().expect("the process status reads").is_none();
  child.kill().expect("the test stops the process it left alone");
  child.wait().expect("the test reaps the process");
  closed.expect("the close leaves a process that no longer names the profile alone");
  assert!(hook_ran.load(Ordering::SeqCst), "the close never ran the after-scan hook");
  assert!(left_alone.load(Ordering::SeqCst), "the close's scan did not match the shell");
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
  let stdin = child.stdin.take().expect("the shell's stdin is piped");
  wait_until_argv_names(&mut child, profile.path());
  let mut renderer = WarmRenderer::new(PathBuf::from("unused-chrome"));
  renderer.user_data_dir = Some(profile);

  renderer.close().expect("the close ends the renderer process");
  // A shell the close did not signal reads end of file and exits, so the wait ends either way. A signaled shell
  // cannot run again, so its status stays SIGKILL.
  drop(stdin);
  let status = child.wait().expect("the killed process is reaped");
  assert_eq!(
    status.signal(),
    Some(libc::SIGKILL),
    "the close kills the process that names the profile"
  );
}
