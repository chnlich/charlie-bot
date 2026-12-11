//! The Open API base the Feishu feature's clients call. The listener's reopen catch-up and the post wrappers build their
//! clients from the features, not from a caller's client, so the base they call is read from the features: a test home
//! sets its fake endpoint as the hooks' Feishu API base override, and without one the clients call `BASE_URL`.

use charliebot_services::FeatureContext;

use crate::platforms::feishu::client::BASE_URL;
use crate::platforms::feishu::package::NAME;

/// The Open API base a client built from the features calls: the hooks' override for Feishu, else `BASE_URL`.
pub(crate) fn api_base_of(features: &FeatureContext) -> String {
  features.hooks.api_base_override(NAME).unwrap_or(BASE_URL).to_string()
}
