use super::tests::{TEST_ACCESS_KEY, body_text, gated_app_with_session, page_request};
use crate::composition::PAGE_STATE;
use axum::http::StatusCode;
use tower::ServiceExt;

/// The home page links the talk card to the Talk tab and prints no query string as its route. The first render of a
/// process reads the checkout's templates, which the unit-test time bound does not fit. It runs in Integration.
#[tokio::test]
#[ignore = "integration"]
async fn the_home_talk_card_links_the_talk_tab_and_shows_no_query_string() {
  let _page_state = PAGE_STATE.read().await;
  let home = tempfile::tempdir().expect("a temporary home");
  let (app, _) = gated_app_with_session(&home).await;
  let config = home.path().join("config.yaml");
  let mut yaml = std::fs::read_to_string(&config).expect("the config reads");
  yaml.push_str(
    "voice:\n  talk:\n    model: synthetic-live\n    endpoint: https://synthetic.invalid/v1beta\n    credential: gemini.api_key\n    session: session-1\n    speech_model: synthetic-speech\n",
  );
  std::fs::write(&config, yaml).expect("the talk block");
  let response =
    app.oneshot(page_request("/home", Some(TEST_ACCESS_KEY))).await.expect("the home page answers");
  assert_eq!(response.status(), StatusCode::OK);
  let body = body_text(response).await.replace("&#x2f;", "/").replace("&amp;", "&");
  assert!(body.contains("href=\"/?session=&talk=1&from=home\""), "{body}");
  assert!(!body.contains(">/?session="), "{body}");
}
