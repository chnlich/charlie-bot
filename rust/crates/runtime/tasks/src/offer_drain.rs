//! Dispatches each live-input offer that the boot walk deferred, once the server is ready.
//!
//! The deferral lives in `offer_deferral`, which the dispatcher imports. The drain reaches the adapter, so it sits in its
//! own module: the dispatcher's import path then has no route back to the dispatcher, and the module graph stays acyclic.

use std::sync::Arc;

use crate::execution::TaskExecutionAdapter;

/// Dispatches each recorded session once the server is ready. The drain ends without a dispatch when startup is stopped
/// before readiness.
pub(crate) fn spawn_drain(adapter: Arc<TaskExecutionAdapter>) {
  tokio::spawn(drain(adapter));
}

pub(crate) async fn drain(adapter: Arc<TaskExecutionAdapter>) {
  if !adapter.features.services.startup_stop.ready().await {
    return;
  }
  for session_id in adapter.dispatch.deferred_offers.take() {
    if let Err(error) = adapter.dispatch.dispatch_pending(&session_id).await {
      tracing::error!(
        target: "charliebot_tasks",
        session_id = %session_id,
        error = %error,
        "deferred_offer_dispatch_failed"
      );
    }
  }
}
