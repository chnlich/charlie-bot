//! What the talk's live modules share: the token lifetime, the socket URL of the live service, the text scrub that keeps the
//! key out of errors, and the read of the key. The token path (`live`), the relay's create (`live_create`) and the relay
//! (`live_relay`) use it, and it uses none of them, so the modules form no import cycle.

use std::time::Duration;

use axum::http::StatusCode;
use charliebot_services::FeatureContext;

use super::block::TalkSettings;

const LIVE_PATH: &str = "/interactions/live";
/// How long the page's token works, and how long a relay stays open. The mint request names the instant it expires at.
pub(super) const TOKEN_LIFETIME: Duration = Duration::from_secs(30 * 60);

/// The socket URL of an https API base: the same host and path with `wss`, and the live path after it.
pub(super) fn live_url(base: &str) -> String {
  format!("{}{LIVE_PATH}", base.replacen("https://", "wss://", 1))
}

/// The text with the key replaced, so no error the page or the log receives holds the key.
pub(super) fn scrub(text: &str, key: &str) -> String {
  text.replace(key, "***")
}

/// The key the block's credential holds. The talk routes and the relay read it through here, so a missing credential is
/// named alike.
pub(super) fn talk_key(
  features: &FeatureContext,
  talk: &TalkSettings,
) -> Result<String, (StatusCode, String)> {
  let credentials = features
    .credentials
    .get()
    .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
  credentials
    .require(&talk.credential.section, &talk.credential.field)
    .map_err(|error| (StatusCode::BAD_REQUEST, error.to_string()))
}
