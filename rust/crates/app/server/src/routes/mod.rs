//! The route families and the one list that mounts them.
//!
//! Each family is a module with its axum routes and a path matcher. The matcher answers whether a
//! path falls under one of the family's routes, which the trailing-slash redirect consults against
//! every route. WebSocket upgrades never reach these routes: [`websockets::gate`] answers them
//! first.

mod asset_version;
pub mod family;
mod home;
mod page_load;
mod page_memos;
pub mod pages;
pub mod system;
pub mod websockets;

use std::sync::Arc;

use axum::Router;
use axum::extract::{ConnectInfo, Request, State};
use axum::response::Response;
use axum::routing::any;
use charliebot_compat::responses;
use charliebot_compat::static_files;
use charliebot_services::pages::STATIC_URL_PREFIX;
use http::{StatusCode, header};

use crate::connection::ConnectionInfo;
use crate::request_path;
use crate::state::AppState;
use asset_version::stamp_asset_version;
use family::Family;

/// Every route family, in route order.
pub const FAMILIES: &[Family] = &[pages::FAMILY, home::FAMILY, system::FAMILY, STATIC_FAMILY];

/// The `/static` family: each page package's `static/`, then `web/static`. Its serving falls
/// through to this module's not-found answer, so the family lives here beside it.
pub(crate) const STATIC_FAMILY: Family = Family {
  routes: static_routes,
  matches: |state, path| state.static_mounts.iter().any(|mount| mount.route_path(path).is_some()),
};

fn static_routes() -> Router<Arc<AppState>> {
  let rest = format!("{STATIC_URL_PREFIX}{{*rest}}");
  Router::new().route(STATIC_URL_PREFIX, any(serve)).route(&rest, any(serve))
}

/// The first mount whose prefix holds the path serves it; a path under no mount (no `web/static` at
/// startup) takes the router's not-found answer.
async fn serve(State(state): State<Arc<AppState>>, request: Request) -> Response {
  let path = request_path::of(&request).to_string();
  let Some(index) = state.static_mounts.iter().position(|mount| mount.route_path(&path).is_some())
  else {
    return not_found(State(state), request).await;
  };
  let method = request.method().clone();
  let headers = request.headers().clone();
  tokio::task::spawn_blocking(move || {
    let mount = &state.static_mounts[index];
    let below = mount.route_path(&path).expect("the mount matched this path above");
    let mut response =
      static_files::serve(&mount.directory, &state.mime_types, below, &method, &headers);
    stamp_asset_version(&mut response, &state.features.services.templating);
    response
  })
  .await
  .expect("serving a static file does not panic")
}

/// The HTTP router: every family's routes, then the not-found answer.
pub fn router() -> Router<Arc<AppState>> {
  FAMILIES
    .iter()
    .fold(Router::new(), |router, family| router.merge((family.routes)()))
    .fallback(not_found)
}

/// The not-found answer: a 307 to the slash-toggled path when that path matches
/// a route, else 404. The routes are the route families and the registered routers.
pub async fn not_found(State(state): State<Arc<AppState>>, request: Request) -> Response {
  let path = request_path::of(&request);
  if path != "/" {
    let toggled =
      if path.ends_with('/') { path.trim_end_matches('/').to_string() } else { format!("{path}/") };
    let family_matches = FAMILIES.iter().any(|family| (family.matches)(&state, &toggled));
    let router_matches = state.features.hooks.routers().iter().any(|route| route.claims(&toggled));
    if family_matches || router_matches {
      return responses::redirect(&redirect_url(&request, &toggled));
    }
  }
  responses::http_exception(StatusCode::NOT_FOUND)
}

/// The redirect URL with the path replaced: the `Host` header when present, else the
/// socket's own address; the query string carries over.
fn redirect_url(request: &Request, path: &str) -> String {
  let host = request
    .headers()
    .get(header::HOST)
    .map(|value| value.as_bytes().iter().map(|b| *b as char).collect::<String>());
  let mut url = match host {
    Some(host) => format!("http://{host}{path}"),
    None => {
      let server = request
        .extensions()
        .get::<ConnectInfo<ConnectionInfo>>()
        .expect("the server records every connection's addresses")
        .0
        .server;
      if server.port() == 80 {
        format!("http://{}{path}", server.ip())
      } else {
        format!("http://{}:{}{path}", server.ip(), server.port())
      }
    }
  };
  if let Some(query) = request.uri().query().filter(|query| !query.is_empty()) {
    url.push('?');
    url.push_str(query);
  }
  url
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::routes::asset_version::ASSET_VERSION_HEADER;
  use axum::body::Body;
  use charliebot_services::templating::Templating;

  /// A static answer names the version the server's templating computes, the one a page's own version matches.
  #[test]
  fn a_static_answer_names_the_static_asset_version() {
    let repo_root = tempfile::tempdir().expect("temporary repo root");
    let templating = Templating::new(repo_root.path(), repo_root.path(), &[], None);
    let mut response = Response::new(Body::empty());
    stamp_asset_version(&mut response, &templating);
    let expected = templating.static_asset_version().expect("the version reads the empty tree");
    assert_eq!(response.headers()[ASSET_VERSION_HEADER], expected.as_str());
  }
}
