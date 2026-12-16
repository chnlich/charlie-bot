//! The session that owns a landing queue entry and its wake: the owner's token, its pending triggers, and the wake
//! registration and cancellation that run a queued command and wake the session when it exits. Nothing here reads or
//! writes the queue's refs; the queue module drives this side through `Site` and `Claim`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context as _;
use charliebot_core::run_token::SESSION_ID_ENV;
use charliebot_store::layout;
use charliebot_store::metadata::read_metadata_value;
use charliebot_store::trigger_files;
use serde_json::Value;

use crate::land::ci_gate::{QUEUE_WAIT, RATE_LIMIT_WAIT, TIMEOUT_SECS};
use tokio::process::Command;

/// The longest wait a queued command registers, in seconds: a four-hour bound for the landing queue's turn, which the
/// pull request merge wake keeps as its whole wait.
pub const WAKE_MAX_WAIT_SECS: i64 = 14400;

/// The longest wait a queued landing command registers, in seconds. The command waits for its turn for up to
/// `WAKE_MAX_WAIT_SECS`, then writes main and observes the commit's CI under the same `timeout`. The watch of that CI
/// runs at most `TIMEOUT_SECS` of counted time, `QUEUE_WAIT` of runner queue time and `RATE_LIMIT_WAIT` of
/// rate-limit time, so the wake outlives all three.
pub const LANDING_WAKE_MAX_WAIT_SECS: i64 =
  WAKE_MAX_WAIT_SECS + QUEUE_WAIT.as_secs() as i64 + TIMEOUT_SECS + RATE_LIMIT_WAIT.as_secs() as i64;

/// The bound of one `charliebot` call that registers or cancels a wake.
const CALL_TIMEOUT: Duration = Duration::from_secs(60);

/// The session that owns a waiting entry and its wake: the entry name carries the session's `owner_token`, and the wake
/// is a trigger in the session's directory, registered and cancelled through `program` (`charliebot`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Owner {
  pub session_id: String,
  pub session_dir: PathBuf,
  pub worktree: PathBuf,
  pub program: PathBuf,
}

impl Owner {
  /// The owner key of this session's entries and turn: `owner_token` of its id.
  pub fn token(&self) -> anyhow::Result<String> {
    owner_token(&self.session_id)
  }

  /// The session's pending triggers on disk, with their labels.
  pub async fn pending(&self) -> anyhow::Result<Vec<PendingWake>> {
    let triggers_dir = layout::triggers_dir(&self.session_dir);
    if !triggers_dir.is_dir() {
      return Ok(Vec::new());
    }
    let mut wakes = Vec::new();
    for (path, _) in trigger_files::iter_trigger_file_stats(&triggers_dir)? {
      let stored = match read_metadata_value(&path) {
        Ok(stored) => stored,
        Err(error) => {
          // A trigger file the server is still writing reads as unreadable for a moment; the next read sees it whole.
          tracing::warn!(target: "charliebot_tasks", path = %path.display(), error = %error, "land_queue_trigger_unreadable");
          continue;
        }
      };
      if stored.get("status").and_then(Value::as_str) != Some("pending") {
        continue;
      }
      let id =
        stored.get("id").and_then(Value::as_str).ok_or_else(|| anyhow::anyhow!("{} has no id", path.display()))?;
      let message = stored.get("message").and_then(Value::as_str).unwrap_or_default();
      wakes.push(PendingWake { id: id.to_string(), message: message.to_string() });
    }
    Ok(wakes)
  }

  /// Registers a wake that runs `cmd` detached and wakes the session when it exits, or after `max_wait` seconds.
  pub async fn register(&self, message: &str, cmd: &str, max_wait: i64) -> anyhow::Result<()> {
    let max_wait = max_wait.to_string();
    self.charliebot(&["session", "trigger", "--max-wait", &max_wait, "--message", message, "--cmd", cmd]).await
  }

  /// Cancels one pending wake of the session.
  pub async fn cancel(&self, id: &str) -> anyhow::Result<()> {
    self.charliebot(&["session", "trigger", "cancel", id]).await
  }

  async fn charliebot(&self, args: &[&str]) -> anyhow::Result<()> {
    run_program(&self.program, &self.worktree, &self.session_id, args).await.map(|_| ())
  }
}

/// The owner token of a session: the first 16 hex digits of the SHA-256 of its id. The queue writes the token into its
/// ref names and heartbeat messages in place of the id, so the pushed text carries no session id. Sixteen digits, 64
/// bits, keep the entries of distinct sessions apart. An empty id names no session, so it is an error.
pub fn owner_token(session_id: &str) -> anyhow::Result<String> {
  anyhow::ensure!(!session_id.is_empty(), "the landing queue needs a session id to name its entry; nothing was queued");
  let digest = charliebot_core::text_repr::sha256_bytes_hex(session_id.as_bytes());
  Ok(digest[..16].to_string())
}

/// One pending wake of a session: its trigger id and label.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingWake {
  pub id: String,
  pub message: String,
}

/// Runs `program` with `args` in `worktree`. The call names `session_id` as its session, so a caller outside the
/// session (the server's one-shot delivery read) registers the wake for the session that owns the entry, not for
/// whatever session its own environment names, or none.
async fn run_program(program: &Path, worktree: &Path, session_id: &str, args: &[&str]) -> anyhow::Result<String> {
  let mut command = Command::new(program);
  command.args(args).current_dir(worktree).env(SESSION_ID_ENV, session_id).kill_on_drop(true);
  let output = tokio::time::timeout(CALL_TIMEOUT, command.output())
    .await
    .map_err(|_| anyhow::anyhow!("charliebot {} timed out", args.join(" ")))?
    .with_context(|| format!("charliebot {} failed to start", args.join(" ")))?;
  if !output.status.success() {
    anyhow::bail!(
      "charliebot {} failed (exit {}): {}",
      args.join(" "),
      output.status.code().unwrap_or(-1),
      String::from_utf8_lossy(&output.stderr).trim()
    );
  }
  Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::os::unix::fs::PermissionsExt;

  use super::*;

  #[tokio::test]
  async fn a_wake_call_names_the_owner_session_in_its_environment() {
    let dir = tempfile::tempdir().expect("temporary directory is available");
    let stub = dir.path().join("charliebot");
    fs::write(&stub, "#!/bin/sh\nprintf '%s' \"$CHARLIEBOT_SESSION_ID\" > \"$(dirname \"$0\")/session.txt\"\n")
      .expect("the stub is written");
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).expect("the stub is executable");
    let owner = Owner {
      session_id: "task-session".to_string(),
      session_dir: dir.path().join("session"),
      worktree: dir.path().to_path_buf(),
      program: stub,
    };
    owner
      .register("land queue 0123456789ab", "true", WAKE_MAX_WAIT_SECS)
      .await
      .expect("the stub accepts the registration");
    let named = fs::read_to_string(dir.path().join("session.txt")).expect("the stub recorded its session");
    assert_eq!(named, "task-session");
  }
}
