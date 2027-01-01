//! The cases of the Discord server-side commands, run through the thread core and the internal routes against the
//! loopback Discord fake in `test_support`.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use charliebot_core::event_types;
use charliebot_store::listener_files::{self, ListenerFile};
use serde_json::{Value, json};
use tower::ServiceExt;

use super::{Bot, DISCORD};
use crate::listener::arrival::home_of;
use crate::platforms::discord::discord_client::REQUIRED_PERMISSIONS;
use crate::platforms::discord::discord_listener::summon_session_id;
use crate::platforms::discord::test_support::{
  ALLOWED_PERSON, ALLOWED_USER, Home, Msg, TEST_TOKEN, snowflake,
};

const GUILD: &str = "800000000000000001";
const PARENT: &str = "800000000000000002";
const THREAD: &str = "800000000000000003";
const OTHER_CHANNEL: &str = "800000000000000004";
const OTHER_GUILD: &str = "800000000000000005";
const BOT: &str = "600000000000000001";
const UNLISTED: &str = "700000000000000003";

fn bot(home: &Home) -> Bot {
  Bot::new(Arc::clone(&home.handles), home.api.clone())
}

fn origin() -> Value {
  json!({"guild_id": GUILD, "parent_channel_id": PARENT, "thread_id": THREAD})
}

/// A Discord-backed session like a summon leaves it, with an optional read point.
async fn make_session(home: &Home, read_point: Option<String>) -> String {
  home.thread_session(&summon_session_id(GUILD, THREAD), origin(), read_point.as_deref()).await
}

/// The messages the fake serves for the thread, set oldest first.
fn thread_messages(home: &Home, messages: &[Msg]) {
  home.fake().channels.insert(THREAD.to_string(), messages.iter().map(Msg::value).collect());
}

async fn listen_channel(home: &Home, session_id: &str, read_points: BTreeMap<String, String>) {
  home
    .listen(&DISCORD, &format!("{GUILD}-{PARENT}"), session_id, "Discord #general", read_points)
    .await;
}

fn messages(read: &Value) -> &[Value] {
  read["messages"].as_array().unwrap()
}

fn ids(read: &Value) -> Vec<String> {
  messages(read).iter().map(|message| message["id"].as_str().unwrap().to_string()).collect()
}

/// One field of each message in a readback, in order.
fn fields(read: &Value, key: &str) -> Vec<Value> {
  messages(read).iter().map(|message| message[key].clone()).collect()
}

/// The discord_ack events the session logged, in order.
fn acks(home: &Home, session_id: &str) -> Vec<Value> {
  home.events(session_id).into_iter().filter(|event| event["type"] == "discord_ack").collect()
}

/// A summon injection as the log holds it: the discord block and the one-line content.
fn summon_event(mention_id: &str) -> Value {
  json!({
    "type": event_types::AGENT_MESSAGE,
    "content": DISCORD.summon_line,
    "discord": {"guild_id": GUILD, "channel_id": THREAD, "thread_id": THREAD, "mention_id": mention_id},
  })
}

/// Writes the terminal manager run record of a turn that ended before its launch: no start time, only its end.
fn finish_manager_run_without_start(
  home: &Home,
  session_id: &str,
  run_id: &str,
  input_event_ids: &[&str],
) {
  let run_path = home.features.store.run_metadata_path(session_id, run_id);
  std::fs::create_dir_all(run_path.parent().expect("run directory")).expect("run directory");
  let run = json!({
    "id": run_id,
    "session_id": session_id,
    "kind": "manager_turn",
    "input_event_ids": input_event_ids,
    "ended_at": "2026-11-02T08:21:00Z",
  });
  std::fs::write(&run_path, run.to_string()).expect("run record");
}

/// The status and JSON answer of a POST of `body` to `path` on the router.
async fn send(router: Router, path: &str, body: Value) -> (StatusCode, Value) {
  let request = Request::builder()
    .method(Method::POST)
    .uri(path)
    .header(header::CONTENT_TYPE, "application/json")
    .body(Body::from(body.to_string()))
    .expect("the request builds");
  let response = router.oneshot(request).await.expect("the router answers");
  let status = response.status();
  let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("the body reads");
  let answer = serde_json::from_slice(&bytes).unwrap_or_else(|error| {
    panic!("the answer is JSON ({error}): {status} {}", String::from_utf8_lossy(&bytes))
  });
  (status, answer)
}

/// The window starts at the oldest unread. The ack covers exactly its unread ids.
#[tokio::test]
async fn read_marks_only_returned_unread_and_reports_more_unread() {
  let home = Home::new(true).await;
  thread_messages(
    &home,
    &[
      Msg::new(1, "hello"),
      Msg::new(2, "first follow up").attachment("https://cdn.discordapp.com/attachments/shot.png"),
      Msg::new(3, "bot noise").by(BOT).bot(),
      Msg::new(4, "third follow up"),
      Msg::new(5, "fourth follow up"),
    ],
  );
  let session_id = make_session(&home, Some(snowflake(1))).await;

  let (status, result) = send(
    home.router(),
    "/api/internal/discord/read",
    json!({"session_id": session_id, "limit": 3}),
  )
  .await;

  assert_eq!(status, StatusCode::OK);
  assert_eq!(ids(&result), [2, 3, 4].map(snowflake));
  assert_eq!(fields(&result, "unread"), [true, false, true].map(Value::Bool));
  assert_eq!(
    messages(&result)[0]["attachments"],
    json!(["https://cdn.discordapp.com/attachments/shot.png"])
  );
  assert_eq!(result["read_point_id"], snowflake(4));
  assert_eq!(result["more_unread"], 1);
  assert_eq!(home.read_point(&session_id).await, Some(snowflake(4)));
  let acked = acks(&home, &session_id);
  assert_eq!(acked.len(), 1);
  assert_eq!(
    acked[0]["discord_ack"],
    json!({"message_ids": [snowflake(2), snowflake(4)], "read_point_id": snowflake(4), "thread": THREAD})
  );
}

/// A read after an earlier window resumes after that window's read point.
#[tokio::test]
async fn read_continues_after_the_previous_window() {
  let home = Home::new(true).await;
  thread_messages(
    &home,
    &[
      Msg::new(8, "fourth follow up"),
      Msg::new(9, "fifth follow up"),
      Msg::new(10, "sixth follow up"),
    ],
  );
  let session_id = make_session(&home, Some(snowflake(7))).await;

  let result = bot(&home).read_thread(&session_id, None, None, None, 4).await.unwrap();

  assert_eq!(ids(&result), [8, 9, 10].map(snowflake));
  assert_eq!(fields(&result, "unread"), [true, true, true].map(Value::Bool));
  assert_eq!(result["read_point_id"], snowflake(10));
  assert_eq!(result["more_unread"], 0);
}

/// Nothing unread: the window is the newest `limit` messages and nothing is marked.
#[tokio::test]
async fn read_without_unread_returns_the_newest_limit() {
  let home = Home::new(true).await;
  thread_messages(&home, &(1..=8).map(|i| Msg::new(i, &format!("m{i}"))).collect::<Vec<_>>());
  let session_id = make_session(&home, Some(snowflake(8))).await;

  let result = bot(&home).read_thread(&session_id, None, None, None, 3).await.unwrap();

  assert_eq!(ids(&result), [6, 7, 8].map(snowflake));
  assert_eq!(fields(&result, "unread"), [false, false, false].map(Value::Bool));
  assert_eq!(result["read_point_id"], snowflake(8));
  assert_eq!(result["more_unread"], 0);
  assert!(acks(&home, &session_id).is_empty());
}

/// A message arriving after the thread read stays out of the readback and breaks nothing.
#[tokio::test]
async fn read_succeeds_when_a_message_lands_after_the_full_read() {
  let home = Home::new(true).await;
  thread_messages(&home, &[Msg::new(1, "first"), Msg::new(2, "second")]);
  let session_id = make_session(&home, Some(snowflake(2))).await;
  // The new message lands right after the first full read, so the readback already taken does not hold it.
  home.fake().landing = Some((THREAD.to_string(), Msg::new(3, "arrived in between").value()));

  let result = bot(&home).read_thread(&session_id, None, None, None, 50).await.unwrap();

  assert_eq!(ids(&result), [1, 2].map(snowflake));
  assert_eq!(fields(&result, "unread"), [false, false].map(Value::Bool));
  assert_eq!(result["read_point_id"], snowflake(2));
  assert_eq!(result["more_unread"], 0);
  assert!(acks(&home, &session_id).is_empty());
}

/// The summon step marked the mention read, so the window would start at the later unread message and hide the
/// question. The readback starts at the pending summon's mention instead and flags it `summon: true`. The pending
/// summon waits for an ack like any stored input no round has claimed, so the read marks it unread and its ack
/// releases it.
#[tokio::test]
async fn read_flags_the_pending_summon_and_starts_the_window_at_it() {
  let home = Home::new(true).await;
  thread_messages(&home, &[Msg::new(1, "the question"), Msg::new(2, "a later follow up")]);
  // The summon step consumed its own mention.
  let session_id = make_session(&home, Some(snowflake(1))).await;
  home.append(&session_id, summon_event(&snowflake(1))).await;

  let result = bot(&home).read_thread(&session_id, None, None, None, 2).await.unwrap();

  assert_eq!(ids(&result), [1, 2].map(snowflake));
  assert_eq!(fields(&result, "summon"), [true, false].map(Value::Bool));
  assert_eq!(fields(&result, "unread"), [true, true].map(Value::Bool));
  assert_eq!(
    acks(&home, &session_id)[0]["discord_ack"],
    json!({"message_ids": [snowflake(1), snowflake(2)], "read_point_id": snowflake(2), "thread": THREAD})
  );
  assert_eq!(result["read_point_id"], snowflake(2));
  assert_eq!(result["more_unread"], 0);
}

/// A summon whose round finished (a master_done names it) is answered history, not a pending ask: no flag, and the
/// window start stays with the unread.
#[tokio::test]
async fn read_does_not_flag_a_summon_a_master_done_names() {
  let home = Home::new(true).await;
  thread_messages(&home, &[Msg::new(1, "the question"), Msg::new(2, "a later follow up")]);
  let session_id = make_session(&home, Some(snowflake(1))).await;
  let summon = home.append(&session_id, summon_event(&snowflake(1))).await;
  home
    .append(
      &session_id,
      json!({
        "type": event_types::MASTER_DONE,
        "exit_code": 0,
        "still_thinking": false,
        "input_event_id": summon["id"],
      }),
    )
    .await;

  let result = bot(&home).read_thread(&session_id, None, None, None, 2).await.unwrap();

  // Not pending: the window keeps its old start (the oldest unread), so the answered mention stays out entirely.
  assert_eq!(
    result["messages"],
    json!([{
      "id": snowflake(2),
      "author_id": ALLOWED_USER,
      "author": "plain-name",
      "person": ALLOWED_PERSON,
      "timestamp": "2026-08-26T00:00:02Z",
      "content": "a later follow up",
      "attachments": [],
      "unread": true,
      "summon": false,
    }])
  );
}

/// A summon a restart-resumed turn received is answered history even though its `master_done` carries no input ids:
/// the run record's receipts retire it, so it is not pending.
#[tokio::test]
async fn read_does_not_flag_a_summon_a_resumed_turn_received() {
  let home = Home::new(true).await;
  thread_messages(&home, &[Msg::new(1, "the question"), Msg::new(2, "a later follow up")]);
  let session_id = make_session(&home, Some(snowflake(1))).await;
  let summon = home.append(&session_id, summon_event(&snowflake(1))).await;
  let summon_id = summon["id"].as_str().expect("an appended event carries its id");
  let started = summon["timestamp"].as_str().expect("an appended event carries its timestamp");
  home.launch_run(&session_id, "resumed-run", &[summon_id], started);
  home
    .append(
      &session_id,
      json!({
        "type": event_types::MASTER_DONE,
        "run_id": "resumed-run",
        "exit_code": 0,
        "still_thinking": false,
        "input_event_ids": [],
      }),
    )
    .await;

  let result = bot(&home).read_thread(&session_id, None, None, None, 2).await.unwrap();

  assert_eq!(ids(&result), [snowflake(2)]);
  assert_eq!(fields(&result, "summon"), [json!(false)]);
}

/// A summon whose manager turn ended before launch is answered history even without a master_done: the terminal
/// run_finished retires it, so no flag and the window start stays with the unread.
#[tokio::test]
async fn read_does_not_flag_a_summon_whose_manager_turn_failed_before_launch() {
  let home = Home::new(true).await;
  thread_messages(&home, &[Msg::new(1, "the question"), Msg::new(2, "a later follow up")]);
  let session_id = make_session(&home, Some(snowflake(1))).await;
  let summon = home.append(&session_id, summon_event(&snowflake(1))).await;
  let summon_id = summon["id"].as_str().expect("an appended event carries its id");
  finish_manager_run_without_start(&home, &session_id, "quota-run", &[summon_id]);
  home
    .append(
      &session_id,
      json!({
        "type": event_types::RUN_FINISHED,
        "run_id": "quota-run",
        "outcome": "failed",
        "input_event_ids": [summon_id],
      }),
    )
    .await;

  let result = bot(&home).read_thread(&session_id, None, None, None, 2).await.unwrap();

  assert_eq!(ids(&result), [snowflake(2)]);
  assert_eq!(fields(&result, "summon"), [json!(false)]);
  assert_eq!(fields(&result, "unread"), [json!(true)]);
}

/// Consecutive reads keep moving the read point while a pending summon sits behind the unread backlog.
#[tokio::test]
async fn read_pages_past_a_pending_summon_until_no_unread_remains() {
  let home = Home::new(true).await;
  thread_messages(&home, &(1..=6).map(|i| Msg::new(i, &format!("m{i}"))).collect::<Vec<_>>());
  let session_id = make_session(&home, Some(snowflake(1))).await;
  home.append(&session_id, summon_event(&snowflake(1))).await;

  let first = bot(&home).read_thread(&session_id, None, None, None, 2).await.unwrap();
  let second = bot(&home).read_thread(&session_id, None, None, None, 2).await.unwrap();
  let third = bot(&home).read_thread(&session_id, None, None, None, 2).await.unwrap();

  assert_eq!(ids(&first), [1, 2].map(snowflake));
  assert_eq!(first["more_unread"], 4);
  assert_eq!(ids(&second), [3, 4].map(snowflake));
  assert_eq!(second["more_unread"], 2);
  assert_eq!(ids(&third), [5, 6].map(snowflake));
  assert_eq!(third["more_unread"], 0);
  assert_eq!(home.read_point(&session_id).await, Some(snowflake(6)));
  assert_eq!(acks(&home, &session_id).len(), 3);
}

/// A summon the boot backfill marked lost never gets a master_done, so the marker alone must retire it. No flag, and
/// the window start stays with the unread instead of dragging back to the dead mention on every later read.
#[tokio::test]
async fn read_does_not_flag_a_summon_a_backfill_marker_names() {
  let home = Home::new(true).await;
  thread_messages(&home, &[Msg::new(1, "the question"), Msg::new(2, "a later follow up")]);
  let session_id = make_session(&home, Some(snowflake(1))).await;
  let summon = home.append(&session_id, summon_event(&snowflake(1))).await;
  home
    .append(
      &session_id,
      json!({
        "type": event_types::ASSISTANT_ERROR,
        "content": "这条 Discord 召唤在服务重启时还排在队列里，没有任何轮次回答它；已在对应线程里说明。",
        (DISCORD.backfill_key()): {(event_types::INPUT_EVENT_ID): summon["id"]},
      }),
    )
    .await;

  let result = bot(&home).read_thread(&session_id, None, None, None, 2).await.unwrap();

  // Not pending: the window starts at the oldest unread, so the lost mention stays out and nothing carries the flag.
  assert_eq!(ids(&result), [snowflake(2)]);
  assert_eq!(fields(&result, "summon"), [json!(false)]);
  assert_eq!(fields(&result, "unread"), [json!(true)]);
  assert_eq!(result["more_unread"], 0);
}

/// A mention that started the thread names the starter: the prepended starter view carries the summon flag.
#[tokio::test]
async fn read_flags_a_starter_message_mention() {
  let home = Home::new(true).await;
  home
    .fake()
    .channels
    .insert(PARENT.to_string(), vec![Msg::new(0, "the question").id(THREAD).value()]);
  thread_messages(&home, &[Msg::new(1, "a follow up")]);
  // The summon step consumed the starter mention.
  let session_id = make_session(&home, Some(THREAD.to_string())).await;
  home.append(&session_id, summon_event(THREAD)).await;

  let result = bot(&home).read_thread(&session_id, None, None, None, 5).await.unwrap();

  assert_eq!(ids(&result), [THREAD.to_string(), snowflake(1)]);
  assert_eq!(fields(&result, "summon"), [true, false].map(Value::Bool));
  assert_eq!(fields(&result, "unread"), [false, true].map(Value::Bool));
}

/// A nudge carries the summon block with `nudge_of`: it never flags a message.
#[tokio::test]
async fn read_flags_a_nudge_neither() {
  let home = Home::new(true).await;
  thread_messages(&home, &[Msg::new(1, "hello")]);
  let session_id = make_session(&home, Some(snowflake(1))).await;
  let mut nudge = summon_event(&snowflake(1));
  nudge["discord"]["nudge_of"] = json!("s0");
  home.append(&session_id, nudge).await;

  let result = bot(&home).read_thread(&session_id, None, None, None, 5).await.unwrap();

  assert_eq!(fields(&result, "summon"), [json!(false)]);
}

/// A thread started from a parent message reads its starter first, not counted in `limit`.
#[tokio::test]
async fn read_prepends_the_parent_starter_outside_the_limit() {
  let home = Home::new(true).await;
  home.fake().channels.insert(
    PARENT.to_string(),
    vec![Msg::new(0, "please plan the release").id(THREAD).global_name("Display Name").value()],
  );
  thread_messages(&home, &[Msg::new(1, "first follow up"), Msg::new(2, "second follow up")]);
  let session_id = make_session(&home, None).await;

  let result = bot(&home).read_thread(&session_id, None, None, None, 2).await.unwrap();

  assert_eq!(ids(&result), [THREAD.to_string(), snowflake(1), snowflake(2)]);
  // The starter rides first, unread false and not a summon. Limit=2 still delivered both unread.
  assert_eq!(
    messages(&result)[0],
    json!({
      "id": THREAD,
      "author_id": ALLOWED_USER,
      "author": "Display Name",
      "person": ALLOWED_PERSON,
      "timestamp": "2026-08-26T00:00:00Z",
      "content": "please plan the release",
      "attachments": [],
      "unread": false,
      "summon": false,
    })
  );
  // A message view: global_name unset falls back to the username.
  assert_eq!(
    messages(&result)[1],
    json!({
      "id": snowflake(1),
      "author_id": ALLOWED_USER,
      "author": "plain-name",
      "person": ALLOWED_PERSON,
      "timestamp": "2026-08-26T00:00:01Z",
      "content": "first follow up",
      "attachments": [],
      "unread": true,
      "summon": false,
    })
  );
}

/// A forum post or a thread not started from a message has no starter: the read goes on without one.
#[tokio::test]
async fn read_skips_a_404_starter() {
  let home = Home::new(true).await;
  thread_messages(&home, &[Msg::new(1, "first follow up"), Msg::new(2, "second follow up")]);
  let session_id = make_session(&home, None).await;

  let result = bot(&home).read_thread(&session_id, None, None, None, 2).await.unwrap();

  assert_eq!(ids(&result), [snowflake(1), snowflake(2)]);
  assert_eq!(fields(&result, "unread"), [json!(true), json!(true)]);
}

/// `person` is the account's configured name. An author outside the map reads as None everywhere.
#[tokio::test]
async fn read_names_the_author_person_for_listed_and_unlisted_authors() {
  let home = Home::new(true).await;
  thread_messages(&home, &[Msg::new(1, "mine"), Msg::new(2, "unlisted").by(UNLISTED)]);
  let session_id = make_session(&home, None).await;

  let own = bot(&home).read_thread(&session_id, None, None, None, 5).await.unwrap();

  assert_eq!(fields(&own, "person"), [json!(ALLOWED_PERSON), Value::Null]);
}

/// The newest `limit` of the linked channel, all unread false, nothing acked.
#[tokio::test]
async fn read_with_url_reads_the_linked_channel_and_marks_nothing() {
  let home = Home::new(true).await;
  home.fake().channels.insert(
    OTHER_CHANNEL.to_string(),
    (1..=5)
      .map(|i| {
        let message = Msg::new(i, &format!("m{i}"));
        if i == 3 { message.by(UNLISTED).value() } else { message.value() }
      })
      .collect(),
  );
  let session_id = make_session(&home, None).await;
  let url = format!("https://discord.com/channels/{GUILD}/{OTHER_CHANNEL}");

  let result =
    bot(&home).read_thread(&session_id, Some(url.as_str()), None, None, 3).await.unwrap();

  assert_eq!(ids(&result), [3, 4, 5].map(snowflake));
  assert_eq!(fields(&result, "unread"), [false, false, false].map(Value::Bool));
  assert_eq!(messages(&result)[0]["person"], Value::Null);
  assert_eq!(result["read_point_id"], Value::Null);
  assert_eq!(result["more_unread"], 0);
  // Nothing was marked: the session's read point is untouched and no ack landed.
  assert_eq!(home.read_point(&session_id).await, None);
  assert!(acks(&home, &session_id).is_empty());
  // Only the linked channel was read, newest-three shape (no `after`).
  assert_eq!(
    home.fake().calls,
    [format!("GET /api/v10/channels/{OTHER_CHANNEL}/messages?limit=3")]
  );
}

/// `before` pages the thread's earlier history: the page is the messages before the cursor, oldest first. It marks
/// nothing read and leaves the read point where it stands.
#[tokio::test]
async fn read_before_pages_earlier_history_and_marks_nothing() {
  let home = Home::new(true).await;
  thread_messages(
    &home,
    &[Msg::new(1, "a"), Msg::new(2, "b"), Msg::new(3, "c"), Msg::new(4, "d"), Msg::new(5, "e")],
  );
  let session_id = make_session(&home, Some(snowflake(5))).await;

  let (status, result) = send(
    home.router(),
    "/api/internal/discord/read",
    json!({"session_id": session_id, "before": snowflake(4), "limit": 2}),
  )
  .await;

  assert_eq!(status, StatusCode::OK);
  assert_eq!(ids(&result), [2, 3].map(snowflake));
  assert_eq!(fields(&result, "unread"), [false, false].map(Value::Bool));
  assert_eq!(result["more_older"], 1);
  assert_eq!(result["read_point_id"], snowflake(5));
  assert!(acks(&home, &session_id).is_empty());
  assert_eq!(home.read_point(&session_id).await, Some(snowflake(5)));
}

/// The cursor must be a message id, and it reads the session's own thread, so a link with it refuses with 422.
#[tokio::test]
async fn read_before_refuses_a_non_id_cursor_and_a_link() {
  let home = Home::new(true).await;
  thread_messages(&home, &[Msg::new(1, "a")]);
  let session_id = make_session(&home, None).await;
  let url = format!("https://discord.com/channels/{GUILD}/{THREAD}");

  let (status, _) = send(
    home.router(),
    "/api/internal/discord/read",
    json!({"session_id": session_id, "before": "not-an-id", "limit": 2}),
  )
  .await;
  assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

  let (status, _) = send(
    home.router(),
    "/api/internal/discord/read",
    json!({"session_id": session_id, "before": snowflake(1), "url": url, "limit": 2}),
  )
  .await;
  assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

/// A 403 from Discord answers 404 "cannot see". A non-discord.com link answers 422.
#[tokio::test]
async fn read_with_url_refuses_hidden_channel_and_bad_link() {
  let home = Home::new(true).await;
  home.fake().hidden.push(OTHER_CHANNEL.to_string());
  let session_id = make_session(&home, None).await;
  let router = home.router();
  let url = format!("https://discord.com/channels/{GUILD}/{OTHER_CHANNEL}");

  let (hidden_status, hidden) = send(
    router.clone(),
    "/api/internal/discord/read",
    json!({"session_id": session_id, "url": url}),
  )
  .await;
  let (bad_status, bad) = send(
    router,
    "/api/internal/discord/read",
    json!({"session_id": session_id, "url": "https://x.com/no"}),
  )
  .await;

  assert_eq!(hidden_status, StatusCode::NOT_FOUND);
  assert_eq!(hidden["detail"], "the bot cannot see this channel");
  assert_eq!(bad_status, StatusCode::UNPROCESSABLE_ENTITY);
  assert!(
    bad["detail"].as_str().unwrap().contains("not a discord.com channel/message link"),
    "{bad}"
  );
}

/// A session without a Discord thread refuses with 409 before any Discord call.
#[tokio::test]
async fn read_on_a_non_discord_session_answers_409() {
  let home = Home::new(true).await;
  let session_id = home.plain_session("plain").await.id;

  let (status, body) =
    send(home.router(), "/api/internal/discord/read", json!({"session_id": session_id})).await;

  assert_eq!(status, StatusCode::CONFLICT);
  assert_eq!(body["detail"], "Session has no Discord thread");
  assert!(home.fake().calls.is_empty());
}

/// A Discord session whose thread no listener holds: the thread file its summon wrote is removed.
async fn unlistened_thread_session(home: &Home) -> String {
  let session_id = make_session(home, None).await;
  let home_dir = home_of(&home.features).expect("the home resolves");
  let key = (DISCORD.listener.key_of)(&origin()).expect("the origin names a place");
  let guard = home.features.store.control_lock().await;
  assert!(
    listener_files::remove_listener(&home_dir, DISCORD.name, &key, &guard)
      .expect("the listener removes")
  );
  session_id
}

/// Every Discord listener file the home holds, as its place key and file.
fn discord_listeners(home: &Home) -> Vec<(String, ListenerFile)> {
  let home_dir = home_of(&home.features).expect("the home resolves");
  listener_files::list_listeners(&home_dir, DISCORD.name).expect("the listener files list")
}

/// A read of a thread no listener holds answers its messages without a refusal, records its ack in the session's log and
/// creates no listener file, so no listener's read point moves.
#[tokio::test]
async fn read_of_an_unlistened_thread_answers_its_messages_and_creates_no_listener() {
  let home = Home::new(true).await;
  thread_messages(&home, &[Msg::new(1, "hello"), Msg::new(2, "follow up")]);
  let session_id = unlistened_thread_session(&home).await;

  let (status, result) = send(
    home.router(),
    "/api/internal/discord/read",
    json!({"session_id": session_id, "limit": 10}),
  )
  .await;

  assert_eq!(status, StatusCode::OK);
  assert_eq!(ids(&result), [1, 2].map(snowflake));
  assert_eq!(fields(&result, "unread"), [true, true].map(Value::Bool));
  assert_eq!(result["read_point_id"], snowflake(2));
  assert_eq!(home.read_point(&session_id).await, None);
  assert!(discord_listeners(&home).is_empty(), "the read creates no listener file");
  assert_eq!(
    acks(&home, &session_id)[0]["discord_ack"],
    json!({"message_ids": [snowflake(1), snowflake(2)], "read_point_id": snowflake(2), "thread": THREAD})
  );
}

/// A session that holds a whole-channel listener names the thread to read: a read without `--thread` refuses with 422
/// before any Discord call, and the refusal leaves the channel's file as it stood with no thread file beside it.
#[tokio::test]
async fn read_under_a_held_channel_refuses_its_own_thread_and_creates_no_second_file() {
  let home = Home::new(true).await;
  thread_messages(&home, &[Msg::new(1, "hello"), Msg::new(2, "follow up")]);
  let session_id = unlistened_thread_session(&home).await;
  listen_channel(&home, &session_id, BTreeMap::new()).await;

  let (status, body) = send(
    home.router(),
    "/api/internal/discord/read",
    json!({"session_id": session_id, "limit": 10}),
  )
  .await;

  assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
  assert!(body["detail"].as_str().is_some_and(|detail| detail.contains("--thread")), "{body}");
  assert!(home.fake().calls.is_empty());
  let listeners = discord_listeners(&home);
  assert_eq!(listeners.len(), 1, "the refused read creates no second listener file");
  assert_eq!(
    listeners[0].0,
    (DISCORD.listener.channel_key_of)(&origin()).expect("the origin names a channel")
  );
  assert!(listeners[0].1.read_points.is_empty());
}

#[tokio::test]
async fn reply_refuses_412_while_unread_then_posts_after_a_read() {
  let home = Home::new(true).await;
  home
    .fake()
    .channel_objects
    .insert(PARENT.to_string(), json!({"id": PARENT, "type": 0, "name": "general"}));
  thread_messages(
    &home,
    &[Msg::new(0, "summon"), Msg::new(1, "first follow up"), Msg::new(2, "second follow up")],
  );
  home.fake().channels.insert(PARENT.to_string(), Vec::new());
  let session_id = make_session(&home, None).await;
  crate::test_support::store_claimed_summon(
    &home.features,
    &session_id,
    summon_event(&snowflake(0)),
    "summon-run",
  )
  .await;
  let router = home.router();

  let (refused_status, refused) = send(
    router.clone(),
    "/api/internal/discord/reply",
    json!({"session_id": session_id, "text": "the answer"}),
  )
  .await;
  assert_eq!(refused_status, StatusCode::PRECONDITION_FAILED);
  assert_eq!(refused["detail"]["error"], "stale_thread");
  let new_messages = refused["detail"]["new_messages"].as_array().unwrap();
  assert_eq!(
    new_messages.iter().map(|message| message["id"].clone()).collect::<Vec<_>>(),
    [snowflake(1), snowflake(2)].map(Value::String)
  );
  assert!(home.fake().posts.is_empty());

  let (read_status, read) =
    send(router.clone(), "/api/internal/discord/read", json!({"session_id": session_id})).await;
  assert_eq!(read_status, StatusCode::OK);
  assert_eq!(read["more_unread"], 0);

  let (posted_status, posted) = send(
    router,
    "/api/internal/discord/reply",
    json!({"session_id": session_id, "text": "the answer"}),
  )
  .await;
  assert_eq!(posted_status, StatusCode::OK);
  assert_eq!(posted["posted"], true);
  assert_eq!(home.fake().posts, [(THREAD.to_string(), "the answer".to_string())]);
}

/// A stale reply returns the unread message and sends no post.
#[tokio::test]
async fn reply_refuses_412_while_unread() {
  let home = Home::new(true).await;
  thread_messages(&home, &[Msg::new(1, "unread follow up")]);
  let session_id = make_session(&home, None).await;
  let router = home.router();

  let (refused_status, refused) = send(
    router,
    "/api/internal/discord/reply",
    json!({"session_id": session_id, "text": "the answer"}),
  )
  .await;
  assert_eq!(refused_status, StatusCode::PRECONDITION_FAILED);
  assert_eq!(refused["detail"]["error"], "stale_thread");
  let new_messages = refused["detail"]["new_messages"].as_array().unwrap();
  assert_eq!(
    new_messages.iter().map(|message| message["id"].clone()).collect::<Vec<_>>(),
    [snowflake(1)].map(Value::String)
  );
  assert!(home.fake().posts.is_empty());
}

#[tokio::test]
async fn an_answered_message_missing_from_the_thread_read_is_refused_by_name() {
  let home = Home::new(true).await;
  home
    .fake()
    .channel_objects
    .insert(PARENT.to_string(), json!({"id": PARENT, "type": 0, "name": "general"}));
  thread_messages(&home, &[Msg::new(1, "earlier")]);
  let session_id = make_session(&home, None).await;
  crate::test_support::store_claimed_summon(
    &home.features,
    &session_id,
    summon_event(&snowflake(5)),
    "summon-run",
  )
  .await;
  let router = home.router();

  let (status, refused) = send(
    router,
    "/api/internal/discord/reply",
    json!({"session_id": session_id, "text": "the answer"}),
  )
  .await;

  assert_eq!(status, StatusCode::CONFLICT);
  assert_eq!(refused["detail"]["error"], "answered_message_missing");
  assert!(home.fake().posts.is_empty(), "no reply reaches Discord");
}

/// A thread started from a parent-channel message: the listing is empty and the starter answers from the parent.
fn parent_starter(home: &Home) {
  home
    .fake()
    .channel_objects
    .insert(PARENT.to_string(), json!({"id": PARENT, "type": 0, "name": "general"}));
  home
    .fake()
    .channels
    .insert(PARENT.to_string(), vec![Msg::new(0, "please plan the release").id(THREAD).value()]);
}

/// A summon whose answered message is the starter, read at the thread's starter (`THREAD`).
#[tokio::test]
async fn reply_to_a_starter_summon_posts_into_the_thread() {
  let home = Home::new(true).await;
  parent_starter(&home);
  thread_messages(&home, &[]);
  let session_id = make_session(&home, Some(THREAD.to_string())).await;
  crate::test_support::store_claimed_summon(
    &home.features,
    &session_id,
    summon_event(THREAD),
    "summon-run",
  )
  .await;

  let (status, posted) = send(
    home.router(),
    "/api/internal/discord/reply",
    json!({"session_id": session_id, "text": "the answer"}),
  )
  .await;

  assert_eq!(status, StatusCode::OK);
  assert_eq!(posted["posted"], true);
  assert_eq!(home.fake().posts, [(THREAD.to_string(), "the answer".to_string())]);
}

/// The starter is read and an unread follow-up above the read point is refused: only the follow-up is listed.
#[tokio::test]
async fn reply_to_a_starter_summon_refuses_an_unread_follow_up_and_not_the_read_starter() {
  let home = Home::new(true).await;
  parent_starter(&home);
  thread_messages(&home, &[Msg::new(1, "unread follow up")]);
  let session_id = make_session(&home, Some(THREAD.to_string())).await;
  crate::test_support::store_claimed_summon(
    &home.features,
    &session_id,
    summon_event(THREAD),
    "summon-run",
  )
  .await;

  let (status, refused) = send(
    home.router(),
    "/api/internal/discord/reply",
    json!({"session_id": session_id, "text": "the answer"}),
  )
  .await;

  assert_eq!(status, StatusCode::PRECONDITION_FAILED);
  assert_eq!(refused["detail"]["error"], "stale_thread");
  let new_messages = refused["detail"]["new_messages"].as_array().unwrap();
  assert_eq!(
    new_messages.iter().map(|message| message["id"].clone()).collect::<Vec<_>>(),
    [snowflake(1)].map(Value::String)
  );
  assert!(home.fake().posts.is_empty());
}

/// A starter the parent channel no longer holds (404) leaves the answered message absent from the read.
#[tokio::test]
async fn reply_to_a_deleted_starter_summon_is_refused_by_name() {
  let home = Home::new(true).await;
  home
    .fake()
    .channel_objects
    .insert(PARENT.to_string(), json!({"id": PARENT, "type": 0, "name": "general"}));
  thread_messages(&home, &[]);
  let session_id = make_session(&home, None).await;
  crate::test_support::store_claimed_summon(
    &home.features,
    &session_id,
    summon_event(THREAD),
    "summon-run",
  )
  .await;

  let (status, refused) = send(
    home.router(),
    "/api/internal/discord/reply",
    json!({"session_id": session_id, "text": "the answer"}),
  )
  .await;

  assert_eq!(status, StatusCode::CONFLICT);
  assert_eq!(refused["detail"]["error"], "answered_message_missing");
  assert!(home.fake().posts.is_empty(), "no reply reaches Discord");
}

/// A starter read that fails with a non-404 Discord error is refused as a failed thread read, and nothing is posted.
#[tokio::test]
async fn reply_refuses_502_when_the_starter_read_fails_outside_404() {
  let home = Home::new(true).await;
  home.fake().hidden.push(PARENT.to_string());
  thread_messages(&home, &[]);
  let session_id = make_session(&home, None).await;
  crate::test_support::store_claimed_summon(
    &home.features,
    &session_id,
    summon_event(THREAD),
    "summon-run",
  )
  .await;

  let (status, refused) = send(
    home.router(),
    "/api/internal/discord/reply",
    json!({"session_id": session_id, "text": "the answer"}),
  )
  .await;

  assert_eq!(status, StatusCode::BAD_GATEWAY);
  assert_eq!(refused["detail"]["error"], "thread_read_failed");
  assert!(home.fake().posts.is_empty(), "no reply reaches Discord");
}

#[tokio::test]
async fn reply_posts_after_reading_the_unread_thread() {
  let home = Home::new(true).await;
  home
    .fake()
    .channel_objects
    .insert(PARENT.to_string(), json!({"id": PARENT, "type": 0, "name": "general"}));
  thread_messages(&home, &[Msg::new(0, "summon"), Msg::new(1, "unread follow up")]);
  home.fake().channels.insert(PARENT.to_string(), Vec::new());
  let session_id = make_session(&home, None).await;
  crate::test_support::store_claimed_summon(
    &home.features,
    &session_id,
    summon_event(&snowflake(0)),
    "summon-run",
  )
  .await;
  let router = home.router();

  let (read_status, read) =
    send(router.clone(), "/api/internal/discord/read", json!({"session_id": session_id})).await;
  assert_eq!(read_status, StatusCode::OK);
  assert_eq!(read["more_unread"], 0);

  let (status, posted) = send(
    router,
    "/api/internal/discord/reply",
    json!({"session_id": session_id, "text": "the answer"}),
  )
  .await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(posted["posted"], true);
  assert_eq!(home.fake().posts, [(THREAD.to_string(), "the answer".to_string())]);
}

#[tokio::test]
async fn a_reply_rejects_a_null_thread_target() {
  let home = Home::new(true).await;
  let (status, body) = send(
    home.router(),
    "/api/internal/discord/reply",
    json!({"session_id": "missing", "text": "the answer", "thread": null}),
  )
  .await;

  assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
  assert!(body["detail"].to_string().contains("thread"), "{body}");
}

#[tokio::test]
async fn a_channel_listener_replies_in_a_missing_message_thread() {
  let home = Home::new(true).await;
  home
    .fake()
    .channel_objects
    .insert(PARENT.to_string(), json!({"id": PARENT, "type": 0, "name": "general"}));
  let session_id = home.plain_session("channel-listener").await.id;
  let root = snowflake(10);
  let root_message = json!({
    "id": root,
    "author": {"id": ALLOWED_USER, "username": ALLOWED_PERSON, "bot": false},
    "timestamp": "2026-12-04T00:00:00Z",
    "type": 0,
    "content": "Please answer this",
  });
  home.fake().channels.insert(PARENT.to_string(), vec![root_message]);
  home.fake().missing_channels.push(root.clone());
  listen_channel(&home, &session_id, BTreeMap::from([(String::new(), root.clone())])).await;

  let (status, body) = send(
    home.router(),
    "/api/internal/discord/reply",
    json!({"session_id": session_id, "text": "the answer", "thread": root}),
  )
  .await;

  assert_eq!(status, StatusCode::OK, "{body}");
  assert_eq!(
    home.fake().started_threads,
    [(PARENT.to_string(), root.clone(), "CharlieBot".to_string())]
  );
  assert_eq!(home.fake().posts, [(root, "the answer".to_string())]);
}

#[tokio::test]
async fn a_channel_listener_freshness_check_skips_the_root_but_refuses_an_unread_reply() {
  let home = Home::new(true).await;
  let session_id = home.plain_session("channel-listener").await.id;
  let root = snowflake(10);
  let reply = snowflake(11);
  let root_message = json!({
    "id": root,
    "author": {"id": ALLOWED_USER, "username": ALLOWED_PERSON, "bot": false},
    "timestamp": "2026-12-04T00:00:00Z",
    "type": 0,
    "content": "Please answer this",
  });
  let reply_message = json!({
    "id": reply,
    "author": {"id": ALLOWED_USER, "username": ALLOWED_PERSON, "bot": false},
    "timestamp": "2026-12-04T00:00:01Z",
    "type": 19,
    "content": "One more detail",
  });
  home.fake().channels.insert(root.clone(), vec![root_message, reply_message]);
  listen_channel(&home, &session_id, BTreeMap::from([(String::new(), root.clone())])).await;

  let (status, body) = send(
    home.router(),
    "/api/internal/discord/reply",
    json!({"session_id": session_id, "text": "the answer", "thread": root}),
  )
  .await;

  assert_eq!(status, StatusCode::PRECONDITION_FAILED);
  assert_eq!(
    body["detail"]["new_messages"]
      .as_array()
      .unwrap()
      .iter()
      .map(|message| message["id"].clone())
      .collect::<Vec<_>>(),
    [reply].map(Value::String)
  );
  assert!(home.fake().posts.is_empty());
}

/// A guild missing ADD_REACTIONS names it, the intent off reads false, and ok is false.
///
/// The pinned answer for this case names the missing permission and the intent state, so a change in either
/// read or in the answer's build order breaks this test.
#[tokio::test]
async fn check_reports_missing_permissions_and_intent_off() {
  let every_permission_but_reactions: u64 = REQUIRED_PERMISSIONS
    .iter()
    .filter(|(name, _)| *name != "ADD_REACTIONS")
    .map(|(_, bit)| bit)
    .sum();
  let home = Home::new(true).await;
  {
    let mut fake = home.fake();
    fake.user = json!({"id": BOT, "username": "charlie-bot"});
    fake.application = json!({"id": "600000000000000009", "flags": 0});
    fake.guilds = json!([
      {"id": GUILD, "name": "Research", "permissions": every_permission_but_reactions.to_string()},
      {"id": OTHER_GUILD, "name": "Ops", "permissions": (1u64 << 3).to_string()},
    ]);
  }

  let (status, body) = send(home.router(), "/api/internal/discord/check", json!({})).await;

  assert_eq!(status, StatusCode::OK);
  assert_eq!(
    body,
    json!({
      "ok": false,
      "bot_user": {"id": BOT, "username": "charlie-bot"},
      "application_id": "600000000000000009",
      "message_content_intent": false,
      "guilds": [
        {"id": GUILD, "name": "Research", "missing_permissions": ["ADD_REACTIONS"]},
        {"id": OTHER_GUILD, "name": "Ops", "missing_permissions": []},
      ],
    })
  );
  assert!(!body.to_string().contains(TEST_TOKEN));
}

/// No bot token set: 409 naming the key, before any Discord call.
#[tokio::test]
async fn check_without_a_token_answers_409() {
  let home = Home::new(false).await;

  let (status, body) = send(home.router(), "/api/internal/discord/check", json!({})).await;

  assert_eq!(status, StatusCode::CONFLICT);
  assert_eq!(body["detail"], "credentials.discord.bot_token is not set");
  assert!(home.fake().calls.is_empty());
}

/// A Discord reply opens no group message: the reply and check routes refuse `chat`, and nothing posts.
#[tokio::test]
async fn the_reply_routes_refuse_a_chat() {
  let home = Home::new(true).await;
  let session_id = make_session(&home, None).await;
  for path in ["/api/internal/discord/reply", "/api/internal/discord/reply-check"] {
    let body =
      json!({"session_id": session_id, "text": "a question", "chat": "oc_synthetic_group"});
    let (status, answer) = send(home.router(), path, body).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}: {answer}");
  }
  assert!(
    home.fake().calls.iter().all(|call| !call.starts_with("POST")),
    "{:?}",
    home.fake().calls
  );
}
