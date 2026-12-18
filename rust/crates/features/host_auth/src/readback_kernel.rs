//! The kernel interfaces of the readback sandbox: a Landlock domain that refuses every TCP bind except one to port
//! 0, a seccomp filter that holds `execve`, `execveat` and `bind` for a user-space judge, and the reads and answers
//! that judge makes.
//!
//! The supervisor installs the Landlock domain and the filter on one thread, so only the processes that thread starts
//! carry them. Each call here is a raw syscall or ioctl, or a read of a file the caller owns. The unsafe blocks name what
//! each one relies on.

use std::fmt::Display;
use std::fs::File;
use std::io::{self, ErrorKind};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::FileExt;
use std::path::PathBuf;

use charliebot_core::proc_identity;

/// The Landlock ABI that restricts TCP bind. ABI 4 added the network rules.
pub const LANDLOCK_NET_ABI: i64 = 4;

const SYS_LANDLOCK_CREATE_RULESET: libc::c_long = 444;
const SYS_LANDLOCK_ADD_RULE: libc::c_long = 445;
const SYS_LANDLOCK_RESTRICT_SELF: libc::c_long = 446;
const SYS_PIDFD_OPEN: libc::c_long = 434;
const SYS_PIDFD_GETFD: libc::c_long = 438;
const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1;
const LANDLOCK_RULE_NET_PORT: u32 = 2;
const LANDLOCK_ACCESS_NET_BIND_TCP: u64 = 1;

/// The port a bind to port 0 names. The kernel picks an ephemeral port for it, so the bind cannot hold a
/// port that a login chose, such as a login's local callback port.
pub const EPHEMERAL_PORT: u16 = 0;

const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
const SECCOMP_RET_USER_NOTIF: u32 = 0x7fc0_0000;
const BPF_LD_W_ABS: u16 = 0x20;
const BPF_JEQ_K: u16 = 0x15;
const BPF_JGE_K: u16 = 0x35;
const BPF_RET_K: u16 = 0x06;
/// The `x32` ABI's system calls carry this bit in their numbers, and this filter knows none of them.
const X32_SYSCALL_BIT: u32 = 0x4000_0000;

#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH: u32 = 0xC000_003E;
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH: u32 = 0xC000_00B7;
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
compile_error!("the readback sandbox supports x86_64 and aarch64 only");

/// The system calls the gate holds: each one is a point where the tree starts a program or opens a port.
pub const SYS_EXECVE: u32 = libc::SYS_execve as u32;
pub const SYS_EXECVEAT: u32 = libc::SYS_execveat as u32;
pub const SYS_BIND: u32 = libc::SYS_bind as u32;

/// The gate's answer to one held call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
  /// The call continues as the kernel would run it.
  Allow,
  /// The call fails with this errno, and the program does not run it.
  Deny(i32),
}

#[repr(C)]
struct LandlockRulesetAttr {
  handled_access_fs: u64,
  handled_access_net: u64,
}

#[repr(C)]
struct LandlockNetPortAttr {
  allowed_access: u64,
  port: u64,
}

/// The Landlock ABI version of the running kernel. A kernel without Landlock answers an error.
pub fn landlock_abi() -> io::Result<i64> {
  // SAFETY: a version query takes a null attribute and a zero size, and reads nothing else.
  let abi = unsafe {
    libc::syscall(
      SYS_LANDLOCK_CREATE_RULESET,
      std::ptr::null::<u8>(),
      0usize,
      LANDLOCK_CREATE_RULESET_VERSION,
    )
  };
  if abi < 0 {
    return Err(io::Error::last_os_error());
  }
  Ok(abi as i64)
}

/// `require_net_abi`: the sandbox runs only on a kernel whose Landlock restricts TCP binds. An older kernel ends the check
/// before any command starts, so no check runs without the restriction.
pub fn require_net_abi(abi: i64) -> io::Result<()> {
  if abi < LANDLOCK_NET_ABI {
    return Err(io::Error::other(format!(
      "Landlock ABI {abi} is older than {LANDLOCK_NET_ABI}, so the sandbox cannot refuse a TCP bind"
    )));
  }
  Ok(())
}

/// Restrict the calling thread and every process it starts from now on: a TCP bind succeeds only to
/// `EPHEMERAL_PORT`. The rule set handles only the bind right and grants that right for that one port, so every
/// other TCP bind fails.
pub fn restrict_tcp_bind() -> io::Result<()> {
  let attr =
    LandlockRulesetAttr { handled_access_fs: 0, handled_access_net: LANDLOCK_ACCESS_NET_BIND_TCP };
  // SAFETY: the attribute is a live struct of the size passed, and the kernel reads it during the call.
  let fd = unsafe {
    libc::syscall(
      SYS_LANDLOCK_CREATE_RULESET,
      &attr as *const LandlockRulesetAttr,
      std::mem::size_of::<LandlockRulesetAttr>(),
      0u32,
    )
  };
  if fd < 0 {
    return Err(io::Error::last_os_error());
  }
  // SAFETY: the kernel returned a new descriptor that nothing else owns.
  let ruleset = unsafe { OwnedFd::from_raw_fd(fd as RawFd) };
  let port_attr = LandlockNetPortAttr {
    allowed_access: LANDLOCK_ACCESS_NET_BIND_TCP,
    port: u64::from(EPHEMERAL_PORT),
  };
  // SAFETY: the attribute is a live struct of the size the kernel reads for a net port rule, and the kernel
  // reads it during the call. The rule set is the descriptor created above.
  if unsafe {
    libc::syscall(
      SYS_LANDLOCK_ADD_RULE,
      ruleset.as_raw_fd(),
      LANDLOCK_RULE_NET_PORT,
      &port_attr as *const LandlockNetPortAttr,
      0u32,
    )
  } < 0
  {
    return Err(io::Error::last_os_error());
  }
  set_no_new_privs()?;
  // SAFETY: the descriptor is the rule set created above; restrict_self reads no pointer.
  if unsafe { libc::syscall(SYS_LANDLOCK_RESTRICT_SELF, ruleset.as_raw_fd(), 0u32) } < 0 {
    return Err(io::Error::last_os_error());
  }
  Ok(())
}

/// `PR_SET_NO_NEW_PRIVS` for the calling thread. A seccomp filter needs it for an unprivileged process.
pub fn set_no_new_privs() -> io::Result<()> {
  // SAFETY: the prctl takes integers only.
  if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
    return Err(io::Error::last_os_error());
  }
  Ok(())
}

/// The filter program: a non-matching architecture or a multiplexed `x32` call is killed. `execve`, `execveat` and `bind`
/// are held for the user-space judge. Every other call is allowed.
fn gate_program() -> [libc::sock_filter; 11] {
  let stmt = |code: u16, k: u32| libc::sock_filter { code, jt: 0, jf: 0, k };
  let jump = |code: u16, k: u32, jt: u8| libc::sock_filter { code, jt, jf: 0, k };
  // The offsets are those of `struct seccomp_data`: `nr` at 0, `arch` at 4.
  [
    stmt(BPF_LD_W_ABS, 4),
    jump(BPF_JEQ_K, AUDIT_ARCH, 1),
    stmt(BPF_RET_K, SECCOMP_RET_KILL_PROCESS),
    stmt(BPF_LD_W_ABS, 0),
    jump(BPF_JGE_K, X32_SYSCALL_BIT, 5),
    jump(BPF_JEQ_K, SYS_EXECVE, 3),
    jump(BPF_JEQ_K, SYS_EXECVEAT, 2),
    jump(BPF_JEQ_K, SYS_BIND, 1),
    stmt(BPF_RET_K, SECCOMP_RET_ALLOW),
    stmt(BPF_RET_K, SECCOMP_RET_USER_NOTIF),
    stmt(BPF_RET_K, SECCOMP_RET_KILL_PROCESS),
  ]
}

/// Install the gate filter on the calling thread and return its notification descriptor. The filter holds `execve`,
/// `execveat` and `bind` for the gate, and every process the thread starts inherits it.
pub fn install_gate() -> io::Result<OwnedFd> {
  set_no_new_privs()?;
  let mut program = gate_program();
  let header =
    libc::sock_fprog { len: program.len() as libc::c_ushort, filter: program.as_mut_ptr() };
  // SAFETY: the header and the program it points at live across the call, and the kernel copies the program.
  let fd = unsafe {
    libc::syscall(
      libc::SYS_seccomp,
      libc::SECCOMP_SET_MODE_FILTER,
      libc::SECCOMP_FILTER_FLAG_NEW_LISTENER,
      &header as *const libc::sock_fprog,
    )
  };
  if fd < 0 {
    let error = io::Error::last_os_error();
    return Err(io::Error::new(
      error.kind(),
      format!("seccomp user notification is unavailable: {error}"),
    ));
  }
  // SAFETY: the kernel returned a new descriptor that nothing else owns.
  Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
}

/// The next held call of a notification descriptor, which blocks until one comes.
pub fn receive(listener: RawFd) -> io::Result<libc::seccomp_notif> {
  // SAFETY: a zeroed notification is valid, and the ioctl overwrites it with one notification.
  let mut notif: libc::seccomp_notif = unsafe { std::mem::zeroed() };
  // SAFETY: the buffer is a live notification of the size the request names.
  if unsafe {
    libc::ioctl(listener, libc::SECCOMP_IOCTL_NOTIF_RECV, &mut notif as *mut libc::seccomp_notif)
  } < 0
  {
    return Err(io::Error::last_os_error());
  }
  Ok(notif)
}

/// Answer a held call. A call whose process has gone fails with ENOENT, which the caller takes as done.
pub fn answer(listener: RawFd, id: u64, verdict: Verdict) -> io::Result<()> {
  let response = match verdict {
    Verdict::Allow => libc::seccomp_notif_resp {
      id,
      val: 0,
      error: 0,
      flags: libc::SECCOMP_USER_NOTIF_FLAG_CONTINUE as u32,
    },
    Verdict::Deny(errno) => libc::seccomp_notif_resp { id, val: 0, error: -errno, flags: 0 },
  };
  // SAFETY: the response is a live struct of the size the request names.
  if unsafe {
    libc::ioctl(
      listener,
      libc::SECCOMP_IOCTL_NOTIF_SEND,
      &response as *const libc::seccomp_notif_resp,
    )
  } < 0
  {
    return Err(io::Error::last_os_error());
  }
  Ok(())
}

/// Whether a held call is still waiting for its answer. Its process may have gone, and the answer then fails.
pub fn still_held(listener: RawFd, id: u64) -> io::Result<bool> {
  // SAFETY: the id is a live u64 that the request reads.
  if unsafe { libc::ioctl(listener, libc::SECCOMP_IOCTL_NOTIF_ID_VALID, &id as *const u64) } < 0 {
    let error = io::Error::last_os_error();
    return if error.raw_os_error() == Some(libc::ENOENT) {
      Ok(false)
    } else {
      Err(named("ioctl SECCOMP_IOCTL_NOTIF_ID_VALID", error))
    };
  }
  Ok(true)
}

/// The memory of a process that a held call is stopped in. The gate reads a call's arguments from it.
pub struct TargetMemory {
  pid: u32,
  file: File,
}

/// The longest string the gate reads from a held call: a path, one argument, or one environment entry.
const STRING_LIMIT: usize = 1 << 20;
/// The most arguments and environment entries the gate reads from a held call.
const ENTRY_LIMIT: usize = 1 << 14;
const PAGE: u64 = 4096;

impl TargetMemory {
  pub fn open(pid: u32) -> io::Result<Self> {
    let file = proc_identity::open_memory(pid)
      .map_err(|error| named(format!("open /proc/{pid}/mem"), error))?;
    Ok(TargetMemory { pid, file })
  }

  fn read(&self, address: u64, buffer: &mut [u8]) -> io::Result<()> {
    self.file.read_exact_at(buffer, address).map_err(|error| {
      named(format!("read {} bytes at {address:#x} of process {}", buffer.len(), self.pid), error)
    })
  }

  fn word(&self, address: u64) -> io::Result<u64> {
    let mut bytes = [0u8; 8];
    self.read(address, &mut bytes)?;
    Ok(u64::from_ne_bytes(bytes))
  }

  /// A NUL-terminated string, read without crossing a page the target may not have mapped past.
  pub fn cstring(&self, address: u64) -> io::Result<String> {
    let mut bytes = Vec::new();
    let mut at = address;
    loop {
      let to_page_end = (PAGE - at % PAGE) as usize;
      let mut chunk = vec![0u8; to_page_end.min(256)];
      self.read(at, &mut chunk)?;
      if let Some(end) = chunk.iter().position(|byte| *byte == 0) {
        bytes.extend_from_slice(&chunk[..end]);
        return Ok(String::from_utf8_lossy(&bytes).into_owned());
      }
      bytes.extend_from_slice(&chunk);
      at += chunk.len() as u64;
      if bytes.len() > STRING_LIMIT {
        return Err(io::Error::other(
          "a string the held call passes is longer than the gate reads",
        ));
      }
    }
  }

  /// A NULL-terminated array of string pointers, such as `argv` and `envp`.
  pub fn string_array(&self, address: u64) -> io::Result<Vec<String>> {
    let mut strings = Vec::new();
    if address == 0 {
      return Ok(strings);
    }
    for index in 0..ENTRY_LIMIT {
      let pointer = self.word(address + (index as u64) * 8)?;
      if pointer == 0 {
        return Ok(strings);
      }
      strings.push(self.cstring(pointer)?);
    }
    Err(io::Error::other("the held call passes more entries than the gate reads"))
  }

  /// The first two bytes of a socket address: its family, in the process's byte order.
  pub fn family(&self, address: u64) -> io::Result<u16> {
    let mut bytes = [0u8; 2];
    self.read(address, &mut bytes)?;
    Ok(u16::from_ne_bytes(bytes))
  }

  /// The port of an IPv4 or IPv6 socket address: the two bytes after its family, in network byte order.
  pub fn port(&self, address: u64) -> io::Result<u16> {
    let mut bytes = [0u8; 2];
    self.read(address + 2, &mut bytes)?;
    Ok(u16::from_be_bytes(bytes))
  }
}

/// The thread-group id of a process, which is the pid of its leader. A held call names the thread that made it, and
/// `pidfd_open` takes only a thread-group leader (the kernel answers ENOENT for any other thread id), so the gate opens
/// the leader's pidfd. The threads of a group share one descriptor table, so the leader's pidfd reaches the socket.
fn thread_group_of(pid: u32) -> io::Result<u32> {
  // Named by call: the owner rule keeps the status path's spelling in infra/core.
  let status = proc_identity::read_status_text(pid)
    .map_err(|error| named(format!("read_status_text({pid})"), error))?;
  let group = status.lines().find_map(|line| line.strip_prefix("Tgid:")).ok_or_else(|| {
    io::Error::new(ErrorKind::InvalidData, format!("read_status_text({pid}) has no Tgid line"))
  })?;
  group.trim().parse().map_err(|error| {
    io::Error::new(
      ErrorKind::InvalidData,
      format!("the Tgid from read_status_text({pid}) is not a pid: {error}"),
    )
  })
}

/// The socket type of a descriptor the process `pid` holds. The gate duplicates the descriptor with `pidfd_getfd`, so the
/// type is read from the socket itself.
pub fn socket_type(pid: u32, descriptor: i32) -> io::Result<i32> {
  let group = thread_group_of(pid)?;
  // SAFETY: pidfd_open takes a pid and flags and returns a descriptor the caller owns.
  let pidfd = unsafe { libc::syscall(SYS_PIDFD_OPEN, group as libc::pid_t, 0u32) };
  if pidfd < 0 {
    return Err(named(format!("pidfd_open({group})"), io::Error::last_os_error()));
  }
  // SAFETY: the kernel returned a new descriptor that nothing else owns.
  let pidfd = unsafe { OwnedFd::from_raw_fd(pidfd as RawFd) };
  // SAFETY: pidfd_getfd takes a pidfd, a descriptor number, and flags, and returns a new descriptor.
  let target = unsafe { libc::syscall(SYS_PIDFD_GETFD, pidfd.as_raw_fd(), descriptor, 0u32) };
  if target < 0 {
    let error = io::Error::last_os_error();
    return Err(named(format!("pidfd_getfd({descriptor}) of process {group}"), error));
  }
  // SAFETY: the kernel returned a new descriptor that nothing else owns.
  let target = unsafe { OwnedFd::from_raw_fd(target as RawFd) };
  let mut kind: libc::c_int = 0;
  let mut length = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
  // SAFETY: the option value and its length are live and of the sizes the call writes.
  let read = unsafe {
    libc::getsockopt(
      target.as_raw_fd(),
      libc::SOL_SOCKET,
      libc::SO_TYPE,
      &mut kind as *mut libc::c_int as *mut libc::c_void,
      &mut length,
    )
  };
  if read < 0 {
    let error = io::Error::last_os_error();
    return Err(named(
      format!("getsockopt SO_TYPE of descriptor {descriptor} of process {group}"),
      error,
    ));
  }
  Ok(kind)
}

/// `named`: the error of a gate read, named by the call or path that failed. The kind is kept and the raw errno is not, so a
/// caller that matches an errno does so before it names the error.
pub fn named(what: impl Display, error: io::Error) -> io::Error {
  io::Error::new(error.kind(), format!("{what}: {error}"))
}

/// The IPv4 and IPv6 families, the ones a TCP bind names.
pub fn is_internet_family(family: u16) -> bool {
  family == libc::AF_INET as u16 || family == libc::AF_INET6 as u16
}

/// The program a process runs, from its `exe` link.
pub fn executable_of(pid: u32) -> io::Result<PathBuf> {
  proc_identity::read_process_executable(pid)
    .map_err(|error| named(format!("read /proc/{pid}/exe"), error))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_kernel_whose_landlock_predates_tcp_bind_rules_is_refused_by_its_version() {
    assert!(require_net_abi(3).is_err_and(|error| error.to_string().contains("ABI 3")));
    assert!(require_net_abi(LANDLOCK_NET_ABI).is_ok());
  }

  /// The Landlock backstop, read from the kernel's side: after `restrict_tcp_bind` a bind to port 0 succeeds over
  /// IPv4 and IPv6, and a bind to a fixed port is refused whatever the gate judged. The domain installs on a thread
  /// of its own.
  #[test]
  #[ignore = "integration"]
  fn the_kernel_allows_an_ephemeral_bind_and_refuses_a_fixed_port() {
    std::thread::spawn(|| {
      restrict_tcp_bind().expect("the thread takes the Landlock domain");
      std::net::TcpListener::bind("127.0.0.1:0").expect("an IPv4 bind to port 0 succeeds");
      std::net::TcpListener::bind("[::1]:0").expect("an IPv6 bind to port 0 succeeds");
      let refused = std::net::TcpListener::bind("127.0.0.1:8000")
        .expect_err("a bind to a fixed port is refused");
      assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied, "{refused}");
    })
    .join()
    .expect("the bind thread finishes");
  }

  /// The preflight of a host that runs readbacks: its kernel has the Landlock ABI and the seccomp user notification the
  /// sandbox needs. The filters install on a thread of their own, so the test thread keeps its calls.
  #[test]
  #[ignore = "integration"]
  fn this_host_installs_the_sandbox_it_needs() {
    std::thread::spawn(|| {
      let abi = landlock_abi().expect("the kernel has Landlock");
      require_net_abi(abi).expect("the Landlock ABI restricts TCP binds");
      restrict_tcp_bind().expect("the thread takes the Landlock domain");
      install_gate().expect("the kernel has seccomp user notification");
    })
    .join()
    .expect("the preflight thread finishes");
  }
}
