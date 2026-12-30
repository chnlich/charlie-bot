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
use charliebot_services::templating::AssetVersion;
use http::{HeaderMap, Method, StatusCode, header};

use crate::connection::ConnectionInfo;
use crate::request_path;
use crate::state::AppState;
use asset_version::set_asset_version;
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
  let asked = request.uri().query().and_then(AssetVersion::asked_by);
  let below = state.static_mounts[index]
    .route_path(&path)
    .expect("the mount matched this path above")
    .to_string();
  let target = Arc::new(StaticRequest { state, index, below, method, headers });
  let blocking = Arc::clone(&target);
  let first = tokio::task::spawn_blocking(move || {
    let templating = &blocking.state.features.services.templating;
    let current =
      templating.static_asset_version().expect("the static asset version reads the served trees");
    match asked {
      Some(asked) if asked.as_str() == current => Ok(blocking.current_file(&current)),
      Some(asked) if blocking.method == Method::GET || blocking.method == Method::HEAD => {
        Err((asked, current))
      }
      _ => Ok(blocking.current_file(&current)),
    }
  })
  .await
  .expect("serving a static file does not panic");
  match first {
    Ok(response) => response,
    Err((asked, current)) => target.other_release(asked, current).await,
  }
}

/// One `/static` request: its mount, the path below the mount, and what the answer depends on.
struct StaticRequest {
  state: Arc<AppState>,
  index: usize,
  below: String,
  method: Method,
  headers: HeaderMap,
}

impl StaticRequest {
  /// The mount's file as it stands now, under `version`. It reads the disk.
  fn current_file(&self, version: &str) -> Response {
    let mount = &self.state.static_mounts[self.index];
    let mut response = static_files::serve(
      &mount.directory,
      &self.state.mime_types,
      &self.below,
      &self.method,
      &self.headers,
    );
    set_asset_version(&mut response, version);
    response
  }

  /// A page of another release gets the file of its own release, under its own version; without that file, today's.
  async fn other_release(self: Arc<Self>, asked: AssetVersion, current: String) -> Response {
    let mount = &self.state.static_mounts[self.index];
    let templating = &self.state.features.services.templating;
    let released = templating.released_file(&asked, mount.directory.path(), &self.below).await;
    let Some(file) = released else {
      return tokio::task::spawn_blocking(move || self.current_file(&current))
        .await
        .expect("serving a static file does not panic");
    };
    if asked.names_tree_of(&current) {
      return tokio::task::spawn_blocking(move || self.current_file(asked.as_str()))
        .await
        .expect("serving a static file does not panic");
    }
    let mut response = static_files::serve_held(
      &file.path,
      &file.plain,
      file.brotli.as_ref(),
      &self.state.mime_types,
      &self.method,
      &self.headers,
    );
    set_asset_version(&mut response, asked.as_str());
    response
  }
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
mod tests;
