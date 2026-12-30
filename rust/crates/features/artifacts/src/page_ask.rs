//! `POST /api/artifacts/page-ask`: one question about a passage of an artifact page, answered in place by a small model.
//!
//! The server reads the page file itself, under the rule of the page view, and the model sees the page's text, the
//! passage and the question, with no tools. Nothing is written: no message, event or record reaches a session. A request
//! that the client drops ends the model call.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use axum::Router;
use axum::extract::State;
use axum::response::Response;
use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::tool_less_pool::{ToolLessCall, tool_less_text};
use charliebot_compat::extract::ValidatedJson;
use charliebot_compat::{file_urls, responses, routing};
use charliebot_core::config::CallClass;
use charliebot_services::FeatureContext;
use charliebot_tasks::cold_read;
use charliebot_tasks::prompts::prompt_doc_path;
use charliebot_tasks::spawner_prompt::read_prompt_text;
use http::StatusCode;
use serde::Deserialize;
use serde_json::json;

use crate::artifact_view::resolve_target;

pub(crate) const PAGE_ASK_PATH: &str = "/api/artifacts/page-ask";
const PROMPT_FILE: &str = "page_ask.md";
/// The cap on the model call. The comment box gives up after the same time.
const ASK_TIMEOUT: Duration = Duration::from_secs(60);
const NOT_A_PAGE: &str = "page is not a session artifact page";

#[derive(Clone)]
struct RouteState {
  features: Arc<FeatureContext>,
  pool: Arc<BackendPool>,
}

pub(crate) fn routes(features: &Arc<FeatureContext>, pool: &Arc<BackendPool>) -> Router {
  let state = RouteState { features: Arc::clone(features), pool: Arc::clone(pool) };
  Router::new().route(PAGE_ASK_PATH, routing::post_only(page_ask)).with_state(state)
}

/// The page's link path, the passage and its section as a comment quotes them, and the question.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AskBody {
  page: String,
  quote: String,
  context: String,
  question: String,
}

/// `{"answer": "<text>"}`. An empty question and a page that the page view does not serve are refused with no model
/// call.
async fn page_ask(
  State(state): State<RouteState>,
  ValidatedJson(body): ValidatedJson<AskBody>,
) -> Response {
  if body.question.trim().is_empty() {
    return refusal(StatusCode::UNPROCESSABLE_ENTITY, "the question is empty");
  }
  match answer(state, body).await {
    Ok(Some(answer)) => responses::json(StatusCode::OK, &json!({ "answer": answer })),
    Ok(None) => refusal(StatusCode::BAD_REQUEST, NOT_A_PAGE),
    Err(error) => {
      tracing::warn!(error = %format!("{error:#}"), "page_ask_failed");
      refusal(StatusCode::BAD_GATEWAY, "the model did not answer")
    }
  }
}

fn refusal(status: StatusCode, detail: &str) -> Response {
  responses::http_exception_with_detail(status, detail)
}

/// The model's answer, or `None` when `body.page` names no page the view serves.
async fn answer(state: RouteState, body: AskBody) -> anyhow::Result<Option<String>> {
  let cfg = state.features.config.get()?;
  let sessions_dir = cfg.sessions_dir();
  let link = body.page.clone();
  let text = tokio::task::spawn_blocking(move || {
    let Ok(Some(path)) = file_urls::host_file(Some(&link)) else { return Ok(None) };
    page_text(&sessions_dir, path)
  })
  .await??;
  let Some(text) = text else { return Ok(None) };
  let prompt_path = prompt_doc_path(PROMPT_FILE);
  let system = read_prompt_text(&state.features.services.repo_root, &prompt_path)
    .map_err(|error| anyhow::anyhow!("reading {prompt_path}: {error:?}"))?;
  let prompt = format!(
    "PAGE TEXT\n{text}\n\nSECTION\n{}\n\nPASSAGE\n{}\n\nQUESTION\n{}",
    body.context,
    body.quote,
    body.question.trim()
  );
  let call = ToolLessCall {
    cfg: &cfg,
    registry: Arc::clone(&state.features.hooks),
    base_env: &state.features.services.agent_base.values,
    pool: state.pool,
    class: CallClass::ColdRead,
    timeout: ASK_TIMEOUT,
  };
  Ok(Some(tool_less_text(&call, &prompt, &system).await?.text))
}

/// The text of the HTML artifact page at `path`, under the page view's own rule.
fn page_text(sessions_dir: &std::path::Path, path: PathBuf) -> anyhow::Result<Option<String>> {
  let path = path.to_str().context("the page path is not UTF-8")?;
  let Ok(Some((page, _))) = resolve_target(sessions_dir, path, None) else { return Ok(None) };
  let source = fs::read_to_string(&page).with_context(|| format!("reading {}", page.display()))?;
  Ok(Some(cold_read::text_with_folds_open(&source)?))
}

#[cfg(test)]
#[path = "page_ask_tests.rs"]
mod tests;
