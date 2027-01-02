//! Tests for the renderer close. The hook they set runs once, between the scan of a profile's renderer processes and
//! the kill of their matches.

use std::fmt::Debug;
use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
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

/// The record the close writes when it leaves a matched process alone because its argv no longer names the profile.
const PROFILE_UNNAMED: &str = "headless_renderer_kill_skipped_profile_unnamed";

/// Collects the message of each record the close logs with `pid`, in order. They name the path the close took for that
/// process.
struct CloseLog {
  pid: u32,
  messages: Arc<Mutex<Vec<String>>>,
}

#[derive(Default)]
struct LogFields {
  pid: Option<u64>,
  message: String,
}

impl Visit for LogFields {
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

impl Subscriber for CloseLog {
  fn enabled(&self, _: &Metadata<'_>) -> bool {
    true
  }

  fn new_span(&self, _: &Attributes<'_>) -> Id {
    Id::from_u64(1)
  }

  fn record(&self, _: &Id, _: &Record<'_>) {}

  fn record_follows_from(&self, _: &Id, _: &Id) {}

  fn event(&self, event: &Event<'_>) {
    let mut fields = LogFields::default();
    event.record(&mut fields);
    if fields.pid == Some(u64::from(self.pid)) {
      self.messages.lock().expect("the close log is not poisoned").push(fields.message);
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
  let shell_profile = profile_path.clone();
  // The close scans the profile's processes first. Once that scan has matched the shell, the shell execs `sleep`,
  // so the kill reads an argv that no longer names the profile under the same pid and start tick.
  let matched = Arc::new(Mutex::new(None));
  let hook_matched = Arc::clone(&matched);
  set_test_after_scan(&profile_path, move |pids| {
    *hook_matched.lock().expect("the matched pids are not poisoned") = Some(pids);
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

  let messages = Arc::new(Mutex::new(Vec::new()));
  let log = CloseLog { pid, messages: Arc::clone(&messages) };
  let closed = tracing::subscriber::with_default(log, || renderer.close());
  let ended = child.try_wait().expect("the process status reads");
  child.kill().expect("the test stops the process it left alone");
  child.wait().expect("the test reaps the process");
  closed.expect("the close leaves a process that no longer names the profile alone");
  let matched = matched
    .lock()
    .expect("the matched pids are not poisoned")
    .take()
    .expect("the close runs the after-scan hook");
  let messages = messages.lock().expect("the close log is not poisoned");
  assert!(
    matched.contains(&pid),
    "the close's scan did not match the shell {pid}: it matched {matched:?} and logged {messages:?} for the shell"
  );
  assert!(
    ended.is_none(),
    "the process that no longer names the profile ended during the close ({ended:?}), which logged {messages:?} for it"
  );
  assert!(
    messages.iter().any(|message| message == PROFILE_UNNAMED),
    "the close's scan matched the shell and the close left it running, but not because its argv no longer names the \
     profile: it logged {messages:?} for it"
  );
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

/// A renderer that holds `profile` and no browser, so its close only ends processes that name the profile and removes it.
fn renderer_holding(profile: TempDir) -> WarmRenderer {
  let mut renderer = WarmRenderer::new(PathBuf::from("unused-chrome"));
  renderer.user_data_dir = Some(profile);
  renderer
}

/// The writers are threads, which no process scan finds, as it does not find an exiting child of the browser.
#[test]
fn close_removes_a_profile_that_is_written_during_its_removal() {
  let profile = Builder::new().prefix(RENDERER_TEMP_PREFIX).tempdir().expect("the profile exists");
  let path = profile.path().to_path_buf();
  let writing = AtomicBool::new(true);
  thread::scope(|scope| {
    for writer in 0..4 {
      let (path, writing) = (&path, &writing);
      scope.spawn(move || {
        let end = Instant::now() + Duration::from_millis(30);
        let mut file = 0;
        while writing.load(Ordering::Relaxed) && Instant::now() < end {
          // Fails once the profile is gone, which is the close's success.
          let _ = fs::write(path.join(format!("{writer}-{file}")), "");
          file += 1;
        }
      });
    }
    while fs::read_dir(&path).expect("the profile lists").count() < 20 {
      thread::yield_now();
    }
    let closed = renderer_holding(profile).close();
    writing.store(false, Ordering::Relaxed);
    closed.expect("the close outlasts the writers");
  });
  assert!(!path.exists(), "the profile is removed: {}", path.display());
}

#[test]
fn close_reports_a_profile_that_cannot_be_removed_with_its_path() {
  let profile = Builder::new().prefix(RENDERER_TEMP_PREFIX).tempdir().expect("the profile exists");
  let path = profile.path().to_path_buf();
  let locked = path.join("locked");
  fs::create_dir(&locked).expect("the locked directory is created");
  fs::write(locked.join("file"), "").expect("the locked file is written");
  fs::set_permissions(&locked, Permissions::from_mode(0o500)).expect("the directory locks");

  let closed = renderer_holding(profile).close();

  fs::set_permissions(&locked, Permissions::from_mode(0o700)).expect("the directory unlocks");
  fs::remove_dir_all(&path).expect("the profile is removed");
  let error = format!("{:#}", closed.expect_err("the close cannot remove the profile"));
  assert!(error.contains(&path.display().to_string()), "{error}");
}
