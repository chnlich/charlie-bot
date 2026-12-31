//! The host-wide full-workspace compile queue: the kernel lock every local full compile takes, and the disk-space
//! reading that decides whether it may start. Both the CLI's `compile-run` command and the landing's selected
//! integration runner use this module, so a compile and a landing never hold the compile lock at once.

pub mod lock;
pub mod space;

pub use lock::{
  KernelFileLock, LockFailure, LockStep, LockWait, WAIT_BOUND, acquire_within,
  full_compile_lock_path,
};
pub use space::{
  FULL_COMPILE_NEED_BYTES, SPACE_POLL, Shortage, build_dir, cargo_target, cargo_workspace,
  check_space, checkout_root, free_build_space, needed_bytes, reusable_size,
};
