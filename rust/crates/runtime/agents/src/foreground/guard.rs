//! The guard of one foreground call: it runs as a transient unit outside the call cgroup, so it outlives the process that
//! started the call. It ends the call at the deadline — SIGTERM to the call's processes, the stop grace, `cgroup.kill`,
//! then the call cgroup's removal — and ends sooner when the call cgroup has held a process and emptied again: the
//! call is over, so the guard removes the cgroup itself.

use std::fs;
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use charliebot_core::cgroup::{KILL_FILE_NAME, PROCS_FILE_NAME};
use charliebot_core::proc_identity;
use nix::errno::Errno;
use nix::sys::signal::{self, Signal};
use nix::unistd::Pid;

/// How often the guard polls the call cgroup before its deadline. An emptied call ends the guard within a few
/// seconds; twenty idle guards waking this often cost nothing.
const IDLE_POLL: Duration = Duration::from_millis(200);
/// How often the guard polls the call cgroup while `cgroup.kill` takes effect.
const EMPTY_POLL: Duration = Duration::from_millis(100);
/// The polls the guard makes for the call cgroup to empty after `cgroup.kill`.
const EMPTY_POLL_LIMIT: u32 = 100;

/// The effects of the guard, so its sequence can be checked without signals or cgroups.
pub trait GuardHost {
  /// Whether the call cgroup is still present. The call removes it when the call ends before the deadline.
  fn cgroup_present(&self) -> bool;
  /// The process ids in the call cgroup.
  fn procs(&self) -> io::Result<Vec<i32>>;
  /// Read a process command line. None means the process exited before the read.
  fn command_line(&self, pid: i32) -> io::Result<Option<String>>;
  /// Write the line that explains why this guard is ending the call.
  fn report_deadline(&mut self, line: &str) -> io::Result<()>;
  /// Send SIGTERM to one process. A process that has already exited is not an error.
  fn term(&mut self, pid: i32) -> io::Result<()>;
  /// Write `cgroup.kill`, which ends every process in the call cgroup.
  fn kill_all(&mut self) -> io::Result<()>;
  /// Whether the call cgroup still holds a process.
  fn populated(&self) -> io::Result<bool>;
  /// Sleep for `duration`.
  fn sleep(&mut self, duration: Duration);
  /// The time since the guard started, for the deadline countdown.
  fn elapsed(&self) -> Duration;
  /// Remove the call cgroup directory.
  fn remove(&mut self) -> io::Result<()>;
}

/// Run the guard's sequence: poll the call cgroup until the deadline, then SIGTERM the call's processes, wait the
/// stop grace, `cgroup.kill` and remove the call cgroup. The cgroup starts empty — the command has not entered it
/// yet — so the wait ends early only after the cgroup has held a process and emptied again: the call is over, and
/// the guard removes the cgroup itself. A call cgroup already gone ends the guard at once.
pub fn run_guard<H: GuardHost>(
  host: &mut H,
  call_id: &str,
  session_id: Option<&str>,
  deadline: Duration,
  stop: Duration,
) -> io::Result<()> {
  let mut held = false;
  while host.elapsed() < deadline {
    if !host.cgroup_present() {
      return Ok(());
    }
    if host.populated()? {
      held = true;
    } else if held {
      return host.remove();
    }
    host.sleep(IDLE_POLL.min(deadline.saturating_sub(host.elapsed())));
  }
  if !host.cgroup_present() {
    return Ok(());
  }
  let pids = host.procs()?;
  if !pids.is_empty() {
    let process_lines = pids
      .iter()
      .map(|pid| host.command_line(*pid).map(|command_line| (*pid, command_line)))
      .collect::<io::Result<Vec<_>>>()?;
    host.report_deadline(&deadline_line(call_id, session_id, deadline, &process_lines))?;
  }
  for pid in pids {
    host.term(pid)?;
  }
  host.sleep(stop);
  host.kill_all()?;
  let mut polls = 0;
  while host.populated()? {
    if polls == EMPTY_POLL_LIMIT {
      return Err(io::Error::other("the call cgroup still holds processes after cgroup.kill"));
    }
    polls += 1;
    host.sleep(EMPTY_POLL);
  }
  host.remove()
}

fn deadline_line(
  call_id: &str,
  session_id: Option<&str>,
  deadline: Duration,
  processes: &[(i32, Option<String>)],
) -> String {
  let processes = processes
    .iter()
    .map(|(pid, command_line)| match command_line {
      Some(command_line) => format!("pid={pid} command={command_line:?}"),
      None => format!("pid={pid} command=<gone>"),
    })
    .collect::<Vec<_>>()
    .join(", ");
  format!(
    "foreground-guard: deadline reached call={call_id} session={} deadline={}s processes=[{processes}]",
    session_id.unwrap_or("none"),
    deadline.as_secs()
  )
}

/// Whether `error` says the cgroup is gone. A removed directory answers `NotFound`; a cgroup file whose cgroup is
/// removed between its open and its read or write answers `ENODEV`.
fn is_gone(error: &io::Error) -> bool {
  error.kind() == ErrorKind::NotFound || error.raw_os_error() == Some(Errno::ENODEV as i32)
}

/// The guard's effects on one call cgroup directory.
pub struct CgroupGuardHost {
  cgroup: PathBuf,
  started: Instant,
}

impl CgroupGuardHost {
  pub fn new(cgroup: &Path) -> Self {
    Self { cgroup: cgroup.to_path_buf(), started: Instant::now() }
  }

  fn file(&self, name: &str) -> PathBuf {
    self.cgroup.join(name)
  }
}

impl GuardHost for CgroupGuardHost {
  fn cgroup_present(&self) -> bool {
    self.cgroup.is_dir()
  }

  fn procs(&self) -> io::Result<Vec<i32>> {
    let text = match fs::read_to_string(self.file(PROCS_FILE_NAME)) {
      Ok(text) => text,
      // A call cgroup that is already gone lists no process.
      Err(error) if is_gone(&error) => return Ok(Vec::new()),
      Err(error) => return Err(error),
    };
    text
      .lines()
      .filter(|line| !line.is_empty())
      .map(|line| {
        line
          .parse::<i32>()
          .map_err(|error| io::Error::other(format!("cgroup.procs holds {line:?}: {error}")))
      })
      .collect()
  }

  fn command_line(&self, pid: i32) -> io::Result<Option<String>> {
    let directory = proc_identity::process_dir(pid.cast_unsigned());
    let bytes = match proc_identity::read_cmdline(&directory) {
      Ok(bytes) => bytes,
      Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
      Err(error) => {
        let path = directory.join(proc_identity::CMDLINE_FIELD);
        return Err(io::Error::other(format!("cannot read {}: {error}", path.display())));
      }
    };
    if bytes.is_empty() {
      return Ok(None);
    }
    let arguments = bytes
      .strip_suffix(&[0])
      .unwrap_or(&bytes)
      .split(|byte| *byte == 0)
      .map(|argument| String::from_utf8_lossy(argument).into_owned())
      .collect::<Vec<_>>();
    Ok(Some(arguments.join(" ")))
  }

  fn report_deadline(&mut self, line: &str) -> io::Result<()> {
    let mut stderr = io::stderr().lock();
    writeln!(stderr, "{line}")?;
    stderr.flush()
  }

  fn term(&mut self, pid: i32) -> io::Result<()> {
    match signal::kill(Pid::from_raw(pid), Signal::SIGTERM) {
      Ok(()) => Ok(()),
      // The process exited between the read of cgroup.procs and the signal: nothing is left to end.
      Err(Errno::ESRCH) => Ok(()),
      Err(error) => Err(io::Error::other(format!("SIGTERM to pid {pid} failed: {error}"))),
    }
  }

  fn kill_all(&mut self) -> io::Result<()> {
    match fs::write(self.file(KILL_FILE_NAME), "1") {
      Ok(()) => Ok(()),
      // A call cgroup that is already gone holds nothing to kill.
      Err(error) if is_gone(&error) => Ok(()),
      Err(error) => Err(error),
    }
  }

  fn populated(&self) -> io::Result<bool> {
    Ok(!self.procs()?.is_empty())
  }

  fn sleep(&mut self, duration: Duration) {
    thread::sleep(duration);
  }

  fn elapsed(&self) -> Duration {
    self.started.elapsed()
  }

  fn remove(&mut self) -> io::Result<()> {
    match fs::remove_dir(&self.cgroup) {
      Ok(()) => Ok(()),
      Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
      Err(error) => Err(error),
    }
  }
}

#[cfg(test)]
mod tests {
  use std::cell::Cell;

  use super::*;

  /// Records each effect in order. `occupied_for` is how many `populated` calls answer true before the cgroup
  /// reads empty; `polls_populated` is the number of polls that still see a process after `cgroup.kill`.
  #[derive(Debug, PartialEq, Eq)]
  enum Op {
    Sleep(u64),
    Term(i32),
    KillAll,
    Remove,
  }

  struct Recorder {
    present: bool,
    procs: Vec<i32>,
    occupied_for: u32,
    populated_calls: Cell<u32>,
    polls_populated: u32,
    killed: Cell<bool>,
    slept: Duration,
    ops: Vec<Op>,
    notices: Vec<String>,
    notice_term_counts: Vec<usize>,
  }

  impl Recorder {
    fn new(procs: Vec<i32>, occupied_for: u32, polls_populated: u32) -> Self {
      Self {
        present: true,
        procs,
        occupied_for,
        populated_calls: Cell::new(0),
        polls_populated,
        killed: Cell::new(false),
        slept: Duration::ZERO,
        ops: Vec::new(),
        notices: Vec::new(),
        notice_term_counts: Vec::new(),
      }
    }
  }

  impl GuardHost for Recorder {
    fn cgroup_present(&self) -> bool {
      self.present
    }

    fn procs(&self) -> io::Result<Vec<i32>> {
      Ok(self.procs.clone())
    }

    fn command_line(&self, pid: i32) -> io::Result<Option<String>> {
      Ok(match pid {
        11 => Some("bash -c ./run-width.sh".to_string()),
        12 => Some("charliebot-server --trial".to_string()),
        _ => None,
      })
    }

    fn report_deadline(&mut self, line: &str) -> io::Result<()> {
      self.notices.push(line.to_string());
      self.notice_term_counts.push(self.ops.iter().filter(|op| matches!(op, Op::Term(_))).count());
      Ok(())
    }

    fn term(&mut self, pid: i32) -> io::Result<()> {
      self.ops.push(Op::Term(pid));
      Ok(())
    }

    fn kill_all(&mut self) -> io::Result<()> {
      self.ops.push(Op::KillAll);
      self.killed.set(true);
      Ok(())
    }

    fn populated(&self) -> io::Result<bool> {
      if self.killed.get() {
        return Ok(self.polls_populated > 0);
      }
      let call = self.populated_calls.get();
      self.populated_calls.set(call + 1);
      Ok(call < self.occupied_for)
    }

    fn sleep(&mut self, duration: Duration) {
      self.slept += duration;
      if self.killed.get() && duration == EMPTY_POLL {
        self.polls_populated = self.polls_populated.saturating_sub(1);
      } else if duration >= Duration::from_secs(1) {
        self.ops.push(Op::Sleep(duration.as_secs()));
      }
    }

    fn elapsed(&self) -> Duration {
      self.slept
    }

    fn remove(&mut self) -> io::Result<()> {
      self.ops.push(Op::Remove);
      Ok(())
    }
  }

  #[test]
  fn the_guard_terms_waits_kills_then_removes_in_that_order() {
    let mut host = Recorder::new(vec![11, 12], u32::MAX, 0);
    run_guard(
      &mut host,
      "621454ff068c8756",
      Some("session-1"),
      Duration::from_secs(895),
      Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(host.ops, vec![Op::Term(11), Op::Term(12), Op::Sleep(5), Op::KillAll, Op::Remove]);
    assert!(host.slept >= Duration::from_secs(895));
  }

  #[test]
  fn a_deadline_records_all_processes_before_the_first_term() {
    let mut host = Recorder::new(vec![11, 12], u32::MAX, 0);
    run_guard(
      &mut host,
      "621454ff068c8756",
      Some("session-1"),
      Duration::from_secs(895),
      Duration::from_secs(5),
    )
    .unwrap();

    assert_eq!(
      host.notices,
      vec![
        "foreground-guard: deadline reached call=621454ff068c8756 session=session-1 deadline=895s \
         processes=[pid=11 command=\"bash -c ./run-width.sh\", pid=12 command=\"charliebot-server --trial\"]"
      ]
    );
    assert_eq!(host.notice_term_counts, vec![0]);
  }

  #[test]
  fn the_guard_waits_for_the_cgroup_to_empty_before_removing_it() {
    let mut host = Recorder::new(vec![11], u32::MAX, 3);
    run_guard(
      &mut host,
      "call-1",
      Some("session-1"),
      Duration::from_secs(15),
      Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(host.ops.last(), Some(&Op::Remove));
    assert_eq!(host.polls_populated, 0);
  }

  #[test]
  fn the_guard_stops_when_the_call_already_removed_its_cgroup() {
    let mut host = Recorder::new(vec![], 0, 0);
    host.present = false;
    run_guard(
      &mut host,
      "call-1",
      Some("session-1"),
      Duration::from_secs(15),
      Duration::from_secs(5),
    )
    .unwrap();
    assert!(host.ops.is_empty(), "the guard finds nothing to wait for or end");
    assert!(host.notices.is_empty());
    assert_eq!(host.slept, Duration::ZERO);
  }

  #[test]
  fn an_empty_cgroup_before_the_command_enters_keeps_the_guard() {
    let mut host = Recorder::new(vec![], 0, 0);
    run_guard(
      &mut host,
      "call-1",
      Some("session-1"),
      Duration::from_secs(15),
      Duration::from_secs(5),
    )
    .unwrap();
    // The cgroup never held a process, so the guard waits out the deadline and then finds it empty.
    assert_eq!(host.ops, vec![Op::Sleep(5), Op::KillAll, Op::Remove]);
    assert!(host.slept >= Duration::from_secs(15));
    assert!(host.notices.is_empty());
  }

  #[test]
  fn a_cgroup_that_held_a_process_and_emptied_ends_the_guard_early() {
    let mut host = Recorder::new(vec![], 3, 0);
    run_guard(
      &mut host,
      "call-1",
      Some("session-1"),
      Duration::from_secs(895),
      Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(host.ops, vec![Op::Remove]);
    assert!(host.slept < Duration::from_secs(895));
    assert!(host.notices.is_empty());
  }

  #[test]
  fn a_cgroup_that_never_empties_is_an_error_and_is_kept() {
    let mut host = Recorder::new(vec![11], u32::MAX, u32::MAX);
    let error = run_guard(
      &mut host,
      "call-1",
      Some("session-1"),
      Duration::from_secs(15),
      Duration::from_secs(5),
    )
    .unwrap_err();
    assert!(error.to_string().contains("after cgroup.kill"));
    assert!(!host.ops.contains(&Op::Remove));
  }

  #[test]
  fn the_cgroup_host_reads_pids_and_writes_cgroup_kill() {
    let dir = tempfile::tempdir().unwrap();
    let cgroup = dir.path().join("call-1");
    fs::create_dir(&cgroup).unwrap();
    fs::write(cgroup.join("cgroup.procs"), "41\n42\n").unwrap();
    fs::write(cgroup.join("cgroup.kill"), "").unwrap();
    let mut host = CgroupGuardHost::new(&cgroup);
    assert_eq!(host.procs().unwrap(), vec![41, 42]);
    assert!(host.populated().unwrap());
    host.kill_all().unwrap();
    assert_eq!(fs::read_to_string(cgroup.join("cgroup.kill")).unwrap(), "1");
  }

  #[test]
  fn a_removed_cgroup_is_empty_and_gone_to_its_host() {
    let mut host = CgroupGuardHost::new(Path::new("/nonexistent/charliebot-test-call"));
    assert_eq!(host.procs().unwrap(), Vec::<i32>::new());
    assert!(!host.populated().unwrap());
    host.kill_all().unwrap();
    host.remove().unwrap();
  }

  #[test]
  fn a_cgroup_removed_during_a_read_is_gone() {
    assert!(is_gone(&io::Error::from_raw_os_error(Errno::ENODEV as i32)));
    assert!(!is_gone(&io::Error::from_raw_os_error(Errno::EACCES as i32)));
  }

  #[test]
  fn an_exited_pid_is_not_an_error_to_terminate() {
    let mut host = CgroupGuardHost::new(Path::new("/nonexistent"));
    // A pid that cannot exist: the kernel's pid range stops well below i32::MAX.
    assert_eq!(host.command_line(i32::MAX).unwrap(), None);
    host.term(i32::MAX).unwrap();
  }
}
