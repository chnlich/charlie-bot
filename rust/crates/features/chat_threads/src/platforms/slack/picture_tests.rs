//! A Slack thread reply's pictures: they upload under the bot token, the text and the shared pictures land in the reply's
//! thread, and a refused picture reaches Slack with no call at all.

use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::header::CONTENT_TYPE;
use axum::http::{Method, Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::platforms::slack::api::routes;
use crate::platforms::slack::event_types::SLACK_REPLY;
use crate::platforms::slack::pictures::MAX_PICTURE_BYTES;
use crate::platforms::slack::test_support::{FakeApi, Home};
use crate::platforms::slack::thread_adapter::SlackThreadAdapter;
use crate::thread_base::ThreadAdapter;
use crate::thread_entry;

const THREAD_TS: &str = "1700000000.000050";
const PNG_BYTES: &[u8] = b"\x89PNG\r\n\x1a\nsynthetic picture";
const JPEG_BYTES: &[u8] = b"\xFF\xD8\xFFsynthetic picture";
const TEXT_BYTES: &[u8] = b"not a picture";

/// A thread session with the operator's summon as its newest message, so a reply to it has no unread message to refuse.
async fn summoned_thread(home: &Home, api: &FakeApi) -> String {
  let session = home.thread_session("synthetic-picture-session", THREAD_TS).await;
  home.listen_thread(&session.id, THREAD_TS, Some(THREAD_TS)).await;
  home.store_summon(&session.id, THREAD_TS, THREAD_TS, "U_ALLOWED").await;
  api.set_thread_messages(vec![
    json!({"user": "U_ALLOWED", "ts": THREAD_TS, "text": "<@U_BOT> summon"}),
  ]);
  session.id
}

fn write_file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
  let path = dir.join(name);
  std::fs::write(&path, bytes).expect("the test file writes");
  path
}

/// A file that holds a PNG signature and is one byte over Slack's limit. The extra length is sparse, so it takes no disk.
fn oversize_picture(dir: &Path) -> PathBuf {
  let path = write_file(dir, "oversize.png", PNG_BYTES);
  OpenOptions::new()
    .write(true)
    .open(&path)
    .and_then(|file| file.set_len(MAX_PICTURE_BYTES + 1))
    .expect("the oversize test picture is sized");
  path
}

/// The paths of the calls that make up a reply's picture steps, in the order the fake received them.
fn picture_steps(api: &FakeApi) -> Vec<String> {
  api
    .calls()
    .into_iter()
    .map(|call| call.1)
    .filter(|path| {
      path.starts_with("/upload/")
        || matches!(
          path.as_str(),
          "/api/files.getUploadURLExternal"
            | "/api/chat.postMessage"
            | "/api/files.completeUploadExternal"
        )
    })
    .collect()
}

/// The body of the first call to `path`.
fn first_call(api: &FakeApi, path: &str) -> Value {
  api.calls().into_iter().find(|call| call.1 == path).map(|call| call.2).expect("the call was made")
}

#[tokio::test]
async fn two_pictures_upload_before_the_text_and_share_into_the_reply_thread_after_it() {
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  let session_id = summoned_thread(&home, &api).await;
  let dir = tempfile::tempdir().expect("a scratch directory");
  let first = write_file(dir.path(), "first.png", PNG_BYTES);
  let second = write_file(dir.path(), "second.jpg", JPEG_BYTES);
  let adapter: Arc<dyn ThreadAdapter> =
    Arc::new(SlackThreadAdapter::with_client(Arc::clone(&home.features), Arc::clone(&api.client)));

  let readback = thread_entry::post_reply_to_thread(
    &adapter,
    &home.handles,
    &session_id,
    "the screenshots",
    None,
    None,
    None,
    &[first, second],
    None,
    None,
  )
  .await
  .expect("the reply posts with its pictures");

  assert_eq!(
    picture_steps(&api),
    [
      "/api/files.getUploadURLExternal",
      "/upload/F0001",
      "/api/files.getUploadURLExternal",
      "/upload/F0002",
      "/api/chat.postMessage",
      "/api/files.completeUploadExternal",
    ]
  );
  let calls = api.calls();
  let tickets: Vec<&Value> = calls
    .iter()
    .filter(|call| call.1 == "/api/files.getUploadURLExternal")
    .map(|call| &call.2)
    .collect();
  assert_eq!(tickets[0]["filename"], "first.png");
  assert_eq!(tickets[0]["length"], PNG_BYTES.len().to_string());
  assert_eq!(tickets[1]["filename"], "second.jpg");
  assert_eq!(tickets[1]["length"], JPEG_BYTES.len().to_string());
  assert_eq!(
    api.uploads(),
    vec![("F0001".to_string(), PNG_BYTES.to_vec()), ("F0002".to_string(), JPEG_BYTES.to_vec())]
  );

  let post = first_call(&api, "/api/chat.postMessage");
  assert_eq!(post["channel"], "C_TEST");
  assert_eq!(post["thread_ts"], THREAD_TS);
  assert_eq!(post["text"], "the screenshots");
  let shared = first_call(&api, "/api/files.completeUploadExternal");
  assert_eq!(shared["channel_id"], "C_TEST");
  assert_eq!(shared["thread_ts"], THREAD_TS);
  assert_eq!(shared["files"], json!([{"id": "F0001"}, {"id": "F0002"}]).to_string());
  assert_eq!(
    readback["pictures"],
    json!(["https://files.example.test/F0001", "https://files.example.test/F0002"])
  );
}

#[tokio::test]
async fn a_picture_that_slack_refuses_to_take_posts_no_text() {
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  let session_id = summoned_thread(&home, &api).await;
  api.set_files_missing_scope();
  let dir = tempfile::tempdir().expect("a scratch directory");
  let picture = write_file(dir.path(), "shot.png", PNG_BYTES);
  let adapter: Arc<dyn ThreadAdapter> =
    Arc::new(SlackThreadAdapter::with_client(Arc::clone(&home.features), Arc::clone(&api.client)));

  let refused = thread_entry::post_reply_to_thread(
    &adapter,
    &home.handles,
    &session_id,
    "the screenshot",
    None,
    None,
    None,
    &[picture],
    None,
    None,
  )
  .await
  .unwrap_err();

  assert_eq!(refused.status, StatusCode::BAD_GATEWAY);
  let message = refused.to_string();
  assert!(message.contains("nothing was posted"), "{message}");
  assert!(message.contains("missing_scope"), "{message}");
  assert!(api.posts().is_empty(), "no text reaches the thread");
  assert!(api.uploads().is_empty());
}

/// Each refusal reaches the route before any Slack call: the route answers 422 naming the path and the reason, and the
/// fake server gets no call and no post.
#[tokio::test]
async fn a_refused_picture_names_its_path_and_reason_and_the_fake_server_gets_no_call() {
  let dir = tempfile::tempdir().expect("a scratch directory");
  let valid = write_file(dir.path(), "valid.png", PNG_BYTES);
  let missing = dir.path().join("missing.png");
  let text = write_file(dir.path(), "notes.png", TEXT_BYTES);
  let oversize = oversize_picture(dir.path());
  let cases = [
    (vec![valid.clone(), missing.clone()], missing, "it cannot be read"),
    (vec![text.clone()], text, "not a PNG, JPEG, GIF or WebP image"),
    (vec![oversize.clone()], oversize, "over Slack's limit"),
  ];

  for (pictures, refused_path, reason) in cases {
    let api = FakeApi::start(&[]).await;
    let home = Home::with_api(&api);
    let body = json!({
      "session_id": "synthetic-picture-session",
      "text": "the screenshots",
      "pictures": pictures,
    });
    let request = Request::builder()
      .method(Method::POST)
      .uri("/api/internal/slack/reply")
      .header(CONTENT_TYPE, "application/json")
      .body(Body::from(body.to_string()))
      .unwrap();
    let response = routes(&home.handles).oneshot(request).await.unwrap();

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let detail = serde_json::from_slice::<Value>(&bytes).unwrap()["detail"]
      .as_str()
      .expect("the refusal carries its detail")
      .to_string();
    let path = refused_path.display().to_string();
    assert!(detail.contains(&path), "{detail}");
    assert!(detail.contains(reason), "{detail}");
    assert!(api.calls().is_empty(), "{detail}");
    assert!(api.posts().is_empty(), "{detail}");
  }
}

/// The request id a run's reply carries. A retry of the reply in the same run sends the same id.
const REQUEST_ID: &str = "synthetic-picture-request";

/// The texts the bot posted into the fake thread, in thread order. A text is a bot message with no shared file.
fn bot_texts(api: &FakeApi) -> Vec<String> {
  api
    .thread()
    .iter()
    .filter(|message| message["user"] == "U_BOT" && message.get("files").is_none())
    .map(|message| message["text"].as_str().expect("a bot text carries its text").to_string())
    .collect()
}

/// The file messages the bot shared into the fake thread.
fn shared_file_messages(api: &FakeApi) -> usize {
  api.thread().iter().filter(|message| message.get("files").is_some()).count()
}

fn delete_calls(api: &FakeApi) -> usize {
  api.calls().iter().filter(|call| call.1 == "/api/chat.delete").count()
}

fn replies_reads(api: &FakeApi) -> usize {
  api.calls().iter().filter(|call| call.1 == "/api/conversations.replies").count()
}

#[tokio::test]
async fn a_refused_share_leaves_no_text_and_a_retry_posts_one_text_with_its_pictures() {
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  let session_id = summoned_thread(&home, &api).await;
  let dir = tempfile::tempdir().expect("a scratch directory");
  let picture = write_file(dir.path(), "shot.png", PNG_BYTES);
  let adapter: Arc<dyn ThreadAdapter> =
    Arc::new(SlackThreadAdapter::with_client(Arc::clone(&home.features), Arc::clone(&api.client)));
  let pictures = std::slice::from_ref(&picture);
  api.set_share_refused(true);

  let refused = thread_entry::post_reply_to_thread(
    &adapter,
    &home.handles,
    &session_id,
    "the screenshot",
    None,
    Some(REQUEST_ID),
    None,
    pictures,
    None,
    None,
  )
  .await
  .unwrap_err();

  assert_eq!(refused.status, StatusCode::BAD_GATEWAY);
  let message = refused.to_string();
  assert!(message.contains("not_in_channel"), "{message}");
  assert!(message.contains("taken back"), "{message}");
  assert!(bot_texts(&api).is_empty(), "the thread holds no text of the reply");
  assert_eq!(shared_file_messages(&api), 0);
  assert_eq!(delete_calls(&api), 1);
  assert!(
    home.events(&session_id).iter().all(|event| event["type"] != SLACK_REPLY),
    "the session records no reply that the thread does not hold"
  );

  api.set_share_refused(false);
  let readback = thread_entry::post_reply_to_thread(
    &adapter,
    &home.handles,
    &session_id,
    "the screenshot",
    None,
    Some(REQUEST_ID),
    None,
    pictures,
    None,
    None,
  )
  .await
  .expect("the retry posts the reply");

  assert_eq!(bot_texts(&api), ["the screenshot"]);
  assert_eq!(shared_file_messages(&api), 1);
  assert_eq!(readback["pictures"], json!(["https://files.example.test/F0002"]));
  assert_eq!(
    home.events(&session_id).iter().filter(|event| event["type"] == SLACK_REPLY).count(),
    1
  );
}

#[tokio::test]
async fn a_second_reply_after_a_reply_with_pictures_passes_the_stale_check() {
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  let session_id = summoned_thread(&home, &api).await;
  let dir = tempfile::tempdir().expect("a scratch directory");
  let picture = write_file(dir.path(), "shot.png", PNG_BYTES);
  let adapter: Arc<dyn ThreadAdapter> =
    Arc::new(SlackThreadAdapter::with_client(Arc::clone(&home.features), Arc::clone(&api.client)));
  thread_entry::post_reply_to_thread(
    &adapter,
    &home.handles,
    &session_id,
    "the screenshot",
    None,
    None,
    None,
    &[picture],
    None,
    None,
  )
  .await
  .expect("the reply with its picture posts");

  // The shared picture sits above the summon, so only the bot's identity keeps it out of the 412 list.
  thread_entry::post_reply_to_thread(
    &adapter,
    &home.handles,
    &session_id,
    "the follow up",
    None,
    None,
    None,
    &[],
    None,
    None,
  )
  .await
  .expect("the second reply passes the stale check");

  assert_eq!(bot_texts(&api), ["the screenshot", "the follow up"]);
  assert_eq!(shared_file_messages(&api), 1);
}

#[tokio::test]
async fn a_text_that_slack_will_not_take_back_is_named_as_staying_in_the_thread() {
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  let session_id = summoned_thread(&home, &api).await;
  let dir = tempfile::tempdir().expect("a scratch directory");
  let picture = write_file(dir.path(), "shot.png", PNG_BYTES);
  let adapter: Arc<dyn ThreadAdapter> =
    Arc::new(SlackThreadAdapter::with_client(Arc::clone(&home.features), Arc::clone(&api.client)));
  api.set_share_refused(true);
  api.set_delete_refused();

  let refused = thread_entry::post_reply_to_thread(
    &adapter,
    &home.handles,
    &session_id,
    "the screenshot",
    None,
    Some(REQUEST_ID),
    None,
    &[picture],
    None,
    None,
  )
  .await
  .unwrap_err();

  assert_eq!(refused.status, StatusCode::BAD_GATEWAY);
  let message = refused.to_string();
  assert!(message.contains(&format!("{REQUEST_ID}#1 (")), "{message}");
  assert!(message.contains("cant_delete_message"), "{message}");
  assert!(message.contains("stays in the thread"), "{message}");
  assert_eq!(bot_texts(&api), ["the screenshot"]);
}

/// A text of two paragraphs, each over half Slack's limit, posts as two chunks. The second chunk is refused, so the
/// first one, already in the thread, is taken back.
#[cfg(feature = "test-support")]
#[tokio::test]
async fn a_text_chunk_that_slack_refuses_takes_back_the_chunks_posted_before_it() {
  let _delays =
    crate::test_support::keyed_post_retry_delays_for_test([Duration::ZERO, Duration::ZERO]);
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  let session_id = summoned_thread(&home, &api).await;
  let dir = tempfile::tempdir().expect("a scratch directory");
  let picture = write_file(dir.path(), "shot.png", PNG_BYTES);
  let adapter: Arc<dyn ThreadAdapter> =
    Arc::new(SlackThreadAdapter::with_client(Arc::clone(&home.features), Arc::clone(&api.client)));
  api.reject_post_key(&format!("{REQUEST_ID}#2"));
  let text = format!("{}\n\n{}", "word ".repeat(6_000), "word ".repeat(6_000));

  let refused = thread_entry::post_reply_to_thread(
    &adapter,
    &home.handles,
    &session_id,
    &text,
    None,
    Some(REQUEST_ID),
    None,
    &[picture],
    None,
    None,
  )
  .await
  .unwrap_err();

  assert_eq!(refused.status, StatusCode::BAD_GATEWAY);
  let message = refused.to_string();
  assert!(message.contains("chunk 2 of 2"), "{message}");
  assert!(message.contains("taken back"), "{message}");
  assert!(bot_texts(&api).is_empty(), "the thread holds no chunk of the reply");
  assert_eq!(delete_calls(&api), 1);
}

/// A text of two paragraphs posts as two chunks. Slack refuses the second chunk's post, and the thread read that checks
/// whether that post landed fails. The reply still takes back the first chunk, already in the thread.
#[cfg(feature = "test-support")]
#[tokio::test]
async fn a_thread_read_that_fails_during_a_chunk_takes_back_the_chunks_posted_before_it() {
  let _delays =
    crate::test_support::keyed_post_retry_delays_for_test([Duration::ZERO, Duration::ZERO]);
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  let session_id = summoned_thread(&home, &api).await;
  let dir = tempfile::tempdir().expect("a scratch directory");
  let picture = write_file(dir.path(), "shot.png", PNG_BYTES);
  let adapter: Arc<dyn ThreadAdapter> =
    Arc::new(SlackThreadAdapter::with_client(Arc::clone(&home.features), Arc::clone(&api.client)));
  api.reject_post_key(&format!("{REQUEST_ID}#2"));
  // The reply reads the thread once, in the freshness judgment. The next read is the check
  // after chunk 2's refused post.
  api.set_replies_error_on_call(
    replies_reads(&api) + 2,
    json!({"ok": false, "error": "ratelimited"}),
  );
  let text = format!("{}\n\n{}", "word ".repeat(6_000), "word ".repeat(6_000));

  let refused = thread_entry::post_reply_to_thread(
    &adapter,
    &home.handles,
    &session_id,
    &text,
    None,
    Some(REQUEST_ID),
    None,
    &[picture],
    None,
    None,
  )
  .await
  .unwrap_err();

  assert_eq!(refused.status, StatusCode::INTERNAL_SERVER_ERROR);
  let message = refused.to_string();
  assert!(message.contains("taken back"), "{message}");
  assert!(bot_texts(&api).is_empty(), "the thread holds no chunk of the reply");
  assert_eq!(delete_calls(&api), 1);
}
