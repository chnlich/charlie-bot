//! `POST /api/voice/talk/trial` on the composed server over a home with many sessions: which sessions the front's
//! instruction names, and what the call costs.

use std::fs;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use charliebot_core::event_types;
use charliebot_services::test_home;
use charliebot_store::metadata::{SessionMetadata, SessionStatus, TaskProfile};
use serde_json::{Value, json};
use tower::ServiceExt;

mod support;
use support::fill_late;

const SESSIONS: usize = 32_000;
const ACTIVE_EVERY: usize = 160;

async fn start(app: &Router) -> (String, Duration) {
  let request = Request::builder()
    .method(Method::POST)
    .uri("/api/voice/talk/trial")
    .body(Body::empty())
    .expect("the request builds");
  let started = Instant::now();
  let response = app.clone().oneshot(request).await.expect("the router is infallible");
  let took = started.elapsed();
  let status = response.status();
  let bytes = to_bytes(response.into_body(), usize::MAX).await.expect("the body reads");
  assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
  let body: Value = serde_json::from_slice(&bytes).expect("the body is JSON");
  let text = body["setup"]["setup"]["systemInstruction"]["parts"][0]["text"].as_str();
  (text.expect("the frame has an instruction").to_string(), took)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "integration"]
async fn the_start_call_over_32_000_sessions() {
  let home = tempfile::tempdir().expect("a temporary home is available");
  fs::write(
    home.path().join("config.yaml"),
    "backends:\n  options:\n    - {id: synthetic, label: Synthetic, type: cc-claude, model: claude-opus-5}\n  \
     calls:\n    new_session: synthetic\nvoice:\n  talk:\n    model: synthetic-live\n    \
     endpoint: https://synthetic.invalid/v1beta\n    credential: gemini.api_key\n    trial:\n      \
     session: talk-back\n      model: synthetic-live\n      endpoint: wss://synthetic.invalid/live\n      \
     credential: gemini.api_key\n",
  )
  .expect("the config writes");
  fs::create_dir_all(home.path().join("prompts")).expect("the prompts directory");
  fs::write(home.path().join("prompts/talk_front.md"), "rules").expect("the rules write");

  let wired = charliebot_wiring::register_all().expect("the server's packages register");
  let slots = wired.hooks.metadata_slots();
  let features = test_home::features_over(home.path(), Arc::clone(&wired.hooks));
  fill_late(&features, &wired.late);
  let store = &features.store;
  for index in 0..SESSIONS {
    let id = format!("s{index:05}");
    let mut meta = SessionMetadata::new(&id, format!("name {index:05}"), TaskProfile::Manager);
    if index % ACTIVE_EVERY != 0 {
      meta.status = SessionStatus::Archived;
    }
    meta.set_extra(event_types::WEB_STATUS, json!({"now": format!("doing {index:05}")}));
    let directory = store.session_dir(&id);
    fs::create_dir_all(directory.join("data")).expect("the data directory is created");
    fs::write(directory.join("metadata.json"), meta.to_json_string(&slots, true))
      .expect("metadata");
    fs::write(store.chat_events_path(&id), "").expect("the log writes");
  }
  store.enable_tree_index_background_refresh();
  let app = features
    .hooks
    .routers()
    .iter()
    .fold(Router::new(), |router, route| router.merge((route.build)(&features)));

  let (first_text, first) = start(&app).await;
  let (_, warm) = start(&app).await;
  // Past every memo's lifetime, as between two talks.
  tokio::time::sleep(Duration::from_secs(11)).await;
  let (_, stale) = start(&app).await;
  // Right after a session's metadata changed, as on a busy server.
  store.mark_unread("s00160").await.expect("the mark writes");
  let (_, after_write) = start(&app).await;
  println!(
    "talk_start_32000: first={first:?} warm={warm:?} stale={stale:?} after_write={after_write:?}"
  );

  assert!(first_text.contains("name 31840：doing 31840"), "{first_text}");
  assert!(!first_text.contains("name 00001："));
  // A rename and a status change show in the next call.
  store.rename_session("s00320", "renamed").await.expect("the rename writes");
  let (renamed, _) = start(&app).await;
  assert!(renamed.contains("renamed：doing 00320"), "{renamed}");
}
