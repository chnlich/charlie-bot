//! The catch-up of a reopened session's listened places (`ListenerPlatform::session_reopened`), run in the background
//! so a failing platform read is logged, not returned to the reopen.

use std::sync::Arc;

use charliebot_services::FeatureContext;

/// Catch each listened place of a reopened session up, in the background: the catch-up takes the store's control lock,
/// which the caller holds here. `request_id` is the request the reopen ran under. A failure is logged, not returned.
pub fn spawn(features: &Arc<FeatureContext>, session_id: &str, request_id: &str) {
  for (name, platform) in features.hooks.listener_platforms() {
    let session_id = session_id.to_string();
    let request_id = request_id.to_string();
    tokio::spawn(async move {
      if let Err(error) = platform.session_reopened(&session_id, &request_id).await {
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
