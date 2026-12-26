//! The home page: what waits on the operator, what runs and what is broken, then links to the other pages.
//!
//! The page reads what the server already holds and stores nothing. A source that cannot be read shows its error in its
//! block, so an empty block always means that there is nothing to show.

use std::cmp::Reverse;
use std::collections::HashSet;
use std::fmt::Display;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::{StatusCode, Uri, request::Parts};
use axum::response::Response;
use charliebot_compat::host_auth_page::{LOGIN_ROW_PREFIX, row_link, sudo_request_link};
use charliebot_compat::responses;
use charliebot_compat::routing::get_only;
use charliebot_core::config::HomeService;
use charliebot_services::hooks::OpenSudoRequest;
use charliebot_services::session_news::{NewsItem, OpenItems};
use charliebot_store::metadata::{SESSION_NAME_FIELD, UtcDateTime};
use futures_util::future::join_all;
use serde_json::{Value, json};

use super::family::Family;
use super::pages::{PageRuntime, render_page};
use crate::state::AppState;

/// The kind of an item that asks the user to read a page and nothing else. The page folds these.
const READ_KIND: &str = "read";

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
  let items = async {
    let read = state.features.hooks.open_items_reader().map_err(detail)?;
    read(&state.features).await.map_err(detail)
  };
  let blocking_state = Arc::clone(&state);
  let (statuses, items, sources) = tokio::join!(
    join_all(probes),
    items,
    tokio::task::spawn_blocking(move || Sources::read(&blocking_state)),
  );
  let sources = sources.expect("reading the home sources does not panic");
  let services = cfg
    .ui
    .home_services
    .iter()
    .zip(statuses)
    .map(|(service, up)| {
      home_service_value(service, up.expect("a home service probe does not panic"))
    })
    .collect::<Vec<_>>();
  let mut links = vec![json!({"name": "Chat", "url": "/"})];
  links.extend(
    state
      .features
      .hooks
      .home_cards()
      .iter()
      .map(|card| json!({"name": card.name, "url": card.url})),
  );
  let context = json!({
    "waiting": waiting_value(items, sources.sudo, UtcDateTime::now()),
    "running": sources.running,
    "logins": sources.logins,
    "services": services,
    "links": links,
  });
  render_page(state, request, "home.html", context, PageRuntime::Home, StatusCode::OK).await
}

/// One open sudo request with its session's name.
struct SudoRow {
  request: OpenSudoRequest,
  session_name: String,
}

/// The sources that read the disk on a blocking thread. `running` and `logins` are already the template's values.
struct Sources {
  sudo: Result<Vec<SudoRow>, String>,
  running: Value,
  logins: Value,
}

impl Sources {
  fn read(state: &AppState) -> Self {
    let features = &state.features;
    let sudo = features
      .hooks
      .sudo_request_readers()
      .and_then(|readers| (readers.open_requests)(features))
      .map_err(detail)
      .map(|requests| {
        requests
          .into_iter()
          .map(|request| {
            let session_name =
              match features.store.get_session_cached_or_read_sync(&request.session_id) {
                Ok(Some(meta)) => meta.name.clone(),
                _ => request.session_id.clone(),
              };
            SudoRow { request, session_name }
          })
          .collect()
      });
    let running = source_value(
      "running sessions",
      charliebot_session_api::running_sessions(&features.store, &features.hooks)
        .map(|rows| {
          rows.iter().map(|meta| json!({"url": session_url(&meta.id), "name": meta.name})).collect()
        })
        .map_err(|error| error.to_string()),
    );
    let logins = source_value(
      "host logins",
      features
        .hooks
        .host_row_readers()
        .and_then(|readers| (readers.attention)(features))
        .map_err(detail)
        .map(|rows| {
          rows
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
            .collect()
        }),
    );
    Self { sudo, running, logins }
  }
}

/// A block's template value: its rows, or the error its read raised.
fn source_value(what: &str, rows: Result<Vec<Value>, String>) -> Value {
  match rows {
    Ok(rows) => json!({"rows": rows}),
    Err(error) => json!({"rows": [], "error": read_error(what, &error)}),
  }
}

/// An error with its causes, as the page shows it.
fn detail(error: impl Display) -> String {
  format!("{error:#}")
}

fn read_error(what: &str, error: &str) -> String {
  tracing::error!(source = what, error, "home_source_read_failed");
  format!("Could not read {what}: {error}")
}

fn session_url(session_id: &str) -> String {
  format!("/?session={session_id}")
}

/// Whether an item's link may become an anchor: the status panel's rule (`SAFE_LINK` in `chat/status-panel.js`). The
/// link is text an agent wrote, so any other scheme, `javascript:` above all, stays out of the page.
fn is_safe_link(link: &str) -> bool {
  ["http://", "https://", "/"].iter().any(|prefix| link.starts_with(prefix))
}

/// The waiting block: the sudo requests and the items that need a decision or an action, then the `read` items.
fn waiting_value(
  items: Result<OpenItems, String>,
  sudo: Result<Vec<SudoRow>, String>,
  now: UtcDateTime,
) -> Value {
  let mut errors = Vec::new();
  let mut open = match items {
    Ok(open) => open,
    Err(error) => {
      errors.push(read_error("waiting items", &error));
      OpenItems::default()
    }
  };
  if !open.unreadable.is_empty() {
    errors.push(format!(
      "Could not read the status of {} session(s): {}",
      open.unreadable.len(),
      open.unreadable.join(", ")
    ));
  }
  // The row of a derived source that failed has no holder.
  open.items.retain(|item| {
    let failed = item.session_id.is_empty();
    if failed {
      errors.push(format!("{}: {}", item.text, item.context.as_deref().unwrap_or_default()));
    }
    !failed
  });
  open.items.sort_by_key(|item| Reverse(item.since));
  let linked: HashSet<&str> = open.items.iter().filter_map(|item| item.link.as_deref()).collect();
  let mut actions = Vec::new();
  match sudo {
    Ok(rows) => {
      for SudoRow { request, session_name } in rows {
        let url = sudo_request_link(&request.id);
        // An item that links the request is its row already.
        if linked.contains(url.as_str()) {
          continue;
        }
        actions.push(json!({
          "url": url,
          (SESSION_NAME_FIELD): session_name,
          "text": format!("Approve sudo on {}: {}", request.host, request.reason),
        }));
      }
    }
    Err(error) => errors.push(read_error("sudo requests", &error)),
  }
  let (read, decide): (Vec<&NewsItem>, Vec<&NewsItem>) =
    open.items.iter().partition(|item| item.kind.as_deref() == Some(READ_KIND));
  actions.extend(decide.into_iter().map(|item| item_value(item, now)));
  let read = read.into_iter().map(|item| item_value(item, now)).collect::<Vec<_>>();
  json!({"rows": actions, "read": read, "errors": errors})
}

/// One item's row: its link when it is safe to follow, otherwise its session.
fn item_value(item: &NewsItem, now: UtcDateTime) -> Value {
  let link = item.link.as_deref().filter(|link| is_safe_link(link));
  json!({
    "url": link.map_or_else(|| session_url(&item.session_id), str::to_string),
    // The page stamps the viewing session on an artifact link, as the status panel does.
    "artifact_session": link.filter(|link| link.contains("/artifacts/")).map(|_| &item.session_id),
    (SESSION_NAME_FIELD): item.session_name,
    "text": item.text,
    "age": item.since.map(|since| age_text(since, now)),
  })
}

fn age_text(since: UtcDateTime, now: UtcDateTime) -> String {
  let age = now.into_inner() - since.into_inner();
  match (age.whole_days(), age.whole_hours(), age.whole_minutes()) {
    (days @ 1.., ..) => format!("{days}d"),
    (_, hours @ 1.., _) => format!("{hours}h"),
    (.., minutes) => format!("{}m", minutes.max(0)),
  }
}

fn home_service_value(service: &HomeService, up: bool) -> Value {
  json!({"name": service.name, "url": service.url, "up": up})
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
