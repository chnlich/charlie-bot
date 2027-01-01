//! A question about a passage of an artifact page, answered by a read-only agent: `POST /api/artifacts/page-ask` starts
//! it and returns its id, and `GET /api/artifacts/page-ask/{id}` reads its present step or its answer. Both answer the
//! operator alone.
//!
//! The server reads the page file itself, under the rule of the page view. One lookup run of the class `cold_read` gets
//! the page's path and text, the section, the passage and the question; it reads what the answer needs and can change
//! nothing. The question lives in memory ([`jobs`]) and runs on when the reader leaves. No message, event or record
//! reaches a session.

mod jobs;
mod words;

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use anyhow::Context;
use axum::Router;
use axum::extract::{FromRequestParts, Path as AxumPath, State};
use axum::response::Response;
use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::tool_less_pool::{LookupError, ToolLessCall, lookup_text};
use charliebot_compat::extract::ValidatedJson;
use charliebot_compat::{file_urls, responses, routing};
use charliebot_core::config::{CREDENTIALS_FILENAME, CallClass, CharlieBotConfig};
use charliebot_core::home::{CHARLIEBOT_HOME_ENV, CREDENTIALS_FILE};
use charliebot_core::secret_mask::{SecretMask, load_listed};
use charliebot_services::backend::{Env, LookupCall, LookupRequest};
use charliebot_services::{FeatureContext, caller};
use charliebot_tasks::cold_read;
use charliebot_tasks::prompts::prompt_doc_path;
use charliebot_tasks::spawner_prompt::read_prompt_text;
use http::StatusCode;
use http::request::Parts;
use regex::Regex;
use serde::Deserialize;
use serde_json::json;

use self::jobs::{Jobs, Lookup, State as JobState};
use crate::artifact_view::resolve_target;

pub(crate) const PAGE_ASK_PATH: &str = "/api/artifacts/page-ask";
pub(crate) const PAGE_ASK_READ_PATH: &str = "/api/artifacts/page-ask/{id}";
const PROMPT_FILE: &str = "page_ask.md";
/// The cap on one question's run.
const ASK_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const NOT_A_PAGE: &str = "page is not a session artifact page";

#[derive(Clone)]
struct RouteState {
  features: Arc<FeatureContext>,
  pool: Arc<BackendPool>,
  jobs: Arc<Jobs>,
}

/// The mark that the operator sent the request. Any other caller is refused before the route reads the body: the run
/// reads with the operator's own logins.
struct Operator;

impl FromRequestParts<RouteState> for Operator {
  type Rejection = Response;

  async fn from_request_parts(parts: &mut Parts, state: &RouteState) -> Result<Self, Response> {
    let caller = caller::resolve_caller(&parts.headers, &state.features)?;
    match caller.user_step_refusal("asking about a page") {
      Some(detail) => Err(refusal(StatusCode::FORBIDDEN, &detail)),
      None => Ok(Operator),
    }
  }
}

pub(crate) fn routes(features: &Arc<FeatureContext>, pool: &Arc<BackendPool>) -> Router {
  let state =
    RouteState { features: Arc::clone(features), pool: Arc::clone(pool), jobs: Arc::default() };
  Router::new()
    .route(PAGE_ASK_PATH, routing::post_only(page_ask))
    .route(PAGE_ASK_READ_PATH, routing::get_only(page_answer))
    .with_state(state)
}

/// The page's link path, the passage and its section as a comment quotes them, and the question.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AskBody {
  page: String,
  quote: String,
  context: String,
  question: String,
  #[serde(default)]
  earlier: Vec<Exchange>,
}

#[derive(Deserialize, serde::Serialize)]
struct Exchange {
  question: String,
  answer: String,
}

impl AskBody {
  fn history(&self) -> &[Exchange] {
    let mut remaining = 32 * 1024;
    let mut start = self.earlier.len();
    for turn in self.earlier.iter().rev().take(32) {
      let size = turn.question.len() + turn.answer.len();
      if size > remaining {
        break;
      }
      remaining -= size;
      start -= 1;
    }
    &self.earlier[start..]
  }
}

/// `{"id": "<id>"}` of a started question. An empty question and a page that the page view does not serve are refused
/// with no model call.
async fn page_ask(
  _: Operator,
  State(state): State<RouteState>,
  ValidatedJson(body): ValidatedJson<AskBody>,
) -> Response {
  if body.question.trim().is_empty() {
    return refusal(StatusCode::UNPROCESSABLE_ENTITY, "the question is empty");
  }
  match prepare(&state, body).await {
    Ok(Some(question)) => {
      let Some(id) = state.jobs.start() else {
        return refusal(StatusCode::TOO_MANY_REQUESTS, "too many questions are running");
      };
      let started = id.clone();
      tokio::spawn(async move {
        let end = question.run(&state, &started).await;
        state.jobs.end(&started, end);
      });
      responses::json(StatusCode::OK, &json!({ "id": id }))
    }
    Ok(None) => refusal(StatusCode::BAD_REQUEST, NOT_A_PAGE),
    Err(error) => {
      tracing::warn!(error = %format!("{error:#}"), "page_ask_failed");
      refusal(StatusCode::INTERNAL_SERVER_ERROR, "the server could not read the page")
    }
  }
}

async fn page_answer(
  _: Operator,
  State(state): State<RouteState>,
  AxumPath(id): AxumPath<String>,
) -> Response {
  match state.jobs.read(&id) {
    Some(snapshot) => responses::json(StatusCode::OK, &json!(snapshot)),
    None => refusal(StatusCode::NOT_FOUND, "no such question"),
  }
}

fn refusal(status: StatusCode, detail: &str) -> Response {
  responses::http_exception_with_detail(status, detail)
}

/// A question ready to run.
struct Question {
  cfg: Arc<CharlieBotConfig>,
  page: PathBuf,
  prompt: String,
  system: String,
}

/// The question of `body`, or `None` when `body.page` names no page the view serves.
async fn prepare(state: &RouteState, body: AskBody) -> anyhow::Result<Option<Question>> {
  let cfg = state.features.config.get()?;
  let sessions_dir = cfg.sessions_dir();
  let link = body.page.clone();
  let found = tokio::task::spawn_blocking(move || {
    let Ok(Some(path)) = file_urls::host_file(Some(&link)) else { return Ok(None) };
    page_text(&sessions_dir, path)
  })
  .await??;
  let Some((page, text)) = found else { return Ok(None) };
  let prompt_path = prompt_doc_path(PROMPT_FILE);
  let system = read_prompt_text(&state.features.services.repo_root, &prompt_path)
    .map_err(|error| anyhow::anyhow!("reading {prompt_path}: {error:?}"))?;
  let prompt = format!(
    "PAGE PATH\n{}\n\nPAGE TEXT\n{text}\n\nSECTION\n{}\n\nPASSAGE\n{}\n\nEARLIER\n{}\n\nQUESTION\n{}",
    page.display(),
    body.context,
    body.quote,
    serde_json::to_string(body.history())?,
    body.question.trim()
  );
  Ok(Some(Question { cfg, page, prompt, system }))
}

/// The files of this host's configuration that hold credentials.
fn secret_files(cfg: &CharlieBotConfig) -> Vec<PathBuf> {
  let home = &cfg.charliebot_home;
  // The last two are patterns: the key files that a profile home keeps beside its credentials.
  let mut files =
    vec![home.join(CREDENTIALS_FILENAME), home.join("*.env"), home.join("secrets/**")];
  files.extend(load_listed(home).files);
  files.extend(
    cfg.accounts.claude.iter().map(|account| Path::new(&account.config_dir).join(CREDENTIALS_FILE)),
  );
  files
}

/// The calls of a run: those in flight by id, and the lookups that it made.
#[derive(Default)]
struct Made {
  running: HashMap<String, Lookup>,
  lookups: Vec<Lookup>,
}

impl Question {
  /// Runs the question to its end, reporting each step to the job `id`.
  async fn run(&self, state: &RouteState, id: &str) -> JobState {
    let call = ToolLessCall {
      cfg: &self.cfg,
      registry: Arc::clone(&state.features.hooks),
      base_env: &self.env(state),
      pool: Arc::clone(&state.pool),
      class: CallClass::ColdRead,
      timeout: ASK_TIMEOUT,
    };
    let secret_files = secret_files(&self.cfg);
    let made: Arc<Mutex<Made>> = Arc::default();
    let request = || {
      // A later member starts over, so its note lists its own lookups.
      *made.lock().expect("the lookup list is not poisoned") = Default::default();
      let (made, jobs, id, page) =
        (Arc::clone(&made), Arc::clone(&state.jobs), id.to_string(), self.page.clone());
      let on_call = move |step: LookupCall| {
        let mut made = made.lock().expect("the lookup list is not poisoned");
        match step {
          LookupCall::Started { id: call, tool, input } => {
            if let Some(lookup) = words::lookup(&tool, &input, &page) {
              jobs.step(&id, lookup.text.clone());
              made.running.insert(call, lookup);
            }
          }
          LookupCall::Ended { id: call, refused } => {
            if let Some(lookup) = made.running.remove(&call)
              && !refused
            {
              made.lookups.push(lookup);
            }
          }
        }
      };
      LookupRequest {
        prompt: &self.prompt,
        system: &self.system,
        secret_files: &secret_files,
        on_call: Arc::new(on_call),
      }
    };
    let answer = lookup_text(&call, request).await;
    let lookups =
      std::mem::take(&mut made.lock().expect("the lookup list is not poisoned").lookups);
    match answer {
      Ok(answer) => self.shown(&answer.text, lookups),
      Err(LookupError::TimedOut) => failed("it ran for 5 minutes without finishing"),
      Err(LookupError::Failed(error)) => {
        tracing::warn!(error = %format!("{error:#}"), "page_ask_failed");
        failed("the model did not answer")
      }
    }
  }

  fn env(&self, state: &RouteState) -> Env {
    let mut env = state.features.services.agent_base.values.clone();
    env.insert(
      CHARLIEBOT_HOME_ENV.to_string(),
      self.cfg.charliebot_home.to_string_lossy().into_owned(),
    );
    env
  }

  /// The finished answer as the box may show it: dead links as plain text, stored secrets masked.
  fn shown(&self, answer: &str, lookups: Vec<Lookup>) -> JobState {
    let mask = match SecretMask::load(&self.cfg.charliebot_home) {
      Ok(mask) => mask,
      Err(error) => {
        tracing::warn!(error = %error, "page_ask_mask_failed");
        return failed("the stored secrets could not be read to hide them");
      }
    };
    let masked = |text: String| mask.mask_str(&text).unwrap_or(text);
    let lookups = lookups
      .into_iter()
      .map(|lookup| Lookup { text: masked(lookup.text), href: lookup.href.map(masked) })
      .collect();
    JobState::Done { answer: masked(words::safe_links(answer)), lookups }
  }
}

fn failed(cause: &str) -> JobState {
  JobState::Failed { error: cause.to_string() }
}

static ANCHOR: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r##"(?s)<a\s[^>]*?href="([^"#]+)[^"]*"[^>]*>(.*?)</a>"##)
    .expect("the anchor pattern compiles")
});

/// The path of the HTML artifact page at `path` and its text with each link's address, under the page view's own rule.
fn page_text(sessions_dir: &Path, path: PathBuf) -> anyhow::Result<Option<(PathBuf, String)>> {
  let path = path.to_str().context("the page path is not UTF-8")?;
  let Ok(Some((page, _))) = resolve_target(sessions_dir, path, None) else { return Ok(None) };
  let source = fs::read_to_string(&page).with_context(|| format!("reading {}", page.display()))?;
  let linked = ANCHOR.replace_all(&source, "$2 [$1]");
  let text = cold_read::text_with_folds_open(&linked)?;
  Ok(Some((page, text)))
}

#[cfg(test)]
#[path = "page_ask_tests.rs"]
mod tests;
