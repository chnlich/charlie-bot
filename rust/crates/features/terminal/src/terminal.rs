use axum::extract::ws::WebSocket;
use charliebot_core::event_types::REQUEST_EXCEPTION_EVENT;
use charliebot_core::home;
use charliebot_core::text_repr::sha256_bytes_hex;
use serde_json::json;
use tokio::sync::Mutex;

use crate::pty::{self, Grid, PtyAttachment};

const TERMINAL_SESSION_ID: &str = "terminal";

static ENSURE_LOCK: Mutex<()> = Mutex::const_new(());

pub(super) fn terminal_session_id() -> Result<String, String> {
  let profile_home = home::charliebot_home_dir().map_err(|error| error.to_string())?;
  if profile_home == home::default_charliebot_home() {
    return Ok(TERMINAL_SESSION_ID.to_string());
  }
  let digest = sha256_bytes_hex(profile_home.to_string_lossy().as_bytes());
  Ok(format!("{TERMINAL_SESSION_ID}-{}", &digest[..8]))
}

pub(super) fn terminal_tmux_name(session_id: &str) -> String {
  pty::tmux_session_name(session_id)
}

pub(super) async fn ensure_terminal_session(grid: Grid) -> Result<(), String> {
  let _guard = ENSURE_LOCK.lock().await;
  let session_id = terminal_session_id()?;
  if pty::tmux_session_exists(&session_id).await? {
    return Ok(());
  }

  let name = terminal_tmux_name(&session_id);
  // The pane starts in the operator's home, which is the parent of the default CharlieBot home.
  let default_home = home::default_charliebot_home();
  let cwd = default_home.parent().ok_or("the default CharlieBot home has no parent directory")?;
  // A pane inherits the tmux server's environment, which another profile may have started, so the profile
  // home is passed to the pane explicitly.
  let mut env_args = Vec::new();
  if let Some(profile_home) = home::explicit_charliebot_home().map_err(|error| error.to_string())? {
    env_args.push("-e".to_string());
    env_args.push(format!("{}={}", home::CHARLIEBOT_HOME_ENV, profile_home.display()));
  }
  pty::start_tmux_session(&name, cwd, &env_args, &["bash", "-l"], grid).await?;
  tracing::info!(name = %name, cwd = %cwd.display(), "terminal_tmux_session_created");
  Ok(())
}

/// The attachment of the socket to the profile's terminal. An `Err` is an exception that escaped the handler after
/// accept. The caller logs it and drops the socket.
pub(super) async fn run_terminal_attachment(
  mut socket: WebSocket,
  grid: Grid,
) -> Result<(), String> {
  if let Err(error) = ensure_terminal_session(grid).await {
    tracing::error!(error = %error, "terminal_ensure_session_failed");
    if let Err(send_error) =
      pty::send_json(&mut socket, &json!({"type": pty::PTY_EXIT, "error": error})).await
    {
      tracing::debug!(error = %send_error, "terminal_ensure_error_send_failed");
    }
    return Ok(());
  }

  let session_id = terminal_session_id()?;
  let attachment = match PtyAttachment::spawn(&session_id, grid) {
    Ok(attachment) => attachment,
    Err(error) => {
      tracing::error!(error = %error, "terminal_pty_spawn_failed");
      if let Err(send_error) =
        pty::send_json(&mut socket, &json!({"type": pty::PTY_EXIT, "error": error})).await
      {
        tracing::debug!(error = %send_error, "terminal_spawn_error_send_failed");
      }
      return Ok(());
    }
  };

  pty::run_pty_relay(socket, attachment).await
}

/// The serving of one attachment. Its end is logged: `terminal_ws_disconnected` from the disconnect guard,
/// then the exception that escaped the handler. A peer that resets the socket without a close frame is a
/// disconnect, so that exception is logged at debug, not as an error.
pub(super) async fn serve_attachment(socket: WebSocket, grid: Grid) {
  let outcome = {
    let _disconnected = DisconnectLog;
    run_terminal_attachment(socket, grid).await
  };
  match outcome {
    // The relay keeps the transport error as its text, so the peer's reset is recognised by that text.
    Err(error)
      if error == "WebSocket protocol error: Connection reset without closing handshake" =>
    {
      tracing::debug!(error = %error, "terminal_peer_reset");
    }
    Err(error) => tracing::error!(error = %error, "{}", REQUEST_EXCEPTION_EVENT),
    Ok(()) => {}
  }
}

struct DisconnectLog;

impl Drop for DisconnectLog {
  fn drop(&mut self) {
    tracing::info!("terminal_ws_disconnected");
  }
}
