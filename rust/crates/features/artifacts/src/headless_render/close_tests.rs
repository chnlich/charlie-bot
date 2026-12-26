//! Tests for the renderer close. The hook they set runs once, between the scan of a profile's renderer processes and
//! the kill of their matches.

use std::fmt::Debug;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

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

/// The argv that `/proc` shows for `pid`, or `None` while the read finds no process.
fn argv_of(pid: u32) -> Option<Vec<String>> {
  read_record(pid).map(|process| process.argv)
}

/// Waits until `/proc` shows `child` with `profile` in its argv. A missed deadline ends `child`.
fn wait_until_argv_names(child: &mut Child, profile: &Path) {
  let deadline = Instant::now() + Duration::from_secs(5);
  while !read_record(child.id())
    .is_some_and(|process| process_uses_renderer_profile(&process, profile))
  {
    if Instant::now() >= deadline {
      let seen = argv_of(child.id());
      child.kill().expect("the test stops the shell");
      child.wait().expect("the test reaps the shell");
      panic!("/proc did not show the shell with the profile in its argv within 5s, but {seen:?}");
    }
    thread::sleep(Duration::from_millis(1));
  }
}

/// Collects the messages of the events that name `pid`. The close logs that it left a process alone because its argv no
/// longer names the profile only for a process that its scan matched.
struct PidLog {
  pid: u32,
  messages: Arc<Mutex<Vec<String>>>,
}

#[derive(Default)]
struct PidFields {
  pid: Option<u64>,
  message: String,
}

impl Visit for PidFields {
  fn record_u64(&mut self, field: &Field, value: u64) {
    if field.name() == "pid" {
      self.pid = Some(value);
    }
  }

  fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
    if field.name() == "message" {
      self.message = format!("{value:?}");
    }
  }
}

impl Subscriber for PidLog {
  fn enabled(&self, _: &Metadata<'_>) -> bool {
    true
  }

  fn new_span(&self, _: &Attributes<'_>) -> Id {
    Id::from_u64(1)
  }

  fn record(&self, _: &Id, _: &Record<'_>) {}

  fn record_follows_from(&self, _: &Id, _: &Id) {}

  fn event(&self, event: &Event<'_>) {
    let mut fields = PidFields::default();
    event.record(&mut fields);
    if fields.pid == Some(u64::from(self.pid)) {
      self.messages.lock().expect("the log is not poisoned").push(fields.message);
    }
  }

  fn enter(&self, _: &Id) {}

  fn exit(&self, _: &Id) {}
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
  // The close scans the profile's processes first. Once that scan has matched the shell, the shell execs `sleep`,
  // so the kill reads an argv that no longer names the profile under the same pid and start tick.
  let hook_ran = Arc::new(AtomicBool::new(false));
  let hook_flag = Arc::clone(&hook_ran);
  set_test_after_scan(&profile_path, move || {
    hook_flag.store(true, Ordering::SeqCst);
    stdin.write_all(b"\n").expect("the shell reads its line");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
      let seen = argv_of(pid);
      if seen.as_ref().is_some_and(|argv| argv == &["sleep", "60"]) {
        break;
      }
      assert!(Instant::now() < deadline, "the shell did not exec sleep within 5s, argv {seen:?}");
      thread::sleep(Duration::from_millis(1));
    }
  });
  let mut renderer = WarmRenderer::new(PathBuf::from("unused-chrome"));
  renderer.user_data_dir = Some(profile);

  let messages = Arc::new(Mutex::new(Vec::new()));
  let log = PidLog { pid, messages: Arc::clone(&messages) };
  let closed = tracing::subscriber::with_default(log, || renderer.close());
  let still_running = child.try_wait().expect("the process status reads").is_none();
  let argv_after_close = argv_of(pid);
  child.kill().expect("the test stops the process it left alone");
  child.wait().expect("the test reaps the process");
  closed.expect("the close leaves a process that no longer names the profile alone");
  assert!(hook_ran.load(Ordering::SeqCst), "the close never ran the after-scan hook");
  let messages = messages.lock().expect("the log is not poisoned");
  assert!(
    messages.iter().any(|message| message == "headless_renderer_kill_skipped_profile_unnamed"),
    "the close did not log that it left the shell alone; it logged {messages:?} for pid {pid}, whose argv was \
     {argv_after_close:?}"
  );
  assert!(still_running, "the close signaled a process that no longer names the profile");
}

/// A close that reads a process of its profile during an `execve` must still see the profile in its argv. The shell
/// execs itself without end, so the reads meet it at every stage of an exec.
#[test]
fn a_process_that_execs_reads_with_its_profile_every_time() {
  let profile = Builder::new().prefix(RENDERER_TEMP_PREFIX).tempdir().expect("the profile exists");
  let script = r#"exec sh -c "$0" "$0" "$@""#;
  let mut child = Command::new("sh")
    .args(["-c", script, script])
    .arg(format!("--user-data-dir={}", profile.path().display()))
    .spawn()
    .expect("the shell that execs itself starts");
  // `spawn` can return while `/proc` still shows the test's own argv.
  wait_until_argv_names(&mut child, profile.path());
  let missed = (0..2000).map(|_| argv_of(child.id())).find(|argv| {
    !argv.as_ref().is_some_and(|argv| {
      argv.last().is_some_and(|last| last.ends_with(&profile.path().display().to_string()))
    })
  });
  child.kill().expect("the test stops the shell");
  child.wait().expect("the test reaps the shell");
  assert_eq!(missed, None, "a read during an exec lost the profile");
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
