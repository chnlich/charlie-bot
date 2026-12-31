//! The Landlock domain that git runs in: the calling thread gives up every file right but those listed here, and TCP,
//! and gets none of them back across `execve`. A kernel without Landlock ABI 3 (truncation control) is refused.

#![allow(unsafe_code)]

use std::ffi::{CString, c_void};
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

const EXECUTE: u64 = 1;
const WRITE_FILE: u64 = 1 << 1;
const READ_FILE: u64 = 1 << 2;
const READ_DIR: u64 = 1 << 3;
/// Every file right of ABI 3: the four above, the removals and creations, `REFER` and `TRUNCATE`.
const HANDLED_FS: u64 = (1 << 15) - 1;
/// TCP bind and connect, from ABI 4.
const HANDLED_NET: u64 = 0b11;
const RULE_PATH_BENEATH: u32 = 1;
const CREATE_RULESET_VERSION: u32 = 1;
/// Where git, its libraries and the system configuration live.
const SYSTEM_READ: [&str; 4] = ["/usr", "/lib", "/lib64", "/etc"];
/// The program loaders of the architectures CharlieBot runs on: `execve` of a binary needs the right on its loader.
const LOADERS: [&str; 2] = ["/lib64/ld-linux-x86-64.so.2", "/lib/ld-linux-aarch64.so.1"];

#[repr(C)]
struct RulesetAttr {
  handled_access_fs: u64,
  handled_access_net: u64,
}

#[repr(C, packed)]
struct PathBeneathAttr {
  allowed_access: u64,
  parent_fd: i32,
}

/// Whether the file at `path` is an ELF binary.
pub(super) fn is_elf(path: &Path) -> bool {
  let mut head = [0_u8; 4];
  File::open(path).and_then(|mut file| file.read_exact(&mut head)).is_ok() && head == *b"\x7fELF"
}

pub(super) fn restrict(git: &Path, read_roots: &[PathBuf]) -> io::Result<()> {
  // SAFETY: a null attribute with the version flag only returns the ABI number.
  let abi = unsafe {
    libc::syscall(libc::SYS_landlock_create_ruleset, 0_usize, 0_usize, CREATE_RULESET_VERSION)
  };
  if abi < 3 {
    return Err(io::Error::other(format!(
      "this kernel offers Landlock ABI {abi}, and 3 is needed"
    )));
  }
  let attr = RulesetAttr { handled_access_fs: HANDLED_FS, handled_access_net: HANDLED_NET };
  let size = if abi >= 4 { size_of::<RulesetAttr>() } else { size_of::<u64>() };
  // SAFETY: `attr` lives across the call and `size` is at most its size.
  let ruleset = check(unsafe {
    libc::syscall(
      libc::SYS_landlock_create_ruleset,
      std::ptr::from_ref(&attr).cast::<c_void>(),
      size,
      0_u32,
    )
  })?;

  for root in read_roots {
    allow(ruleset, root, READ_FILE | READ_DIR)?;
  }
  for root in SYSTEM_READ.iter().map(Path::new).filter(|path| path.exists()) {
    allow(ruleset, root, READ_FILE | READ_DIR)?;
  }
  allow(ruleset, Path::new("/dev/null"), READ_FILE | WRITE_FILE)?;
  allow(ruleset, git, EXECUTE | READ_FILE)?;
  for loader in LOADERS.iter().map(Path::new).filter(|path| path.exists()) {
    allow(ruleset, loader, EXECUTE | READ_FILE)?;
  }

  // SAFETY: both calls take plain integers and change only the calling thread's privileges.
  unsafe {
    check(libc::c_long::from(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0)))?;
    check(libc::syscall(libc::SYS_landlock_restrict_self, ruleset, 0_u32))?;
  }
  Ok(())
}

fn allow(ruleset: libc::c_long, path: &Path, access: u64) -> io::Result<()> {
  let name = CString::new(path.as_os_str().as_bytes())?;
  // SAFETY: `name` is a NUL-terminated string that lives across the call.
  let fd = unsafe { libc::open(name.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
  check(libc::c_long::from(fd))?;
  // A file takes no directory right.
  let access = if path.is_dir() { access } else { access & !READ_DIR };
  let rule = PathBeneathAttr { allowed_access: access, parent_fd: fd };
  // SAFETY: `rule` lives across the call, and `fd` is open until the close below.
  let added = unsafe {
    let result = libc::syscall(
      libc::SYS_landlock_add_rule,
      ruleset,
      RULE_PATH_BENEATH,
      std::ptr::from_ref(&rule).cast::<c_void>(),
      0_u32,
    );
    let added = check(result);
    libc::close(fd);
    added
  };
  added.map(|_| ())
}

fn check(result: libc::c_long) -> io::Result<libc::c_long> {
  if result < 0 { Err(io::Error::last_os_error()) } else { Ok(result) }
}
