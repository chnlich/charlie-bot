//! The Open API base the Feishu feature's clients call. The listener's reopen catch-up and the post wrappers build their
//! clients from the features, not from a caller's client, so the base they call is read from the features: a test home
//! inserts its fake endpoint as `ApiEndpoint`, and without one the clients call `BASE_URL`.

use charliebot_registry::FeatureContext;

use crate::platforms::feishu::client::BASE_URL;

/// The Open API base a client built from the features calls, inserted into the startup state by a test home.
pub(crate) struct ApiEndpoint(pub(crate) String);

/// The Open API base a client built from the features calls: the inserted endpoint, else `BASE_URL`.
pub(crate) fn api_base_of(features: &FeatureContext) -> String {
  features.startup.get::<ApiEndpoint>().map_or_else(|| BASE_URL.to_string(), |endpoint| endpoint.0.clone())
}
