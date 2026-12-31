//! The host-auth routes: the status page, the status and row JSON, the manual probe, and each login's start, row check and
//! input routes.

use std::path::Path;
use std::sync::Arc;

use axum::Router;
use axum::extract::{Path as RoutePath, Query, State};
use axum::http::request::Parts;
use axum::response::Response;
use charliebot_compat::host_auth_page::PAGE_PATH;
use charliebot_compat::responses::{self, Failure};
use charliebot_compat::routing::{get_only, post_only};
use charliebot_services::FeatureContext;
use charliebot_tasks::dispatch::Dispatcher;
use http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;

use crate::already_signed_in;
use crate::browser_login::{self, InputRefused, StartAnswer, StartFailed};
use crate::concurrent_wait;
use crate::config::{self, BrowserLoginConfig};
use crate::host_auth::{self, AliasNotInConfig, RoundSlot};
use crate::link_probe;
use crate::page;
use crate::readback_task;
use crate::redirect::{see_other, see_other_to, unusable_link};
use crate::route_paths::{LOGIN_INPUT_PATH, LOGIN_START_PATH, ROW_CHECK_PATH, ROW_PATH};
use crate::rows;
use crate::sudo_api;
use crate::tailscale_borrow::Borrow;
use crate::timestamps;

#[cfg(not(test))]
use crate::probe::probe_host_fresh as host_probe;
#[cfg(test)]
use crate::test_support::bound_probe as host_probe;

/// The host-auth routes, registered with the application feature context as shared state.
pub fn routes(features: &Arc<FeatureContext>, dispatch: &Arc<Dispatcher>) -> Router {
  Router::new()
    .route(PAGE_PATH, get_only(host_auth_page))
    .route("/api/host-auth/status", get_only(host_auth_status))
    .route("/api/host-auth/probe", post_only(host_auth_probe))
    .route(ROW_PATH, get_only(host_auth_row))
    .route(ROW_CHECK_PATH, post_only(host_auth_row_check))
    .route(LOGIN_START_PATH, post_only(browser_login_start))
    .route(LOGIN_INPUT_PATH, post_only(browser_login_input))
    .with_state(Arc::clone(features))
    .merge(sudo_api::routes(features, dispatch))
}

/// The paths the routes answer, for the trailing-slash redirect: a slashed form of one of them redirects to it.
pub fn matches(path: &str) -> bool {
  if matches!(path, PAGE_PATH | "/api/host-auth/status" | "/api/host-auth/probe") {
    return true;
  }
  login_action_name(path, "start").or_else(|| login_action_name(path, "input")).is_some()
    || row_id_of(path).is_some()
    || sudo_api::matches(path)
}

/// The login name of `/api/host-auth/logins/{name}/<action>`: one non-empty segment, as matchit's parameter captures.
fn login_action_name<'a>(path: &'a str, action: &str) -> Option<&'a str> {
  let name =
    path.strip_prefix("/api/host-auth/logins/")?.strip_suffix(action)?.strip_suffix('/')?;
  (!name.is_empty() && !name.contains('/')).then_some(name)
}

/// The row id of `/api/host-auth/rows/{id}` or `/api/host-auth/rows/{id}/check`: one non-empty segment.
fn row_id_of(path: &str) -> Option<&str> {
  let rest = path.strip_prefix("/api/host-auth/rows/")?;
  let rest = rest.strip_suffix('/').unwrap_or(rest);
  let id = rest.strip_suffix("/check").unwrap_or(rest);
  (!id.is_empty() && !id.contains('/')).then_some(id)
}

/// The browser logins of the config, in config order.
fn load_logins(features: &FeatureContext) -> anyhow::Result<Vec<BrowserLoginConfig>> {
  let cfg = features.config.get()?;
  config::browser_logins(&cfg)
}

/// The ssh aliases of the hosts in Tailscale's check mode, from the same config read as the logins.
fn load_tailscale_hosts(features: &FeatureContext) -> anyhow::Result<Vec<String>> {
  let cfg = features.config.get()?;
  Ok(host_auth::check_mode_hosts(&cfg, &host_auth::ssh_config_path()))
}

/// `host_auth.tailscale_check_hosts` as the config lists it, which decides what a row says about renewal.
fn load_check_hosts(features: &FeatureContext) -> anyhow::Result<Vec<String>> {
  let cfg = features.config.get()?;
  Ok(config::tailscale_check_hosts(&cfg))
}

/// `GET /host-auth`: the standing page, rendered from the state file and the config. It runs no check: each login's row
/// is checked by the browser after the page is shown.
async fn host_auth_page(State(features): State<Arc<FeatureContext>>, request: Parts) -> Response {
  let rendered = tokio::task::spawn_blocking(move || {
    let state_path = host_auth::default_state_path()
      .map_err(|error| Failure::new("Exception", error.to_string()))?;
    let state = host_auth::load_state(&state_path);
    page::render(&features, &state, timestamps::utc_now(), &request)
  })
  .await
  .expect("rendering the host-auth page does not panic");
  match rendered {
    Ok(mut response) => {
      responses::refuse_framing(&mut response);
      response
    }
    Err(failure) => responses::internal_error(&failure.kind, failure.detail),
  }
}

/// `GET /api/host-auth/status`: the state file, with the table's `rows` and the `summary` of the rows that need the user
/// and the broken rows.
async fn host_auth_status(State(features): State<Arc<FeatureContext>>) -> Response {
  let logins = match load_logins(&features) {
    Ok(logins) => logins,
    Err(error) => return failure(error),
  };
  let check_hosts = match load_check_hosts(&features) {
    Ok(check_hosts) => check_hosts,
    Err(error) => return failure(error),
  };
  let body = tokio::task::spawn_blocking(move || -> anyhow::Result<Value> {
    let (state_path, config_path) = host_auth::default_paths()?;
    status_body(&state_path, &config_path, &logins, &check_hosts, timestamps::utc_now())
  })
  .await
  .expect("reading the host-auth status does not panic");
  match body {
    Ok(value) => responses::json(StatusCode::OK, &value),
    Err(error) => failure(error),
  }
}

/// The status body: the state, with its `rows` and `summary` added.
pub fn status_body(
  state_path: &Path,
  config_path: &Path,
  logins: &[BrowserLoginConfig],
  check_hosts: &[String],
  now: OffsetDateTime,
) -> anyhow::Result<Value> {
  let mut state = host_auth::load_state(state_path);
  let ssh_hosts = host_auth::readable_ssh_hosts(config_path);
  let rows = rows::rows(&state, ssh_hosts.as_ref(), logins, check_hosts, now)?;
  let due = rows::renewal_due(&state, ssh_hosts.as_ref(), logins, check_hosts, now)?;
  let summary = rows::summary(&rows, &due);
  state.insert("rows".to_string(), Value::Array(rows));
  state.insert("summary".to_string(), summary);
  Ok(Value::Object(state))
}

/// `GET /api/host-auth/rows/{id}`: one row as the table shows it, from the state and the live attempt.
async fn host_auth_row(
  State(features): State<Arc<FeatureContext>>,
  RoutePath(id): RoutePath<String>,
) -> Response {
  let logins = match load_logins(&features) {
    Ok(logins) => logins,
    Err(error) => return failure(error),
  };
  let check_hosts = match load_check_hosts(&features) {
    Ok(check_hosts) => check_hosts,
    Err(error) => return failure(error),
  };
  let lookup = id.clone();
  let found = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<Value>> {
    let (state_path, config_path) = host_auth::default_paths()?;
    let state = host_auth::load_state(&state_path);
    let ssh_hosts = host_auth::readable_ssh_hosts(&config_path);
    let now = timestamps::utc_now();
    rows::row(&state, ssh_hosts.as_ref(), &logins, &check_hosts, &lookup, now)
  })
  .await
  .expect("reading a host-auth row does not panic");
  match found {
    Ok(Some(row)) => responses::json(StatusCode::OK, &row),
    Ok(None) => no_such_row(&id),
    Err(error) => failure(error),
  }
}

/// The query of a row check. `link_probe=true` also runs the login's link probe, which the self-check asks for, and
/// only for a login whose row shows that it needs approval. The page's row refresh sends no query, so it checks the
/// readback only.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckQuery {
  #[serde(default)]
  link_probe: bool,
}

/// `POST /api/host-auth/rows/{id}/check`: run the row's check, persist its result, and answer the row.
async fn host_auth_row_check(
  State(features): State<Arc<FeatureContext>>,
  RoutePath(id): RoutePath<String>,
  Query(query): Query<CheckQuery>,
) -> Response {
  let logins = match load_logins(&features) {
    Ok(logins) => logins,
    Err(error) => return failure(error),
  };
  let tailscale = match load_tailscale_hosts(&features) {
    Ok(tailscale) => tailscale,
    Err(error) => return failure(error),
  };
  let check_hosts = match load_check_hosts(&features) {
    Ok(check_hosts) => check_hosts,
    Err(error) => return failure(error),
  };
  let outcome: anyhow::Result<Option<Value>> = async {
    let (state_path, config_path) = host_auth::default_paths()?;
    let answer = rows::check_row(
      &state_path,
      &config_path,
      &logins,
      &tailscale,
      &id,
      query.link_probe,
      host_probe,
    );
    if answer.await?.is_none() {
      return Ok(None);
    }
    let state = host_auth::load_state(&state_path);
    let ssh_hosts = host_auth::readable_ssh_hosts(&config_path);
    let now = timestamps::utc_now();
    rows::row(&state, ssh_hosts.as_ref(), &logins, &check_hosts, &id, now)
  }
  .await;
  match outcome {
    Ok(Some(row)) => responses::json(StatusCode::OK, &row),
    Ok(None) => no_such_row(&id),
    Err(error) => alias_failure(&id, &logins, error),
  }
}

/// The answer of a check whose ssh alias the config does not hold. A configured login's row stays listed, so its
/// answer is a 409 that names the login and the alias. A host row answers 404: the check has just dropped the host from
/// the state. Any other error is a 500.
fn alias_failure(id: &str, logins: &[BrowserLoginConfig], error: anyhow::Error) -> Response {
  if error.downcast_ref::<AliasNotInConfig>().is_none() {
    return failure(error);
  }
  let status =
    if rows::is_login_row(id, logins) { StatusCode::CONFLICT } else { StatusCode::NOT_FOUND };
  responses::http_exception_with_detail(status, &format!("{error:#}"))
}

/// `POST /api/host-auth/probe`: start a forced round unless one runs, and return to the page either way.
async fn host_auth_probe(State(features): State<Arc<FeatureContext>>) -> Response {
  let logins = match load_logins(&features) {
    Ok(logins) => logins,
    Err(error) => return failure(error),
  };
  let tailscale = match load_tailscale_hosts(&features) {
    Ok(tailscale) => tailscale,
    Err(error) => return failure(error),
  };
  if let Some(slot) = RoundSlot::claim() {
    tokio::spawn(manual_round(slot, logins, tailscale));
  }
  see_other()
}

/// The manual round: forced, with its failure logged. The slot is released when the round ends.
async fn manual_round(_slot: RoundSlot, logins: Vec<BrowserLoginConfig>, tailscale: Vec<String>) {
  let outcome = async {
    let (state_path, config_path) = host_auth::default_paths()?;
    host_auth::run_round(true, &state_path, &config_path, &logins, &Borrow::new(&tailscale))
      .await?;
    anyhow::Ok(())
  }
  .await;
  if let Err(error) = outcome {
    tracing::error!(error = %format!("{error:#}"), "host_auth_manual_round_failed");
  }
}

/// `POST /api/host-auth/logins/{name}/start`: start the named login and redirect to its approval link. It answers 200
/// with the already-signed-in page when the login gives no link and its check passes, 409 with the concurrent-wait page
/// when another Okta authorization holds the router, and 502 with the failure body when the login gives no link and is
/// not signed in, or gives a link that cannot be a redirect location.
async fn browser_login_start(
  State(features): State<Arc<FeatureContext>>,
  RoutePath(name): RoutePath<String>,
) -> Response {
  let logins = match load_logins(&features) {
    Ok(logins) => logins,
    Err(error) => return failure(error),
  };
  let Some(login) = logins.iter().find(|login| login.name == name) else {
    return no_such_login(&name);
  };
  let tailscale = match load_tailscale_hosts(&features) {
    Ok(tailscale) => tailscale,
    Err(error) => return failure(error),
  };
  // The row's own checks end before the login starts, so they hold no router or port the login needs.
  if let Err(error) = readback_task::end_check(&name).await {
    return failure(anyhow::Error::from(error));
  }
  if let Err(error) = link_probe::end(&name).await {
    return failure(anyhow::Error::from(error));
  }
  match browser_login::start_login(login, &logins, &tailscale).await {
    Ok(StartAnswer::Link(link)) => match see_other_to(&link) {
      Ok(redirect) => redirect,
      Err(error) => unusable_link(&name, &error),
    },
    Ok(StartAnswer::SignedIn) => match check_end_of(&features, &logins, login) {
      Ok(end) => already_signed_in::response(&login.name, &login.label, end.as_deref()),
      Err(error) => failure(error),
    },
    Err(StartFailed::ConcurrentWait) => {
      concurrent_wait::response(&concurrent_wait::holders(&logins, &tailscale, &name))
    }
    Err(StartFailed::Failed(body)) => responses::plain_text(StatusCode::BAD_GATEWAY, &body),
  }
}

/// [`rows::pending_check_end`] of `login`, from the current state and config.
fn check_end_of(
  features: &FeatureContext,
  logins: &[BrowserLoginConfig],
  login: &BrowserLoginConfig,
) -> anyhow::Result<Option<String>> {
  let state = host_auth::read_state(&host_auth::default_state_path()?)?;
  let check_hosts = load_check_hosts(features)?;
  rows::pending_check_end(&state, logins, login, &check_hosts, timestamps::utc_now())
}

/// `POST /api/host-auth/logins/{name}/input`: write the body's `value` to the login that waits for it, once. The value
/// goes to the login and nowhere else: no log line, state file or response carries it.
async fn browser_login_input(
  State(features): State<Arc<FeatureContext>>,
  RoutePath(name): RoutePath<String>,
  body: String,
) -> Response {
  let login = match login_named(&features, &name) {
    Ok(Some(login)) => login,
    Ok(None) => return no_such_login(&name),
    Err(error) => return failure(error),
  };
  if login.input_prompt.is_none() {
    return responses::http_exception_with_detail(
      StatusCode::CONFLICT,
      &format!("login '{name}' takes no input"),
    );
  }
  let Some(value) = input_value(&body) else {
    return responses::http_exception_with_detail(
      StatusCode::BAD_REQUEST,
      "the body must be {\"value\": one non-empty line}",
    );
  };
  match browser_login::give_input(&login.name, value).await {
    Ok(()) => responses::json(StatusCode::OK, &json!({ "ok": true })),
    Err(InputRefused::NotAwaiting) => responses::http_exception_with_detail(
      StatusCode::CONFLICT,
      &format!("login '{name}' is not waiting for a value"),
    ),
    Err(InputRefused::Write(error)) => {
      tracing::error!(login = %name, error = %error, "browser_login_input_failed");
      responses::internal_error(
        "OSError",
        "the value could not be written to the login".to_string(),
      )
    }
  }
}

/// The value of an input body, `{"value": string}`: one non-empty line with its surrounding spaces trimmed. A body that
/// does not parse, or a value that is empty or holds a line break, is refused with no part of the body in the answer.
fn input_value(body: &str) -> Option<String> {
  let parsed: Value = serde_json::from_str(body).ok()?;
  let value = parsed.get("value")?.as_str()?.trim();
  (!value.is_empty() && !value.contains(['\n', '\r'])).then(|| value.to_string())
}

/// The login `name` names in the current config, copied out, or `None` when no login has that name.
fn login_named(
  features: &FeatureContext,
  name: &str,
) -> anyhow::Result<Option<BrowserLoginConfig>> {
  Ok(load_logins(features)?.into_iter().find(|login| login.name == name))
}

/// The 404 answer for a login name the config does not hold.
fn no_such_login(name: &str) -> Response {
  responses::http_exception_with_detail(
    StatusCode::NOT_FOUND,
    &format!("no browser login named '{name}'"),
  )
}

/// The 404 answer for a row id the table does not hold.
fn no_such_row(id: &str) -> Response {
  responses::http_exception_with_detail(
    StatusCode::NOT_FOUND,
    &format!("no host-auth row named '{id}'"),
  )
}

/// `ServerErrorMiddleware`'s answer to a handler that raised.
fn failure(error: anyhow::Error) -> Response {
  responses::internal_error("Exception", format!("{error:#}"))
}

#[cfg(test)]
#[path = "api_tests.rs"]
pub(crate) mod tests;
