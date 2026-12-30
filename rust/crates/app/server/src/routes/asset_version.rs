use axum::response::Response;
use charliebot_services::templating::Templating;
use http::{HeaderName, HeaderValue};

/// The static asset version the server names on its answers: each `/static` file and each navigation preload. It holds
/// the value the page's own `STATIC_ASSET_VERSION` holds.
pub(super) const ASSET_VERSION_HEADER: HeaderName = HeaderName::from_static("x-asset-version");

/// Names the server's current static asset version on an answer. A feature script's loader compares this header with
/// the page's own version before it runs the script, and the offline shell worker compares it with its own build.
pub(super) fn stamp_asset_version(response: &mut Response, templating: &Templating) {
  let version =
    templating.static_asset_version().expect("the static asset version reads the served trees");
  set_asset_version(response, &version);
}

/// Names `version` as the static asset version of an answer's file.
pub(super) fn set_asset_version(response: &mut Response, version: &str) {
  response.headers_mut().insert(
    ASSET_VERSION_HEADER,
    HeaderValue::from_str(version).expect("a static asset version is a header value"),
  );
}
