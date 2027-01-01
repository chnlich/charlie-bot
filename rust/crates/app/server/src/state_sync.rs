//! The server's side of the state database: start the live writer and the startup comparison, and pass their
//! fault and rebuild reports to the operator.

use std::sync::Arc;

use charliebot_services::{FeatureContext, StartupStop};
use charliebot_store::STATE_DB_FILE_NAME;

pub fn start(features: Arc<FeatureContext>, stop: StartupStop) {
  let store = Arc::clone(&features.store);
  if let Some(mut faults) = store.take_state_fault_receiver() {
    let features = Arc::clone(&features);
    tokio::spawn(async move {
      while let Some(fault) = faults.recv().await {
        let text = format!(
          "CharlieBot cannot keep {STATE_DB_FILE_NAME} up to date. Session files remain in use. {fault}"
        );
        let sent = async { features.hooks.owner_dm_sender()?(&features, &text).await }.await;
        match sent {
          Ok(ts) => tracing::info!(ts = %ts, "state_sync_report_sent"),
          Err(error) => {
            tracing::error!(%error, "state_sync_report_failed");
            features.store.state_fault_unsent();
          }
        }
      }
    });
  }
  if let Some(mut rebuilds) = store.take_state_rebuild_receiver() {
    let features = Arc::clone(&features);
    tokio::spawn(async move {
      // The store composed the whole message; it goes out as written. A failed send loses it — the rebuild has
      // no marker to re-arm — and the log keeps the report.
      while let Some(text) = rebuilds.recv().await {
        let sent = async { features.hooks.owner_dm_sender()?(&features, &text).await }.await;
        match sent {
          Ok(ts) => tracing::info!(ts = %ts, "state_db_rebuild_report_sent"),
          Err(error) => tracing::error!(%error, "state_db_rebuild_report_failed"),
        }
      }
    });
  }
  store.start_state_live();
  tokio::task::spawn_blocking(move || {
    // The store reports the failure itself.
    if let Err(error) = store.sync_state(|| stop.is_cancelled()) {
      tracing::error!(error = format!("{error:#}"), "state_sync_failed");
    }
  });
}
