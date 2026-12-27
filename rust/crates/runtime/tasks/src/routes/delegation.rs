//! Runs one delegation in its own task and logs its step times.

use std::future::Future;
use std::time::Instant;

use axum::response::Response;
use charliebot_compat::responses;
use charliebot_core::step_laps::time_steps;

pub(super) async fn run_detached(
  session: String,
  delegation: impl Future<Output = Response> + Send + 'static,
) -> Response {
  // Detach post-auth delegation from the connection future so a client timeout or disconnect cannot abort an
  // in-flight delegation between child creation and run launch.
  let handle = tokio::spawn(async move {
    let started = Instant::now();
    let (response, steps) = time_steps(delegation).await;
    tracing::info!(
      target: "charliebot_tasks",
      session = %session,
      status = response.status().as_u16(),
      total_ms = started.elapsed().as_millis() as u64,
      %steps,
      "delegate_steps"
    );
    response
  });
  match handle.await {
    Ok(response) => response,
    Err(error) => {
      tracing::error!(target: "charliebot_tasks", error = %error, "delegate_task_panicked");
      responses::internal_error("RuntimeError", format!("delegate task failed: {error}"))
    }
  }
}
