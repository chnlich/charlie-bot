//! The entity-tag hash calls each coded answer path makes on a repeat request.
//!
//! The base hashed each coded form once, when its memo first built it, and answered every repeat from the memo without
//! hashing. This test proves each path keeps that count: the second of two requests for one body makes no hash call.
//! The counter is process-wide, and nextest runs each test in its own process, so no other test's hashes enter a
//! measurement window.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use charliebot_compat::compression::entity_tag_hashes;
use charliebot_services::templating::Templating;
use charliebot_store::metadata::TaskProfile;
use tower::ServiceExt;

use crate::Handles;
use crate::test_support::{create_node, feature_context};

const GZIP: &str = "gzip";
/// The first two bytes of a gzip stream.
const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];

/// The session-api routes this test measures, over one feature context.
fn router(handles: &Arc<Handles>) -> Router {
  crate::routes::routes(handles).merge(crate::concurrency::routes(handles))
}

/// One answer through `app`, with the request naming gzip.
async fn answer(app: &Router, path: &str) -> (StatusCode, Vec<u8>) {
  let request = Request::builder()
    .uri(path)
    .header(header::ACCEPT_ENCODING, GZIP)
    .body(Body::empty())
    .expect("the request builds");
  let response = app.clone().oneshot(request).await.expect("the route answers");
  let status = response.status();
  let body =
    axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("the body reads").to_vec();
  (status, body)
}

/// The fewest entity-tag hash calls a repeat of `path` makes: the second of two requests that answer one body, over
/// several request pairs. A body that moves between the two requests is retried, and the fewest repeat count of a
/// path whose inputs can move (a status generation, a record set) is the count a steady repeat takes.
async fn repeat_hash_calls(app: &Router, path: &str) -> u64 {
  const PAIRS: usize = 4;
  let mut fewest = u64::MAX;
  for _ in 0..PAIRS {
    let (status, first) = answer(app, path).await;
    assert_eq!(status, StatusCode::OK, "{path} answers its body");
    // A body under the transport's minimum is sent plain, with no coded form to hash, so a plain answer would pass with
    // zero hash calls. The gzip header shows the body is coded, so its repeat exercises the memo.
    assert!(first.starts_with(&GZIP_MAGIC), "{path} answers a coded body");
    let before = entity_tag_hashes();
    let (status, second) = answer(app, path).await;
    let calls = entity_tag_hashes() - before;
    assert_eq!(status, StatusCode::OK, "{path} answers its body on the repeat");
    if first == second {
      fewest = fewest.min(calls);
    }
  }
  assert_ne!(
    fewest,
    u64::MAX,
    "{path} answered two different bodies in every one of {PAIRS} request pairs"
  );
  fewest
}

/// Every coded answer path hashes no body on a repeat request where the base served the body from its memo.
#[tokio::test]
async fn a_repeat_request_hashes_no_more_bodies_than_the_base_served_from_its_memo() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let session =
    create_node(&features.store, "hash-count-session", None, TaskProfile::Manager).await;
  // Each row costs a metadata write with its syncs, so the rows are few and long-named: eight rows of 90-character
  // names keep every row answer past the transport's minimum size, so each one is coded and its repeat is the memo path.
  for index in 0..8 {
    let name = format!("hash-count-row-{index}-{}", "n".repeat(90));
    create_node(&features.store, &name, None, TaskProfile::Manager).await;
  }
  let events = features.store.chat_events_path(&session.id);
  std::fs::create_dir_all(events.parent().expect("the session directory"))
    .expect("the session directory");
  let lines: String = (0..40)
    .map(|index| {
      format!("{{\"type\":\"assistant\",\"content\":\"event {index} {}\"}}\n", "e".repeat(60))
    })
    .collect();
  std::fs::write(&events, lines).expect("the events file");
  let app = router(&handles);
  let rows = [
    ("status", "/api/sessions/status?filter=all".to_string()),
    ("search", "/api/sessions/search?q=hash".to_string()),
    ("tree", "/api/sessions/tree".to_string()),
    ("whole listing", "/api/sessions/".to_string()),
    ("compact listing", "/api/sessions/?compact=1".to_string()),
    ("compact move listing", "/api/sessions/?compact=move".to_string()),
    ("bootstrap", format!("/api/sessions/{}/bootstrap", session.id)),
    ("events file", format!("/api/sessions/{}/events.jsonl", session.id)),
    ("history", "/api/concurrency/history?range=7d".to_string()),
  ];
  println!("{:<24} {:>12}", "path", "repeat hashes");
  let mut over = Vec::new();
  for (class, path) in &rows {
    let calls = repeat_hash_calls(&app, path).await;
    println!("{class:<24} {calls:>12}");
    if calls > 0 {
      over.push(format!("{class} ({path}) took {calls} hash calls on a repeat request"));
    }
  }

  // The page path: the templating layer's coded response for one body. The first and second answers serve one kept
  // form, and a changed body takes a new tag.
  let root = tempfile::tempdir().expect("a template root");
  let templating = Templating::new(root.path(), root.path(), &[], None);
  let parts = Request::builder()
    .uri("/page")
    .header(header::ACCEPT_ENCODING, GZIP)
    .body(())
    .expect("the request builds")
    .into_parts()
    .0;
  let page = format!("<main>{}</main>", "<p>a page row</p>".repeat(200));
  let first = templating.page_response("page.html", page.clone(), &parts);
  assert_eq!(first.status(), StatusCode::OK);
  let before = entity_tag_hashes();
  let second = templating.page_response("page.html", page.clone(), &parts);
  let calls = entity_tag_hashes() - before;
  println!("{:<24} {calls:>12}", "page");
  if calls > 0 {
    over.push(format!("page took {calls} hash calls on a repeat request"));
  }
  let changed = templating.page_response("page.html", format!("{page}<!-- changed -->"), &parts);
  assert_eq!(tag(&second), tag(&first), "a repeat page answer names the same tag");
  assert_ne!(tag(&changed), tag(&first), "a changed page body takes a new tag");

  assert!(
    over.is_empty(),
    "a repeat request hashed where the base served from its memo:\n{}",
    over.join("\n")
  );
}

/// The `ETag` header of `response`.
fn tag(response: &axum::response::Response) -> String {
  response
    .headers()
    .get(header::ETAG)
    .expect("a coded page names its tag")
    .to_str()
    .expect("an entity tag is visible ASCII")
    .to_string()
}
