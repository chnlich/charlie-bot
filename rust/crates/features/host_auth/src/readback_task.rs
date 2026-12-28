//! A login row's readback check as a task of its own, and the Start that ends it.
//!
//! The check task owns its process. The process is registered from the moment the task exists, so a Start on the row can
//! end it, and the task writes the check's result and its log line itself, so a request that went away loses neither. A
//! check that a Start ended writes nothing: the row keeps its last result.

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Instant;

use charliebot_compat::host_auth_page::login_row_id;
use charliebot_core::config::BrowserLoginConfig;
use tokio::sync::watch;
use tokio::sync::watch::{Receiver, Sender};
use tokio::task::JoinHandle;

use crate::attention::{Finding, classify_row_attention};
use crate::browser_login;
use crate::checking::CheckGuard;
use crate::login_state;
use crate::process_tree;
use crate::readback_rule::RuleFacts;
use crate::readback_sandbox::{Readback, timeout_text};
use crate::readback_watch;
use crate::tailscale_borrow;
use crate::timestamps;

/// One check in progress: the login it checks, its supervisor's pid once started, whether a Start ended it, and the
/// signal its task sends when it is done.
struct Running {
  login: String,
  pid: Option<u32>,
  ended_by_start: bool,
  done: Sender<bool>,
}

/// The checks in progress, by their id. A login can have more than one, as two requests can check it.
static RUNNING: LazyLock<Mutex<HashMap<u64, Running>>> =
  LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_ID: AtomicU64 = AtomicU64::new(0);

/// `spawn_row_check`: start the readback check of `login` as a task. The row shows Checking until the task ends, and the
/// task's result is the handle's: the finding the check recorded, `Superseded` when a Start ended it, or `NothingRead`. The row's
/// state, its result and its log line are written by the task.
pub fn spawn_row_check(
  state_path: &Path,
  login: &BrowserLoginConfig,
  rules: &RuleFacts,
) -> JoinHandle<anyhow::Result<Finding>> {
  let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
  let checking = CheckGuard::start(&login_row_id(&login.name));
  let (done, _) = watch::channel(false);
  RUNNING
    .lock()
    .expect("the running-check map is never poisoned")
    .insert(id, Running { login: login.name.clone(), pid: None, ended_by_start: false, done });
  let state_path = state_path.to_path_buf();
  let login = login.clone();
  let rules = rules.clone();
  tokio::spawn(async move {
    let _checking = checking;
    let _registration = Registration(id);
    run_row_check(id, &state_path, &login, &rules).await
  })
}

/// The check's body: start the readback under the sandbox, wait for it, log what it owes a line, and record its result.
/// A check that a Start ended before it started, or while it ran, records nothing and answers `Superseded`. A check that
/// borrows the master of a Tailscale check-mode host while no master is open records nothing and answers `NothingRead`.
async fn run_row_check(
  id: u64,
  state_path: &Path,
  login: &BrowserLoginConfig,
  rules: &RuleFacts,
) -> anyhow::Result<Finding> {
  if tailscale_borrow::master_closed(&login.readback_command, rules).await? {
    return Ok(Finding::NothingRead);
  }
  let started = Instant::now();
  let child = {
    let mut running = RUNNING.lock().expect("the running-check map is never poisoned");
    let entry = running.get_mut(&id).expect("a check is registered before its task runs");
    if entry.ended_by_start {
      return Ok(Finding::Superseded);
    }
    let child = browser_login::start_readback(&login.readback_command, rules);
    if let Ok(child) = &child {
      entry.pid = child.id();
    }
    child
  };
  let readback = match child {
    Ok(child) => browser_login::finish_readback(child).await,
    Err(reason) => Readback::CannotRun { reason },
  };
  if ended_by_start(id) {
    return Ok(Finding::Superseded);
  }
  readback_watch::report(&login.name, &readback, started.elapsed(), rules);
  let (finding, detail) = match readback {
    Readback::Exited { code, output } => (Finding::Check { exit: Some(code) }, output),
    Readback::TimedOut { after_sec } => (Finding::Check { exit: None }, timeout_text(after_sec)),
    Readback::CannotRun { reason } => (Finding::CannotRun, reason),
    Readback::Refused(refusal) => (Finding::CannotRun, refusal.check_text()),
  };
  let state = classify_row_attention(finding);
  let detail = browser_login::shown_output(&detail);
  login_state::record_check(state_path, &login.name, state, detail, timestamps::utc_now()).await?;
  Ok(finding)
}

/// Whether a Start ended the check with this id.
fn ended_by_start(id: u64) -> bool {
  RUNNING
    .lock()
    .expect("the running-check map is never poisoned")
    .get(&id)
    .is_some_and(|entry| entry.ended_by_start)
}

/// The registration of a check, removed when its task ends on every path. A task that panics or is dropped still tells the
/// Start that waits for it that the check is done, so no Start waits on a check that has no task.
struct Registration(u64);

impl Drop for Registration {
  fn drop(&mut self) {
    finish(self.0);
  }
}

/// Remove a finished check and tell its waiters it is done.
fn finish(id: u64) {
  if let Some(entry) = RUNNING.lock().expect("the running-check map is never poisoned").remove(&id)
  {
    entry.done.send_replace(true);
  }
}

/// `end_check`: end the checks in progress of `login`, a Start's own row. Each check's process tree is killed, and the
/// call returns once every such check has finished, so the login starts with no check holding its resources.
pub async fn end_check(login: &str) -> io::Result<()> {
  let waits: Vec<Receiver<bool>> = {
    let mut running = RUNNING.lock().expect("the running-check map is never poisoned");
    let mut waits = Vec::new();
    let login_checks = running.values_mut().filter(|entry| entry.login == login);
    for entry in login_checks {
      entry.ended_by_start = true;
      if let Some(pid) = entry.pid {
        process_tree::kill_tree(pid)?;
      }
      waits.push(entry.done.subscribe());
    }
    waits
  };
  for mut wait in waits {
    wait
      .wait_for(|done| *done)
      .await
      .map_err(|_| io::Error::other(format!("the check of {login} ended without finishing")))?;
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::path::{Path, PathBuf};
  use std::time::Duration;

  use charliebot_core::test_support::LogCapture;
  use tempfile::TempDir;

  use super::*;
  use crate::host_auth;
  use crate::login_state::{self, LoginState, LoginStatus};
  use crate::process_tree;

  /// The tests that write stub scripts hold this lock: a stub that is written while a sibling test forks fails with
  /// `Text file busy` when it runs.
  static SERIAL: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(tokio::sync::Mutex::default);

  /// A login named `name` whose readback is `readback`. Its login command is `login_command`.
  fn login(name: &str, login_command: Vec<String>, readback: Vec<String>) -> BrowserLoginConfig {
    BrowserLoginConfig {
      name: name.to_string(),
      label: name.to_string(),
      host: None,
      login_command,
      approval_url_pattern: r"https://device\.example\S*".to_string(),
      readback_command: readback,
      use_pty: false,
      enter_after_pattern: None,
      user_code_pattern: None,
      input_prompt: None,
      lifetime_sec: None,
      on_demand: false,
      claude_config_dir: None,
    }
  }

  /// An executable shell script under `dir` with `body`, and its path.
  fn script(dir: &Path, name: &str, body: &str) -> String {
    let path = dir.join(name);
    charliebot_shell_harness::write_executable(&path, format!("#!/bin/sh\n{body}"));
    path.to_str().expect("the temp path is UTF-8").to_string()
  }

  /// The state file and the captured log of one finished check.
  struct Checked {
    state_path: PathBuf,
    log: String,
    elapsed: Duration,
  }

  /// Runs one check of `login` to its end, as a row check does, and captures the log lines it writes.
  async fn run_check(dir: &Path, login: &BrowserLoginConfig) -> Checked {
    let state_path = dir.join(host_auth::STATE_FILENAME);
    let rules = RuleFacts::new(dir.to_path_buf(), std::slice::from_ref(login), &[]);
    let capture = LogCapture::default();
    let started = Instant::now();
    {
      let _guard = capture.install();
      spawn_row_check(&state_path, login, &rules)
        .await
        .expect("the check task joins")
        .expect("the check records its result");
    }
    Checked { state_path, log: capture.text(), elapsed: started.elapsed() }
  }

  /// The stored record of `name` in the state file.
  fn recorded(state_path: &Path, name: &str) -> LoginState {
    let state = host_auth::read_state(state_path).expect("the state reads");
    login_state::login_state(&state, name).expect("the record reads")
  }

  /// The pid of the running check of `login`, once its supervisor has started.
  async fn started(login: &str) -> u32 {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
      let pid = RUNNING
        .lock()
        .expect("the running-check map is never poisoned")
        .values()
        .find(|entry| entry.login == login)
        .and_then(|entry| entry.pid);
      if let Some(pid) = pid {
        return pid;
      }
      assert!(tokio::time::Instant::now() < deadline, "the check of {login} did not start");
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
  }

  /// A login whose own command the readback never runs.
  fn bystander_command() -> Vec<String> {
    vec!["/opt/vendor/bin/login-now".to_string()]
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_readback_that_execs_a_login_program_ends_refused_and_logs_one_line() {
    let _serial = SERIAL.lock().await;
    let dir = TempDir::new().expect("temporary directory exists");
    let login_program =
      script(dir.path(), "login-now", "printf '%s\n' 'https://device.example/abc'\n");
    let runner = script(dir.path(), "readback", "\"$1\"\n");
    let login = login("refused-row", vec![login_program.clone()], vec![runner, login_program]);

    let checked = run_check(dir.path(), &login).await;

    let record = recorded(&checked.state_path, "refused-row");
    assert_eq!(record.status, Some(LoginStatus::Broken));
    let detail = record.detail.expect("the refused check keeps its text");
    assert!(detail.contains("(rule R0)"), "{detail}");
    assert_eq!(checked.log.matches("browser_login_readback_flagged").count(), 1, "{}", checked.log);
    assert!(checked.log.contains("refused"), "{}", checked.log);
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_readback_that_binds_a_tcp_port_ends_refused_and_logs_one_line() {
    let dir = TempDir::new().expect("temporary directory exists");
    // Port 8000 is a login's local callback port, the kind of fixed port a check must never hold.
    let binder = vec![
      "python3".to_string(),
      "-c".to_string(),
      "import socket; socket.socket().bind(('127.0.0.1', 8000))".to_string(),
    ];
    let login = login("bind-row", bystander_command(), binder);

    let checked = run_check(dir.path(), &login).await;

    let record = recorded(&checked.state_path, "bind-row");
    assert_eq!(record.status, Some(LoginStatus::Broken));
    let detail = record.detail.expect("the refused check keeps its text");
    assert!(detail.contains("(rule port)") && detail.contains("binds a TCP port"), "{detail}");
    assert_eq!(checked.log.matches("browser_login_readback_flagged").count(), 1, "{}", checked.log);
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_readback_that_binds_the_ephemeral_port_runs_to_its_end() {
    let dir = TempDir::new().expect("temporary directory exists");
    let binder = vec![
      "python3".to_string(),
      "-c".to_string(),
      "import socket; socket.socket().bind(('127.0.0.1', 0))".to_string(),
    ];
    let login = login("ephemeral-row", bystander_command(), binder);

    let checked = run_check(dir.path(), &login).await;

    let record = recorded(&checked.state_path, "ephemeral-row");
    assert_eq!(record.status, Some(LoginStatus::Ok), "{record:?} {:?}", checked.log);
    assert_eq!(checked.log.matches("browser_login_readback_flagged").count(), 0, "{}", checked.log);
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_check_that_execs_ssh_by_name_is_judged_at_the_program_the_path_finds() {
    let _serial = SERIAL.lock().await;
    // `execvp` asks the kernel for each PATH entry, and the first entry holds no ssh. That attempt runs no program, so
    // the gate must let it through and judge the real ssh the next entry names.
    let dir = TempDir::new().expect("temporary directory exists");
    let empty = dir.path().join("empty");
    fs::create_dir(&empty).expect("the empty PATH entry exists");
    let bin = dir.path().join("bin");
    fs::create_dir(&bin).expect("the PATH entry exists");
    script(
      &bin,
      "ssh",
      "if [ \"$1\" = \"-G\" ]; then echo 'batchmode yes'; else echo 'ssh ran'; fi\nexit 0\n",
    );
    let runner = script(dir.path(), "runner", "ssh -T -n -o BatchMode=yes example true\n");
    let readback = vec![
      "/usr/bin/env".to_string(),
      format!("PATH={}:{}", empty.display(), bin.display()),
      runner,
    ];
    let login = login("named-ssh-row", bystander_command(), readback);

    let checked = run_check(dir.path(), &login).await;

    let record = recorded(&checked.state_path, "named-ssh-row");
    assert_eq!(record.status, Some(LoginStatus::Ok), "{record:?} {:?}", checked.log);
    assert_eq!(record.detail.as_deref(), Some("ssh ran"), "the check ran the ssh its path names");
    assert_eq!(checked.log.matches("browser_login_readback_flagged").count(), 0, "{}", checked.log);
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_gate_failure_ends_the_check_as_broken_within_its_bound() {
    // A process that makes itself non-dumpable cannot be read by the gate, so the gate's read of its exec fails.
    let readback = vec![
      "python3".to_string(),
      "-c".to_string(),
      "import ctypes, os; ctypes.CDLL(None, use_errno=True).prctl(4, 0, 0, 0, 0); os.execv('/bin/true', ['true'])"
        .to_string(),
    ];
    let dir = TempDir::new().expect("temporary directory exists");
    let login = login("gate-row", bystander_command(), readback);

    let checked = run_check(dir.path(), &login).await;

    assert!(
      checked.elapsed < Duration::from_secs(30),
      "the check ends within its bound: {:?}",
      checked.elapsed
    );
    let record = recorded(&checked.state_path, "gate-row");
    assert_eq!(record.status, Some(LoginStatus::Broken));
    let detail = record.detail.expect("the failed check keeps its reason");
    assert!(detail.contains("the sandbox gate failed"), "{detail}");
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_start_ends_its_own_rows_running_check_and_writes_nothing() {
    let _serial = SERIAL.lock().await;
    let dir = TempDir::new().expect("temporary directory exists");
    let slow =
      login("slow-row", bystander_command(), vec![script(dir.path(), "slow", "sleep 60\n")]);
    let other =
      login("other-row", bystander_command(), vec![script(dir.path(), "other", "sleep 60\n")]);
    let state_path = dir.path().join(host_auth::STATE_FILENAME);
    let rules = RuleFacts::new(dir.path().to_path_buf(), &[slow.clone(), other.clone()], &[]);
    let slow_check = spawn_row_check(&state_path, &slow, &rules);
    let other_check = spawn_row_check(&state_path, &other, &rules);
    let slow_pid = started("slow-row").await;
    let other_pid = started("other-row").await;

    end_check("slow-row").await.expect("the Start ends its own row's check");

    assert!(!process_tree::is_running(slow_pid), "the Start ends the row's readback tree");
    slow_check.await.expect("the check task joins").expect("the ended check finishes");
    assert!(process_tree::is_running(other_pid), "another row's check keeps running");
    assert!(
      !state_path.exists(),
      "an ended check writes nothing, so the row keeps its last result"
    );

    end_check("other-row").await.expect("the other row's check ends");
    other_check.await.expect("the check task joins").expect("the ended check finishes");
  }

  /// A login whose readback is `ssh` to the check-mode host `host3` over the master at `control`. The stub `ssh` logs each
  /// call under `dir`. It answers `-O check` with `master_open`, and a connection call with success.
  fn borrowing_login(dir: &Path, master_open: bool) -> BrowserLoginConfig {
    let exit = if master_open { 0 } else { 255 };
    let ssh = script(
      dir,
      "ssh",
      &format!(
        "echo \"$*\" >> \"$(dirname \"$0\")/calls.log\"\nif [ \"$1\" = \"-G\" ]; then printf 'batchmode yes\\ncontrolmaster false\\ncontrolpath {}/master\\nproxycommand false\\n'; exit 0; fi\ncase \"$*\" in *\"-O check\"*) exit {exit} ;; esac\nexit 0\n",
        dir.display()
      ),
    );
    let readback = vec![
      ssh,
      "-T".to_string(),
      "-o".to_string(),
      "BatchMode=yes".to_string(),
      "-o".to_string(),
      "ControlMaster=no".to_string(),
      "-o".to_string(),
      format!("ControlPath={}/master", dir.display()),
      "-o".to_string(),
      "ProxyCommand=false".to_string(),
      "-n".to_string(),
      "host3".to_string(),
      "true".to_string(),
    ];
    login("borrowing-row", bystander_command(), readback)
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_check_of_a_check_mode_host_with_no_open_master_opens_no_connection_and_writes_nothing()
  {
    let _serial = SERIAL.lock().await;
    let dir = TempDir::new().expect("temporary directory exists");
    let login = borrowing_login(dir.path(), false);
    let state_path = dir.path().join(host_auth::STATE_FILENAME);
    let rules = RuleFacts::new(
      dir.path().to_path_buf(),
      std::slice::from_ref(&login),
      &["host3".to_string()],
    );

    let finding = spawn_row_check(&state_path, &login, &rules)
      .await
      .expect("the check task joins")
      .expect("the check answers");

    assert!(matches!(finding, Finding::NothingRead), "{finding:?}");
    assert!(!state_path.exists(), "a check with no open master keeps the row's last result");
    let calls = fs::read_to_string(dir.path().join("calls.log")).expect("the ssh stub ran");
    assert_eq!(calls.lines().count(), 1, "only the master probe ran: {calls}");
    assert!(calls.contains("-O check"), "{calls}");
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_check_of_a_check_mode_host_with_an_open_master_reuses_it_and_records_its_result() {
    let _serial = SERIAL.lock().await;
    let dir = TempDir::new().expect("temporary directory exists");
    let login = borrowing_login(dir.path(), true);
    let state_path = dir.path().join(host_auth::STATE_FILENAME);
    let rules = RuleFacts::new(
      dir.path().to_path_buf(),
      std::slice::from_ref(&login),
      &["host3".to_string()],
    );

    spawn_row_check(&state_path, &login, &rules)
      .await
      .expect("the check task joins")
      .expect("the check records its result");

    let record = recorded(&state_path, "borrowing-row");
    assert_eq!(record.status, Some(LoginStatus::Ok), "{record:?}");
    let calls = fs::read_to_string(dir.path().join("calls.log")).expect("the ssh stub ran");
    assert!(
      calls.lines().any(|line| !line.contains("-O")),
      "the check ran over the master: {calls}"
    );
  }
}
