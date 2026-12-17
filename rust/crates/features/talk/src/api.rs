//! `GET /talk`: the talk page's document. The page holds no data of its own: it reads sessions, replies and the live
//! session through the routes the other pages use. Its words follow the `talk_table` template
//! global, which the voice feature registers from `voice.languages`.

use std::sync::Arc;

use axum::Router;
use axum::extract::State;
use axum::response::Response;
use charliebot_compat::responses::{self, Failure};
use charliebot_compat::routing;
use charliebot_services::FeatureContext;
use charliebot_services::templating::STATIC_ASSET_VERSION_KEY;
use http::request::Parts;
use serde_json::json;

pub const TALK_PAGE_PATH: &str = "/talk";
const TEMPLATE: &str = "talk/talk.html";

/// The router of the page's one route. The feature context is the route's state.
pub fn routes(features: &Arc<FeatureContext>) -> Router {
  Router::new().route(TALK_PAGE_PATH, routing::get_only(talk_page)).with_state(Arc::clone(features))
}

/// The paths the routes answer, for the trailing-slash redirect.
pub fn matches(path: &str) -> bool {
  path == TALK_PAGE_PATH
}

async fn talk_page(State(features): State<Arc<FeatureContext>>, request: Parts) -> Response {
  let rendered = tokio::task::spawn_blocking(move || render(&features, &request))
    .await
    .expect("rendering the talk page does not panic");
  match rendered {
    Ok(response) => response,
    Err(failure) => responses::internal_error(&failure.kind, failure.detail),
  }
}

fn render(features: &FeatureContext, request: &Parts) -> Result<Response, Failure> {
  let templating = &features.services.templating;
  let asset_version = templating
    .static_asset_version()
    .map_err(|error| Failure::new("OSError", error.to_string()))?;
  let context = json!({ (STATIC_ASSET_VERSION_KEY): asset_version });
  let html = templating
    .render_page_html(features, TEMPLATE, &context, request, &[])
    .map_err(|error| Failure::new(error.kind(), error.to_string()))?;
  Ok(templating.page_response(TEMPLATE, html, request))
}
