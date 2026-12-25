//! The list page and its operator routes: the page, the Done mark, the correction, and the removal of a rule. Each route
//! answers the operator only; a session is refused, because the rule file and the message states are the operator's.

use std::collections::BTreeSet;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{FromRef, Path, Query, State};
use axum::http::HeaderMap;
use axum::http::request::Parts;
use axum::response::Response;
use charliebot_agents::backend_pool::BackendPool;
use charliebot_compat::extract::{self, ValidatedJson};
use charliebot_compat::responses::{self, Failure};
use charliebot_compat::routing::{get_only, post_only};
use charliebot_core::event_types;
use charliebot_services::FeatureContext;
use charliebot_services::caller;
use charliebot_services::templating::STATIC_ASSET_VERSION_KEY;
use charliebot_store::SESSION_NOT_FOUND_DETAIL;
use charliebot_store::control_events::{ACTOR_FIELD, ACTOR_USER};
use http::{Request, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::log::session_events;
use crate::paths::{self, RULE_REMOVE_PATH, RULES_PATH, SEEN_PATH};
use crate::{BackendRuleModel, MessageKey, Outcome, derive, learn, page, rules};

const TEMPLATE: &str = "slack_auto_reply.html";

/// The state of the list routes: the feature context, and the backend pool that the rule calls select from.
#[derive(Clone)]
pub struct RouteState {
  features: Arc<FeatureContext>,
  pool: Arc<BackendPool>,
}

impl FromRef<RouteState> for Arc<FeatureContext> {
  fn from_ref(state: &RouteState) -> Self {
    Arc::clone(&state.features)
  }
}

impl FromRef<RouteState> for Arc<BackendPool> {
  fn from_ref(state: &RouteState) -> Self {
    Arc::clone(&state.pool)
  }
}

/// The list page and its routes, mounted at the paths in [`crate::paths`].
pub fn routes(features: &Arc<FeatureContext>, pool: &Arc<BackendPool>) -> Router {
  Router::new()
    .route(paths::PAGE_PATH, get_only(page_route))
    .route(SEEN_PATH, post_only(seen))
    .route(RULES_PATH, post_only(learn_rule))
    .route(RULE_REMOVE_PATH, post_only(remove_rule))
    .with_state(RouteState { features: Arc::clone(features), pool: Arc::clone(pool) })
}

/// The refusal for a caller that is not the operator, or `None` for the operator.
fn refuse_unless_operator(headers: &HeaderMap, features: &FeatureContext) -> Option<Response> {
  match caller::resolve_caller(headers, features) {
    Ok(caller) => caller
      .user_step_refusal("opening or changing the Slack auto-reply list")
      .map(|refusal| responses::http_exception_with_detail(StatusCode::FORBIDDEN, &refusal)),
    Err(response) => Some(response),
  }
}

fn session_not_found() -> Response {
  responses::http_exception_with_detail(StatusCode::NOT_FOUND, SESSION_NOT_FOUND_DETAIL)
}

/// The query of the list page: the session whose messages it lists.
#[derive(Deserialize)]
struct PageQuery {
  session: Option<String>,
}

async fn page_route(
  Query(query): Query<PageQuery>,
  State(features): State<Arc<FeatureContext>>,
  request: Request<Body>,
) -> Response {
  let (parts, _stream) = request.into_parts();
  if let Some(refusal) = refuse_unless_operator(&parts.headers, &features) {
    return refusal;
  }
  let Some(session_id) = query.session else {
    return session_not_found();
  };
  match features.store.get_session(&session_id).await {
    Ok(Some(_)) => {}
    Ok(None) => return session_not_found(),
    Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
  }
  let rendered = tokio::task::spawn_blocking(move || render(&features, &session_id, &parts))
    .await
    .expect("rendering the Slack auto-reply page does not panic");
  match rendered {
    Ok(mut response) => {
      responses::refuse_framing(&mut response);
      response
    }
    Err(failure) => responses::internal_error(&failure.kind, failure.detail),
  }
}

/// The list page for one session, derived from its log on this load.
fn render(
  features: &FeatureContext,
  session_id: &str,
  request: &Parts,
) -> Result<Response, Failure> {
  let events = session_events(&features.store, session_id).map_err(failure)?;
  let messages = derive(&events).map_err(failure)?;
  let rules = rules::read(&rules::default_path().map_err(failure)?).map_err(failure)?;
  let zone = charliebot_core::instance_zone::zone()
    .map_err(|error| Failure::new("RuntimeError", format!("{error:?}")))?;
  let automatic = features
    .hooks
    .auto_reply_status()
    .and_then(|status| status.automatic(features, session_id))
    .map_err(failure)?;
  let mut context =
    page::context(session_id, &messages, &rules, &automatic, &zone).map_err(failure)?;
  let templating = &features.services.templating;
  let asset_version = templating
    .static_asset_version()
    .map_err(|error| Failure::new("OSError", error.to_string()))?;
  if let Some(object) = context.as_object_mut() {
    object.insert(STATIC_ASSET_VERSION_KEY.to_string(), Value::String(asset_version));
  }
  templating
    .render_page(features, TEMPLATE, &context, request)
    .map_err(|error| Failure::new(error.kind(), error.to_string()))
}

fn failure(error: anyhow::Error) -> Failure {
  Failure::new("Exception", format!("{error:#}"))
}

/// The body of the Done route: the message's channel and Slack timestamp.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SeenBody {
  channel: String,
  ts: String,
}

/// Marks one message done with an `auto_reply_seen` event. A message already marked is left as it is.
async fn seen(
  Path(session_id): Path<String>,
  State(features): State<Arc<FeatureContext>>,
  request: Request<Body>,
) -> Response {
  let (parts, stream) = request.into_parts();
  if let Some(refusal) = refuse_unless_operator(&parts.headers, &features) {
    return refusal;
  }
  let json = match extract::read_json(&parts.headers, stream).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  let ValidatedJson(body) = match ValidatedJson::<SeenBody>::from_json(json) {
    Ok(body) => body,
    Err(response) => return *response,
  };
  match features.store.get_session(&session_id).await {
    Ok(Some(_)) => {}
    Ok(None) => return session_not_found(),
    Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
  }
  let messages =
    match session_events(&features.store, &session_id).and_then(|events| derive(&events)) {
      Ok(messages) => messages,
      Err(error) => return responses::internal_error("Exception", format!("{error:#}")),
    };
  let key = MessageKey { channel: body.channel.clone(), ts: body.ts.clone() };
  let Some(message) = messages.iter().find(|message| message.key == key) else {
    return responses::http_exception_with_detail(
      StatusCode::NOT_FOUND,
      &format!("no Slack message {} in {} in this session", body.ts, body.channel),
    );
  };
  if !message.handled {
    let event = json!({
      "type": event_types::AUTO_REPLY_SEEN,
      "id": Uuid::new_v4().to_string(),
      ACTOR_FIELD: ACTOR_USER,
      "channel": body.channel,
      "ts": message.key.ts,
    });
    if let Err(error) = features.store.persist_and_broadcast(&session_id, event).await {
      return responses::internal_error("RuntimeError", error.to_string());
    }
  }
  responses::json(StatusCode::OK, &json!({"ok": true}))
}

/// The body of the correction route: the operator's sentence as posted to Slack.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CorrectionBody {
  sentence: String,
}

/// Turns a posted correction into a rule. The reply names the outcome: `written` with the rule, `already_there` with the
/// rule the file already holds, `rejected` with the reason, or `none` when the correction teaches no general rule.
async fn learn_rule(
  Path(session_id): Path<String>,
  State(features): State<Arc<FeatureContext>>,
  State(pool): State<Arc<BackendPool>>,
  request: Request<Body>,
) -> Response {
  let (parts, stream) = request.into_parts();
  if let Some(refusal) = refuse_unless_operator(&parts.headers, &features) {
    return refusal;
  }
  let json = match extract::read_json(&parts.headers, stream).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  let ValidatedJson(body) = match ValidatedJson::<CorrectionBody>::from_json(json) {
    Ok(body) => body,
    Err(response) => return *response,
  };
  let sentence = body.sentence.trim();
  if sentence.is_empty() {
    return responses::http_exception_with_detail(
      StatusCode::UNPROCESSABLE_ENTITY,
      "the correction sentence is empty",
    );
  }
  match features.store.get_session(&session_id).await {
    Ok(Some(_)) => {}
    Ok(None) => return session_not_found(),
    Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
  }
  match run_learn(&features, &pool, &session_id, sentence).await {
    Ok(outcome) => responses::json(StatusCode::OK, &outcome_json(&outcome)),
    Err(error) => responses::internal_error("Exception", format!("{error:#}")),
  }
}

/// The rule call for one correction. The known names are the Slack users the session's log names.
async fn run_learn(
  features: &FeatureContext,
  pool: &Arc<BackendPool>,
  session_id: &str,
  sentence: &str,
) -> anyhow::Result<Outcome> {
  let events = session_events(&features.store, session_id)?;
  let known_names: Vec<String> = derive(&events)?
    .into_iter()
    .map(|message| message.asker)
    .filter(|asker| !asker.trim().is_empty())
    .collect::<BTreeSet<String>>()
    .into_iter()
    .collect();
  let cfg = features.config.get()?;
  let path = rules::default_path()?;
  let model = BackendRuleModel {
    cfg: &cfg,
    registry: Arc::clone(&features.hooks),
    base_env: &features.services.agent_base.values,
    pool: Arc::clone(pool),
  };
  learn(&model, &path, sentence, &known_names).await
}

fn outcome_json(outcome: &Outcome) -> Value {
  match outcome {
    Outcome::Written(rule) => json!({"outcome": "written", "rule": rule}),
    Outcome::AlreadyThere(rule) => json!({"outcome": "already_there", "rule": rule}),
    Outcome::Rejected(reason) => json!({"outcome": "rejected", "reason": reason}),
    Outcome::NoRule => json!({"outcome": "none"}),
  }
}

/// The body of the removal route: the rule's exact text.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoveBody {
  rule: String,
}

/// Removes one rule from the rule file.
async fn remove_rule(
  State(features): State<Arc<FeatureContext>>,
  request: Request<Body>,
) -> Response {
  let (parts, stream) = request.into_parts();
  if let Some(refusal) = refuse_unless_operator(&parts.headers, &features) {
    return refusal;
  }
  let json = match extract::read_json(&parts.headers, stream).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  let ValidatedJson(body) = match ValidatedJson::<RemoveBody>::from_json(json) {
    Ok(body) => body,
    Err(response) => return *response,
  };
  let path = match rules::default_path() {
    Ok(path) => path,
    Err(error) => return responses::internal_error("Exception", format!("{error:#}")),
  };
  match rules::remove(&path, &body.rule) {
    Ok(true) => responses::json(StatusCode::OK, &json!({"removed": true})),
    Ok(false) => responses::http_exception_with_detail(StatusCode::NOT_FOUND, "no such rule"),
    Err(error) => responses::internal_error("Exception", format!("{error:#}")),
  }
}

#[cfg(test)]
mod tests {
  use std::ffi::OsString;
  use std::fs;
  use std::path::Path;
  use std::sync::{Mutex, MutexGuard};

  use axum::body::to_bytes;
  use charliebot_agents::backend_pool::build_pool;
  use charliebot_core::config::CONFIG_FILENAME;
  use charliebot_core::home::CHARLIEBOT_HOME_ENV;
  use charliebot_core::instance_zone;
  use charliebot_services::auto_reply::AutomaticState;
  use charliebot_services::backend::Env;
  use charliebot_services::{AutoReplyStatus, RuntimeHooks, test_home};
  use charliebot_store::metadata::TaskProfile;
  use charliebot_store::{CreateTask, TaskCaller};
  use http::Method;
  use serde_json::Map;
  use tempfile::TempDir;
  use tower::ServiceExt;

  use super::*;
  use crate::paths::{PAGE_PATH, page_link};

  fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(4).expect("the crate lies under the repo")
  }

  /// The header's state with the switch off: the route tests read the page, not a cron task file.
  struct SwitchOff;

  impl AutoReplyStatus for SwitchOff {
    fn automatic(&self, _: &FeatureContext, _: &str) -> anyhow::Result<AutomaticState> {
      Ok(AutomaticState { enabled: false, places: Vec::new() })
    }
  }

  /// The features over the synthetic home at `home`, with the checkout's page templates.
  fn features_at_home(home: &Path) -> Arc<FeatureContext> {
    fs::write(home.join(CONFIG_FILENAME), "backends:\n  options: []\n")
      .expect("the config is written");
    let mut registry = RuntimeHooks::new();
    registry.add_page_package("features.slack_auto_reply").expect("the page package lists once");
    registry.register_auto_reply_status(Arc::new(SwitchOff)).expect("the status registers once");
    test_home::features_at(home, repo_root(), Env::new(), Arc::new(registry))
  }

  /// One manager session node, created on the synthetic home's store.
  async fn session(features: &FeatureContext) -> String {
    features
      .store
      .create_task(
        CreateTask {
          request_id: "list".to_string(),
          task_parent_id: None,
          profile: TaskProfile::Manager,
          task: None,
          name: Some("list".to_string()),
          backend: Some("synthetic-web".to_string()),
          group: None,
          session_id: None,
        },
        TaskCaller::System,
        Map::new(),
      )
      .await
      .expect("a synthetic session node")
      .id
  }

  /// The status and body of a GET of `uri` to the list routes. A request with no bearer is the operator's.
  async fn get(
    features: &Arc<FeatureContext>,
    pool: &Arc<BackendPool>,
    uri: &str,
  ) -> (StatusCode, Vec<u8>) {
    let request = Request::builder()
      .method(Method::GET)
      .uri(uri)
      .body(Body::empty())
      .expect("the request builds");
    let response = routes(features, pool).oneshot(request).await.expect("the router answers");
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.expect("the body reads");
    (status, body.to_vec())
  }

  /// Held by every case that sets `CHARLIEBOT_HOME`, so no two of them write it at once.
  static ENVIRONMENT_LOCK: Mutex<()> = Mutex::new(());

  /// Points `CHARLIEBOT_HOME` at a synthetic home until it drops, because the page reads its rule file there.
  struct HomeEnv {
    _lock: MutexGuard<'static, ()>,
    original: Option<OsString>,
  }

  impl HomeEnv {
    fn point_at(home: &Path) -> HomeEnv {
      let lock = ENVIRONMENT_LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
      let original = std::env::var_os(CHARLIEBOT_HOME_ENV);
      // SAFETY: the guard holds `ENVIRONMENT_LOCK`, so no other case writes the variable while it lives.
      unsafe { std::env::set_var(CHARLIEBOT_HOME_ENV, home) };
      HomeEnv { _lock: lock, original }
    }
  }

  impl Drop for HomeEnv {
    fn drop(&mut self) {
      // SAFETY: the guard holds `ENVIRONMENT_LOCK` until this drop ends, and it runs after the test's requests have
      // ended.
      unsafe {
        match &self.original {
          Some(value) => std::env::set_var(CHARLIEBOT_HOME_ENV, value),
          None => std::env::remove_var(CHARLIEBOT_HOME_ENV),
        }
      }
    }
  }

  #[tokio::test]
  async fn the_page_opens_at_the_session_query() {
    instance_zone::install("UTC");
    let home = TempDir::new().expect("a temporary home");
    let _home_env = HomeEnv::point_at(home.path());
    let features = features_at_home(home.path());
    let pool = build_pool(home.path(), Arc::clone(&features.hooks), false);
    let session_id = session(&features).await;
    let (status, body) = get(&features, &pool, &page_link(&session_id)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(String::from_utf8_lossy(&body).contains(&session_id));
  }

  #[tokio::test]
  async fn the_old_path_answers_not_found() {
    let home = TempDir::new().expect("a temporary home");
    let features = features_at_home(home.path());
    let pool = build_pool(home.path(), Arc::clone(&features.hooks), false);
    let session_id = session(&features).await;
    let (status, _) = get(&features, &pool, &format!("/slack-auto-reply/{session_id}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
  }

  #[tokio::test]
  async fn a_missing_or_unknown_session_answers_as_an_unknown_session_did() {
    let home = TempDir::new().expect("a temporary home");
    let features = features_at_home(home.path());
    let pool = build_pool(home.path(), Arc::clone(&features.hooks), false);
    for uri in [PAGE_PATH.to_string(), format!("{PAGE_PATH}?session=no-such-session")] {
      let (status, body) = get(&features, &pool, &uri).await;
      assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
      let answer: Value = serde_json::from_slice(&body).expect("a JSON answer");
      assert_eq!(answer["detail"], SESSION_NOT_FOUND_DETAIL, "{uri}");
    }
  }

  #[tokio::test]
  async fn a_done_mark_on_a_thread_row_is_written_under_the_last_message_its_burst_covered() {
    instance_zone::install("UTC");
    let home = TempDir::new().expect("a temporary home");
    let _home_env = HomeEnv::point_at(home.path());
    let features = features_at_home(home.path());
    let pool = build_pool(home.path(), Arc::clone(&features.hooks), false);
    let session_id = session(&features).await;
    let registered = json!({
      "type": event_types::DRAFT_REGISTERED,
      "draft_id": "d1",
      "target": {"users": ["U1"]},
      "body": "[AI auto reply] held",
      "reply_to": {
        "channel": "D1", "ts": "1000.0", "asker": "Colleague", "text": "a question",
        "place": "dm", "kind": "needs_operator", "sources": [], "covered": ["1000.5", "1000.6"],
      },
    });
    features
      .store
      .persist_and_broadcast(&session_id, registered)
      .await
      .expect("the draft is logged");
    let request = Request::builder()
      .method(Method::POST)
      .uri(paths::seen_link(&session_id))
      .header(http::header::CONTENT_TYPE, "application/json")
      .body(Body::from(json!({"channel": "D1", "ts": "1000.6"}).to_string()))
      .expect("the request builds");
    let response = routes(&features, &pool).oneshot(request).await.expect("the router answers");
    assert_eq!(response.status(), StatusCode::OK);
    let events = session_events(&features.store, &session_id).expect("the log reads");
    let marks: Vec<&Value> =
      events.iter().filter(|event| event["type"] == event_types::AUTO_REPLY_SEEN).collect();
    assert_eq!(marks.len(), 1, "the Done click writes one mark");
    assert_eq!(marks[0]["ts"], "1000.6", "the mark names the burst's last covered message");
  }

  #[tokio::test]
  async fn a_done_on_one_of_two_open_rows_of_a_thread_closes_that_row_alone() {
    let home = TempDir::new().expect("a temporary home");
    let _home_env = HomeEnv::point_at(home.path());
    let features = features_at_home(home.path());
    let pool = build_pool(home.path(), Arc::clone(&features.hooks), false);
    let session_id = session(&features).await;
    for (draft_id, covered) in [("d1", "1000.5"), ("d2", "1000.9")] {
      let registered = crate::fixtures::thread_registered(
        draft_id,
        "1000.0",
        &[covered],
        "needs_operator",
        "[AI auto reply] held",
      );
      features
        .store
        .persist_and_broadcast(&session_id, registered)
        .await
        .expect("the draft is logged");
    }
    let request = Request::builder()
      .method(Method::POST)
      .uri(paths::seen_link(&session_id))
      .header(http::header::CONTENT_TYPE, "application/json")
      .body(Body::from(json!({"channel": "D1", "ts": "1000.5"}).to_string()))
      .expect("the request builds");
    let response = routes(&features, &pool).oneshot(request).await.expect("the router answers");
    assert_eq!(response.status(), StatusCode::OK);

    let events = session_events(&features.store, &session_id).expect("the log reads");
    let marks: Vec<&Value> =
      events.iter().filter(|event| event["type"] == event_types::AUTO_REPLY_SEEN).collect();
    assert_eq!(marks.len(), 1, "the Done click writes one mark");
    assert_eq!(
      marks[0]["ts"], "1000.5",
      "the mark is the first burst's key, the one the handler's log reads for that burst"
    );
    let messages = derive(&events).expect("the log derives");
    let handled = |ts: &str| {
      messages
        .iter()
        .find(|message| message.key.ts == ts)
        .expect("the burst's row is listed")
        .handled
    };
    assert!(handled("1000.5"), "the clicked row is done");
    assert!(!handled("1000.9"), "the thread's other row stays open");
  }

  #[tokio::test]
  async fn a_copy_reads_the_unknown_result_that_its_source_holds() {
    let home = TempDir::new().expect("a temporary home");
    let features = features_at_home(home.path());
    let source = session(&features).await;
    let registered = crate::fixtures::registered(
      "d1",
      crate::fixtures::reply_to("1000.1", "answer"),
      "[AI auto reply] one",
    );
    features.store.persist_and_broadcast(&source, registered).await.expect("the draft is logged");
    let copy = features.store.fork_session(&source, None, None).await.expect("the fork").id;
    let failed = crate::fixtures::failed("d1", "unknown");
    features.store.persist_and_broadcast(&source, failed).await.expect("the failure is logged");

    let events = session_events(&features.store, &copy).expect("the log reads");

    let messages = derive(&events).expect("the log derives");
    assert!(messages[0].draft.as_ref().expect("the row has its draft").may_be_out);
  }
}
