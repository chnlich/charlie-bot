//! The coding and zstd level each route class answers with, read from the wire through the composed app.
//!
//! A class is sent twice: with `Accept-Encoding: zstd` alone, and with the list a browser sends. A zstd body's level is
//! read from the bytes the client receives, whichever layer compressed them: a level reproduces the body when its zstd
//! form of the decoded body equals those bytes. A row passes when its table level reproduces the body and, on a
//! per-request row, level 19 does not. A page row passes when its body is the whole body at level 9 or a head frame at
//! level 9 followed by the page tail's frame. Levels of one strategy can produce the same bytes, so a mismatch prints
//! every level that reproduces the body.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::Response;
use charliebot_compat::compression::{ZSTD_TAIL_LEVEL, entity_tag_hashes};
use charliebot_compat::file_urls::FILE_SERVER_MOUNT;
use charliebot_compat::mimetypes::MimeTypes;
use charliebot_compat::responses::Failure;
use charliebot_registry::FeatureContext;
use charliebot_store::metadata::TaskProfile;
use charliebot_store::{CreateTask, TaskCaller};
use http_body_util::BodyExt;
use serde_json::Map;
use tower::ServiceExt;
use tower::util::BoxCloneSyncService;

use crate::app;
use crate::buildinfo::BuildInfo;
use crate::packages::composed_app;
use crate::state::{AppState, StaticMount};

type App = BoxCloneSyncService<Request<Body>, Response, std::convert::Infallible>;

const ACCESS_KEY: &str = "synthetic-access-key";
/// The `Accept-Encoding` of a zstd-only client, and the list a browser sends.
const ZSTD_ONLY: &str = "zstd";
const FULL_LIST: &str = "gzip, deflate, br, zstd";
/// The synthetic sessions the listing routes name, and the lines of the first session's events file. Each listing body
/// and each events body is larger than the transport's minimum size.
const SESSIONS: usize = 12;
const EVENT_LINES: usize = 40;

/// The coding a route class answers with: identity, gzip, or zstd at the levels its table names.
///
/// `ZstdPage` is a page body that a page's tail may split: the whole body at level 9, or, after the page's first body,
/// a head frame at level 9 and the page tail's frame at [`ZSTD_TAIL_LEVEL`].
#[derive(Clone, Copy, Debug)]
enum Wire {
  Identity,
  Gzip,
  Zstd(i32),
  ZstdPage,
}

impl Wire {
  fn label(self) -> String {
    match self {
      Wire::Identity => "identity".to_string(),
      Wire::Gzip => "gzip".to_string(),
      Wire::Zstd(level) => format!("zstd {level}"),
      Wire::ZstdPage => "zstd page".to_string(),
    }
  }
}

/// A synthetic home served by the composed app. The home stays alive with the fixture, since the app reads its files.
struct Fixture {
  app: App,
  session: String,
  /// A plain text file under the home, read through the file server's absolute-path mount.
  notes: PathBuf,
  _home: tempfile::TempDir,
}

/// The composed app's router over `features`, with the `/static` mount the server's startup gives the web app's static
/// tree (`main.rs`). `composed_app` builds with no static mounts, so a `/static` path would answer 404 there.
fn app_with_static_mount(features: Arc<FeatureContext>) -> App {
  let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../..");
  let state = Arc::new(AppState {
    features,
    build_info: BuildInfo { sha: "synthetic".to_string(), started_at: "synthetic".to_string() },
    static_mounts: StaticMount::app_mounts(&repo_root, &[]),
    mime_types: MimeTypes::builtin(),
  });
  app::build(state)
}

async fn fixture() -> Fixture {
  fixture_over(SESSIONS, true).await
}

/// [`fixture`] with `sessions` synthetic sessions, and with the `/static` mount only when `static_mount` asks for it.
/// The hash-count test needs neither the static mount nor a dozen sessions, so it builds the cheaper fixture.
async fn fixture_over(sessions: usize, static_mount: bool) -> Fixture {
  let home = tempfile::tempdir().expect("a temporary home");
  std::fs::write(home.path().join("credentials.yaml"), format!("charliebot:\n  access_key: {ACCESS_KEY}\n"))
    .expect("the credentials file");
  std::fs::write(
    home.path().join("config.yaml"),
    "backends:\n  options:\n    - {id: synthetic-claude, label: Synthetic, type: cc-claude, model: claude-opus-5}\n  calls:\n    new_session: synthetic-claude\n",
  )
  .expect("the config file");
  let (composed, features) = composed_app(home.path());
  let app = if static_mount { app_with_static_mount(Arc::clone(&features)) } else { composed };
  let mut ids = Vec::new();
  for index in 0..sessions {
    let meta = features
      .store
      .create_task(
        CreateTask {
          request_id: format!("route-level-{index}"),
          task_parent_id: None,
          profile: TaskProfile::Manager,
          task: None,
          name: Some(format!("needle session {index}")),
          backend: Some("synthetic-claude".to_string()),
          group: None,
          session_id: None,
        },
        TaskCaller::System,
        Map::new(),
      )
      .await
      .expect("a synthetic session");
    ids.push(meta.id);
  }
  let session = ids.swap_remove(0);
  let events = features.store.chat_events_path(&session);
  std::fs::create_dir_all(events.parent().expect("the session directory")).expect("the session directory");
  let lines: String = (0..EVENT_LINES)
    .map(|index| format!("{{\"type\":\"assistant\",\"content\":\"event {index} {}\"}}\n", "e".repeat(60)))
    .collect();
  std::fs::write(&events, lines).expect("the events file");
  let notes = home.path().join("notes.txt");
  let text: String = (0..EVENT_LINES)
    .map(|index| {
      let hash = (index as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
      format!("note {index} {hash:016x} {}\n", "n".repeat(24))
    })
    .collect();
  std::fs::write(&notes, text).expect("the notes file");
  Fixture { app, session, notes, _home: home }
}

/// One answer through the app: its status, its `Content-Encoding`, its body, and the failure a 500 carries.
struct Answer {
  status: StatusCode,
  coding: Option<String>,
  body: Vec<u8>,
  failure: Option<String>,
}

async fn answer(app: &App, path: &str, accept: &str) -> Answer {
  let request = Request::builder()
    .uri(path)
    .header(header::AUTHORIZATION, format!("Bearer {ACCESS_KEY}"))
    .header(header::ACCEPT_ENCODING, accept)
    .body(Body::empty())
    .expect("the request builds");
  let response = app.clone().oneshot(request).await.expect("the route answers");
  let status = response.status();
  let coding = response
    .headers()
    .get(header::CONTENT_ENCODING)
    .map(|value| value.to_str().expect("a coding is visible ASCII").to_string());
  let failure = response.extensions().get::<Failure>().map(|failure| format!("{}: {}", failure.kind, failure.detail));
  let body = response.into_body().collect().await.expect("the body reads").to_bytes().to_vec();
  Answer { status, coding, body, failure }
}

/// Whether the zstd form of `wire`'s decoded body at `level` is `wire` itself.
fn reproduces(wire: &[u8], level: i32) -> bool {
  let decoded = zstd::decode_all(wire).expect("the zstd body decodes");
  zstd::encode_all(decoded.as_slice(), level).expect("the body compresses") == wire
}

/// Every level from 1 to 19 that reproduces `wire`, for a mismatch's message.
fn reproducing_levels(wire: &[u8]) -> Vec<i32> {
  (1..=19).filter(|level| reproduces(wire, *level)).collect()
}

/// Whether `wire` is a page body in its tail form: a head frame at level 9 and the page tail's frame at its own level,
/// each frame reproducing the bytes it decodes to.
fn reproduces_as_page_tail(wire: &[u8]) -> bool {
  let head_len = zstd::zstd_safe::find_frame_compressed_size(wire).expect("the first zstd frame measures");
  let (head, tail) = wire.split_at(head_len);
  let head_plain = zstd::decode_all(head).expect("the head frame decodes");
  let tail_plain = zstd::decode_all(tail).expect("the tail frame decodes");
  zstd::encode_all(head_plain.as_slice(), 9).expect("the head compresses") == head
    && zstd::encode_all(tail_plain.as_slice(), ZSTD_TAIL_LEVEL).expect("the tail compresses") == tail
}

/// Whether `answer` is the wire `expected` names. A zstd row checks its table level and, on a per-request row, that
/// level 19 does not reproduce the body: a level-19 body is the form this test exists to exclude.
fn matches(answer: &Answer, expected: Wire) -> bool {
  match (expected, answer.coding.as_deref()) {
    (Wire::Identity, None) | (Wire::Gzip, Some("gzip")) => true,
    (Wire::Zstd(level), Some("zstd")) => {
      reproduces(&answer.body, level) && (level == 19 || !reproduces(&answer.body, 19))
    }
    (Wire::ZstdPage, Some("zstd")) => reproduces(&answer.body, 9) || reproduces_as_page_tail(&answer.body),
    _ => false,
  }
}

/// Sends each row's route with both client headers, prints one row per answer, and returns the answers that differ from
/// the wire their row names.
async fn check_rows(app: &App, rows: &[(&str, String, Wire, Wire)]) -> Vec<String> {
  println!("{:<18} {:<26} {:<16} {:<12} result", "route class", "Accept-Encoding", "Content-Encoding", "expected");
  let mut mismatches = Vec::new();
  for (class, path, zstd_only, full_list) in rows {
    for (accept, expected) in [(ZSTD_ONLY, *zstd_only), (FULL_LIST, *full_list)] {
      let answer = answer(app, path, accept).await;
      assert_eq!(
        answer.status,
        StatusCode::OK,
        "{class} answers 200 for Accept-Encoding {accept}: {:?} {}",
        answer.failure,
        String::from_utf8_lossy(&answer.body[..answer.body.len().min(400)])
      );
      let ok = matches(&answer, expected);
      let shown = answer.coding.as_deref().unwrap_or("identity");
      let result = if ok { "ok" } else { "MISMATCH" };
      println!("{class:<18} {accept:<26} {shown:<16} {:<12} {result}", expected.label());
      if !ok {
        let levels = match answer.coding.as_deref() {
          Some("zstd") => format!("zstd levels that reproduce the body: {:?}", reproducing_levels(&answer.body)),
          _ => "no zstd levels".to_string(),
        };
        mismatches.push(format!("{class} for {accept}: coding {shown}, {levels}, expected {}", expected.label()));
      }
    }
  }
  mismatches
}

/// The test takes longer than the unit-test time bound in a debug build, so it runs in the Integration lane. The
/// Integration workflow selects it through the `dev/integration-paths.toml` entry for `rust/crates/app/server/**` that
/// names `charliebot-server::bin/charliebot-server`.
#[tokio::test]
#[ignore = "integration"]
async fn the_json_and_event_routes_answer_the_coding_and_zstd_level_their_table_names() {
  let fixture = fixture().await;
  let session = &fixture.session;
  let rows = [
    ("tree", "/api/sessions/tree".to_string(), Wire::Zstd(9), Wire::Zstd(9)),
    ("search", "/api/sessions/search?q=needle".to_string(), Wire::Zstd(9), Wire::Zstd(9)),
    ("bootstrap", format!("/api/sessions/{session}/bootstrap"), Wire::Zstd(6), Wire::Zstd(6)),
    ("history", "/api/concurrency/history?range=7d".to_string(), Wire::Zstd(6), Wire::Zstd(6)),
    ("events full file", format!("/api/sessions/{session}/events.jsonl"), Wire::Zstd(3), Wire::Zstd(3)),
    ("events tail", format!("/api/sessions/{session}/events.jsonl?tail=200"), Wire::Identity, Wire::Gzip),
    ("status answer", "/api/sessions/status?filter=all".to_string(), Wire::Identity, Wire::Gzip),
    ("static asset", "/static/css/styles.css".to_string(), Wire::Identity, Wire::Gzip),
    ("plain file", format!("{FILE_SERVER_MOUNT}{}", fixture.notes.display()), Wire::Zstd(9), Wire::Zstd(9)),
  ];
  let mismatches = check_rows(&fixture.app, &rows).await;
  assert!(mismatches.is_empty(), "the wire differs from the table:\n{}", mismatches.join("\n"));
}

/// The chat page's body is keyed by its session, sidebar and bootstrap texts, so both client headers take the page
/// form: the whole body at level 9, or, for a body after the page's first, a level-9 head and the tail frame at its
/// own level. The test takes longer than the unit-test time bound in a debug build, so it runs in the Integration lane.
/// The Integration workflow selects it through the `dev/integration-paths.toml` entry for `rust/crates/app/server/**`
/// that names `charliebot-server::bin/charliebot-server`.
#[tokio::test]
#[ignore = "integration"]
async fn the_chat_page_answers_its_page_zstd_form_through_the_composed_app() {
  let fixture = fixture().await;
  let rows = [("chat page", format!("/?session={}", fixture.session), Wire::ZstdPage, Wire::ZstdPage)];
  let mismatches = check_rows(&fixture.app, &rows).await;
  assert!(mismatches.is_empty(), "the wire differs from the table:\n{}", mismatches.join("\n"));
}

/// One answer's status, headers and body through the app, for a request that names `accept` as its `Accept-Encoding`
/// and `if_none_match` as its `If-None-Match`, when each is given.
async fn answer_with_headers(
  app: &App,
  path: &str,
  accept: Option<&str>,
  if_none_match: Option<&str>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
  let mut request = Request::builder().uri(path).header(header::AUTHORIZATION, format!("Bearer {ACCESS_KEY}"));
  if let Some(accept) = accept {
    request = request.header(header::ACCEPT_ENCODING, accept);
  }
  if let Some(tag) = if_none_match {
    request = request.header(header::IF_NONE_MATCH, tag);
  }
  let response = app.clone().oneshot(request.body(Body::empty()).expect("the request builds")).await;
  let response = response.expect("the route answers");
  let status = response.status();
  let headers = response.headers().clone();
  let body = response.into_body().collect().await.expect("the body reads").to_bytes().to_vec();
  (status, headers, body)
}

/// The ETag a `coding` form of the answer named `identity_tag` takes: the identity tag with the coding's name before
/// its closing quote (RFC 9110 section 8.8.3).
fn coded_tag_of(identity_tag: &str, coding: &str) -> String {
  let unquoted = identity_tag.strip_suffix('"').expect("an identity tag ends with its closing quote");
  format!("{unquoted}-{coding}\"")
}

fn tag_text(headers: &HeaderMap, class: &str) -> String {
  headers
    .get(header::ETAG)
    .unwrap_or_else(|| panic!("{class} names its answer's version with an ETag"))
    .to_str()
    .expect("an ETag is visible ASCII")
    .to_string()
}

/// Asks the route for its identity answer and its gzip answer. The gzip answer names the identity answer's tag with
/// the gzip coding, and its decoded body is the identity body. A body that moves between two requests (a status token,
/// a row a background task just wrote) gives the two answers different bodies, so the pair is asked again until both
/// hold one body.
/// A stored form that is wrong gives different bodies on every try, so the tenth try panics.
async fn assert_gzip_answer_names_identity_tag(app: &App, class: &str, path: &str) {
  const ATTEMPTS: usize = 10;
  for _ in 0..ATTEMPTS {
    let (status, identity_headers, identity) = answer_with_headers(app, path, None, None).await;
    assert_eq!(status, StatusCode::OK, "{class} answers its identity body");
    let identity_tag = tag_text(&identity_headers, class);

    let (status, headers, body) = answer_with_headers(app, path, Some("gzip"), None).await;
    assert_eq!(status, StatusCode::OK, "{class} answers its gzip form");
    assert_eq!(headers[header::CONTENT_ENCODING], "gzip", "{class} names its coding");
    let mut decoded = Vec::new();
    flate2::read::GzDecoder::new(&body[..]).read_to_end(&mut decoded).expect("the gzip form inflates");
    if decoded != identity {
      continue;
    }
    assert_eq!(
      tag_text(&headers, class),
      coded_tag_of(&identity_tag, "gzip"),
      "{class}: the gzip form names the identity tag {identity_tag} with the coding's name"
    );
    return;
  }
  panic!("{class}: the identity and gzip answers held different bodies in {ATTEMPTS} attempts");
}

#[tokio::test]
async fn the_search_gzip_answer_names_the_identity_tag_with_gzip() {
  let fixture = fixture().await;
  assert_gzip_answer_names_identity_tag(&fixture.app, "search", "/api/sessions/search?q=needle").await;
}

#[tokio::test]
async fn the_compact_listing_gzip_answer_names_the_identity_tag_with_gzip() {
  let fixture = fixture().await;
  assert_gzip_answer_names_identity_tag(&fixture.app, "compact listing", "/api/sessions/?compact=1").await;
}

#[tokio::test]
async fn the_bootstrap_gzip_answer_names_the_identity_tag_with_gzip() {
  let fixture = fixture().await;
  let path = format!("/api/sessions/{}/bootstrap", fixture.session);
  assert_gzip_answer_names_identity_tag(&fixture.app, "bootstrap", &path).await;
}

#[tokio::test]
async fn the_full_events_file_gzip_answer_names_the_identity_tag_with_gzip() {
  let fixture = fixture().await;
  let path = format!("/api/sessions/{}/events.jsonl", fixture.session);
  assert_gzip_answer_names_identity_tag(&fixture.app, "full events file", &path).await;
}

/// A request that names a coded tag gets `304` with no body, and the identity tag does not name the gzip form.
#[tokio::test]
async fn a_request_naming_the_gzip_tag_gets_304_with_no_body() {
  let fixture = fixture().await;
  let path = format!("/api/sessions/{}/events.jsonl", fixture.session);
  let (_, identity_headers, _) = answer_with_headers(&fixture.app, &path, None, None).await;
  let identity_tag = tag_text(&identity_headers, "full events file");
  let (_, gzip_headers, _) = answer_with_headers(&fixture.app, &path, Some("gzip"), None).await;
  let coded_tag = tag_text(&gzip_headers, "full events file");

  let (status, headers, body) = answer_with_headers(&fixture.app, &path, Some("gzip"), Some(&coded_tag)).await;
  assert_eq!(status, StatusCode::NOT_MODIFIED, "the coded tag answers 304");
  assert!(body.is_empty(), "a 304 carries no body");
  assert_eq!(tag_text(&headers, "full events file"), coded_tag);

  let (status, _, body) = answer_with_headers(&fixture.app, &path, Some("gzip"), Some(&identity_tag)).await;
  assert_eq!(status, StatusCode::OK, "the identity tag does not name the gzip form");
  assert!(!body.is_empty());
}

/// The other JSON answers that set their own coding name the identity answer's tag with it too: the status answer, the
/// session tree and the whole sidebar listing.
#[tokio::test]
async fn the_status_tree_and_whole_listing_gzip_answers_name_the_identity_tag() {
  let fixture = fixture().await;
  for (class, path) in [
    ("status answer", "/api/sessions/status?filter=all"),
    ("session tree", "/api/sessions/tree"),
    ("whole listing", "/api/sessions/"),
  ] {
    assert_gzip_answer_names_identity_tag(&fixture.app, class, path).await;
  }
}

/// The entity-tag hash calls one answer path takes on a repeat request: the second of two requests that name the same
/// body's coding, retried until both answers hold one body. The counter is process-wide, and nextest runs each test in
/// its own process, so no other test's hashes enter this window.
async fn repeat_hash_calls(app: &App, path: &str, accept: &str) -> u64 {
  const ATTEMPTS: usize = 10;
  for _ in 0..ATTEMPTS {
    let (status, _, first) = answer_with_headers(app, path, Some(accept), None).await;
    assert_eq!(status, StatusCode::OK, "{path} answers its body");
    let before = entity_tag_hashes();
    let (status, _, second) = answer_with_headers(app, path, Some(accept), None).await;
    let calls = entity_tag_hashes() - before;
    assert_eq!(status, StatusCode::OK, "{path} answers its body on the repeat");
    if first == second {
      return calls;
    }
  }
  panic!("{path} answered different bodies in {ATTEMPTS} attempts");
}

/// Every answer path that returns a coded or tagged body hashes no more on a repeat request than the base did, when
/// the base served the body from its memo. The base hashed each of these coded forms once, when its memo first built
/// it, and answered every repeat from the memo without hashing. The fixture's first render of the chat page costs
/// longer than the unit-test time bound, so this test runs in the Integration lane.
#[tokio::test]
#[ignore = "integration"]
async fn a_repeat_request_hashes_no_more_bodies_than_the_base_served_from_its_memo() {
  let fixture = fixture_over(SESSIONS, false).await;
  let session = &fixture.session;
  let rows = [
    ("chat page", format!("/?session={session}")),
    ("home page", "/home".to_string()),
    ("events viewer page", format!("/sessions/{session}/events")),
    ("status", "/api/sessions/status?filter=all".to_string()),
    ("search", "/api/sessions/search?q=needle".to_string()),
    ("tree", "/api/sessions/tree".to_string()),
    ("whole listing", "/api/sessions/".to_string()),
    ("compact listing", "/api/sessions/?compact=1".to_string()),
    ("compact move listing", "/api/sessions/?compact=move".to_string()),
    ("bootstrap", format!("/api/sessions/{session}/bootstrap")),
    ("events file", format!("/api/sessions/{session}/events.jsonl")),
    ("history", "/api/concurrency/history?range=7d".to_string()),
  ];
  println!("{:<24} {:>12}", "path", "repeat hashes");
  let mut over = Vec::new();
  for (class, path) in &rows {
    let calls = repeat_hash_calls(&fixture.app, path, "gzip").await;
    println!("{class:<24} {calls:>12}");
    if calls > 0 {
      over.push(format!("{class} ({path}) took {calls} hash calls on a repeat request"));
    }
  }
  assert!(over.is_empty(), "a repeat request hashed where the base served from its memo:\n{}", over.join("\n"));
}
