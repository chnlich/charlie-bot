//! The catch-up of a reopened session's listened places (`ListenerPlatform::session_reopened`), run in the background
//! so a failing platform read is logged, not returned to the reopen.

use std::sync::Arc;

use charliebot_registry::FeatureContext;

/// Catch each listened place of a reopened session up, in the background: the catch-up takes the store's control lock,
/// which the caller holds here. A failure is logged, not returned.
pub fn spawn(features: &Arc<FeatureContext>, session_id: &str) {
  for (name, platform) in features.registry.listener_platforms() {
    let features = Arc::clone(features);
    let session_id = session_id.to_string();
    tokio::spawn(async move {
      if let Err(error) = platform.session_reopened(&features, &session_id).await {
        tracing::error!(
          event = "listener_reopen_catch_up_failed",
          platform = name,
          session = %session_id,
          error = %error
        );
      }
    });
  }
}
