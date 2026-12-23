//! `GET /api/sessions/chat-threads`: the sidebar Threads view's list.

use std::collections::HashMap;
use std::env::VarError;
use std::sync::{Arc, LazyLock};

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use charliebot_compat::responses;
use charliebot_compat::routing::get_only;
use charliebot_services::FeatureContext;
use charliebot_session_api::listing::{self, ListingCorpus, SessionsListMemos};
use charliebot_store::sidebar_state::DerivedSidebarMap;
use serde_json::{Map, Value, json};

use crate::sidebar::THREADS_VIEW;

/// The render memos of this route alone, held for the server's lifetime, so the Workspace list's memos never serve
/// the Threads body.
static CHAT_THREADS_MEMOS: LazyLock<SessionsListMemos> = LazyLock::new(SessionsListMemos::default);

/// The overlay an empty Threads view answers with. No row reads it, and one shared allocation keeps the listing
/// memo's source comparison a hit across the view's polls.
static EMPTY_DERIVED: LazyLock<Arc<DerivedSidebarMap>> =
  LazyLock::new(|| Arc::new(DerivedSidebarMap::new()));

/// The controller fields an empty Threads view answers with, shared as [`EMPTY_DERIVED`] is.
static EMPTY_SEQUENCE_FIELDS: LazyLock<HashMap<String, Map<String, Value>>> =
  LazyLock::new(HashMap::new);

/// The switch that turns the blocking-thread list scan on or off.
pub const USE_BLOCKING_CHAT_THREADS: &str = "USE_BLOCKING_CHAT_THREADS";

/// The route table, built with the shared feature context.
pub(crate) fn routes(features: &Arc<FeatureContext>) -> Router {
  Router::new()
    .route("/api/sessions/chat-threads", get_only(list_chat_threads))
    .with_state(Arc::clone(features))
}

/// Match the route family for the server's trailing-slash redirect.
pub(crate) fn matches(path: &str) -> bool {
  path == "/api/sessions/chat-threads"
}

/// The active corpus's rows that the `threads` view holds, newest first. The Workspace list is the complement over the
/// same corpus. A view that holds no row answers without building that corpus.
///
/// With `ids`, the route answers those named rows alone, as the sidebar's row refresh: the ids the view no longer holds
/// come back in `gone`, and the rest in the compact column form the full list's rows take.
async fn list_chat_threads(
  State(features): State<Arc<FeatureContext>>,
  request: Request<Body>,
) -> Response {
  list_chat_threads_with_mode(features, request, blocking_chat_threads_enabled_from_env()).await
}

async fn list_chat_threads_with_mode(
  features: Arc<FeatureContext>,
  request: Request<Body>,
  blocking: bool,
) -> Response {
  if !blocking {
    return list_chat_threads_sync(features, request);
  }
  tokio::task::spawn_blocking(move || list_chat_threads_sync(features, request))
    .await
    .expect("the chat-thread list task completes")
}

/// Whether the switch leaves the blocking-thread scan on: unset means on, and `0` or `false` (any case) off.
fn blocking_chat_threads_enabled_from_env() -> bool {
  blocking_chat_threads_enabled_from_value(std::env::var(USE_BLOCKING_CHAT_THREADS))
}

fn blocking_chat_threads_enabled_from_value(value: Result<String, VarError>) -> bool {
  match value {
    Ok(value) => {
      let value = value.trim();
      value != "0" && !value.eq_ignore_ascii_case("false")
    }
    Err(VarError::NotPresent | VarError::NotUnicode(_)) => true,
  }
}

fn list_chat_threads_sync(features: Arc<FeatureContext>, request: Request<Body>) -> Response {
  let views = match features.store.view_subtree_roots() {
    Ok(views) => views,
    Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
  };
  let threads = views.get(THREADS_VIEW);
  let query_ids = listing::row_refresh_ids(&request);
  // An empty Threads view holds no row, so no row's state feeds the answer. The Workspace corpus would be built,
  // polled and copied only for the view to discard every row, so the empty view answers from its own emptiness.
  if threads.is_none_or(HashMap::is_empty) {
    if let Some(ids) = query_ids {
      if ids.is_empty() {
        return responses::json(
          StatusCode::UNPROCESSABLE_ENTITY,
          &json!({"detail": "ids must name at least one session"}),
        );
      }
      let text = match listing::row_refresh_text_for(
        &features.store,
        &[],
        &EMPTY_DERIVED,
        &EMPTY_SEQUENCE_FIELDS,
        &ids,
        listing::LISTING_PROJECTION,
      ) {
        Ok(text) => text,
        Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
      };
      return responses::fast_json_rendered(StatusCode::OK, text.into_bytes());
    }
    return listing::sessions_list_response(
      &request,
      &features.store,
      &[],
      None,
      &EMPTY_DERIVED,
      &EMPTY_SEQUENCE_FIELDS,
      &CHAT_THREADS_MEMOS,
    );
  }
  let ListingCorpus { mut rows, derived, sequence_fields } =
    match listing::active_listing_corpus(&features.store, &features.hooks) {
      Ok(corpus) => corpus,
      Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
    };
  rows.retain(|row| threads.is_some_and(|members| members.contains_key(&row.id)));
  if let Some(ids) = query_ids {
    if ids.is_empty() {
      return responses::json(
        StatusCode::UNPROCESSABLE_ENTITY,
        &json!({"detail": "ids must name at least one session"}),
      );
    }
    let text = match listing::row_refresh_text_for(
      &features.store,
      &rows,
      &derived,
      &sequence_fields,
      &ids,
      listing::LISTING_PROJECTION,
    ) {
      Ok(text) => text,
      Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
    };
    return responses::fast_json_rendered(StatusCode::OK, text.into_bytes());
  }
  // The view filters the corpus into a list of its own, so the source keeps the row-by-row comparison.
  listing::sessions_list_response(
    &request,
    &features.store,
    &rows,
    None,
    &derived,
    &sequence_fields,
    &CHAT_THREADS_MEMOS,
  )
}

#[cfg(test)]
mod tests {
  use std::env::VarError;
  use std::fs;

  use axum::body::to_bytes;
  use charliebot_core::config::CREDENTIALS_FILENAME;

  use charliebot_agents::backend_pool::build_pool;
  use charliebot_core::metadata_slot::{MetadataFile, MetadataSlot, SlotField};
  use charliebot_services::RuntimeHooks;
  use charliebot_services::{Late, test_home};
  use charliebot_session_api::build_handles;
  use tower::ServiceExt;

  use charliebot_store::metadata::{SessionMetadata, TaskProfile};
  use serde_json::Value;

  use super::*;

  fn test_features() -> (tempfile::TempDir, Arc<FeatureContext>) {
    let home = tempfile::tempdir().expect("a temporary home is available");
    fs::write(home.path().join("config.yaml"), "").expect("the config file writes");
    fs::write(home.path().join(CREDENTIALS_FILENAME), "charliebot: {}\n")
      .expect("the credentials file writes");
    let mut registry = RuntimeHooks::new();
    registry
      .install_package("features.chat_threads", |hooks| crate::register(hooks, &Late::default()))
      .expect("the chat threads package registers");
    registry
      .install_package("features.taste", charliebot_taste::register)
      .expect("the taste package registers");
    registry
      .install_package("test.discord", |registry| {
        registry.metadata_slot(MetadataSlot {
          owner: "discord",
          on: MetadataFile::Session,
          after: None,
          fields: vec![SlotField { name: "discord_origin", default: Value::Null }],
        })?;
        registry.thread_origin_field("discord", "discord_origin")
      })
      .expect("the test origin slot registers");
    let features = test_home::features_over(home.path(), Arc::new(registry));
    (home, features)
  }

  fn seed_thread(features: &FeatureContext) {
    let mut meta = SessionMetadata::new("thread", "thread", TaskProfile::Manager);
    meta.set_extra("discord_origin", json!({"guild_id": "guild", "thread_id": "thread"}));
    let path = features.store.metadata_path(&meta.id);
    fs::create_dir_all(path.parent().expect("a session file has a directory"))
      .expect("the session directory is created");
    fs::write(path, meta.to_json_string(&features.hooks.metadata_slots(), true))
      .expect("the metadata is written");
  }

  fn list_request() -> Request<Body> {
    Request::builder()
      .method("GET")
      .uri("/api/sessions/chat-threads?ids=thread")
      .body(Body::empty())
      .expect("the request builds")
  }

  async fn response_json(response: Response) -> Value {
    assert_eq!(response.status(), StatusCode::OK);
    serde_json::from_slice(
      &to_bytes(response.into_body(), usize::MAX).await.expect("the body reads"),
    )
    .expect("the list response is JSON")
  }

  #[tokio::test]
  async fn the_blocking_and_direct_list_paths_answer_the_same_rows() {
    let (_home, features) = test_features();
    seed_thread(&features);

    let direct = response_json(
      list_chat_threads_with_mode(Arc::clone(&features), list_request(), false).await,
    )
    .await;
    let blocking =
      response_json(list_chat_threads_with_mode(features, list_request(), true).await).await;
    assert_eq!(direct, blocking);
    assert_eq!(direct["sessions"]["name"], json!(["thread"]));
    assert_eq!(direct["gone"], json!([]));
  }

  #[test]
  fn the_blocking_switch_is_on_unless_it_reads_zero_or_false() {
    assert!(blocking_chat_threads_enabled_from_value(Err(VarError::NotPresent)));
    assert!(blocking_chat_threads_enabled_from_value(Ok("1".to_string())));
    assert!(!blocking_chat_threads_enabled_from_value(Ok("0".to_string())));
    assert!(!blocking_chat_threads_enabled_from_value(Ok(" FALSE ".to_string())));
  }

  /// A view with no member is still a view: the status poll answers it, and refuses only a name no feature declares.
  #[tokio::test]
  async fn the_status_filter_answers_a_view_without_a_session() {
    let (home, features) = test_features();
    let pool = build_pool(home.path(), Arc::clone(&features.hooks), false);
    let router = charliebot_session_api::routes(&build_handles(features, pool));
    let get = |uri: &str| {
      let request = Request::builder().uri(uri).body(Body::empty()).expect("the request builds");
      router.clone().oneshot(request)
    };

    let answer = response_json(
      get("/api/sessions/status?filter=threads").await.expect("the router is infallible"),
    )
    .await;
    assert_eq!(answer["rows"], json!({}));
    let unknown = get("/api/sessions/status?filter=nope").await.expect("the router is infallible");
    assert_eq!(unknown.status(), StatusCode::UNPROCESSABLE_ENTITY);
  }
}
