use super::tests::{TEST_ACCESS_KEY, body_text, gated_app_with_session, page_request};
use crate::composition::PAGE_STATE;
use axum::http::StatusCode;
use tower::ServiceExt;

/// A home card whose URL has a query string prints no route line. The first render of a process reads the
/// checkout's templates, which the unit-test time bound does not fit. It runs in Integration.
#[tokio::test]
#[ignore = "integration"]
async fn a_home_service_with_a_query_string_url_shows_no_route_line() {
  let _page_state = PAGE_STATE.read().await;
  let home = tempfile::tempdir().expect("a temporary home");
  let (app, _) = gated_app_with_session(&home).await;
  let config = home.path().join("config.yaml");
  let mut yaml = std::fs::read_to_string(&config).expect("the config reads");
  yaml.push_str("ui:\n  home_services:\n    - name: Synthetic\n      url: \"http://127.0.0.1:9/synthetic?tab=1\"\n      description: A synthetic service.\n");
  std::fs::write(&config, yaml).expect("the home service");
  let response =
    app.oneshot(page_request("/home", Some(TEST_ACCESS_KEY))).await.expect("the home page answers");
  assert_eq!(response.status(), StatusCode::OK);
  let body = body_text(response).await.replace("&#x2f;", "/").replace("&amp;", "&");
  assert!(body.contains("href=\"http://127.0.0.1:9/synthetic?tab=1\""), "{body}");
  assert!(!body.contains(">http://127.0.0.1:9/synthetic?"), "{body}");
}
