//! The package's registrations: the extension's WebSocket, the command route, the "Connect Chrome" page with the
//! extension's download, and the home card.

use std::sync::{Arc, LazyLock};

use axum::extract::State;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use charliebot_compat::mimetypes_table::APPLICATION_ZIP;
use charliebot_compat::responses;
use charliebot_compat::routing::{get_only, post_only};
use charliebot_services::caller::resolve_caller;
use charliebot_services::caller_identity::CallerIdentity;
use charliebot_services::pages::{HomeCard, WEB_DIR_NAME, package_directory};
use charliebot_services::templating::STATIC_ASSET_VERSION_KEY;
use charliebot_services::{FeatureContext, HookError, RuntimeHooks, WebSocketRequest};
use futures_util::future::BoxFuture;
use http::{HeaderMap, HeaderValue, StatusCode, header};
use serde_json::{Value, json};

use crate::command::{Action, Command, valid_site};
use crate::hub::{Answer, Hub};
use crate::{code, socket, ticket, zip};

const PAGE_PATH: &str = "/browser/connect";
const ZIP_PATH: &str = "/browser/connect/extension.zip";
pub(crate) const COMMAND_PATH: &str = "/api/browser/command";

pub const PACKAGE: &str = "features.browser";

/// The extension's files under the package's `extension/` directory, as the download holds them.
const EXTENSION: &[&str] =
  &["manifest.json", "background.js", "used.js", "options.html", "options.js", "icon.png"];

static HUB: LazyLock<Hub> = LazyLock::new(Hub::new);

pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.extension_websocket("/ws/browser", browser_websocket)?;
  registry.router(
    |features| routes(features, &HUB),
    |path| [PAGE_PATH, ZIP_PATH, COMMAND_PATH].contains(&path),
  )?;
  registry.home_card(HomeCard {
    name: "Connect Chrome",
    url: PAGE_PATH,
    description: "Share a Chrome window on your computer with the agents here.",
  })
}

fn browser_websocket(
  features: Arc<FeatureContext>,
  request: WebSocketRequest,
) -> BoxFuture<'static, Response> {
  Box::pin(socket::serve(&HUB, features, request))
}

fn routes(features: &Arc<FeatureContext>, hub: &'static Hub) -> Router {
  Router::new()
    .route(PAGE_PATH, get_only(connect_page))
    .route(ZIP_PATH, get_only(extension_zip))
    .route(
      COMMAND_PATH,
      post_only(
        move |State(features): State<Arc<FeatureContext>>, headers: HeaderMap, Json(body)| {
          command(hub, features, headers, body)
        },
      ),
    )
    .with_state(Arc::clone(features))
}

fn refusal(status: StatusCode, detail: &str) -> Response {
  responses::json(status, &json!({ "detail": detail }))
}

/// Every command needs the token of a live run. A `wait` may show a step ticket instead: a trigger's command goes on
/// after the run that registered it has ended, and the ticket reads the word of its one step and does nothing else.
async fn command(
  hub: &'static Hub,
  features: Arc<FeatureContext>,
  headers: HeaderMap,
  mut command: Command,
) -> Response {
  if !valid_site(&command.site) {
    return refusal(StatusCode::BAD_REQUEST, "SITE holds lower-case letters, digits and hyphens");
  }
  let key = match features
    .credentials
    .get()
    .map_err(|error| error.to_string())
    .and_then(|held| held.access_key().map_err(|error| error.to_string()))
  {
    Ok(Some(key)) => key,
    Ok(None) => return refusal(StatusCode::FORBIDDEN, "this server has no access key"),
    Err(detail) => return responses::internal_error("ValueError", detail),
  };
  let shown = command.ticket.take();
  let step = match shown.filter(|_| matches!(command.action, Action::Wait)) {
    Some(shown) => match ticket::step(&shown, &key, &command.site) {
      Some(step) => Some(step),
      None => return refusal(StatusCode::UNAUTHORIZED, "the step ticket is not valid here"),
    },
    None => match resolve_caller(&headers, &features) {
      Ok(CallerIdentity::Agent { .. }) => None,
      Ok(_) => return refusal(StatusCode::FORBIDDEN, "only an agent run commands the browser"),
      Err(refused) => return refused,
    },
  };
  // A wait that showed a ticket gets none back: the ticket keeps its own expiry.
  let renews = step.is_none();
  let site = command.site.clone();
  let asks = matches!(command.action, Action::Ask { .. });
  let (answer, step) = if matches!(command.action, Action::Wait) {
    hub.wait(&site, step).await
  } else {
    let answer = hub.run(command).await;
    let step = match &answer {
      Answer::Done(value) if asks => value["step"].as_str().map(str::to_string),
      _ => None,
    };
    (answer, step)
  };
  let mut body = match answer {
    Answer::Done(value) => value,
    Answer::Word(word) => json!({ "word": word }),
    Answer::Pending => json!({}),
    Answer::Error(error) => return refusal(StatusCode::BAD_REQUEST, &error),
  };
  if renews && let Some(step) = step {
    body["ticket"] = Value::String(ticket::issue(&key, &site, &step));
  }
  responses::json(StatusCode::OK, &body)
}

/// The page shows the secret that admits an extension, so it opens for the user's login alone.
async fn connect_page(
  State(features): State<Arc<FeatureContext>>,
  caller: CallerIdentity,
  request: Parts,
) -> Response {
  if let Some(detail) = caller.user_step_refusal("opening \"Connect Chrome\"") {
    return refusal(StatusCode::FORBIDDEN, &detail);
  }
  match render_page(&features, &request) {
    Ok(mut response) => {
      responses::refuse_framing(&mut response);
      response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
      response
    }
    Err(detail) => responses::internal_error("RuntimeError", detail),
  }
}

fn render_page(features: &FeatureContext, request: &Parts) -> Result<Response, String> {
  let key = features
    .credentials
    .get()
    .map_err(|error| error.to_string())?
    .access_key()
    .map_err(|error| error.to_string())?;
  let templating = &features.services.templating;
  let version = templating.static_asset_version().map_err(|error| error.to_string())?;
  let mut context = json!({ "secret": key.as_deref().map(code::secret) });
  context[STATIC_ASSET_VERSION_KEY] = Value::String(version);
  templating
    .render_page(features, "browser_connect.html", &context, request)
    .map_err(|error| error.to_string())
}

async fn extension_zip(
  State(features): State<Arc<FeatureContext>>,
  caller: CallerIdentity,
) -> Response {
  if let Some(detail) = caller.user_step_refusal("downloading the extension") {
    return refusal(StatusCode::FORBIDDEN, &detail);
  }
  let web = features.services.repo_root.served_root(WEB_DIR_NAME);
  let directory = package_directory(&web, PACKAGE).join("extension");
  let files: Result<Vec<_>, _> = EXTENSION
    .iter()
    .map(|name| std::fs::read(directory.join(name)).map(|data| (*name, data)))
    .collect();
  match files {
    Ok(files) => (
      [
        (header::CONTENT_TYPE, APPLICATION_ZIP),
        (header::CONTENT_DISPOSITION, "attachment; filename=\"charliebot-chrome.zip\""),
      ],
      zip::stored(&files),
    )
      .into_response(),
    Err(error) => responses::internal_error("OSError", error.to_string()),
  }
}

#[cfg(test)]
mod tests;
