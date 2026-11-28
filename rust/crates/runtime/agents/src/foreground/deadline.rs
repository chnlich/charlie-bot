//! The foreground deadline: the seconds a call may run, the grace before the guard's kill, and the error text that tells
//! the agent the deadline ended its command.

use charliebot_core::cgroup::SESSION_CGROUP_ENV;

/// The deadline of one foreground call, in seconds. The guard sends SIGTERM at this point.
pub const FOREGROUND_DEADLINE_SECS: u64 = 895;
/// The grace between SIGTERM and `cgroup.kill`, in seconds.
pub const FOREGROUND_STOP_SECS: u64 = 5;

/// The exit status of a command that the deadline ended: the SIGTERM status.
pub const DEADLINE_EXIT_CODE: i32 = 143;

// The guard's SIGKILL lands within the 15-minute limit that a foreground command keeps.
const _: () = assert!(FOREGROUND_DEADLINE_SECS + FOREGROUND_STOP_SECS <= 900);

/// The error text the agent's tool result carries when the deadline ended the command.
pub fn deadline_error_text(deadline_secs: u64) -> String {
  format!(
    "charliebot foreground deadline: command ended at the {deadline_secs} s limit (exit {DEADLINE_EXIT_CODE}). \
     Background jobs it started ended with it; a job that must outlive it moves into ${SESSION_CGROUP_ENV}."
  )
}
