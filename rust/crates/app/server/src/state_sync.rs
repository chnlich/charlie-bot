use charliebot_services::{FeatureContext, StartupStop};
use std::sync::Arc;

pub fn start(features: Arc<FeatureContext>, stop: StartupStop) {
  let store = Arc::clone(&features.store);
  tokio::spawn(run(
    move || store.sync_state(|| stop.is_cancelled()),
    async move |text: String| {
      let sent = async { features.hooks.owner_dm_sender()?(&features, &text).await }.await;
      match sent {
        Ok(ts) => tracing::info!(ts = %ts, "state_sync_report_sent"),
        Err(error) => tracing::error!(%error, "state_sync_report_failed"),
      }
    },
  ));
}

async fn run<E: std::fmt::Display + Send + 'static>(
  sync: impl FnOnce() -> Result<(), E> + Send + 'static,
  report: impl AsyncFnOnce(String),
) {
  let error = match tokio::task::spawn_blocking(sync).await {
    Ok(Ok(())) => return,
    Ok(Err(e)) => format!("{e:#}"),
    Err(e) => e.to_string(),
  };
  tracing::error!(%error, "state_sync_failed");
  report(format!(
    "CharlieBot could not synchronize state.sqlite3. Session files remain in use. {error}"
  ))
  .await;
}

#[cfg(test)]
mod tests {
  #[tokio::test]
  async fn only_a_failed_startup_sync_contacts_the_operator_once() {
    let mut reports = Vec::new();
    for result in [Ok(()), Err("disk full")] {
      super::run(move || result, async |text| reports.push(text)).await;
    }
    assert_eq!(reports.len(), 1);
    assert!(reports[0].contains("disk full"));
  }
}
