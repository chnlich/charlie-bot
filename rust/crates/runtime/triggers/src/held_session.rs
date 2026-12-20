//! The held remote session: one ssh session per remote host that a pending remote wait watches.
//!
//! The session runs a POSIX sh script on the host. The script checks every watched pid each second and every
//! watched Slurm job each ten seconds. It prints `END pid <pid> <epoch.ns>` or `END slurm <jobid> <state>` when a
//! target ends, and prints `HB` every thirty seconds. A waiter subscribes to the ends of its own targets and runs
//! its readback when one arrives. The interval probes in `triggers/wait.rs` keep running alongside, so whichever path
//! reports the end first wakes the trigger, and the fire path is idempotent per trigger.
//!
//! The session holds the ssh child of its host. A change to the host's wait set reopens the session. The new
//! script then checks every target on its first pass, so an end inside the reopen gap is still reported. Silence
//! for longer than the silence limit kills the child, and every session that ends reconnects after a pause.
//!
//! The switch `USE_REMOTE_HELD_SESSION` turns the module off. Unset or `1` opens sessions, `0` or `false` (any
//! case) leaves every watch inert, and the waiter then runs the interval probes alone.

use charliebot_core::logging::TRIGGERS_LOG_TARGET;
use std::collections::{BTreeMap, BTreeSet};
use std::env::VarError;
use std::io;
use std::os::unix::process::CommandExt;
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::runtime::Handle;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

use crate::end_record;

/// The switch that turns held sessions on or off.
pub const USE_REMOTE_HELD_SESSION: &str = "USE_REMOTE_HELD_SESSION";

/// The remote pid check interval, in seconds.
const PID_CHECK_SECONDS: u64 = 1;
/// The remote Slurm check interval, in seconds.
const SLURM_CHECK_SECONDS: u64 = 10;
/// The heartbeat interval, in seconds.
const HEARTBEAT_SECONDS: u64 = 30;
/// How long a session may stay silent before the server kills it.
const SILENCE_SECONDS: u64 = 90;
/// How long a session waits before it reconnects.
const RECONNECT_PAUSE_SECONDS: u64 = 30;
/// How long a session waits for its stderr reader once ssh has ended. The reader ends at the pipe's end, and a process
/// that inherited the pipe can hold it open, so the wait is bounded and the close reason goes out without the line.
const STDERR_DRAIN_SECONDS: u64 = 1;

/// The script one held session runs on the remote host. The `@...@` words are replaced with the wait set and the
/// sacct query before it is sent. The pid and job checks use the same predicates as the interval probes: `kill -0`
/// for a pid, and the terminal-state rule of the sacct query for a job.
const SCRIPT: &str = r##"pids='@PIDS@'
jobs='@JOBS@'
tick=0
while :; do
  if [ $((tick % @HEARTBEAT@)) -eq 0 ]; then echo HB; fi
  rest=''
  for pid in $pids; do
    if kill -0 "$pid" >/dev/null 2>&1; then
      rest="$rest $pid"
    else
      echo "END pid $pid $(date +%s.%N)"
    fi
  done
  pids=$rest
  if [ -n "$jobs" ] && [ $((tick % @SLURM_CHECK@)) -eq 0 ]; then
    rows=$(sacct -j "$jobs" -X -n -P --format=@SACCT_FORMAT@ 2>/dev/null)
    gone=''
    while IFS='|' read -r id state code end; do
      [ -n "$id" ] || continue
      set -- $state
      case "$1" in
        @TERMINAL@) echo "END slurm $id $state"; gone="$gone $id" ;;
      esac
    done <<ROWS
$rows
ROWS
    left=''
    for id in $(echo "$jobs" | tr ',' ' '); do
      case " $gone " in
        *" $id "*) ;;
        *) left="${left:+$left,}$id" ;;
      esac
    done
    jobs=$left
  fi
  sleep @PID_CHECK@
  tick=$((tick + 1))
done
"##;

/// How long a session may stay silent, and how long it waits before it reconnects.
#[derive(Clone, Copy, Debug)]
pub struct HeldTiming {
  pub silence: Duration,
  pub reconnect_pause: Duration,
}

/// The production limits: silence for 90 seconds kills the session, and a reconnect waits 30 seconds.
pub const PRODUCTION_TIMING: HeldTiming = HeldTiming {
  silence: Duration::from_secs(SILENCE_SECONDS),
  reconnect_pause: Duration::from_secs(RECONNECT_PAUSE_SECONDS),
};

/// Whether the switch leaves held sessions on: unset means on, and `0` or `false` (any case) means off.
pub fn enabled_from_env() -> bool {
  enabled_from_value(std::env::var(USE_REMOTE_HELD_SESSION))
}

fn enabled_from_value(value: Result<String, VarError>) -> bool {
  match value {
    Ok(value) => {
      let value = value.trim();
      value != "0" && !value.eq_ignore_ascii_case("false")
    }
    Err(VarError::NotPresent | VarError::NotUnicode(_)) => true,
  }
}

/// One remote target a wait watches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeldTarget {
  Pid { host: String, pid: i64 },
  Slurm { host: String, job_id: i64 },
}

/// One end a remote script reported for a target that a wait watches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeldEnd {
  Pid { host: String, pid: i64 },
  Slurm { host: String, job_id: i64, state: String },
}

/// The builder of one remote command's argv on a host.
pub type SshArgv = Arc<dyn Fn(&str, &str) -> io::Result<Vec<String>> + Send + Sync>;

/// The registry of held sessions. The sessions and their watches share the state through one lock.
pub struct HeldSessions {
  state: Arc<StdMutex<State>>,
}

struct State {
  enabled: bool,
  argv: SshArgv,
  timing: HeldTiming,
  terminal_states: &'static [&'static str],
  next_watch: u64,
  hosts: BTreeMap<String, HostWatch>,
}

#[derive(Default)]
struct HostWatch {
  watchers: Vec<Watcher>,
  session: Option<Session>,
}

/// One open session and the wait set its script was written for.
struct Session {
  keys: WaitSet,
  task: JoinHandle<()>,
}

/// The pids and Slurm jobs one host's script watches.
#[derive(Clone, Default, PartialEq, Eq)]
struct WaitSet {
  pids: BTreeSet<i64>,
  jobs: BTreeSet<i64>,
}

impl WaitSet {
  fn union<'a>(sets: impl Iterator<Item = &'a WaitSet>) -> WaitSet {
    let mut all = WaitSet::default();
    for set in sets {
      all.pids.extend(&set.pids);
      all.jobs.extend(&set.jobs);
    }
    all
  }

  fn wants(&self, end: &HeldEnd) -> bool {
    match end {
      HeldEnd::Pid { pid, .. } => self.pids.contains(pid),
      HeldEnd::Slurm { job_id, .. } => self.jobs.contains(job_id),
    }
  }

  fn remove(&mut self, end: &HeldEnd) {
    match end {
      HeldEnd::Pid { pid, .. } => {
        self.pids.remove(pid);
      }
      HeldEnd::Slurm { job_id, .. } => {
        self.jobs.remove(job_id);
      }
    }
  }

  fn insert(&mut self, target: &HeldTarget) {
    match target {
      HeldTarget::Pid { pid, .. } => {
        self.pids.insert(*pid);
      }
      HeldTarget::Slurm { job_id, .. } => {
        self.jobs.insert(*job_id);
      }
    }
  }
}

/// One wait's targets on one host that no session has reported yet, and the channel its ends go to.
struct Watcher {
  id: u64,
  trigger_id: String,
  set: WaitSet,
  tx: UnboundedSender<HeldEnd>,
}

impl HeldSessions {
  /// A registry with the switch's state, the ssh argv builder, the silence and reconnect limits, and the Slurm
  /// terminal states the remote script checks.
  pub fn new(
    enabled: bool,
    argv: SshArgv,
    timing: HeldTiming,
    terminal_states: &'static [&'static str],
  ) -> HeldSessions {
    let state =
      State { enabled, argv, timing, terminal_states, next_watch: 0, hosts: BTreeMap::new() };
    HeldSessions { state: Arc::new(StdMutex::new(state)) }
  }

  /// The watch over `targets` for one trigger. The returned watch yields the ends the remote scripts report for them
  /// until it is dropped. Dropping it removes its targets from every host's wait set.
  pub fn watch(&self, trigger_id: &str, targets: Vec<HeldTarget>) -> HeldWatch {
    let (tx, rx) = mpsc::unbounded_channel();
    let mut state = self.state.lock().expect("held session state is not poisoned");
    let mut hosts: BTreeMap<String, WaitSet> = BTreeMap::new();
    if state.enabled {
      for target in targets {
        match target {
          HeldTarget::Pid { host, pid } => {
            hosts.entry(host).or_default().pids.insert(pid);
          }
          HeldTarget::Slurm { host, job_id } => {
            hosts.entry(host).or_default().jobs.insert(job_id);
          }
        }
      }
    }
    state.next_watch += 1;
    let id = state.next_watch;
    for (host, set) in &hosts {
      let watcher =
        Watcher { id, trigger_id: trigger_id.to_string(), set: set.clone(), tx: tx.clone() };
      state.hosts.entry(host.clone()).or_default().watchers.push(watcher);
      refresh(&self.state, &mut state, host);
    }
    HeldWatch {
      state: Arc::clone(&self.state),
      id,
      hosts: hosts.into_keys().collect(),
      rx,
      _tx: tx,
    }
  }
}

/// One wait's subscription to the ends of its targets on every host it names.
pub struct HeldWatch {
  state: Arc<StdMutex<State>>,
  id: u64,
  hosts: Vec<String>,
  rx: UnboundedReceiver<HeldEnd>,
  /// The watch keeps its own sender, so the channel stays open when no host registers the watch (the switch is off).
  _tx: UnboundedSender<HeldEnd>,
}

impl HeldWatch {
  /// The next end a remote script reported for one of this watch's targets.
  pub async fn recv(&mut self) -> HeldEnd {
    self.rx.recv().await.expect("the watch holds the sender its channel needs")
  }

  /// The re-watch of one target after a readback found it still alive. The script dropped the target when it reported
  /// that end, and the registry dropped it from this watch's set with the end. Without this call only the
  /// interval probe watches the target. The reopened session checks the target on its first pass.
  pub fn resubscribe(&mut self, target: HeldTarget) {
    let host = match &target {
      HeldTarget::Pid { host, .. } | HeldTarget::Slurm { host, .. } => host.clone(),
    };
    if !self.hosts.contains(&host) {
      return;
    }
    let mut state = self.state.lock().expect("held session state is not poisoned");
    let Some(entry) = state.hosts.get_mut(&host) else {
      return;
    };
    let Some(watcher) = entry.watchers.iter_mut().find(|watcher| watcher.id == self.id) else {
      return;
    };
    watcher.set.insert(&target);
    refresh(&self.state, &mut state, &host);
  }
}

impl Drop for HeldWatch {
  fn drop(&mut self) {
    if self.hosts.is_empty() {
      return;
    }
    let mut state = self.state.lock().expect("held session state is not poisoned");
    for host in &self.hosts {
      if let Some(entry) = state.hosts.get_mut(host) {
        entry.watchers.retain(|watcher| watcher.id != self.id);
      }
    }
    for host in &self.hosts {
      refresh(&self.state, &mut state, host);
    }
  }
}

/// The alignment of one host's session with its watchers. No watcher closes the session. A changed wait set reopens it.
fn refresh(shared: &Arc<StdMutex<State>>, state: &mut State, host: &str) {
  let terminal_states = state.terminal_states;
  let argv = Arc::clone(&state.argv);
  let timing = state.timing;
  let Some(entry) = state.hosts.get_mut(host) else {
    return;
  };
  if entry.watchers.is_empty() {
    if let Some(session) = entry.session.take() {
      session.task.abort();
    }
    state.hosts.remove(host);
    return;
  }
  let keys = WaitSet::union(entry.watchers.iter().map(|watcher| &watcher.set));
  if entry.session.as_ref().is_some_and(|session| session.keys == keys) {
    return;
  }
  if let Some(session) = entry.session.take() {
    session.task.abort();
  }
  // Only a watch dropped after its runtime has stopped gets here, and then no session has a runtime left to run in.
  let Ok(runtime) = Handle::try_current() else {
    return;
  };
  let trigger_ids = entry
    .watchers
    .iter()
    .map(|watcher| watcher.trigger_id.as_str())
    .collect::<BTreeSet<_>>()
    .into_iter()
    .collect::<Vec<_>>();
  let script = held_script(&keys, terminal_states);
  let task = runtime.spawn(run_session(
    Arc::clone(shared),
    host.to_string(),
    script,
    trigger_ids.join(","),
    argv,
    timing,
  ));
  entry.session = Some(Session { keys, task });
}

/// The script text one wait set needs: the pids and jobs it watches, the terminal states, and the query's columns.
fn held_script(set: &WaitSet, terminal_states: &[&str]) -> String {
  let pids = set.pids.iter().map(i64::to_string).collect::<Vec<_>>().join(" ");
  let jobs = set.jobs.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
  SCRIPT
    .replace("@PIDS@", &pids)
    .replace("@JOBS@", &jobs)
    .replace("@TERMINAL@", &terminal_states.join("|"))
    .replace("@SACCT_FORMAT@", &end_record::SACCT_FORMAT_COLUMNS.join(","))
    .replace("@PID_CHECK@", &PID_CHECK_SECONDS.to_string())
    .replace("@SLURM_CHECK@", &SLURM_CHECK_SECONDS.to_string())
    .replace("@HEARTBEAT@", &HEARTBEAT_SECONDS.to_string())
}

/// One host's session for its whole life: it reconnects after every failure, and it ends only when its task is
/// aborted by a change to the wait set.
async fn run_session(
  shared: Arc<StdMutex<State>>,
  host: String,
  script: String,
  trigger_ids: String,
  argv: SshArgv,
  timing: HeldTiming,
) {
  loop {
    let error = run_once(&shared, &host, &script, &trigger_ids, &argv, timing.silence).await;
    tracing::error!(
      target: TRIGGERS_LOG_TARGET,
      host = %host,
      trigger_ids = %trigger_ids,
      error = %error,
      "held_session_error"
    );
    sleep(timing.reconnect_pause).await;
  }
}

/// The parent-death signal that makes the kernel SIGKILL `command`'s child when this server exits, so no held ssh
/// client outlives the server.
///
/// A client that outlived the server would keep its ssh connection until the remote script ends on its heartbeat.
/// `PR_SET_PDEATHSIG` follows the thread that starts the child, and the sessions start their clients on runtime worker
/// threads, which live as long as the server. The parent-death signal is Linux's. Elsewhere the child still refuses to
/// start once the server is gone, and an orphan ends when its channel closes.
fn die_with_server(command: &mut std::process::Command) {
  let server = std::process::id() as libc::pid_t;
  // SAFETY: prctl and getppid are async-signal-safe, which is all a hook between fork and exec may call.
  unsafe {
    command.pre_exec(move || {
      #[cfg(target_os = "linux")]
      if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
        return Err(io::Error::last_os_error());
      }
      // The kernel signals only a child whose parent is alive when prctl runs. A server that exited first has left
      // the child reparented, so the child does not start.
      if libc::getppid() != server {
        return Err(io::Error::other("the server exited before the held ssh client started"));
      }
      Ok(())
    });
  }
}

/// One ssh session from its start to its end. It returns the reason the session ended, with the ssh exit status and the
/// last stderr line that ssh printed.
async fn run_once(
  shared: &StdMutex<State>,
  host: &str,
  script: &str,
  trigger_ids: &str,
  argv: &SshArgv,
  silence: Duration,
) -> String {
  let remote = match shlex::try_quote(script) {
    Ok(quoted) => format!("sh -c {quoted}"),
    Err(error) => return format!("the held script is not quotable: {error}"),
  };
  let command = match argv(host, &remote) {
    Ok(command) => command,
    Err(error) => return format!("building the ssh command failed: {error}"),
  };
  tracing::info!(
    target: TRIGGERS_LOG_TARGET,
    trigger_ids = %trigger_ids,
    host = %host,
    purpose = "held",
    "remote_ssh_started"
  );
  let (program, args) = command.split_first().expect("an ssh command names a program");
  let mut process = Command::new(program);
  process
    .args(args)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
  die_with_server(process.as_std_mut());
  let mut child = match process.spawn() {
    Ok(child) => child,
    Err(error) => return format!("spawn failed: {error}"),
  };
  // The last stderr line names the failure ssh printed. A reader task keeps it, and the close awaits that reader once
  // ssh has ended, so the reason carries the line ssh printed just before its stdout closed.
  let mut stderr_lines = BufReader::new(child.stderr.take().expect("stderr is piped")).lines();
  let stderr_reader = tokio::spawn(async move {
    let mut last = None;
    loop {
      match stderr_lines.next_line().await {
        Ok(Some(line)) => last = Some(line),
        Ok(None) => return last,
        Err(error) => {
          tracing::warn!(target: TRIGGERS_LOG_TARGET, error = %error, "held_session_stderr_failed");
          return last;
        }
      }
    }
  });
  let mut lines = BufReader::new(child.stdout.take().expect("stdout is piped")).lines();
  let reason = loop {
    match timeout(silence, lines.next_line()).await {
      Err(_) => break format!("silent for {silence:?}"),
      Ok(Err(error)) => break format!("read failed: {error}"),
      Ok(Ok(None)) => break "the session closed".to_string(),
      Ok(Ok(Some(line))) => {
        if let Err(error) = dispatch_line(shared, host, &line) {
          break error;
        }
      }
    }
  };
  if let Err(error) = child.kill().await {
    tracing::warn!(target: TRIGGERS_LOG_TARGET, host = %host, error = %error, "held_session_kill_failed");
  }
  let exit = match child.wait().await {
    Ok(status) => format!("ssh ended with {status}"),
    Err(error) => format!("waiting for ssh failed: {error}"),
  };
  let last_stderr = match timeout(Duration::from_secs(STDERR_DRAIN_SECONDS), stderr_reader).await {
    Ok(Ok(line)) => line,
    Ok(Err(error)) => {
      tracing::warn!(target: TRIGGERS_LOG_TARGET, host = %host, error = %error, "held_session_stderr_failed");
      None
    }
    Err(_) => {
      tracing::warn!(target: TRIGGERS_LOG_TARGET, host = %host, "held_session_stderr_undrained");
      None
    }
  };
  match last_stderr {
    Some(line) => format!("{reason}; {exit}; last stderr line: {line}"),
    None => format!("{reason}; {exit}"),
  }
}

/// The route of one line the script printed. A heartbeat is only proof of life. An end goes to the watches that
/// name it.
fn dispatch_line(shared: &StdMutex<State>, host: &str, line: &str) -> Result<(), String> {
  let words = line.split_whitespace().collect::<Vec<_>>();
  match words.as_slice() {
    ["HB"] => {}
    ["END", "pid", pid, _seen_at] => {
      let pid =
        pid.parse::<i64>().map_err(|error| format!("malformed END pid line {line:?}: {error}"))?;
      dispatch(shared, host, HeldEnd::Pid { host: host.to_string(), pid });
    }
    ["END", "slurm", job_id, state @ ..] if !state.is_empty() => {
      let job_id = job_id
        .parse::<i64>()
        .map_err(|error| format!("malformed END slurm line {line:?}: {error}"))?;
      dispatch(
        shared,
        host,
        HeldEnd::Slurm { host: host.to_string(), job_id, state: state.join(" ") },
      );
    }
    _ => {
      tracing::debug!(target: TRIGGERS_LOG_TARGET, host = %host, line = %line, "held_session_unknown_line")
    }
  }
  Ok(())
}

fn dispatch(shared: &StdMutex<State>, host: &str, end: HeldEnd) {
  let mut state = shared.lock().expect("held session state is not poisoned");
  let Some(entry) = state.hosts.get_mut(host) else {
    return;
  };
  // The script drops a target once it reports the end, and a waiter that received the end no longer needs it. Both
  // sets drop the target, so the session stays reusable only while it still watches every target its waits need. A
  // watch that arrives after the end therefore reopens the session, and the new script's first pass reports the end.
  if let Some(session) = entry.session.as_mut() {
    session.keys.remove(&end);
  }
  for watcher in &mut entry.watchers {
    if !watcher.set.wants(&end) {
      continue;
    }
    watcher.set.remove(&end);
    if watcher.tx.send(end.clone()).is_err() {
      tracing::debug!(target: TRIGGERS_LOG_TARGET, trigger_id = %watcher.trigger_id, "held_watch_closed");
    }
  }
}

#[cfg(test)]
mod tests {
  use std::sync::atomic::{AtomicUsize, Ordering};

  use super::*;

  #[test]
  fn switch_is_on_unless_it_reads_zero_or_false() {
    assert!(enabled_from_value(Err(std::env::VarError::NotPresent)));
    assert!(enabled_from_value(Ok("1".to_string())));
    assert!(!enabled_from_value(Ok("0".to_string())));
    assert!(!enabled_from_value(Ok(" False ".to_string())));
  }

  const TERMINAL: &[&str] = &["COMPLETED"];

  fn timing() -> HeldTiming {
    HeldTiming { silence: Duration::from_secs(60), reconnect_pause: Duration::from_millis(50) }
  }

  /// An argv builder whose remote command runs as a local shell command, so each held script runs here. It counts the
  /// sessions it starts. `exec` makes the shell the script's own process, so killing the session kills the script.
  fn local_argv(starts: Arc<AtomicUsize>) -> SshArgv {
    Arc::new(move |_host: &str, remote: &str| {
      starts.fetch_add(1, Ordering::SeqCst);
      Ok(vec!["sh".to_string(), "-c".to_string(), format!("exec {remote}")])
    })
  }

  fn spawn_sleeper() -> std::process::Child {
    std::process::Command::new("sleep").arg("600").spawn().expect("spawn a sleeper")
  }

  fn end_sleeper(mut child: std::process::Child) {
    child.kill().expect("kill the sleeper");
    child.wait().expect("reap the sleeper");
  }

  fn pid_target(host: &str, child: &std::process::Child) -> HeldTarget {
    HeldTarget::Pid { host: host.to_string(), pid: i64::from(child.id()) }
  }

  async fn wait_until(mut condition: impl FnMut() -> bool, what: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !condition() {
      assert!(std::time::Instant::now() < deadline, "timed out waiting for {what}");
      sleep(Duration::from_millis(20)).await;
    }
  }

  /// Whether the host's session is open: it has an entry, and its task has not ended.
  fn session_open(held: &HeldSessions, host: &str) -> bool {
    let state = held.state.lock().expect("held session state is not poisoned");
    state
      .hosts
      .get(host)
      .and_then(|entry| entry.session.as_ref())
      .is_some_and(|session| !session.task.is_finished())
  }

  /// The reason one session's close writes, for a command that stands in for the ssh session.
  async fn close_reason(held: &HeldSessions, command: &str) -> String {
    let command = command.to_string();
    let argv: SshArgv = Arc::new(move |_host: &str, _remote: &str| {
      Ok(vec!["sh".to_string(), "-c".to_string(), command.clone()])
    });
    run_once(
      &held.state,
      "host2",
      "held script",
      "synthetic-trigger",
      &argv,
      Duration::from_secs(5),
    )
    .await
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_held_session_stays_open_while_its_triggers_are_attached() {
    let cases = [
      ("host2", 1),
      ("host2", 2),
      ("host2", 3),
      ("host2", 4),
      ("host2", 5),
      ("host3", 1),
      ("host3", 2),
    ];
    for (host, count) in cases {
      let starts = Arc::new(AtomicUsize::new(0));
      let held = HeldSessions::new(true, local_argv(Arc::clone(&starts)), timing(), TERMINAL);
      let sleepers: Vec<_> = (0..count).map(|_| spawn_sleeper()).collect();
      let mut watches = Vec::new();
      let indexed_sleepers = sleepers.iter().enumerate();
      for (index, sleeper) in indexed_sleepers {
        watches
          .push(held.watch(&format!("synthetic-trigger-{index}"), vec![pid_target(host, sleeper)]));
        // Each new trigger reopens the host's session, so the next trigger waits until that session has started.
        wait_until(|| starts.load(Ordering::SeqCst) > index, "the session start").await;
      }
      sleep(Duration::from_secs(1)).await;
      assert_eq!(
        starts.load(Ordering::SeqCst),
        count,
        "{host} with {count} triggers: no close and no reopen"
      );
      assert!(session_open(&held, host), "{host} with {count} triggers: the session is open");
      drop(watches);
      for sleeper in sleepers {
        end_sleeper(sleeper);
      }
    }
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_held_session_stays_open_until_its_last_trigger_ends() {
    let starts = Arc::new(AtomicUsize::new(0));
    let held = HeldSessions::new(true, local_argv(Arc::clone(&starts)), timing(), TERMINAL);
    let host = "host2";
    let first = spawn_sleeper();
    let second = spawn_sleeper();
    let first_pid = i64::from(first.id());
    let second_pid = i64::from(second.id());
    let mut first_watch = held.watch("synthetic-first", vec![pid_target(host, &first)]);
    wait_until(|| starts.load(Ordering::SeqCst) >= 1, "the first session").await;
    let mut second_watch = held.watch("synthetic-second", vec![pid_target(host, &second)]);
    wait_until(|| starts.load(Ordering::SeqCst) >= 2, "the reopened session").await;

    end_sleeper(first);
    let end = timeout(Duration::from_secs(20), first_watch.recv())
      .await
      .expect("the first trigger's end arrives");
    assert_eq!(end, HeldEnd::Pid { host: host.to_string(), pid: first_pid });
    assert!(session_open(&held, host), "the second trigger keeps the session open");

    end_sleeper(second);
    let end = timeout(Duration::from_secs(20), second_watch.recv())
      .await
      .expect("the second trigger's end arrives");
    assert_eq!(end, HeldEnd::Pid { host: host.to_string(), pid: second_pid });
    assert!(session_open(&held, host), "the session stays open while the last trigger is attached");

    drop(first_watch);
    assert!(
      session_open(&held, host),
      "the session stays open while one trigger is still attached"
    );
    drop(second_watch);
    wait_until(|| !session_open(&held, host), "the session to close once no trigger is attached")
      .await;
  }

  #[tokio::test]
  async fn a_close_writes_the_ssh_exit_and_its_last_stderr_line() {
    let held =
      HeldSessions::new(true, local_argv(Arc::new(AtomicUsize::new(0))), timing(), TERMINAL);
    let with_stderr =
      close_reason(&held, "echo 'read from master failed: Broken pipe' >&2; exit 255").await;
    assert_eq!(
      with_stderr,
      "the session closed; ssh ended with exit status: 255; last stderr line: read from master failed: Broken pipe"
    );
    let killed = close_reason(&held, "kill -9 $$").await;
    assert!(killed.starts_with("the session closed; ssh ended with signal: 9"), "{killed}");
  }
}
