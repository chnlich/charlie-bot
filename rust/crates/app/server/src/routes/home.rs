//! The home page: a card for every page and service, then the logins that need the user.
//!
//! The page reads what the server already holds and stores nothing. An unreadable login state shows its error, so a
//! page without the login block always means that no login needs the user.

use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::{StatusCode, Uri, request::Parts};
use axum::response::Response;
use charliebot_compat::host_auth_page::{LOGIN_ROW_PREFIX, row_link};
use charliebot_compat::responses;
use charliebot_compat::routing::get_only;
use charliebot_services::FeatureContext;
use futures_util::future::join_all;
use serde_json::{Value, json};

use super::family::Family;
use super::pages::{PageRuntime, render_page};
use crate::state::AppState;

pub(super) const FAMILY: Family = Family { routes, matches: |_, path| path == "/home" };

fn routes() -> Router<Arc<AppState>> {
  Router::new().route("/home", get_only(home_page))
}

async fn home_page(State(state): State<Arc<AppState>>, request: Parts) -> Response {
  let cfg = match state.config() {
    Ok(cfg) => cfg,
    Err(error) => return responses::internal_error("ValueError", error.to_string()),
  };
  let probes = cfg.ui.home_services.iter().map(|service| {
    let url = service.url.clone();
    tokio::task::spawn_blocking(move || probe_home_service(&url))
  });
  // The login rows read the disk, so they run on a blocking thread.
  let blocking_state = Arc::clone(&state);
  let (statuses, logins) = tokio::join!(
    join_all(probes),
    tokio::task::spawn_blocking(move || login_value(&blocking_state.features)),
  );
  let mut cards =
    vec![card_value("Chat", "/", "Talk to CharlieBot and follow every session.", true)];
  cards.extend(
    state
      .features
      .hooks
      .home_cards()
      .iter()
      .map(|card| card_value(card.name, card.url, card.description, true)),
  );
  cards.extend(cfg.ui.home_services.iter().zip(statuses).map(|(service, up)| {
    let up = up.expect("a home service probe does not panic");
    card_value(&service.name, &service.url, &service.description, up)
  }));
  let context =
    json!({"cards": cards, "logins": logins.expect("reading the login rows does not panic")});
  render_page(state, request, "home.html", context, PageRuntime::Home, StatusCode::OK).await
}

fn card_value(name: &str, url: &str, description: &str, up: bool) -> Value {
  json!({"name": name, "url": url, "description": description, "up": up})
}

/// The login block's value: the cached rows that need the user, or the error their read raised.
fn login_value(features: &FeatureContext) -> Value {
  let rows = features.hooks.host_row_readers().and_then(|readers| (readers.attention)(features));
  match rows {
    Ok(rows) => {
      let rows = rows
        .iter()
        .map(|row| {
          json!({
            "url": row_link(&row.id),
            "kind": if row.id.starts_with(LOGIN_ROW_PREFIX) { "Browser login" } else { "SSH host" },
            "name": row.label,
            "state": row.state.label(),
            "detail": row.detail,
          })
        })
        .collect::<Vec<_>>();
      json!({"rows": rows})
    }
    Err(error) => {
      let error = format!("{error:#}");
      tracing::error!(error, "home_login_read_failed");
      json!({"rows": [], "error": format!("Could not read host logins: {error}")})
    }
  }
}

fn probe_home_service(url: &str) -> bool {
  let Ok(parsed) = url.parse::<Uri>() else { return false };
  let Some(host) = parsed.host() else { return false };
  let port =
    parsed.port_u16().unwrap_or(if parsed.scheme_str() == Some("https") { 443 } else { 80 });
  let Ok(addresses) = (host, port).to_socket_addrs() else { return false };
  addresses
    .into_iter()
    .any(|address| TcpStream::connect_timeout(&address, Duration::from_millis(300)).is_ok())
}
