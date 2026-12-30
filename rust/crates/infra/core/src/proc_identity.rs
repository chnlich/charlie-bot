//! Process identity reads shared by run stores and task-tree liveness checks, and the `/proc/<pid>/stat` text and its
//! fields that the readback and renderer process trees read for their state, parent and start time. The `cmdline` and
//! `environ` files of a process directory and its short command name (`comm`) are read here too: the process scans
//! match a command line or an environment entry, and the leftover report names each process. The links and files that
//! the open-path scans read (`cwd`, `root`, `exe`, the `fd` directory and `maps`) are read here as well. The process
//! root is listed here as well, by `list_process_dirs`, so each scan reads the same pid entries. The memory file
//! (`mem`) is opened here too, and the held-call readback reads through the handle that it gets. The error that such a
//! read gives once its process has ended is classified here as well (`is_process_gone`).

use std::fmt::{self, Display, Formatter};
use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::num::ParseIntError;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
#[cfg(feature = "test-hooks")]
use std::sync::Mutex;

use nix::sys::resource::{UsageWho, getrusage};
use procfs::process::Process;
use procfs::{CurrentSI, KernelStats};
use time::OffsetDateTime;

/// The record field holding a process instance's start tick, which tells a process from an earlier one that held the
/// same pid. A run record and a fence holder record carry it under this name.
pub const PID_START_FIELD: &str = "pid_start";

/// The state letters of a process that has ended: `Z`, a zombie that waits for its parent's reap, and `X`, a dead
/// process that the reap is removing (`x` on kernels 2.6.33 to 3.13). The shell checks of a pid build their `[...]`
/// pattern from this text too.
pub const ENDED_STATE_LETTERS: &str = "ZXx";

/// Whether a `/proc/<pid>/stat` state letter says that the process has ended.
pub fn is_ended_state(state: char) -> bool {
  ENDED_STATE_LETTERS.contains(state)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessStat {
  pub pid_start: String,
  pub state: String,
}

impl ProcessStat {
  /// Whether the process had ended when it was read ([`is_ended_state`]).
  pub fn has_ended(&self) -> bool {
    self.state.chars().next().is_some_and(is_ended_state)
  }
}

/// Field 22 (start tick) and field 3 (state) of `/proc/<pid>/stat`; `None` when the process cannot be read, whatever
/// the reason. A caller that reports the failure uses [`try_read_pid_stat`], which says what failed.
pub fn read_pid_stat(pid: u32) -> Option<ProcessStat> {
  let stat = Process::new(i32::try_from(pid).ok()?).ok()?.stat().ok()?;
  Some(ProcessStat { pid_start: stat.starttime.to_string(), state: stat.state.to_string() })
}

/// The text of `/proc/<pid>/stat`. A process that has ended has no entry, so the read fails with `NotFound`, or with
/// `ESRCH` when the entry goes away during the read; each caller decides what that absence means.
pub fn read_stat_text(pid: u32) -> io::Result<String> {
  fs::read_to_string(format!("/proc/{pid}/stat"))
}

/// The text of `/proc/<pid>/status`, which names the process and reports its memory and parent. A caller that reads its
/// own status passes `std::process::id()`, which names the same file as `/proc/self/status`.
pub fn read_status_text(pid: u32) -> io::Result<String> {
  fs::read_to_string(format!("/proc/{pid}/status"))
}

/// The file in a process's `/proc/<pid>` directory that holds its argument bytes.
pub const CMDLINE_FIELD: &str = "cmdline";

/// The `/proc/<pid>` directory of a process.
pub fn process_dir(pid: u32) -> PathBuf {
  PathBuf::from(format!("/proc/{pid}"))
}

/// The process root of this host: one directory per process, named by its pid.
pub const PROC_ROOT: &str = "/proc";

/// The `<pid>` directories of a process root, each as its pid and its path, in the order the root lists them. An entry
/// whose name is not all digits is left out. The root's read failure is the outer error, and an entry's read failure is
/// an item of the iterator, so each caller words its own message. `proc_root` is [`PROC_ROOT`] on this host; a test
/// passes a fake root.
pub fn list_process_dirs(
  proc_root: &Path,
) -> io::Result<impl Iterator<Item = io::Result<(u32, PathBuf)>>> {
  Ok(fs::read_dir(proc_root)?.filter_map(|entry| {
    let entry = match entry {
      Ok(entry) => entry,
      Err(error) => return Some(Err(error)),
    };
    let name = entry.file_name();
    let pid = name
      .to_str()
      .filter(|name| name.bytes().all(|byte| byte.is_ascii_digit()))?
      .parse::<u32>()
      .ok()?;
    Some(Ok((pid, entry.path())))
  }))
}

/// The argument bytes of a process, read from the `CMDLINE_FIELD` file in its `/proc/<pid>` directory. A process that
/// has ended has no file, so the read fails with `NotFound`, or with `ESRCH` when the file goes away during the read;
/// each caller decides what that absence means.
///
/// The bytes come from one `read` call, because the kernel looks up the process's memory again on each call. With two
/// calls, an `exec` between them joins the start of the old arguments to the rest of the new ones, or to nothing.
pub fn read_cmdline(process_dir: &Path) -> io::Result<Vec<u8>> {
  let file = File::open(process_dir.join(CMDLINE_FIELD))?;
  let mut bytes = vec![0; CMDLINE_BUFFER_BYTES];
  loop {
    let length = file.read_at(&mut bytes, 0)?;
    if length < bytes.len() {
      bytes.truncate(length);
      return Ok(bytes);
    }
    // The arguments may go on past a full buffer, so a larger one reads them again from the start.
    bytes.resize(bytes.len() * 2, 0);
  }
}

/// The first buffer of [`read_cmdline`]: one page, which holds the arguments of most processes.
const CMDLINE_BUFFER_BYTES: usize = 4096;

/// The environment block of a process, from `/proc/<pid>/environ`: its `NAME=value` entries, each ended by a NUL byte.
/// A process that has ended has no entry, so the read fails with `NotFound`; each caller decides what that absence
/// means.
pub fn read_environ(pid: u32) -> io::Result<Vec<u8>> {
  fs::read(format!("/proc/{pid}/environ"))
}

/// The executable link of a process.
pub fn read_process_executable(pid: u32) -> io::Result<PathBuf> {
  fs::read_link(format!("/proc/{pid}/exe"))
}

/// The memory file of a process, which the held-call readback opens to read a target's arguments. A process that has
/// ended has no entry, so the open fails with `NotFound`; the caller decides what that absence means.
pub fn open_memory(pid: u32) -> io::Result<File> {
  File::open(format!("/proc/{pid}/mem"))
}

/// The directory entry of a process directory that names its working directory, read with [`read_link_target`].
pub const CWD_LINK: &str = "cwd";

/// The directory entry of a process directory that names its root directory, read with [`read_link_target`].
pub const ROOT_LINK: &str = "root";

/// The directory entry of a process directory that names its executable, read with [`read_link_target`]. By pid,
/// [`read_process_executable`] reads the same link.
pub const EXE_LINK: &str = "exe";

/// The directory of a process directory that holds one symbolic link per open file descriptor, read with
/// [`read_fd_targets`].
pub const FD_DIR: &str = "fd";

/// The file of a process directory that lists its mapped memory regions, one per line with the pathname last, read
/// with [`read_maps`].
pub const MAPS_FILE: &str = "maps";

/// The target of one link of a process directory (`CWD_LINK`, `ROOT_LINK` or `EXE_LINK`), as the kernel reports it. A
/// target that the kernel has unlinked keeps its ` (deleted)` marker. A process that has ended has no link, so the read
/// fails with `NotFound`, or with `ESRCH` when the link goes away during the read; each caller decides what that
/// absence means.
pub fn read_link_target(process_dir: &Path, link: &str) -> io::Result<PathBuf> {
  fs::read_link(process_dir.join(link))
}

/// The target of each open file descriptor of a process, in the order of the descriptor's name. The outer error is the
/// failure to list `FD_DIR` or to read one of its entries, and each item's error is the failure to read that
/// descriptor's link. A listing that fails because the process has ended reports `NotFound` or `ESRCH`, as
/// [`read_link_target`] does.
pub fn read_fd_targets(process_dir: &Path) -> io::Result<Vec<io::Result<PathBuf>>> {
  let mut entries = fs::read_dir(process_dir.join(FD_DIR))?.collect::<io::Result<Vec<_>>>()?;
  entries.sort_by_key(|entry| entry.file_name());
  Ok(entries.iter().map(|entry| fs::read_link(entry.path())).collect())
}

/// The bytes of a process's [`MAPS_FILE`]. A process that has ended has no file, so the read fails with `NotFound`, or
/// with `ESRCH` when the file goes away during the read.
pub fn read_maps(process_dir: &Path) -> io::Result<Vec<u8>> {
  fs::read(process_dir.join(MAPS_FILE))
}

/// The file of a process directory that holds its short command name.
pub const COMM_FILE: &str = "comm";

/// The short command name of a process directory: the raw bytes of its [`COMM_FILE`], with the trailing newline. A
/// process that has ended has no file, so the read fails with `NotFound`, or with `ESRCH` when the file goes away during
/// the read; each caller decides what that absence means.
pub fn read_comm(process_dir: &Path) -> io::Result<Vec<u8>> {
  fs::read(process_dir.join(COMM_FILE))
}

/// The uid that owns a process directory. The kernel gives the directory the uid of the process.
pub fn process_dir_uid(process_dir: &Path) -> io::Result<u32> {
  Ok(fs::metadata(process_dir)?.uid())
}

/// The short command name of a process, from `/proc/<pid>/comm`, with its trailing newline. A process that has ended
/// has no entry, so the read fails with `NotFound`; the caller decides what that absence means.
pub fn read_command_name(pid: u32) -> io::Result<String> {
  fs::read_to_string(format!("/proc/{pid}/comm"))
}

/// The fields of a stat text that follow the command name, or `None` when the text has no `)`. The command name sits
/// in parentheses and may hold spaces, so the fields start after its last `)`: the state, then the parent pid, then
/// the process group, in the kernel's order.
fn stat_fields_after_command(stat: &str) -> Option<&str> {
  stat.rsplit_once(')').map(|(_, fields)| fields)
}

/// The fields of a `/proc/<pid>/stat` text that the process-tree readers use. The numbers are the field numbers that
/// `proc(5)` gives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StatFields {
  /// Field 3: the state letter, such as `R`, `S` or `Z`.
  pub state: char,
  /// Field 4: the parent pid.
  pub parent_pid: u32,
  /// Field 9: whether the task carries the kernel's `PF_KTHREAD` flag. A kernel thread has no environment.
  pub kernel_thread: bool,
  /// Field 22: the start tick, which tells a process from an earlier one that held the same pid.
  pub start_tick: u64,
}

impl StatFields {
  /// Whether the process had ended when it was read ([`is_ended_state`]).
  pub fn has_ended(&self) -> bool {
    is_ended_state(self.state)
  }
}

/// The kernel's task flag for a kernel thread, `PF_KTHREAD` in `include/linux/sched.h`.
const PF_KTHREAD: u64 = 0x0020_0000;

/// Why a stat text does not give its [`StatFields`]. Each message completes a sentence that names the stat file.
#[derive(Debug)]
pub enum StatFieldError {
  NoCommandDelimiter,
  MissingState,
  MissingParentPid,
  InvalidParentPid(ParseIntError),
  MissingFlags,
  InvalidFlags(ParseIntError),
  MissingStartTick,
  InvalidStartTick(ParseIntError),
}

impl Display for StatFieldError {
  fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
    match self {
      StatFieldError::NoCommandDelimiter => {
        write!(f, "has no command name: no closing parenthesis follows it")
      }
      StatFieldError::MissingState => write!(f, "has no process state"),
      StatFieldError::MissingParentPid => write!(f, "has no parent pid"),
      StatFieldError::InvalidParentPid(error) => write!(f, "has an invalid parent pid: {error}"),
      StatFieldError::MissingFlags => write!(f, "has no process flags"),
      StatFieldError::InvalidFlags(error) => write!(f, "has invalid process flags: {error}"),
      StatFieldError::MissingStartTick => write!(f, "has no process start time"),
      StatFieldError::InvalidStartTick(error) => {
        write!(f, "has an invalid process start time: {error}")
      }
    }
  }
}

/// The [`StatFields`] of a `/proc/<pid>/stat` text. Every field the struct names must be present and parse, because the
/// kernel writes each one on every line.
pub fn parse_stat_fields(stat: &str) -> Result<StatFields, StatFieldError> {
  let fields: Vec<&str> = stat_fields_after_command(stat)
    .ok_or(StatFieldError::NoCommandDelimiter)?
    .split_whitespace()
    .collect();
  let state =
    fields.first().and_then(|field| field.chars().next()).ok_or(StatFieldError::MissingState)?;
  let parent_pid: u32 = fields
    .get(1)
    .ok_or(StatFieldError::MissingParentPid)?
    .parse()
    .map_err(StatFieldError::InvalidParentPid)?;
  let flags: u64 = fields
    .get(6)
    .ok_or(StatFieldError::MissingFlags)?
    .parse()
    .map_err(StatFieldError::InvalidFlags)?;
  let start_tick: u64 = fields
    .get(19)
    .ok_or(StatFieldError::MissingStartTick)?
    .parse()
    .map_err(StatFieldError::InvalidStartTick)?;
  Ok(StatFields { state, parent_pid, kernel_thread: flags & PF_KTHREAD != 0, start_tick })
}

/// Why [`try_read_pid_stat`] gives no [`ProcessStat`]. Each message names the stat file and the part that failed.
#[derive(Debug)]
pub enum PidStatError {
  /// The file cannot be read: the process has ended, or the read failed.
  Unreadable(io::Error),
  /// The text lacks a field that the identity needs.
  Malformed(StatFieldError),
}

impl Display for PidStatError {
  fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
    match self {
      PidStatError::Unreadable(error) => write!(f, "the stat file cannot be read: {error}"),
      PidStatError::Malformed(error) => write!(f, "the stat file {error}"),
    }
  }
}

impl std::error::Error for PidStatError {}

/// The [`ProcessStat`] of `/proc/<pid>/stat`, or the reason it gives none. The fields are those that [`read_pid_stat`]
/// gives, read through [`read_stat_text`] and [`parse_stat_fields`].
pub fn try_read_pid_stat(pid: u32) -> Result<ProcessStat, PidStatError> {
  let text = read_stat_text(pid).map_err(PidStatError::Unreadable)?;
  let fields = parse_stat_fields(&text).map_err(PidStatError::Malformed)?;
  Ok(ProcessStat { pid_start: fields.start_tick.to_string(), state: fields.state.to_string() })
}

/// Whether an I/O error from a read of a process's `/proc` entry, or from `pidfd_open` on its pid, says that the process
/// has ended: the entry is missing (`NotFound`), or the kernel answers `ESRCH`. Every other error is a failure.
pub fn is_process_gone(error: &io::Error) -> bool {
  error.kind() == ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
}

// Test hook (`test-hooks` feature, dev-dependency only): an installed boot time answers every read, so a test of a
// run's boot interval does not depend on the uptime of its host. Production builds read `/proc/stat`.
#[cfg(feature = "test-hooks")]
static HOST_BOOT_TIME_OVERRIDE: Mutex<Option<OffsetDateTime>> = Mutex::new(None);

/// Installs the boot time `read_host_boot_time` answers until `clear_host_boot_time_override` runs.
#[cfg(feature = "test-hooks")]
pub fn set_host_boot_time_override(boot: OffsetDateTime) {
  *HOST_BOOT_TIME_OVERRIDE.lock().expect("host boot time override is not poisoned") = Some(boot);
}

/// Restores the `/proc/stat` read of `read_host_boot_time`.
#[cfg(feature = "test-hooks")]
pub fn clear_host_boot_time_override() {
  *HOST_BOOT_TIME_OVERRIDE.lock().expect("host boot time override is not poisoned") = None;
}

/// The host boot time from `/proc/stat`'s `btime` line.
pub fn read_host_boot_time() -> io::Result<OffsetDateTime> {
  #[cfg(feature = "test-hooks")]
  if let Some(boot) =
    *HOST_BOOT_TIME_OVERRIDE.lock().expect("host boot time override is not poisoned")
  {
    return Ok(boot);
  }
  let seconds = i64::try_from(KernelStats::current().map_err(io::Error::other)?.btime)
    .map_err(|error| io::Error::new(ErrorKind::InvalidData, error))?;
  OffsetDateTime::from_unix_timestamp(seconds)
    .map_err(|error| io::Error::new(ErrorKind::InvalidData, error))
}

/// This process's storage reads from `/proc/self/io`: the bytes fetched from the storage layer (`read_bytes`)
/// and the read syscalls (`syscr`). `None` when the kernel does not expose the file.
pub fn read_self_storage_reads() -> Option<(u64, u64)> {
  let io = Process::myself().ok()?.io().ok()?;
  Some((io.read_bytes, io.syscr))
}

/// Linux reports the process's own storage reads in 512-byte blocks. RUSAGE_SELF includes
/// exited threads and excludes reaped children in the same sample.
pub fn read_self_own_storage_bytes() -> Option<u64> {
  let usage = getrusage(UsageWho::RUSAGE_SELF).ok()?;
  u64::try_from(usage.block_reads()).ok()?.checked_mul(512)
}

/// Whether `pid` still names the process instance that started at tick `pid_start` and has not ended. A reused pid
/// carries another start tick, and an ended process runs nothing, so neither counts.
pub fn is_same_process(pid: u32, pid_start: &str) -> bool {
  read_pid_stat(pid).is_some_and(|stat| stat.pid_start == pid_start && !stat.has_ended())
}

/// Whether the recorded process id, start tick, a state that is not ended, and current boot interval match a live process.
pub fn is_run_alive(
  pid: Option<u32>,
  pid_start: Option<&str>,
  started_at: Option<OffsetDateTime>,
  host_boot_time: OffsetDateTime,
) -> bool {
  let (Some(pid), Some(pid_start), Some(started_at)) = (pid, pid_start, started_at) else {
    return false;
  };
  is_same_process(pid, pid_start) && started_at > host_boot_time
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::process::Command;
  use std::thread;
  use std::time::{Duration, Instant};

  use tempfile::TempDir;

  use super::*;

  #[test]
  fn parses_the_fields_after_a_command_name_that_holds_spaces_and_parentheses() {
    // The fields after `(chrome (renderer) x)`: state `S`, parent pid 4321, and start tick 98765 at field 22.
    let stat =
      "1234 (chrome (renderer) x) S 4321 1234 1234 0 -1 4194560 1 2 3 4 5 6 7 8 9 10 11 12 98765 0";
    let fields = parse_stat_fields(stat).unwrap();
    assert_eq!(
      fields,
      StatFields { state: 'S', parent_pid: 4321, kernel_thread: false, start_tick: 98765 }
    );
  }

  #[test]
  fn reads_the_kernel_thread_flag_of_a_kernel_thread_line() {
    // The line of kthreadd, pid 2, as the kernel writes it: field 9 holds flags 2129984, which include PF_KTHREAD.
    let stat = "2 (kthreadd) S 0 0 0 0 -1 2129984 0 0 0 0 0 161 0 0 20 0 1 0 29 0 0 18446744073709551615 \
                0 0 0 0 0 0 0 2147483647 0 0 0 0 0 3 0 0 0 0 0 0 0 0 0 0 0 0 0";
    let fields = parse_stat_fields(stat).unwrap();
    assert_eq!(
      fields,
      StatFields { state: 'S', parent_pid: 0, kernel_thread: true, start_tick: 29 }
    );
  }

  #[test]
  fn only_zombie_and_dead_states_are_ended() {
    for state in ['Z', 'X', 'x'] {
      assert!(is_ended_state(state), "{state}");
    }
    for state in ['R', 'S', 'D', 'T', 't', 'I'] {
      assert!(!is_ended_state(state), "{state}");
    }
  }

  #[test]
  fn a_process_root_lists_only_its_pid_entries() {
    let root = TempDir::new().unwrap();
    for name in ["1", "42", "self", "sys", "4x", "+7"] {
      fs::create_dir(root.path().join(name)).unwrap();
    }
    let mut pids: Vec<u32> =
      list_process_dirs(root.path()).unwrap().map(|entry| entry.unwrap().0).collect();
    pids.sort_unstable();
    assert_eq!(pids, [1, 42]);
  }

  #[test]
  fn a_command_line_of_any_length_reads_whole() {
    let process = TempDir::new().unwrap();
    let page = CMDLINE_BUFFER_BYTES;
    for length in [0, 1, page - 1, page, page + 1, 2 * page, 5 * page + 7] {
      let written: Vec<u8> = (0..=u8::MAX).cycle().take(length).collect();
      fs::write(process.path().join(CMDLINE_FIELD), &written).unwrap();
      assert!(read_cmdline(process.path()).unwrap() == written, "{length} bytes");
    }
  }

  #[test]
  fn status_text_names_the_process_it_was_asked_for() {
    let pid = std::process::id();
    let status = read_status_text(pid).expect("the test process has a proc status");
    let named = status
      .lines()
      .find_map(|line| line.strip_prefix("Pid:"))
      .expect("a status file has a Pid line");
    assert_eq!(named.trim(), pid.to_string());
  }

  #[ignore = "integration"]
  #[test]
  fn reads_the_current_process_start_tick() {
    let stat = read_pid_stat(std::process::id()).expect("the test process has a proc stat");
    assert!(!stat.pid_start.is_empty());
    assert!(!stat.state.is_empty());
    // The state can change between the two reads, so only the start tick, which a process keeps, is compared.
    let checked = try_read_pid_stat(std::process::id()).expect("the test process has a stat text");
    assert_eq!(checked.pid_start, stat.pid_start);
  }

  #[ignore = "integration"]
  #[test]
  fn pid_stat_fields_match_the_proc_file_text() {
    let mut child = Command::new("sleep").arg("30").spawn().unwrap();
    let pid = child.id();
    let deadline = Instant::now() + Duration::from_secs(1);
    let comparison = (|| -> Result<_, String> {
      loop {
        let text =
          fs::read_to_string(format!("/proc/{pid}/stat")).map_err(|error| error.to_string())?;
        let fields: Vec<&str> = text
          .rsplit_once(')')
          .ok_or("proc stat has no command delimiter")?
          .1
          .split_whitespace()
          .collect();
        if fields.first() == Some(&"S") {
          let stat = read_pid_stat(pid).ok_or("procfs did not read the sleeping child")?;
          return Ok((fields[19].to_owned(), fields[0].to_owned(), stat));
        }
        if Instant::now() >= deadline {
          return Err("sleep child did not enter the sleeping state".to_owned());
        }
        thread::sleep(Duration::from_millis(1));
      }
    })();
    child.kill().unwrap();
    child.wait().unwrap();
    let (pid_start, state, stat) = comparison.unwrap();
    assert_eq!(stat.pid_start, pid_start);
    assert_eq!(stat.state, state);
  }

  #[ignore = "integration"]
  #[test]
  fn a_missing_pid_has_no_stat() {
    assert!(read_pid_stat(u32::MAX).is_none());
    assert!(matches!(try_read_pid_stat(u32::MAX), Err(PidStatError::Unreadable(_))));
  }

  #[ignore = "integration"]
  #[test]
  fn boot_time_is_the_btime_line_of_proc_stat() {
    let text = fs::read_to_string("/proc/stat").unwrap();
    let btime: i64 =
      text.lines().find_map(|line| line.strip_prefix("btime ")).unwrap().parse().unwrap();
    assert_eq!(read_host_boot_time().unwrap().unix_timestamp(), btime);
  }

  #[ignore = "integration"]
  #[test]
  fn a_missing_identity_is_not_alive() {
    let boot = read_host_boot_time().unwrap();
    assert!(!is_run_alive(None, Some("1"), Some(boot), boot));
  }

  #[test]
  fn a_read_error_says_a_process_is_gone_only_for_a_missing_entry_or_esrch() {
    assert!(
      is_process_gone(&io::Error::from_raw_os_error(libc::ESRCH)),
      "ESRCH means the process exited"
    );
    assert!(
      is_process_gone(&io::Error::from(ErrorKind::NotFound)),
      "a missing entry means the process was reaped"
    );
    assert!(
      is_process_gone(&io::Error::from_raw_os_error(libc::ENOENT)),
      "ENOENT is a missing entry"
    );
    assert!(
      !is_process_gone(&io::Error::from_raw_os_error(libc::EACCES)),
      "a denied read is a failure"
    );
    assert!(
      !is_process_gone(&io::Error::from_raw_os_error(libc::EIO)),
      "an I/O error is a failure"
    );
    assert!(
      !is_process_gone(&io::Error::from(ErrorKind::PermissionDenied)),
      "a permission error is a failure"
    );
  }
}
