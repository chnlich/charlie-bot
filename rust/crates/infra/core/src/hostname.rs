//! The local host's name: the usage ledger keys a capture with it, a page shows it, a sudo request names it, and the
//! Claude CLI's lock record holds it.

use std::ffi::OsString;

use nix::errno::Errno;

/// This host's name, read from the kernel. The caller renders it and decides how a failure reads.
pub fn os_name() -> Result<OsString, Errno> {
  nix::unistd::gethostname()
}
