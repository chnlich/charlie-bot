//! The exit of a start that printed no approval link. A login that exits 0 by itself, with no concurrent wait shown, is
//! already signed in: the attempt's check answers for it. Every other exit fails the start, as a start without a link
//! always did. This module imports nothing from its parent, so the parent can call it without a module cycle.

use std::io;
use std::process::ExitStatus;

use charliebot_core::proc_status;
use tokio::process::Child;
use tokio::time::Instant;

/// How the login of a start that printed no link exited.
pub(super) struct Exit {
  /// The login's exit code. A login still running at the deadline is killed, and takes the code that its kill leaves.
  pub(super) code: i32,
  /// Whether the login is signed in: it exited 0 by itself, with no concurrent wait shown.
  pub(super) signed_in: bool,
}

/// Waits for the login's exit until the start deadline. A login still running then is killed, so it never takes the
/// signed-in path.
pub(super) async fn finish(
  child: &mut Child,
  deadline: Instant,
  concurrent: bool,
) -> io::Result<Exit> {
  let (code, exited_by_itself) = match tokio::time::timeout_at(deadline, child.wait()).await {
    Ok(status) => (exit_code(status?), true),
    Err(_elapsed) => {
      child.start_kill().expect("a spawned child that has not been reaped takes the kill");
      (exit_code(child.wait().await?), false)
    }
  };
  Ok(Exit { code, signed_in: exited_by_itself && code == 0 && !concurrent })
}

fn exit_code(status: ExitStatus) -> i32 {
  proc_status::code_of(status).expect("an exit status has a code or a signal")
}
