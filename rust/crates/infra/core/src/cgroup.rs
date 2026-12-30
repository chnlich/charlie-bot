//! Shared names and cleanup for per-session process cgroups.

use crate::logging::AGENTS_LOG_TARGET;
use crate::process_home::{self, ExecWindow};
use crate::process_signal;
use std::collections::BTreeSet;
use std::ffi::CStr;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use nix::sys::signal::Signal;
use nix::unistd::Pid;

use crate::config::CharlieBotConfig;
use crate::proc_identity;

pub const SESSION_CGROUP_PREFIX: &str = "charliebot-sess-";
/// The one leaf slice that holds every session cgroup. It carries the host's agent memory limit.
pub const AGENTS_SLICE: &str = "charliebot-agents.slice";
/// The control file that lists a cgroup's processes; a write to it moves a pid into the cgroup.
pub const PROCS_FILE_NAME: &str = "cgroup.procs";
/// The file under a process's `/proc` directory that sets its OOM priority to `SESSION_CGROUP_OOM_SCORE_ADJ`.
pub const OOM_SCORE_ADJ_FILE_NAME: &str = "oom_score_adj";
/// The control file that ends every process in a cgroup when it is written `1`.
pub const KILL_FILE_NAME: &str = "cgroup.kill";
/// The control file of a session cgroup's memory limit, in bytes.
pub const MEMORY_MAX_FILE_NAME: &str = "memory.max";
/// The control file of a session cgroup's swap limit, in bytes.
pub const MEMORY_SWAP_MAX_FILE_NAME: &str = "memory.swap.max";
/// The control file of a session cgroup's limit on processes and threads.
pub const PIDS_MAX_FILE_NAME: &str = "pids.max";
/// The control file of a session cgroup's cpu weight.
pub const CPU_WEIGHT_FILE_NAME: &str = "cpu.weight";
/// The control file of a session cgroup's io weight.
pub const IO_WEIGHT_FILE_NAME: &str = "io.weight";
/// The control file with a cgroup's memory counters, among them the `oom_kill` count.
pub const MEMORY_EVENTS_FILE_NAME: &str = "memory.events";
/// The same file of the calling process, for a child that sets its own priority before it execs.
pub const SELF_OOM_SCORE_ADJ_PATH: &CStr = c"/proc/self/oom_score_adj";
/// The launch environment variable naming the session cgroup.
pub const SESSION_CGROUP_ENV: &str = "CHARLIEBOT_SESSION_CGROUP";
/// The pre-split parent of the session slices. Nothing is created here; a leftover directory is still swept.
pub const RETIRED_APP_SLICE: &str = "app.slice";
/// The log event stating that the session cgroup limits are on.
pub const SESSION_CGROUP_ENABLED_EVENT: &str = "session_cgroup_enabled";
/// The log event naming each session cgroup the server created.
pub const SESSION_CGROUP_CREATED_EVENT: &str = "session_cgroup_created";
/// The log event naming the count of empty session cgroups the startup sweep removed.
pub const SESSION_CGROUP_SWEEP_REMOVED_EVENT: &str = "session_cgroup_sweep_removed";
/// The log event stating the count of populated session cgroups the startup sweep kept.
pub const SESSION_CGROUP_SWEEP_RETAINED_EVENT: &str = "session_cgroup_sweep_retained";
/// The `oom_score_adj` of every agent process: a host-wide OOM picks an agent process before the server, which keeps
/// the default 0. The value is positive, which an unprivileged writer may set.
pub const SESSION_CGROUP_OOM_SCORE_ADJ: i64 = 500;
/// The cpu and io weight of each session cgroup: the cgroup-v2 default, so competing sessions split evenly.
pub const SESSION_WEIGHT: u64 = 100;
/// The cpu weight of a session cgroup while a manager turn that answers the user runs in it, so that the turn gets a
/// processor ahead of other agent work.
pub const USER_TURN_WEIGHT: u64 = 1000;

/// The session cgroup placement: the delegated cgroup base and the caps and switches copied from the server
/// configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionCgroupConfig {
  /// Delegated cgroup directory that holds the session cgroups.
  pub base_dir: PathBuf,
  pub memory_max_mb: i64,
  pub swap_max_mb: i64,
  pub tasks_max: i64,
  /// Session cgroups carry a cpu weight, [`SESSION_WEIGHT`] or [`USER_TURN_WEIGHT`]; `server.enable_session_cpu_weight` turns this off.
  pub enable_cpu_weight: bool,
  /// Session cgroups carry an io weight of [`SESSION_WEIGHT`]; `server.enable_session_io_weight` turns this off.
  pub enable_io_weight: bool,
}

impl SessionCgroupConfig {
  /// The caps and switches of the server configuration `cfg`, under this user's delegated cgroup base.
  pub fn from_config(cfg: &CharlieBotConfig) -> Self {
    Self {
      base_dir: session_cgroup_base_dir(),
      memory_max_mb: cfg.server.session_memory_max_mb,
      swap_max_mb: cfg.server.session_swap_max_mb,
      tasks_max: cfg.server.session_tasks_max,
      enable_cpu_weight: cfg.server.enable_session_cpu_weight,
      enable_io_weight: cfg.server.enable_session_io_weight,
    }
  }

  /// A placement with cgroup control off: a zero memory cap starts no session cgroup, so no directory is read.
  pub fn disabled() -> Self {
    Self {
      base_dir: PathBuf::new(),
      memory_max_mb: 0,
      swap_max_mb: 0,
      tasks_max: 0,
      enable_cpu_weight: false,
      enable_io_weight: false,
    }
  }
}

/// The file name of Chrome's browser process, as its `/proc/<pid>/exe` link and the basename of its `argv[0]` show it.
pub const CHROME_EXE: &str = "chrome";
/// The `/proc/<pid>/exe` name of Chrome's crashpad handler, the helper a browser starts to write crash dumps.
pub const CRASHPAD_HANDLER_EXE: &str = "chrome_crashpad_handler";
/// The `/proc/<pid>/exe` file names of the browser processes a session sweep ends. `exe` rather than `comm`, which
/// truncates to 15 characters.
const BROWSER_EXE_NAMES: [&str; 6] = [
  CHROME_EXE,
  "chromium",
  "chromium-browser",
  "chrome-headless-shell",
  "headless_shell",
  CRASHPAD_HANDLER_EXE,
];
/// How long a session browser sweep waits for the killed browsers to leave `cgroup.procs`.
const SESSION_BROWSER_EXIT_WAIT: Duration = Duration::from_secs(5);
/// How long a cancelled worker's processes get to exit after SIGTERM before SIGKILL is sent.
const SESSION_PROCESS_TERM_GRACE: Duration = Duration::from_secs(5);
/// How long the processes that a cancel SIGKILLed get to leave `cgroup.procs`.
const SESSION_PROCESS_KILL_WAIT: Duration = Duration::from_secs(2);

/// The test base a unit test installed over the real cgroup base, which tests cannot write.
static TEST_BASE_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

/// The delegated cgroup base that the spawn placement, the session browser sweep and the cgroup cleanup resolve: this user's real base, or
/// the fake tree a unit test installed with [`use_test_cgroup_base_dir`].
pub fn session_cgroup_base_dir() -> PathBuf {
  TEST_BASE_DIR
    .lock()
    .expect("the test cgroup base lock is not poisoned")
    .clone()
    .unwrap_or_else(system_cgroup_base_dir)
}

/// Point [`session_cgroup_base_dir`] at `base_dir` until the returned guard drops: a unit test's private fake tree
/// takes the place of the user's delegated cgroup base.
#[doc(hidden)]
pub fn use_test_cgroup_base_dir(base_dir: PathBuf) -> TestBaseDirGuard {
  let previous =
    TEST_BASE_DIR.lock().expect("the test cgroup base lock is not poisoned").replace(base_dir);
  assert!(previous.is_none(), "a test cgroup base is already installed");
  TestBaseDirGuard
}

/// Restores the real cgroup base when dropped.
#[doc(hidden)]
pub struct TestBaseDirGuard;

impl Drop for TestBaseDirGuard {
  fn drop(&mut self) {
    *TEST_BASE_DIR.lock().expect("the test cgroup base lock is not poisoned") = None;
  }
}

/// This user's delegated systemd service directory, which holds the session slices.
pub fn system_cgroup_base_dir() -> PathBuf {
  // SAFETY: `getuid` takes no arguments, reads no memory and cannot fail, so no precondition can be violated.
  let uid = unsafe { libc::getuid() };
  PathBuf::from(format!("/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service"))
}

/// The cgroup directory systemd gives the user slice `unit` under `base_dir`.
///
/// systemd nests a slice inside the slice each dash prefix of its name names (`a-b.slice` lives in
/// `a.slice/a-b.slice`). So the agents' leaf slice sits inside `charliebot.slice`, not beside it.
pub fn user_slice_dir(base_dir: &Path, unit: &str) -> PathBuf {
  let name = unit.strip_suffix(".slice").unwrap_or(unit);
  let parts: Vec<&str> = name.split('-').collect();
  let mut dir = base_dir.to_path_buf();
  for end in 1..=parts.len() {
    dir.push(format!("{}.slice", parts[..end].join("-")));
  }
  dir
}

/// The directory of the agents' leaf slice under `base_dir`, which holds every session cgroup.
pub fn agents_slice_dir(base_dir: &Path) -> PathBuf {
  user_slice_dir(base_dir, AGENTS_SLICE)
}

/// Every directory a session cgroup may live under: the agents' slice and the retired slice.
pub fn session_slice_dirs(base_dir: &Path) -> [PathBuf; 2] {
  [agents_slice_dir(base_dir), user_slice_dir(base_dir, RETIRED_APP_SLICE)]
}

/// The cgroup directory name for one session.
pub fn session_cgroup_name(session_id: &str) -> String {
  let prefix: String = session_id.chars().take(8).collect();
  format!("{SESSION_CGROUP_PREFIX}{prefix}")
}

/// The path of a session cgroup under `base_dir`.
pub fn session_cgroup_path(base_dir: &Path, session_id: &str) -> PathBuf {
  base_dir.join(session_cgroup_name(session_id))
}

/// End every browser process in the session's cgroups and return how many were SIGKILLed; other processes in the
/// cgroup stay. The sweep waits at most [`SESSION_BROWSER_EXIT_WAIT`] for the killed pids to leave `cgroup.procs`,
/// and logs `session_browsers_ended` with the count.
pub fn end_session_browsers(base_dir: &Path, session_id: &str, home: &Path) -> usize {
  end_session_browsers_with_wait(base_dir, session_id, home, SESSION_BROWSER_EXIT_WAIT)
}

fn end_session_browsers_with_wait(
  base_dir: &Path,
  session_id: &str,
  home: &Path,
  wait: Duration,
) -> usize {
  let mut killed = Vec::new();
  let window = ExecWindow::open();
  for pid in session_procs(base_dir, session_id) {
    if killed.contains(&pid) || !is_browser_process(pid) {
      continue;
    }
    match process_home::may_signal_within(pid, home, "end_session_browsers", &window) {
      Ok(true) => {}
      Ok(false) => continue,
      Err(error) => {
        tracing::warn!(target: AGENTS_LOG_TARGET, session_id, pid, error = %error, "session_browser_owner_unreadable");
        continue;
      }
    }
    match signal_process(pid, Signal::SIGKILL) {
      Ok(()) => killed.push(pid),
      Err(error) => {
        tracing::warn!(target: AGENTS_LOG_TARGET, session_id, pid, error = %error, "session_browser_kill_failed")
      }
    }
  }
  let deadline = Instant::now() + wait;
  while Instant::now() < deadline && browsers_still_listed(base_dir, session_id, &killed) {
    thread::sleep(Duration::from_millis(50));
  }
  tracing::info!(target: AGENTS_LOG_TARGET, session_id, count = killed.len(), "session_browsers_ended");
  killed.len()
}

/// The pids in the session's `cgroup.procs` under every slice. A slice without the session's cgroup contributes none;
/// any other read error is logged, and that slice contributes none.
fn session_procs(base_dir: &Path, session_id: &str) -> Vec<u32> {
  let mut pids = Vec::new();
  for slice in session_slice_dirs(base_dir) {
    let procs_path = session_cgroup_path(&slice, session_id).join(PROCS_FILE_NAME);
    match fs::read_to_string(&procs_path) {
      Ok(procs) => {
        pids.extend(procs.split_whitespace().filter_map(|entry| entry.parse::<u32>().ok()))
      }
      Err(error) if error.kind() == ErrorKind::NotFound => {}
      Err(error) => {
        let path = procs_path.display();
        tracing::warn!(target: AGENTS_LOG_TARGET, session_id, %path, error = %error, "session_procs_read_failed")
      }
    }
  }
  pids
}

/// Whether `pid`'s `/proc/<pid>/exe` names one of [`BROWSER_EXE_NAMES`], with the kernel's ` (deleted)` marker of an
/// unlinked binary removed. A process that has no readable exe, such as one that just exited, is no browser.
fn is_browser_process(pid: u32) -> bool {
  proc_identity::read_process_executable(pid)
    .ok()
    .and_then(|target| target.file_name()?.to_str().map(str::to_owned))
    .is_some_and(|name| {
      let name = name.strip_suffix(" (deleted)").unwrap_or(&name);
      BROWSER_EXE_NAMES.contains(&name)
    })
}

/// Send `signal` to `pid`; a process that is already gone is not an error.
fn signal_process(pid: u32, signal: Signal) -> io::Result<()> {
  let encoded =
    i32::try_from(pid).map_err(|error| io::Error::new(ErrorKind::InvalidInput, error))?;
  if signal == Signal::SIGTERM {
    crate::runtime_signal::record_sigterm(pid);
  }
  process_signal::signal_process(Pid::from_raw(encoded), signal)
    .map_err(|error| io::Error::other(error.to_string()))
}

/// Whether any of `pids` is still listed in the session's `cgroup.procs`. A pid that no longer runs — a kill takes
/// effect even before its parent reaps it — has left for good.
fn browsers_still_listed(base_dir: &Path, session_id: &str, pids: &[u32]) -> bool {
  session_procs(base_dir, session_id).into_iter().any(|pid| pids.contains(&pid) && !has_exited(pid))
}

/// Whether `pid` no longer runs: its `/proc/<pid>/stat` is gone, or the process has ended and the entry remains.
fn has_exited(pid: u32) -> bool {
  match crate::proc_identity::read_pid_stat(pid) {
    Some(stat) => stat.has_ended(),
    None => true,
  }
}

/// End every process in the session's cgroups: SIGTERM to each one listed, SIGKILL to those still listed after the
/// grace, then read the cgroups back. Returns how many processes the stop signalled, and logs
/// `session_processes_ended` with that count. A cgroup that still lists a process is an error naming the cgroup and
/// the pids left; it is logged as `session_processes_retained`.
pub fn end_session_processes(base_dir: &Path, session_id: &str, home: &Path) -> io::Result<usize> {
  end_session_processes_with(
    base_dir,
    session_id,
    SESSION_PROCESS_TERM_GRACE,
    SESSION_PROCESS_KILL_WAIT,
    signal_process,
    |pid, window| process_home::may_signal_within(pid, home, "end_session_processes", window),
  )
}

/// `owner` answers whether the server may signal a listed pid; a pid it refuses stays running and is left out of the
/// read-back, so a process of another home does not fail the stop.
fn end_session_processes_with(
  base_dir: &Path,
  session_id: &str,
  grace: Duration,
  kill_wait: Duration,
  send: impl Fn(u32, Signal) -> io::Result<()>,
  owner: impl Fn(u32, &ExecWindow) -> io::Result<bool>,
) -> io::Result<usize> {
  let mut sweep = SessionSweep::default();
  signal_listed_until_empty(
    base_dir,
    session_id,
    Signal::SIGTERM,
    grace,
    &send,
    &owner,
    &mut sweep,
  )?;
  signal_listed_until_empty(
    base_dir,
    session_id,
    Signal::SIGKILL,
    kill_wait,
    &send,
    &owner,
    &mut sweep,
  )?;
  let ended = sweep.ended;
  let left: Vec<(PathBuf, Vec<u32>)> = listed_session_procs(base_dir, session_id)?
    .into_iter()
    .map(|(dir, pids)| {
      (dir, pids.into_iter().filter(|pid| !sweep.refused.contains(pid)).collect::<Vec<u32>>())
    })
    .filter(|(_, pids)| !pids.is_empty())
    .collect();
  if !left.is_empty() {
    let listed: Vec<String> =
      left.iter().map(|(dir, pids)| format!("{} lists pids {pids:?}", dir.display())).collect();
    let error = io::Error::other(format!(
      "session {session_id} processes could not be stopped: {}",
      listed.join("; ")
    ));
    tracing::warn!(target: AGENTS_LOG_TARGET, session_id, count = ended.len(), error = %error, "session_processes_retained");
    return Err(error);
  }
  tracing::info!(target: AGENTS_LOG_TARGET, session_id, count = ended.len(), "session_processes_ended");
  Ok(ended.len())
}

/// What one stop of a session's cgroups signalled, and what it left running because another home owns it.
#[derive(Default)]
struct SessionSweep {
  ended: BTreeSet<u32>,
  refused: BTreeSet<u32>,
}

/// Send `signal` once to each process the session's cgroups list, and poll until no cgroup lists one or `wait` has
/// passed. A process that joins a cgroup during the wait is signalled too. A process that `owner` refuses is recorded
/// in `sweep.refused` and never signalled. A failed signal is logged; the process stays listed, so the read-back in
/// [`end_session_processes_with`] reports it.
fn signal_listed_until_empty(
  base_dir: &Path,
  session_id: &str,
  signal: Signal,
  wait: Duration,
  send: &impl Fn(u32, Signal) -> io::Result<()>,
  owner: &impl Fn(u32, &ExecWindow) -> io::Result<bool>,
  sweep: &mut SessionSweep,
) -> io::Result<()> {
  let deadline = Instant::now() + wait;
  let window = ExecWindow::open();
  let mut sent = BTreeSet::new();
  loop {
    let listed: Vec<u32> = listed_session_procs(base_dir, session_id)?
      .into_iter()
      .flat_map(|(_, pids)| pids)
      .filter(|pid| !sweep.refused.contains(pid))
      .collect();
    if listed.is_empty() {
      return Ok(());
    }
    for pid in listed {
      if !sent.insert(pid) {
        continue;
      }
      match owner(pid, &window) {
        Ok(true) => {}
        Ok(false) => {
          sweep.refused.insert(pid);
          continue;
        }
        Err(error) => {
          tracing::warn!(target: AGENTS_LOG_TARGET, session_id, pid, error = %error, "session_process_owner_unreadable");
          continue;
        }
      }
      match send(pid, signal) {
        Ok(()) => {
          sweep.ended.insert(pid);
        }
        Err(error) => {
          tracing::warn!(target: AGENTS_LOG_TARGET, session_id, pid, error = %error, "session_process_signal_failed")
        }
      }
    }
    if Instant::now() >= deadline {
      return Ok(());
    }
    thread::sleep(Duration::from_millis(50));
  }
}

/// The pids each of the session's cgroups lists under every slice, keyed by the cgroup directory; a cgroup that lists
/// none is left out. A slice without the session's cgroup contributes none. Any other read error fails the call, so
/// a cgroup that cannot be read is never taken for an empty one.
fn listed_session_procs(base_dir: &Path, session_id: &str) -> io::Result<Vec<(PathBuf, Vec<u32>)>> {
  let mut listed = Vec::new();
  for slice in session_slice_dirs(base_dir) {
    let dir = session_cgroup_path(&slice, session_id);
    let procs_path = dir.join(PROCS_FILE_NAME);
    match fs::read_to_string(&procs_path) {
      Ok(procs) => {
        let pids: Vec<u32> =
          procs.split_whitespace().filter_map(|entry| entry.parse().ok()).collect();
        if !pids.is_empty() {
          listed.push((dir, pids));
        }
      }
      Err(error) if error.kind() == ErrorKind::NotFound => {}
      Err(error) => {
        return Err(io::Error::new(error.kind(), format!("{}: {error}", procs_path.display())));
      }
    }
  }
  Ok(listed)
}

/// Remove the session's empty cgroup from every slice; a populated or unavailable directory stays in place. Returns
/// whether any directory was removed.
pub fn cleanup_session_cgroup(base_dir: &Path, session_id: &str) -> bool {
  let mut removed = false;
  for slice in session_slice_dirs(base_dir) {
    let path = session_cgroup_path(&slice, session_id);
    match fs::remove_dir(&path) {
      Ok(()) => {
        tracing::info!(target: AGENTS_LOG_TARGET, path = %path.display(), "session_cgroup_removed");
        removed = true;
      }
      Err(error) if error.kind() == ErrorKind::NotFound => {}
      Err(error) => {
        tracing::debug!(target: AGENTS_LOG_TARGET, path = %path.display(), error = %error, "session_cgroup_cleanup_retained");
      }
    }
  }
  removed
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::path::PathBuf;
  use std::process::{Child, Command};

  use serde_json::{Map, Value, json};

  use super::*;
  use crate::fsutil::atomic_write_text_renamed;
  use crate::home::CHARLIEBOT_HOME_ENV;
  use crate::paths::PROBE_FILE_NAME;

  /// A running copy of the workspace's `fake_program` helper named `name`, whose `/proc/<pid>/exe` file name is
  /// `name`. The copy plays the role `name` from the `probe.json` beside it and sleeps until the test stops it; a
  /// renamed copy of the system sleep cannot serve, because where sleep is a multicall binary the copy exits at
  /// once. The copy needs no real cgroup: the sweep reads the fake tree's `cgroup.procs` and the process's `exe`
  /// link.
  fn sleep_stub(directory: &Path, name: &str, home: &Path) -> (Child, PathBuf) {
    let binary = directory.join(name);
    charliebot_shell_harness::copy_file(
      &charliebot_shell_harness::built_binary("fake_program"),
      &binary,
    );
    write_sleep_probe(directory, name);
    let child =
      charliebot_shell_harness::spawn(Command::new(&binary).env(CHARLIEBOT_HOME_ENV, home));
    wait_for_stub_home(&child, home);
    (child, binary)
  }

  /// The `probe.json` the stub copies read: the role `name` sleeps for the stub's whole run and then exits, so the
  /// stub stays up until the test stops it. Roles already in the file keep their steps, and the rename swap keeps a
  /// stub that reads the file after a later role joined from seeing a partial write.
  fn write_sleep_probe(directory: &Path, name: &str) {
    let path = directory.join(PROBE_FILE_NAME);
    let mut roles: Map<String, Value> = fs::read_to_string(&path)
      .ok()
      .and_then(|text| serde_json::from_str(&text).ok())
      .unwrap_or_default();
    roles.insert(name.to_string(), json!([{"sleep_ms": 300_000}, {"exit": 0}]));
    atomic_write_text_renamed(&path, &Value::Object(roles).to_string())
      .expect("the probe steps are written");
  }

  /// Returns once `child`'s exec environment names `home` as its `CHARLIEBOT_HOME`. A `/proc/<pid>/environ` read
  /// just after the spawn can show the parent's environment, which under an agent run names the real home, so a
  /// stop that reads it counts the stub as another home's process. The stub's own environment shows the home once
  /// exec completes. The deadline fails the test with the pid it waited for.
  fn wait_for_stub_home(child: &Child, home: &Path) {
    let pid = child.id();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
      if exec_environment_names_home(pid, home) {
        return;
      }
      assert!(
        Instant::now() < deadline,
        "pid {pid} never showed {CHARLIEBOT_HOME_ENV}={} in its exec environment",
        home.display()
      );
      thread::sleep(Duration::from_millis(5));
    }
  }

  /// Whether `pid`'s exec environment holds `CHARLIEBOT_HOME` naming `home`. A process that is gone or still inside
  /// its exec window reads as not naming it.
  fn exec_environment_names_home(pid: u32, home: &Path) -> bool {
    let Ok(environ) = fs::read(format!("/proc/{pid}/environ")) else { return false };
    let mut entry = format!("{CHARLIEBOT_HOME_ENV}=").into_bytes();
    entry.extend_from_slice(home.as_os_str().as_encoded_bytes());
    environ.split(|byte| *byte == 0).any(|field| field == entry.as_slice())
  }

  #[ignore = "integration"]
  #[test]
  fn the_sweep_ends_the_browser_processes_and_leaves_the_others() {
    let directory = tempfile::tempdir().unwrap();
    let base = directory.path().join("cgroup-base");
    let slice = agents_slice_dir(&base);
    let cgroup = session_cgroup_path(&slice, "synthetic-session");
    fs::create_dir_all(&cgroup).unwrap();
    let (mut browser, _) = sleep_stub(directory.path(), "chrome", directory.path());
    let (mut bystander, _) = sleep_stub(directory.path(), "sleeper", directory.path());
    fs::write(cgroup.join("cgroup.procs"), format!("{}\n{}\n", browser.id(), bystander.id()))
      .unwrap();

    let ended = end_session_browsers_with_wait(
      &base,
      "synthetic-session",
      directory.path(),
      Duration::from_secs(2),
    );

    assert_eq!(ended, 1);
    assert!(browser.try_wait().unwrap().is_some(), "the chrome stub ended");
    assert!(bystander.try_wait().unwrap().is_none(), "the plain sleep stays");
    bystander.kill().unwrap();
    bystander.wait().unwrap();
  }

  #[ignore = "integration"]
  #[test]
  fn the_sweep_recognizes_a_browser_whose_binary_the_kernel_marks_deleted() {
    let directory = tempfile::tempdir().unwrap();
    let (mut browser, binary) = sleep_stub(directory.path(), "chrome", directory.path());
    let (mut bystander, _) = sleep_stub(directory.path(), "sleeper", directory.path());
    fs::remove_file(&binary).expect("the running binary unlinks");

    assert!(is_browser_process(browser.id()), "the deleted binary's exe link still names chrome");
    assert!(!is_browser_process(bystander.id()), "a plain sleep is no browser");
    assert!(!is_browser_process(u32::MAX - 1), "a process without a readable exe is no browser");

    browser.kill().unwrap();
    browser.wait().unwrap();
    bystander.kill().unwrap();
    bystander.wait().unwrap();
  }

  #[test]
  fn session_names_use_the_first_eight_id_characters() {
    assert_eq!(session_cgroup_name("12345678-ignored"), "charliebot-sess-12345678");
  }

  #[test]
  fn user_slice_dir_nests_under_each_dash_prefix() {
    let root = tempfile::tempdir().unwrap();
    let base = root.path().join("user.slice/user-1001.slice/user@1001.service");
    assert_eq!(user_slice_dir(&base, "app.slice"), base.join("app.slice"));
    assert_eq!(
      user_slice_dir(&base, "charliebot-agents.slice"),
      base.join("charliebot.slice").join("charliebot-agents.slice")
    );
    assert_eq!(
      user_slice_dir(&base, "a-b-c.slice"),
      base.join("a.slice").join("a-b.slice").join("a-b-c.slice")
    );
  }

  #[test]
  fn session_cgroup_oom_priority_is_the_same_for_every_agent_process() {
    assert_eq!(SESSION_CGROUP_OOM_SCORE_ADJ, 500);
  }

  #[test]
  fn cleanup_removes_only_an_empty_session_group() {
    let base = tempfile::tempdir().unwrap();
    let slice = agents_slice_dir(base.path());
    fs::create_dir_all(&slice).unwrap();
    let path = session_cgroup_path(&slice, "synthetic-session");
    fs::create_dir(&path).unwrap();
    assert!(cleanup_session_cgroup(base.path(), "synthetic-session"));
    assert!(!path.exists());

    fs::create_dir(&path).unwrap();
    fs::write(path.join("member"), "occupied").unwrap();
    assert!(!cleanup_session_cgroup(base.path(), "synthetic-session"));
    assert!(path.is_dir());
  }

  /// The fake session cgroup `session_id` under the fake `base`, created with an empty `cgroup.procs`.
  fn fake_session_cgroup(base: &Path, session_id: &str) -> PathBuf {
    let cgroup = session_cgroup_path(&agents_slice_dir(base), session_id);
    fs::create_dir_all(&cgroup).unwrap();
    fs::write(cgroup.join(PROCS_FILE_NAME), "").unwrap();
    cgroup
  }

  /// A send that stands in for the kernel: it signals `pid`, and once the process has exited it drops the pid from the
  /// `cgroup.procs` file at `procs`, as the kernel does when a task exits.
  fn kernel_like_send(procs: PathBuf) -> impl Fn(u32, Signal) -> io::Result<()> {
    move |pid, signal| {
      signal_process(pid, signal)?;
      let deadline = Instant::now() + Duration::from_millis(200);
      while !has_exited(pid) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
      }
      if has_exited(pid) {
        let kept: String = fs::read_to_string(&procs)
          .unwrap()
          .split_whitespace()
          .filter(|entry| *entry != pid.to_string())
          .map(|entry| format!("{entry}\n"))
          .collect();
        fs::write(&procs, kept).unwrap();
      }
      Ok(())
    }
  }

  /// Block until `pid` ignores SIGTERM. `sh -c 'trap "" TERM; exec sleep 300'` ignores it once its trap is set, and the
  /// ignore survives the exec into `sleep`.
  fn wait_until_ignores_sigterm(pid: u32) {
    let sigterm_bit = 1u64 << (Signal::SIGTERM as u32 - 1);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
      let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
      let ignored = status
        .lines()
        .find_map(|line| line.strip_prefix("SigIgn:"))
        .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
        .is_some_and(|mask| mask & sigterm_bit != 0);
      if ignored {
        return;
      }
      assert!(Instant::now() < deadline, "process {pid} never set its SIGTERM ignore");
      thread::sleep(Duration::from_millis(10));
    }
  }

  #[ignore = "integration"]
  #[test]
  fn the_stop_leaves_a_process_of_another_home_running() {
    let directory = tempfile::tempdir().unwrap();
    let base = directory.path().join("cgroup-base");
    let target = fake_session_cgroup(&base, "synthetic-session");
    let server_home = directory.path().join("server-home");
    let foreign_home = directory.path().join("foreign-home");
    let (mut own, _) = sleep_stub(directory.path(), "own", &server_home);
    let (mut foreign, _) = sleep_stub(directory.path(), "foreign", &foreign_home);
    let procs = target.join(PROCS_FILE_NAME);
    fs::write(&procs, format!("{}\n{}\n", own.id(), foreign.id())).unwrap();

    let ended = end_session_processes_with(
      &base,
      "synthetic-session",
      Duration::from_secs(2),
      Duration::from_secs(2),
      kernel_like_send(procs.clone()),
      |pid, window| process_home::may_signal_within(pid, &server_home, "test", window),
    )
    .unwrap();

    assert_eq!(ended, 1, "only the server's own process is ended");
    assert!(own.wait().unwrap().code().is_none(), "the own process was signalled");
    assert!(foreign.try_wait().unwrap().is_none(), "the foreign process stays running");
    assert_eq!(fs::read_to_string(&procs).unwrap().trim(), foreign.id().to_string());
    foreign.kill().unwrap();
    foreign.wait().unwrap();
  }

  #[ignore = "integration"]
  #[test]
  fn the_stop_ends_the_session_processes_and_leaves_a_sibling_session() {
    let directory = tempfile::tempdir().unwrap();
    let base = directory.path().join("cgroup-base");
    let target = fake_session_cgroup(&base, "synthetic-session");
    let sibling = fake_session_cgroup(&base, "sibling-session");
    let (mut worker_process, _) = sleep_stub(directory.path(), "sleeper", directory.path());
    let (mut sibling_process, _) = sleep_stub(directory.path(), "sibling", directory.path());
    fs::write(target.join(PROCS_FILE_NAME), format!("{}\n", worker_process.id())).unwrap();
    fs::write(sibling.join(PROCS_FILE_NAME), format!("{}\n", sibling_process.id())).unwrap();

    let ended = end_session_processes_with(
      &base,
      "synthetic-session",
      Duration::from_secs(2),
      Duration::from_secs(2),
      kernel_like_send(target.join(PROCS_FILE_NAME)),
      |_, _| Ok(true),
    )
    .unwrap();

    assert_eq!(ended, 1);
    assert!(worker_process.try_wait().unwrap().is_some(), "the session's process ended");
    assert!(sibling_process.try_wait().unwrap().is_none(), "the sibling session's process stays");
    sibling_process.kill().unwrap();
    sibling_process.wait().unwrap();
  }

  #[ignore = "integration"]
  #[test]
  fn a_process_that_ignores_sigterm_is_killed_after_the_grace() {
    let directory = tempfile::tempdir().unwrap();
    let base = directory.path().join("cgroup-base");
    let cgroup = fake_session_cgroup(&base, "synthetic-session");
    let mut stubborn = charliebot_shell_harness::spawn(
      Command::new("sh").args(["-c", "trap '' TERM; exec sleep 300"]),
    );
    wait_until_ignores_sigterm(stubborn.id());
    fs::write(cgroup.join(PROCS_FILE_NAME), format!("{}\n", stubborn.id())).unwrap();
    let grace = Duration::from_millis(300);
    let started = Instant::now();

    let ended = end_session_processes_with(
      &base,
      "synthetic-session",
      grace,
      Duration::from_secs(2),
      kernel_like_send(cgroup.join(PROCS_FILE_NAME)),
      |_, _| Ok(true),
    )
    .unwrap();

    assert_eq!(ended, 1);
    assert!(started.elapsed() >= grace, "the process got the grace before SIGKILL");
    assert!(
      stubborn.try_wait().unwrap().is_some(),
      "SIGKILL ended the process that ignored SIGTERM"
    );
  }

  #[ignore = "integration"]
  #[test]
  fn a_cgroup_that_keeps_a_process_is_an_error_naming_the_cgroup_and_the_pid() {
    let directory = tempfile::tempdir().unwrap();
    let base = directory.path().join("cgroup-base");
    let cgroup = fake_session_cgroup(&base, "synthetic-session");
    let (mut stuck, _) = sleep_stub(directory.path(), "sleeper", directory.path());
    fs::write(cgroup.join(PROCS_FILE_NAME), format!("{}\n", stuck.id())).unwrap();

    let error = end_session_processes_with(
      &base,
      "synthetic-session",
      Duration::from_millis(100),
      Duration::from_millis(100),
      |_: u32, _: Signal| Err(io::Error::from(ErrorKind::PermissionDenied)),
      |_, _| Ok(true),
    )
    .unwrap_err();

    let message = error.to_string();
    assert!(
      message.contains(&cgroup.display().to_string()),
      "the error names the cgroup: {message}"
    );
    assert!(
      message.contains(&format!("[{}]", stuck.id())),
      "the error names the pid left: {message}"
    );
    stuck.kill().unwrap();
    stuck.wait().unwrap();
  }

  #[test]
  fn a_stop_with_no_session_process_signals_nothing() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let base = tempfile::tempdir().unwrap();
    fake_session_cgroup(base.path(), "synthetic-session");
    let signals = AtomicUsize::new(0);
    let count_signals = |_: u32, _: Signal| {
      signals.fetch_add(1, Ordering::SeqCst);
      Ok(())
    };

    let empty = end_session_processes_with(
      base.path(),
      "synthetic-session",
      Duration::ZERO,
      Duration::ZERO,
      count_signals,
      |_, _| Ok(true),
    );
    let absent = end_session_processes_with(
      base.path(),
      "absent-session",
      Duration::ZERO,
      Duration::ZERO,
      count_signals,
      |_, _| Ok(true),
    );

    assert_eq!(empty.unwrap(), 0);
    assert_eq!(absent.unwrap(), 0);
    assert_eq!(signals.load(Ordering::SeqCst), 0, "no process listed, so no signal");
  }
}
