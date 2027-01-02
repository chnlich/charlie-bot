//! A Slack reply's file-server link posts only where the conversation's members, read at posting time, are the operator
//! and the bot (`SlackThreadAdapter::link_audience`).

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{Value, json};

use crate::platforms::slack::test_support::{FakeApi, Home};
use crate::platforms::slack::thread_adapter::SlackThreadAdapter;
use crate::thread_base::{ThreadAdapter, ThreadReplyError};
use crate::thread_entry;

const THREAD_TS: &str = "1700000000.000050";
const LINK: &str = "https://charliebot.example/absolute_filepath/home/u/page.html";

/// A thread session with the operator's summon as its newest message, so a reply to it has no unread message to refuse.
async fn summoned_thread(home: &Home, api: &FakeApi) -> String {
  let session = home.thread_session("synthetic-link-session", THREAD_TS).await;
  home.listen_thread(&session.id, THREAD_TS, Some(THREAD_TS)).await;
  home.store_summon(&session.id, THREAD_TS, THREAD_TS, "U_ALLOWED").await;
  api.set_thread_messages(vec![
    json!({"user": "U_ALLOWED", "ts": THREAD_TS, "text": "<@U_BOT> summon"}),
  ]);
  session.id
}

/// Post `text` as the session's reply through the Slack adapter.
async fn post_text(
  home: &Home,
  api: &FakeApi,
  session_id: &str,
  text: &str,
) -> Result<Value, ThreadReplyError> {
  let adapter: Arc<dyn ThreadAdapter> =
    Arc::new(SlackThreadAdapter::with_client(Arc::clone(&home.features), Arc::clone(&api.client)));
  thread_entry::post_reply_to_thread(
    &adapter,
    &home.handles,
    session_id,
    text,
    None,
    None,
    None,
    &[],
    None,
    None,
  )
  .await
}

/// The number of `conversations.members` reads the fake served.
fn member_calls(api: &FakeApi) -> usize {
  api.calls().iter().filter(|call| call.1 == "/api/conversations.members").count()
}

#[tokio::test]
async fn a_conversation_of_only_the_operator_and_the_bot_posts_the_file_link() {
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  api.set_member_pages(&[&["U_ALLOWED", "U_BOT"]]);
  let session_id = summoned_thread(&home, &api).await;
  let text = format!("the screenshot: {LINK}");

  post_text(&home, &api, &session_id, &text).await.expect("the reply posts with its link");

  assert_eq!(api.posts().len(), 1);
  assert_eq!(api.posts()[0]["text"].as_str(), Some(text.as_str()));
  // The operator check reads the member list once, and the link check reads it once more.
  assert_eq!(member_calls(&api), 2);
}

#[tokio::test]
async fn a_file_link_is_refused_when_another_person_is_a_member() {
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  api.set_member_pages(&[&["U_ALLOWED", "U_BOT", "U_OTHER"]]);
  let session_id = summoned_thread(&home, &api).await;

  let error = post_text(&home, &api, &session_id, &format!("see {LINK}")).await.unwrap_err();

  assert_eq!(error.status, StatusCode::UNPROCESSABLE_ENTITY);
  let detail = error.to_string();
  assert!(detail.contains("the conversation's other readers cannot open"), "{detail}");
  assert!(detail.contains("the conversation has another member, U_OTHER"), "{detail}");
  assert!(detail.contains(LINK), "{detail}");
  assert!(api.posts().is_empty());
}

#[tokio::test]
async fn a_file_link_is_refused_when_the_member_list_cannot_be_read() {
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  api.set_members_error(json!({"ok": false, "error": "internal_error"}));
  let session_id = summoned_thread(&home, &api).await;

  let error = post_text(&home, &api, &session_id, &format!("see {LINK}")).await.unwrap_err();

  assert_eq!(error.status, StatusCode::UNPROCESSABLE_ENTITY);
  let detail = error.to_string();
  assert!(detail.contains("could not be read in full"), "{detail}");
  assert!(detail.contains(LINK), "{detail}");
  assert!(api.posts().is_empty());
}

#[tokio::test]
async fn a_file_link_is_refused_when_a_member_page_has_no_members_list() {
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  // The fake serves this payload as the member page: Slack answers `ok` without the `members` list a page must carry.
  api.set_members_error(json!({"ok": true, "response_metadata": {"next_cursor": ""}}));
  let session_id = summoned_thread(&home, &api).await;

  let error = post_text(&home, &api, &session_id, &format!("see {LINK}")).await.unwrap_err();

  assert_eq!(error.status, StatusCode::UNPROCESSABLE_ENTITY);
  let detail = error.to_string();
  assert!(detail.contains("could not be read in full"), "{detail}");
  assert!(detail.contains(LINK), "{detail}");
  assert!(api.posts().is_empty());
}

#[tokio::test]
async fn a_file_link_is_refused_when_a_later_member_page_has_another_person() {
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  api.set_member_pages(&[&["U_ALLOWED", "U_BOT"], &["U_OTHER"]]);
  let session_id = summoned_thread(&home, &api).await;

  let error = post_text(&home, &api, &session_id, &format!("see {LINK}")).await.unwrap_err();

  assert_eq!(error.status, StatusCode::UNPROCESSABLE_ENTITY);
  assert!(error.to_string().contains("the conversation has another member, U_OTHER"));
  assert!(api.posts().is_empty());
}

#[tokio::test]
async fn a_reply_without_a_file_link_reads_no_member_list_for_the_link() {
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  api.set_member_pages(&[&["U_ALLOWED", "U_OTHER"]]);
  let session_id = summoned_thread(&home, &api).await;

  post_text(&home, &api, &session_id, "a reply with no link").await.expect("the reply posts");

  assert_eq!(api.posts().len(), 1);
  // Only the operator check reads the member list; the link check reads it for no reply without a link.
  assert_eq!(member_calls(&api), 1);
}

#[tokio::test]
async fn a_dead_file_link_is_refused_even_when_only_the_operator_and_the_bot_are_members() {
  let home = Home::new();
  let api = FakeApi::start(&[]).await;
  api.set_member_pages(&[&["U_ALLOWED", "U_BOT"]]);
  let session_id = summoned_thread(&home, &api).await;
  // A link to this server's own host names a file that does not exist, so the scanner marks it dead.
  let link = "http://localhost:18498/absolute_filepath/nonexistent-link-audience-test/page.html";

  let error = post_text(&home, &api, &session_id, &format!("see {link}")).await.unwrap_err();

  assert_eq!(error.status, StatusCode::UNPROCESSABLE_ENTITY);
  assert!(error.to_string().contains(link), "{error}");
  assert!(api.posts().is_empty());
}
