//! A question about a passage of an artifact page, answered by a read-only agent: `POST /api/artifacts/page-ask` starts
//! it and returns its id, `GET /api/artifacts/page-ask/{id}` reads its present step and text so far, or its answer, and
//! `GET /api/artifacts/page-ask?page=<link>` lists the answered questions of the page and of its older versions, and the
//! page's questions that still have no answer. All
//! answer the operator alone.
//!
//! The server reads the page file itself, under the rule of the page view. One lookup run of the class `cold_read` gets
//! the page's path and text, the section, the passage and the question; it reads what the answer needs and can change
//! nothing. The question lives in memory ([`jobs`]) and runs on when the reader leaves. Its answer is kept beside the
//! page ([`record`]). No message or event reaches a session.

mod jobs;
mod record;
mod words;

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use anyhow::Context;
use axum::Router;
use axum::extract::{FromRequestParts, Path as AxumPath, RawQuery, State};
use axum::response::Response;
use axum::routing::get;
use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::tool_less_pool::{LookupError, ToolLessCall, lookup_text};
use charliebot_compat::extract::ValidatedJson;
use charliebot_compat::urlquote::query_value;
use charliebot_compat::{file_urls, responses, routing};
use charliebot_core::config::{CREDENTIALS_FILENAME, CallClass, CharlieBotConfig};
use charliebot_core::home::{CHARLIEBOT_HOME_ENV, CREDENTIALS_FILE};
use charliebot_core::paths::realpath;
use charliebot_core::secret_mask::{SecretMask, load_listed};
use charliebot_services::backend::{Env, LookupRequest, LookupStep};
use charliebot_services::{FeatureContext, caller};
use charliebot_tasks::cold_read;
use charliebot_tasks::prompts::prompt_doc_path;
use charliebot_tasks::spawner_prompt::read_prompt_text;
use http::StatusCode;
use http::request::Parts;
use jiff::Timestamp;
use regex::Regex;
use serde::Deserialize;
use serde_json::json;

use self::jobs::{Asked, Jobs, State as JobState};
use self::record::{Lookup, PageRecords, Passage, Record};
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
    .route(
      PAGE_ASK_PATH,
      routing::refuse_other_methods(get(page_records).post(page_ask), "GET, POST"),
    )
    .route(PAGE_ASK_READ_PATH, routing::get_only(page_answer))
    .with_state(state)
}

/// The page's link path, the passage and its section as a comment quotes and finds them, and the question.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AskBody {
  page: String,
  quote: String,
  context: String,
  /// A tab opened before the page sent `before` and `occurrence` sends neither.
  before: Option<String>,
  #[serde(default)]
  occurrence: u32,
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
      let Some(id) = state.jobs.start(question.asked()) else {
        return refusal(StatusCode::TOO_MANY_REQUESTS, "too many questions are running");
      };
      let started = id.clone();
      tokio::spawn(async move { question.answer(&state, &started).await });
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

/// `{"records": [...], "open": [...]}`: the answered questions kept for the page that `page` links to and for its older
/// versions, and the page's own questions that the server holds with no answer.
async fn page_records(
  _: Operator,
  State(state): State<RouteState>,
  RawQuery(query): RawQuery,
) -> Response {
  let link = query.as_deref().and_then(|query| query_value(query, "page"));
  let sessions_dir = match state.features.config.get() {
    Ok(cfg) => cfg.sessions_dir(),
    Err(error) => {
      return responses::internal_error(responses::CONFIG_ERROR_CLASS, error.to_string());
    }
  };
  let jobs = Arc::clone(&state.jobs);
  let read = tokio::task::spawn_blocking(move || {
    let Some((page, records)) = served_page(&sessions_dir, link.as_deref())? else {
      return Ok(None);
    };
    // Before the records: a run writes its record and then ends, so a question that ends here is in one of the two.
    let open = jobs.open(&page);
    anyhow::Ok(Some((records.read()?, open)))
  })
  .await
  .map_err(anyhow::Error::from)
  .and_then(|read| read);
  match read {
    Ok(Some((records, open))) => {
      responses::json(StatusCode::OK, &json!({ "records": records, "open": open }))
    }
    Ok(None) => refusal(StatusCode::BAD_REQUEST, NOT_A_PAGE),
    Err(error) => {
      tracing::warn!(error = %format!("{error:#}"), "page_ask_records_failed");
      refusal(StatusCode::INTERNAL_SERVER_ERROR, "the server could not read the page's answers")
    }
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
  records: PageRecords,
  passage: Passage,
  question: String,
}

impl Question {
  /// The question as the list of its page shows it, masked as its record will be.
  fn asked(&self) -> Asked {
    let question = match secret_mask(&self.cfg) {
      Some(mask) => masked(&mask, self.question.clone()),
      // The operator's own words back to the operator; the run itself fails without the mask.
      None => self.question.clone(),
    };
    Asked { page: self.page.clone(), passage: self.passage.clone(), question }
  }
}

/// A run's answer as the box may show it, and the question with its secrets masked in the same way.
struct Shown {
  answer: String,
  lookups: Vec<Lookup>,
  question: String,
}

/// The question of `body`, or `None` when `body.page` names no page the view serves.
async fn prepare(state: &RouteState, body: AskBody) -> anyhow::Result<Option<Question>> {
  let cfg = state.features.config.get()?;
  let sessions_dir = cfg.sessions_dir();
  let link = body.page.clone();
  let found = tokio::task::spawn_blocking(move || {
    let Some((page, records)) = served_page(&sessions_dir, Some(&link))? else { return Ok(None) };
    let text = page_text(&page)?;
    anyhow::Ok(Some((page, records, text)))
  })
  .await??;
  let Some((page, records, text)) = found else { return Ok(None) };
  let prompt_path = prompt_doc_path(PROMPT_FILE);
  let system = read_prompt_text(&state.features.services.repo_root, &prompt_path)
    .map_err(|error| anyhow::anyhow!("reading {prompt_path}: {error:?}"))?;
  let before = body
    .before
    .as_deref()
    .map_or_else(String::new, |before| format!("\n\nWORDS BEFORE THE PASSAGE\n{before}"));
  let prompt = format!(
    "PAGE PATH\n{}\n\nPAGE TEXT\n{text}\n\nSECTION\n{}\n\nPASSAGE\n{}{before}\n\nEARLIER\n{}\n\nQUESTION\n{}",
    page.display(),
    body.context,
    body.quote,
    serde_json::to_string(body.history())?,
    body.question.trim()
  );
  let question = body.question.trim().to_string();
  let passage = Passage {
    quote: body.quote,
    context: body.context,
    before: body.before,
    occurrence: body.occurrence,
  };
  Ok(Some(Question { cfg, page, prompt, system, records, passage, question }))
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
  /// Runs the question to its end, keeps its answer and ends the job `id`.
  async fn answer(self, state: &RouteState, id: &str) {
    let shown = self.run(state, id).await;
    let seconds = state.jobs.seconds(id);
    let end = match shown {
      Ok(shown) => self.keep(shown, seconds).await,
      Err(cause) => JobState::Failed { error: cause.to_string() },
    };
    state.jobs.end(id, seconds, end);
  }

  /// The finished state of `shown`. It carries the answer's time when the record was written.
  async fn keep(self, shown: Shown, seconds: u64) -> JobState {
    let Self { records, passage, .. } = self;
    let record = Record {
      page: records.page().to_string(),
      passage,
      question: shown.question,
      answer: shown.answer,
      seconds,
      lookups: shown.lookups,
      answered_at: Timestamp::now().to_string(),
    };
    let written = tokio::task::spawn_blocking(move || {
      let written = records.append(&record);
      (record, written)
    })
    .await;
    let (record, written) = written.expect("the record write does not panic");
    let answered_at = match written {
      Ok(()) => Some(record.answered_at),
      Err(error) => {
        tracing::warn!(page = %record.page, error = %error, "page_ask_record_failed");
        None
      }
    };
    JobState::Done { answer: record.answer, lookups: record.lookups, answered_at }
  }

  /// Runs the question, reporting each step to the job `id`. The error is the cause that the box shows.
  async fn run(&self, state: &RouteState, id: &str) -> Result<Shown, &'static str> {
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
      // A later member starts over, so its note lists its own lookups and the box drops the earlier member's text.
      *made.lock().expect("the lookup list is not poisoned") = Default::default();
      state.jobs.so_far(id, None);
      LookupRequest {
        prompt: &self.prompt,
        system: &self.system,
        secret_files: &secret_files,
        on_step: self.follow(Arc::clone(&made), Arc::clone(&state.jobs), id.to_string()),
      }
    };
    let answer = lookup_text(&call, request).await;
    let lookups =
      std::mem::take(&mut made.lock().expect("the lookup list is not poisoned").lookups);
    match answer {
      Ok(answer) => self.shown(&answer.text, lookups),
      Err(LookupError::TimedOut) => Err("it ran for 5 minutes without finishing"),
      Err(LookupError::Failed(error)) => {
        tracing::warn!(error = %format!("{error:#}"), "page_ask_failed");
        Err("the model did not answer")
      }
    }
  }

  /// What the run's steps change: the calls in `made`, and what a read of the job `id` answers while it runs.
  fn follow(
    &self,
    made: Arc<Mutex<Made>>,
    jobs: Arc<Jobs>,
    id: String,
  ) -> Arc<dyn Fn(LookupStep) + Send + Sync> {
    let (cfg, page) = (Arc::clone(&self.cfg), self.page.clone());
    Arc::new(move |step| {
      let mut made = made.lock().expect("the lookup list is not poisoned");
      match step {
        LookupStep::Started { id: call, tool, input } => {
          if let Some(lookup) = words::lookup(&tool, &input, &page) {
            jobs.step(&id, lookup.text.clone());
            made.running.insert(call, lookup);
          }
        }
        LookupStep::Ended { id: call, refused } => {
          if let Some(lookup) = made.running.remove(&call)
            && !refused
          {
            made.lookups.push(lookup);
          }
        }
        LookupStep::Wrote(text) => {
          let shown = secret_mask(&cfg).map(|mask| masked(&mask, words::safe_links(&text)));
          jobs.so_far(&id, shown);
        }
      }
    })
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
  fn shown(&self, answer: &str, lookups: Vec<Lookup>) -> Result<Shown, &'static str> {
    let Some(mask) = secret_mask(&self.cfg) else {
      return Err("the stored secrets could not be read to hide them");
    };
    let lookups = lookups
      .into_iter()
      .map(|lookup| Lookup {
        text: masked(&mask, lookup.text),
        href: lookup.href.map(|href| masked(&mask, href)),
      })
      .collect();
    Ok(Shown {
      answer: masked(&mask, words::safe_links(answer)),
      lookups,
      question: masked(&mask, self.question.clone()),
    })
  }
}

/// The mask of the stored secrets, or `None`, and then no text of a run may leave the server.
fn secret_mask(cfg: &CharlieBotConfig) -> Option<SecretMask> {
  SecretMask::load(&cfg.charliebot_home)
    .inspect_err(|error| tracing::warn!(error = %error, "page_ask_mask_failed"))
    .ok()
}

fn masked(mask: &SecretMask, text: String) -> String {
  mask.mask_str(&text).unwrap_or(text)
}

static ANCHOR: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r##"(?s)<a\s[^>]*?href="([^"#]+)[^"]*"[^>]*>(.*?)</a>"##)
    .expect("the anchor pattern compiles")
});

/// The HTML artifact page that `link` names, under the page view's own rule, and where its records are.
fn served_page(
  sessions_dir: &Path,
  link: Option<&str>,
) -> anyhow::Result<Option<(PathBuf, PageRecords)>> {
  let Ok(Some(path)) = file_urls::host_file(link) else { return Ok(None) };
  let path = path.to_str().context("the page path is not UTF-8")?;
  let Ok(Some((page, session_id))) = resolve_target(sessions_dir, path, None) else {
    return Ok(None);
  };
  let session_dir = realpath(sessions_dir).join(session_id);
  let inside = page
    .strip_prefix(&session_dir)
    .context("the page is outside its session directory")?
    .to_str()
    .context("the page path is not UTF-8")?
    .to_string();
  Ok(Some((page, PageRecords::new(&session_dir, inside))))
}

/// The text of the page with each link's address.
fn page_text(page: &Path) -> anyhow::Result<String> {
  let source = fs::read_to_string(page).with_context(|| format!("reading {}", page.display()))?;
  let linked = ANCHOR.replace_all(&source, "$2 [$1]");
  cold_read::text_with_folds_open(&linked)
}

#[cfg(test)]
#[path = "page_ask_tests.rs"]
mod tests;
