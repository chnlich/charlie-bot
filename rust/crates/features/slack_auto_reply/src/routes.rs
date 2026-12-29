//! The list page and its operator routes: the page, the Done mark, the correction, and the removal of a rule. Each route
//! answers the operator only; a session is refused, because the rule file and the message states are the operator's.

// The `Err` of every route function is the response the client gets, so its size is the response's.
#![allow(clippy::result_large_err)]

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::{FromRequestParts, Path, Query, State};
use axum::http::request::Parts;
use axum::response::Response;
use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::tool_less_pool::{ToolLessCall, tool_less_text};
use charliebot_compat::extract::ValidatedJson;
use charliebot_compat::responses::{self, Failure};
use charliebot_compat::routing::{get_only, post_only};
use charliebot_core::config::CallClass;
use charliebot_core::event_types;
use charliebot_core::instance_zone;
use charliebot_services::FeatureContext;
use charliebot_services::caller;
use charliebot_services::templating::STATIC_ASSET_VERSION_KEY;
use charliebot_store::SESSION_NOT_FOUND_DETAIL;
use charliebot_store::control_events::{ACTOR_FIELD, ACTOR_USER};
use http::StatusCode;
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::correction::learn;
use crate::log::session_events;
use crate::paths::{PAGE_PATH, RULE_REMOVE_PATH, RULES_PATH, SEEN_PATH};
use crate::record::{MessageKey, derive};
use crate::{page, rules};

const TEMPLATE: &str = "slack_auto_reply.html";

/// The cap on one rule call.
const RULE_CALL_TIMEOUT: Duration = Duration::from_secs(60);

/// The state of the list routes: the feature context, and the backend pool that the rule calls select from.
#[derive(Clone)]
struct RouteState {
  features: Arc<FeatureContext>,
  pool: Arc<BackendPool>,
}

/// The mark that the operator sent the request. Any other caller is refused before the route reads the body.
struct Operator;

impl FromRequestParts<RouteState> for Operator {
  type Rejection = Response;

  async fn from_request_parts(parts: &mut Parts, state: &RouteState) -> Result<Self, Response> {
    let caller = caller::resolve_caller(&parts.headers, &state.features)?;
    match caller.user_step_refusal("opening or changing the Slack auto-reply list") {
      Some(refusal) => Err(responses::http_exception_with_detail(StatusCode::FORBIDDEN, &refusal)),
      None => Ok(Operator),
    }
  }
}

/// The list page and its routes, mounted at the paths in [`crate::paths`].
pub fn routes(features: &Arc<FeatureContext>, pool: &Arc<BackendPool>) -> Router {
  Router::new()
    .route(PAGE_PATH, get_only(page_route))
    .route(SEEN_PATH, post_only(seen))
    .route(RULES_PATH, post_only(learn_rule))
    .route(RULE_REMOVE_PATH, post_only(remove_rule))
    .with_state(RouteState { features: Arc::clone(features), pool: Arc::clone(pool) })
}

fn not_found(detail: &str) -> Response {
  responses::http_exception_with_detail(StatusCode::NOT_FOUND, detail)
}

fn failed(error: anyhow::Error) -> Response {
  let failure = failure(error);
  responses::internal_error(&failure.kind, failure.detail)
}

fn failure(error: anyhow::Error) -> Failure {
  Failure::new("Exception", format!("{error:#}"))
}

/// Refuses a request for a session that the store does not hold.
async fn require_session(features: &FeatureContext, session_id: &str) -> Result<(), Response> {
  match features.store.get_session(session_id).await {
    Ok(Some(_)) => Ok(()),
    Ok(None) => Err(not_found(SESSION_NOT_FOUND_DETAIL)),
    Err(error) => Err(responses::internal_error("RuntimeError", error.to_string())),
  }
}

/// The query of the list page: the session whose messages it lists.
#[derive(Deserialize)]
struct PageQuery {
  session: Option<String>,
}

async fn page_route(
  Query(query): Query<PageQuery>,
  State(RouteState { features, .. }): State<RouteState>,
  _: Operator,
  request: Parts,
) -> Result<Response, Response> {
  let session_id = query.session.ok_or_else(|| not_found(SESSION_NOT_FOUND_DETAIL))?;
  require_session(&features, &session_id).await?;
  let rendered = tokio::task::spawn_blocking(move || render(&features, &session_id, &request))
    .await
    .expect("rendering the Slack auto-reply page does not panic");
  let mut response =
    rendered.map_err(|failure| responses::internal_error(&failure.kind, failure.detail))?;
  responses::refuse_framing(&mut response);
  Ok(response)
}

/// The list page for one session, derived from its log on this load.
fn render(
  features: &FeatureContext,
  session_id: &str,
  request: &Parts,
) -> Result<Response, Failure> {
  let events = session_events(&features.store, session_id).map_err(failure)?;
  let messages = derive(&events).map_err(failure)?;
  let rules = rules::read(&rules::path(features)).map_err(failure)?;
  let zone =
    instance_zone::zone().map_err(|error| Failure::new("RuntimeError", format!("{error:?}")))?;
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
  context[STATIC_ASSET_VERSION_KEY] = json!(asset_version);
  templating
    .render_page(features, TEMPLATE, &context, request)
    .map_err(|error| Failure::new(error.kind(), error.to_string()))
}

/// Marks one message done with an `auto_reply_seen` event. A message already marked is left as it is.
async fn seen(
  Path(session_id): Path<String>,
  State(RouteState { features, .. }): State<RouteState>,
  _: Operator,
  ValidatedJson(key): ValidatedJson<MessageKey>,
) -> Result<Response, Response> {
  require_session(&features, &session_id).await?;
  let messages = session_events(&features.store, &session_id)
    .and_then(|events| derive(&events))
    .map_err(failed)?;
  let Some(message) = messages.iter().find(|message| message.key == key) else {
    let detail = format!("no Slack message {} in {} in this session", key.ts, key.channel);
    return Err(not_found(&detail));
  };
  if !message.handled {
    let event = json!({
      "type": event_types::AUTO_REPLY_SEEN,
      "id": Uuid::new_v4().to_string(),
      ACTOR_FIELD: ACTOR_USER,
      "channel": key.channel,
      "ts": key.ts,
    });
    features
      .store
      .persist_and_broadcast(&session_id, event)
      .await
      .map_err(|error| responses::internal_error("RuntimeError", error.to_string()))?;
  }
  Ok(responses::json(StatusCode::OK, &json!({"ok": true})))
}

/// The body of the correction route: the operator's sentence as posted to Slack.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CorrectionBody {
  sentence: String,
}

/// Turns a posted correction into a rule and answers with the outcome that [`learn`] names.
async fn learn_rule(
  Path(session_id): Path<String>,
  State(RouteState { features, pool }): State<RouteState>,
  _: Operator,
  ValidatedJson(body): ValidatedJson<CorrectionBody>,
) -> Result<Response, Response> {
  let sentence = body.sentence.trim();
  if sentence.is_empty() {
    return Err(responses::http_exception_with_detail(
      StatusCode::UNPROCESSABLE_ENTITY,
      "the correction sentence is empty",
    ));
  }
  require_session(&features, &session_id).await?;
  let events = session_events(&features.store, &session_id).map_err(failed)?;
  let mut known_names: Vec<String> =
    derive(&events).map_err(failed)?.into_iter().map(|message| message.asker).collect();
  // A rule that holds two names is refused for the same one each time.
  known_names.sort();
  let cfg = features.config.get().map_err(|error| failed(error.into()))?;
  let call = ToolLessCall {
    cfg: &cfg,
    registry: Arc::clone(&features.hooks),
    base_env: &features.services.agent_base.values,
    pool,
    class: CallClass::Thread,
    timeout: RULE_CALL_TIMEOUT,
  };
  let ask = async |prompt: String, system| Ok(tool_less_text(&call, &prompt, system).await?.text);
  let outcome =
    learn(ask, &rules::path(&features), sentence, &known_names).await.map_err(failed)?;
  Ok(responses::json(StatusCode::OK, &outcome))
}

/// The body of the removal route: the rule's exact text.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoveBody {
  rule: String,
}

/// Removes one rule from the rule file.
async fn remove_rule(
  State(RouteState { features, .. }): State<RouteState>,
  _: Operator,
  ValidatedJson(body): ValidatedJson<RemoveBody>,
) -> Result<Response, Response> {
  if !rules::remove(&rules::path(&features), &body.rule).map_err(failed)? {
    return Err(not_found("no such rule"));
  }
  Ok(responses::json(StatusCode::OK, &json!({"removed": true})))
}

#[cfg(test)]
mod tests {
  use std::fs;

  use axum::body::{Body, to_bytes};
  use charliebot_agents::backend_pool::build_pool;
  use charliebot_core::config::CONFIG_FILENAME;
  use charliebot_core::run_token::CALLER_SESSION_HEADER;
  use charliebot_services::auto_reply::AutomaticState;
  use charliebot_services::backend::Env;
  use charliebot_services::{AutoReplyStatus, RuntimeHooks, test_home};
  use charliebot_store::metadata::TaskProfile;
  use charliebot_store::{CreateTask, TaskCaller};
  use http::{Request, header};
  use serde_json::{Map, Value};
  use tempfile::TempDir;
  use tower::ServiceExt;

  use super::*;
  use crate::fixtures::{draft, failed, in_thread};
  use crate::paths::{page_link, session_link};

  /// The header's state with the switch off: the route tests read the page, not a cron task file.
  struct SwitchOff;

  impl AutoReplyStatus for SwitchOff {
    fn automatic(&self, _: &FeatureContext, _: &str) -> anyhow::Result<AutomaticState> {
      Ok(AutomaticState { enabled: false, places: Vec::new() })
    }
  }

  /// The routes over a synthetic home with the checkout's page templates, and one session that holds the list.
  struct Site {
    _home: TempDir,
    features: Arc<FeatureContext>,
    pool: Arc<BackendPool>,
    session_id: String,
  }

  impl Site {
    async fn with_log(events: Vec<Value>) -> Site {
      instance_zone::install("UTC");
      let home = TempDir::new().unwrap();
      fs::write(home.path().join(CONFIG_FILENAME), "backends:\n  options: []\n").unwrap();
      let mut hooks = RuntimeHooks::new();
      hooks.add_page_package("features.slack_auto_reply").unwrap();
      hooks.register_auto_reply_status(Arc::new(SwitchOff)).unwrap();
      let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(4).unwrap();
      let features = test_home::features_at(home.path(), repo_root, Env::new(), Arc::new(hooks));
      let pool = build_pool(home.path(), Arc::clone(&features.hooks), false);
      let task = CreateTask {
        request_id: "list".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some("list".to_string()),
        backend: Some("synthetic-web".to_string()),
        group: None,
        session_id: None,
      };
      let session = features.store.create_task(task, TaskCaller::System, Map::new()).await.unwrap();
      let site = Site { _home: home, features, pool, session_id: session.id };
      for event in events {
        site.log(event).await;
      }
      site
    }

    async fn log(&self, event: Value) {
      self.features.store.persist_and_broadcast(&self.session_id, event).await.unwrap();
    }

    /// The status and body of a GET, or of a POST when there is a body. `caller` is the session that sends it, and a
    /// request without one is the operator's.
    async fn ask(
      &self,
      uri: &str,
      body: Option<Value>,
      caller: Option<&str>,
    ) -> (StatusCode, String) {
      let mut request =
        Request::builder().uri(uri).header(header::CONTENT_TYPE, "application/json");
      if let Some(session_id) = caller {
        request = request.header(CALLER_SESSION_HEADER, session_id);
      }
      let request = match body {
        Some(body) => request.method("POST").body(Body::from(body.to_string())),
        None => request.body(Body::empty()),
      };
      let router = routes(&self.features, &self.pool);
      let response = router.oneshot(request.unwrap()).await.unwrap();
      let status = response.status();
      let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
      (status, String::from_utf8(body.to_vec()).unwrap())
    }
  }

  #[tokio::test]
  async fn the_page_lists_the_messages_of_the_session_that_its_query_names() {
    let mut event = draft("d1", "answer", &["1000.1"]);
    event["reply_to"]["text"] = json!("<script>alert(1)</script>");
    let site = Site::with_log(vec![event]).await;
    let (status, page) = site.ask(&page_link(&site.session_id), None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("<h2>Drafts to send (1)</h2>"));
    assert!(page.contains("&lt;script&gt;alert(1)&lt;/script&gt;"), "the message text is escaped");
    let not_found = json!({"detail": SESSION_NOT_FOUND_DETAIL}).to_string();
    for uri in [PAGE_PATH, "/slack-auto-reply?session=no-such-session"] {
      assert_eq!(
        site.ask(uri, None, None).await,
        (StatusCode::NOT_FOUND, not_found.clone()),
        "{uri}"
      );
    }
    let old_path = format!("{PAGE_PATH}/{}", site.session_id);
    assert_eq!(site.ask(&old_path, None, None).await.0, StatusCode::NOT_FOUND);
  }

  #[tokio::test]
  async fn a_session_may_neither_open_nor_change_the_list() {
    let site = Site::with_log(vec![draft("d1", "answer", &["1000.1"])]).await;
    let session_id = &site.session_id;
    for (uri, body) in [
      (page_link(session_id), None),
      (session_link(SEEN_PATH, session_id), Some(json!({"channel": "D1", "ts": "1000.1"}))),
      (session_link(RULES_PATH, session_id), Some(json!({"sentence": "Keep it short."}))),
      (RULE_REMOVE_PATH.to_string(), Some(json!({"rule": "Keep it short."}))),
    ] {
      let (status, _) = site.ask(&uri, body, Some(session_id)).await;
      assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
    }
  }

  #[tokio::test]
  async fn a_done_click_closes_its_own_row_of_a_thread_with_one_mark() {
    let held = |draft_id, covered: &[&str]| in_thread(draft(draft_id, "needs_operator", covered));
    let site =
      Site::with_log(vec![held("d1", &["1000.4", "1000.5"]), held("d2", &["1000.9"])]).await;
    let uri = session_link(SEEN_PATH, &site.session_id);
    for (ts, status) in
      [("1000.5", StatusCode::OK), ("1000.5", StatusCode::OK), ("1000.0", StatusCode::NOT_FOUND)]
    {
      let answer = site.ask(&uri, Some(json!({"channel": "D1", "ts": ts})), None).await;
      assert_eq!(answer.0, status, "{ts}");
    }
    let events = session_events(&site.features.store, &site.session_id).unwrap();
    let marks = events.iter().filter(|event| event["type"] == event_types::AUTO_REPLY_SEEN);
    assert_eq!(marks.map(|mark| &mark["ts"]).collect::<Vec<_>>(), ["1000.5"]);
    let open = derive(&events).unwrap().into_iter().filter(|message| !message.handled);
    assert_eq!(open.map(|message| message.key.ts).collect::<Vec<_>>(), ["1000.9"]);
  }

  #[tokio::test]
  async fn a_remembered_rule_stands_on_the_page_until_it_is_removed() {
    let site = Site::with_log(Vec::new()).await;
    rules::append(&rules::path(&site.features), "Keep it short.").unwrap();
    let (_, page) = site.ask(&page_link(&site.session_id), None, None).await;
    assert!(page.contains(r#"<button data-action="remove" data-rule="Keep it short.">"#));
    for status in [StatusCode::OK, StatusCode::NOT_FOUND] {
      let body = json!({"rule": "Keep it short."});
      assert_eq!(site.ask(RULE_REMOVE_PATH, Some(body), None).await.0, status);
    }
  }

  #[tokio::test]
  async fn a_copy_reads_the_unknown_result_that_its_source_holds() {
    let site = Site::with_log(vec![draft("d1", "answer", &["1000.1"])]).await;
    let store = &site.features.store;
    let copy = store.fork_session(&site.session_id, None, None).await.unwrap().id;
    site.log(failed("d1", "unknown")).await;
    let messages = derive(&session_events(store, &copy).unwrap()).unwrap();
    assert!(messages[0].draft.as_ref().unwrap().may_be_out);
  }
}
