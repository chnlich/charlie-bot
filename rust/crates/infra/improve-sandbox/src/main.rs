//! The sandbox that runs one improve round's command under a Landlock boundary that limits writes and signals.
//!
//! Usage: `improve-sandbox <direction> --round-cgroup <directory> -- <command> [args...]`
//!
//! The write rules limit writes only: every read stays open. `direction_paths` lists the directories that accept a
//! write. Every other path is denied. The live CharlieBot home, the runtime clone and the host worker's trees
//! therefore stay out of reach. `DEVICE_PATHS` takes a rule for each device that tools write to.
//!
//! The signal scope (`LANDLOCK_SCOPE_SIGNAL`) confines signals to the round's domain. A process of the round can
//! signal only the processes that the round started, so a `kill`, `pkill` or `killall` at another worker's process
//! fails with EPERM. Every process the round starts inherits the domain, so the round still stops what it started.
//!
//! The program creates each missing directory that the boundary owns, because the rules bind to objects that exist when
//! it starts. Two paths it never creates. The round's clone: the round's protocol makes the clone and checks its
//! identity before the round, so a direction without a clone stops the program before it creates a directory or runs a
//! command. The round's cgroup, which `--round-cgroup` names: the runner makes it before the boundary starts, and the
//! program refuses a call without it, so the guarded commands of the round always have their cgroup. The boundary allows
//! writes in that one directory and in nothing above it. It stops with an error when the kernel cannot enforce Landlock
//! ABI 6, since an unguarded round could write anywhere on the host or signal any process of the host. On success it
//! replaces itself with the command, so the command's exit code is the program's exit code.

use std::collections::BTreeSet;
use std::ffi::{CString, OsStr, OsString};
use std::fs;
use std::io;
use std::iter;
use std::mem;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use charliebot_improve_sandbox::{direction_paths, round_cgroup};

/// The Landlock system call numbers. The kernel assigns the same numbers on every Linux architecture.
const SYS_LANDLOCK_CREATE_RULESET: libc::c_long = 444;
const SYS_LANDLOCK_ADD_RULE: libc::c_long = 445;
const SYS_LANDLOCK_RESTRICT_SELF: libc::c_long = 446;
const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1;
const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;
/// The ABI that adds signal scoping. ABI 3 added the truncate right that the write rules depend on, and ABI 6 keeps it.
const REQUIRED_ABI: i64 = 6;

/// Filesystem access rights from `linux/landlock.h`: bit 1 is write, bit 14 is truncate.
const ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
const ACCESS_FS_TRUNCATE: u64 = 1 << 14;
/// The scope from `linux/landlock.h` (ABI 6): bit 1 stops a process from signalling a process outside its domain.
const SCOPE_SIGNAL: u64 = 1 << 1;
/// Every write right: bit 1 and bits 4 to 14 (write, remove and create of each object type, refer, truncate).
/// Bit 0 (execute) and bits 2 and 3 (read) stay out, so reads are never restricted.
const WRITE_ACCESS: u64 = 0x7FF2;
/// The rights that a rule on a regular file can carry. A directory-only right has no meaning there.
const FILE_ACCESS: u64 = ACCESS_FS_WRITE_FILE | ACCESS_FS_TRUNCATE;

const USAGE: &str =
  "usage: improve-sandbox <direction> --round-cgroup <directory> -- <command> [args...]";

/// The device paths that tools write to. A missing one stops the program: a rule on a path that does not exist
/// would turn every later write to it into a denial.
const DEVICE_PATHS: [&str; 9] = [
  "/dev/null",
  "/dev/zero",
  "/dev/full",
  "/dev/random",
  "/dev/urandom",
  "/dev/tty",
  "/dev/ptmx",
  "/dev/pts",
  "/dev/shm",
];

/// `struct landlock_ruleset_attr`: the filesystem rights the ruleset handles, the network rights it handles (none),
/// and the scopes it restricts.
#[repr(C)]
struct RulesetAttr {
  handled_access_fs: u64,
  handled_access_net: u64,
  scoped: u64,
}

/// `struct landlock_path_beneath_attr`. The kernel declares it packed, so the fd sits right after the rights.
#[repr(C, packed)]
struct PathBeneathAttr {
  allowed_access: u64,
  parent_fd: i32,
}

/// The conversion of a negative system call result into the error of the last OS call, named by the operation.
fn check(ret: i64, what: &str) -> Result<i64> {
  if ret < 0 {
    return Err(io::Error::last_os_error()).with_context(|| what.to_string());
  }
  Ok(ret)
}

/// A direction name is a lowercase word with digits and underscores, so it names one directory per round.
fn is_direction(name: &str) -> bool {
  let mut chars = name.chars();
  matches!(chars.next(), Some('a'..='z'))
    && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// The direction, the round cgroup and the command after `--`. The command must name a program. Every call names its round
/// cgroup, so a call without one is refused before the boundary starts.
fn parse_argv(args: &[OsString]) -> Result<(&str, &OsStr, &[OsString])> {
  let [direction, flag, cgroup, separator, command @ ..] = args else {
    bail!(USAGE);
  };
  if flag.as_bytes() != b"--round-cgroup" || separator.as_bytes() != b"--" || command.is_empty() {
    bail!(USAGE);
  }
  let direction = direction.to_str().context(USAGE)?;
  if !is_direction(direction) {
    bail!("not an improve direction: {direction:?}");
  }
  Ok((direction, cgroup.as_os_str(), command))
}

/// The round's clone must already be a directory. The round's protocol makes it and checks its identity before the
/// round starts, so a missing clone stops the program here, before any directory or command is made.
fn require_clone(clone: &Path) -> Result<()> {
  if !clone.is_dir() {
    bail!("the direction clone is missing or not a directory: {}", clone.display());
  }
  Ok(())
}

/// The creation of each missing boundary-owned directory, after checking that every device path exists.
fn create_writable_directories(paths: &[PathBuf]) -> Result<()> {
  for device in DEVICE_PATHS {
    if !Path::new(device).exists() {
      bail!("device path {device} does not exist");
    }
  }
  for path in paths {
    // `lexists`: a dangling symlink counts as present, so the directory is not created over it.
    if !path.exists() && !path.is_symlink() {
      fs::create_dir_all(path).with_context(|| format!("cannot create {}", path.display()))?;
    }
  }
  Ok(())
}

/// The Landlock ABI version of this kernel. A kernel without Landlock stops the program.
fn landlock_abi() -> Result<i64> {
  // SAFETY: a null attribute with size 0 and the version flag only asks the kernel for its ABI version.
  let ret = unsafe {
    libc::syscall(
      SYS_LANDLOCK_CREATE_RULESET,
      std::ptr::null::<libc::c_void>(),
      0usize,
      LANDLOCK_CREATE_RULESET_VERSION,
    )
  };
  check(ret as i64, "this kernel cannot enforce Landlock; the round would run unguarded")
}

fn open_path(path: &Path) -> Result<OwnedFd> {
  let c_path = CString::new(path.as_os_str().as_bytes())
    .with_context(|| format!("a path holds a NUL byte: {}", path.display()))?;
  // SAFETY: c_path is NUL-terminated and lives across the call.
  let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
  check(fd as i64, &format!("open {}", path.display()))?;
  // SAFETY: a non-negative open result is a new descriptor that nothing else owns.
  Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
}

/// The restriction of this process's writes to `write_allowed`, with reads left open, and of its signals to its own
/// domain. The return value is the ABI version.
fn restrict(write_allowed: &BTreeSet<PathBuf>) -> Result<i64> {
  let abi = landlock_abi()?;
  if abi < REQUIRED_ABI {
    bail!(
      "Landlock ABI {abi} cannot scope signals, so a round could signal other workers' processes; ABI {REQUIRED_ABI} \
       is required"
    );
  }
  let attr =
    RulesetAttr { handled_access_fs: WRITE_ACCESS, handled_access_net: 0, scoped: SCOPE_SIGNAL };
  // SAFETY: attr is a live struct of the size passed, and the kernel only reads it.
  let ruleset_fd = unsafe {
    libc::syscall(
      SYS_LANDLOCK_CREATE_RULESET,
      &attr as *const RulesetAttr,
      mem::size_of::<RulesetAttr>(),
      0u32,
    )
  };
  check(ruleset_fd as i64, "landlock_create_ruleset")?;
  // SAFETY: a non-negative create result is a new descriptor that nothing else owns.
  let ruleset = unsafe { OwnedFd::from_raw_fd(ruleset_fd as RawFd) };

  for path in write_allowed {
    let access = if path.is_dir() { WRITE_ACCESS } else { WRITE_ACCESS & FILE_ACCESS };
    let parent = open_path(path)?;
    let rule = PathBeneathAttr { allowed_access: access, parent_fd: parent.as_raw_fd() };
    // SAFETY: rule is a live packed struct of the size the kernel expects, and the kernel only reads it.
    let ret = unsafe {
      libc::syscall(
        SYS_LANDLOCK_ADD_RULE,
        ruleset.as_raw_fd(),
        LANDLOCK_RULE_PATH_BENEATH,
        &rule as *const PathBeneathAttr,
        0u32,
      )
    };
    check(ret as i64, &format!("landlock_add_rule {}", path.display()))?;
  }

  // SAFETY: PR_SET_NO_NEW_PRIVS with these arguments reads and writes no memory.
  let ret = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
  check(ret as i64, "prctl NO_NEW_PRIVS")?;
  // SAFETY: the ruleset descriptor is open and owned by this process.
  let ret = unsafe { libc::syscall(SYS_LANDLOCK_RESTRICT_SELF, ruleset.as_raw_fd(), 0u32) };
  check(ret as i64, "landlock_restrict_self")?;
  Ok(abi)
}

fn main() -> Result<()> {
  let args: Vec<OsString> = std::env::args_os().skip(1).collect();
  let (direction, cgroup, command) = parse_argv(&args)?;
  let home = std::env::home_dir().context("the home directory is unknown")?;
  let paths = direction_paths(&home, direction);
  require_clone(&paths.clone)?;
  let round_cgroup = round_cgroup(cgroup)?;
  create_writable_directories(&paths.owned)?;

  let mut write_allowed = BTreeSet::new();
  let writable = iter::once(&paths.clone)
    .chain(&paths.owned)
    .chain(iter::once(&round_cgroup))
    .map(PathBuf::as_path);
  let allowed_paths = writable.chain(DEVICE_PATHS.iter().map(Path::new));
  for path in allowed_paths {
    write_allowed.insert(
      fs::canonicalize(path).with_context(|| format!("cannot resolve {}", path.display()))?,
    );
  }
  let abi = restrict(&write_allowed)?;
  eprintln!(
    "improve boundary: Landlock ABI {abi} with writes and signals scoped, {} writable paths, {direction}",
    write_allowed.len()
  );

  let error = Command::new(&command[0]).args(&command[1..]).exec();
  Err(error).with_context(|| format!("cannot start {}", command[0].to_string_lossy()))
}
