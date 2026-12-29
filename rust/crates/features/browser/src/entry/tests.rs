use std::collections::HashMap;

use axum::body::{Body, to_bytes};
use axum::http::Request;
use charliebot_core::run_token::{self, RunTokenClaims};
use charliebot_services::test_home;
use charliebot_store::run_records::{RunKind, RunOutcome, RunOutcomeKind, RunRecord};
use tower::ServiceExt;

use super::*;

async fn send(app: &Router, token: &str, body: Value) -> (StatusCode, Value) {
  let request = Request::post(COMMAND_PATH)
    .header(header::CONTENT_TYPE, "application/json")
    .header(header::AUTHORIZATION, format!("Bearer {token}"))
    .body(Body::from(body.to_string()))
    .expect("the request builds");
  let response = app.clone().oneshot(request).await.expect("the route answers");
  let status = response.status();
  let bytes = to_bytes(response.into_body(), usize::MAX).await.expect("the body reads");
  (status, serde_json::from_slice(&bytes).expect("the body is JSON"))
}

/// An ended run's token does nothing. The ticket that its `ask` got reads the word of that step alone, also from a
/// server that remembers nothing.
#[tokio::test]
async fn after_its_run_a_wait_reads_its_step_with_the_ticket_and_nothing_else_works() {
  let home = tempfile::tempdir().expect("a temporary home");
  std::fs::write(home.path().join("credentials.yaml"), "charliebot:\n  access_key: k-1\n")
    .expect("the credentials file");
  let features = test_home::features_over(home.path(), Arc::new(RuntimeHooks::new()));
  let session = "session-a".to_string();
  let claims = RunTokenClaims {
    session_id: session.clone(),
    run_id: "browser-run".to_string(),
    agent: "worker".to_string(),
  };
  let run: RunRecord = serde_json::from_value(json!({
    "id": claims.run_id, "session_id": session, "kind": RunKind::Work, "input_event_ids": [],
  }))
  .expect("a run record");
  let guard = features.store.control_lock().await;
  features
    .store
    .register_run_locked(&guard, &session, run, Some("browser test"))
    .await
    .expect("the run registers");
  drop(guard);
  features
    .store
    .record_launch(&session, &claims.run_id, 424242, "12345")
    .await
    .expect("the run launches");
  let token = run_token::sign_run_token(&claims, "k-1").expect("the run token signs");

  let before: &'static Hub = Box::leak(Box::new(Hub::new()));
  let app = routes(&features, before);
  let shop = || HashMap::from([("shop".to_string(), None)]);
  let (id, mut outbound) = before.attach(shop()).expect("an open tab is taken");
  let extension = tokio::spawn(async move {
    let message = outbound.recv().await.expect("the command goes out");
    let message: Value = serde_json::from_str(&message).expect("the command is JSON");
    before.take(id, json!({ "event": "site", "site": "shop", "step": "one" }));
    before.take(id, json!({ "id": message["id"], "step": "one" }));
  });
  let ask = json!({"site": "shop", "do": "ask", "task": "sign in"});
  let (status, asked) = send(&app, &token, ask).await;
  assert_eq!(status, StatusCode::OK);
  extension.await.expect("the extension answered");
  let ticket = asked["ticket"].as_str().expect("an ask gets a ticket").to_string();

  features
    .store
    .record_finish(&session, &claims.run_id, RunOutcome::new(RunOutcomeKind::Success))
    .await
    .expect("the run ends");
  // The restart: a server that remembers nothing.
  let after: &'static Hub = Box::leak(Box::new(Hub::new()));
  let app = routes(&features, after);
  for body in [
    json!({"site": "shop", "do": "wait"}),
    json!({"site": "shop", "do": "click", "x": 1, "y": 1, "ticket": ticket}),
    json!({"site": "shop", "do": "ask", "task": "again", "ticket": ticket}),
    json!({"site": "shop", "do": "text", "ticket": ticket}),
    json!({"site": "bank", "do": "wait", "ticket": ticket}),
  ] {
    assert_eq!(send(&app, &token, body.clone()).await.0, StatusCode::UNAUTHORIZED, "{body}");
  }
  tokio::time::pause();
  let wait = json!({"site": "shop", "do": "wait", "ticket": ticket});
  assert_eq!(send(&app, &token, wait.clone()).await, (StatusCode::OK, json!({})));
  let (id, _outbound) = after
    .attach(HashMap::from([("shop".to_string(), Some("one".to_string()))]))
    .expect("the reconnect is taken");
  after.take(id, json!({"event": "used", "site": "shop", "step": "one"}));
  assert_eq!(send(&app, &token, wait).await, (StatusCode::OK, json!({"word": "LOOK"})));
}
