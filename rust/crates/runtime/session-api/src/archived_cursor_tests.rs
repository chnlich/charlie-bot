//! The archived listing's cursor, which the route reads at the request boundary.

use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::extract::State;
use axum::http::{Request, StatusCode};
use charliebot_store::metadata::TaskProfile;
use serde_json::Value;

use crate::routes::list_archived;

/// The archived listing reads its cursor at the request boundary. A `before` whose offset cannot be parsed answers
/// 400 with its reason and no unhandled exception, and a readable cursor answers the page.
#[tokio::test]
async fn an_archived_cursor_the_listing_cannot_read_answers_400_and_a_readable_one_the_page() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let archived = crate::test_support::create_node(
    &features.store,
    "cursor-archived",
    None,
    TaskProfile::Manager,
  )
  .await;
  features.store.archive_session(&archived.id).await.unwrap();
  let get = |uri: &str| Request::builder().uri(uri).body(Body::empty()).unwrap();
  let state = || State(Arc::clone(&features));

  let refused = list_archived(
    state(),
    get("/api/sessions/archived?before=2026-11-18T08:46:01.420000%2B8:00&before_id=x"),
  )
  .await;
  assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
  assert!(refused.extensions().get::<charliebot_compat::responses::Failure>().is_none());
  let body: Value =
    serde_json::from_slice(&to_bytes(refused.into_body(), usize::MAX).await.unwrap()).unwrap();
  assert!(
    body["detail"]
      .as_str()
      .is_some_and(|detail| detail.starts_with("before is not a valid ISO timestamp")),
    "{body}"
  );

  let page = list_archived(
    state(),
    get("/api/sessions/archived?before=2026-11-18T08:46:01.420000%2B00:00&before_id=x"),
  )
  .await;
  assert_eq!(page.status(), StatusCode::OK);
}
