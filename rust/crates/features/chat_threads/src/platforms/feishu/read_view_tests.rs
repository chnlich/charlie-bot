//! The read view's self mark and bot name, read through `Bot::read_thread` against the Open API stub.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::platforms::feishu::adapter::Bot;
use crate::platforms::feishu::test_support::{Answer, Home, serve};

const CHAT_ID: &str = "oc_group";
const SESSION_ID: &str = "00000000-0000-4000-8000-000000000002";
const OWN_APP_ID: &str = "cli_synthetic";
const OTHER_APP_ID: &str = "cli_other_app";
const USER_ID: &str = "ou_0000000000000000000000000000000000000002";
const BOT_INFO_PATH: &str = "/open-apis/bot/v3/info";

fn origin() -> Value {
  json!({"tenant_key": "tenant", "chat_id": CHAT_ID, "root_id": "om_plain", "thread_id": "omt_summon"})
}

/// A text message of the thread, sent by `sender_type` with the sender id `sender_id`.
fn message(id: &str, created_at: &str, sender_type: &str, sender_id: &str) -> Value {
  json!({
    "message_id": id,
    "chat_id": CHAT_ID,
    "thread_id": "omt_summon",
    "root_id": null,
    "msg_type": "text",
    "create_time": created_at,
    "sender": {"sender_type": sender_type, "id": sender_id},
    "body": {"content": json!({"text": id}).to_string()},
  })
}

fn list(items: Vec<Value>) -> Answer {
  Answer::json(json!({"code": 0, "data": {"items": items, "has_more": false}}))
}

/// A read of a thread that holds the root, the bot's own post, another bot's post and a person's post. The stub
/// answers the bot-info call with `bot_status` and `bot_body`, and the thread list with those four messages.
async fn read_a_thread_with_bot_info(bot_status: u16, bot_body: Value) -> Value {
  let home = Home::new();
  let read_point = "1700000000000-om_plain";
  let session_id = home.thread_session(SESSION_ID, origin(), Some(read_point)).await;
  let items = vec![
    message("om_plain", "1700000000000", "user", USER_ID),
    message("om_own", "1700000000001", "app", OWN_APP_ID),
    message("om_other", "1700000000002", "app", OTHER_APP_ID),
    message("om_person", "1700000000003", "user", USER_ID),
  ];
  let stub = serve(move |request| {
    if request.target.starts_with(BOT_INFO_PATH) {
      Answer {
        status: bot_status,
        content_type: "application/json",
        body: bot_body.to_string().into_bytes(),
      }
    } else {
      list(items.clone())
    }
  })
  .await;
  let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());
  bot.read_thread(&session_id, None, 50).await.unwrap()
}

fn view_of<'a>(readback: &'a Value, message_id: &str) -> &'a Value {
  readback["messages"]
    .as_array()
    .unwrap()
    .iter()
    .find(|view| view["message_id"] == message_id)
    .unwrap_or_else(|| panic!("no view of {message_id}: {readback}"))
}

#[tokio::test]
async fn a_bot_post_of_this_app_is_marked_self_and_no_other_message_is() {
  let readback = read_a_thread_with_bot_info(
    200,
    json!({"code": 0, "bot": {"app_name": "Synthetic Bot", "open_id": "ou_synthetic_bot"}}),
  )
  .await;
  assert_eq!(view_of(&readback, "om_own")["self"], json!(true));
  assert!(view_of(&readback, "om_other").get("self").is_none(), "{readback}");
  assert!(view_of(&readback, "om_person").get("self").is_none(), "{readback}");
}

#[tokio::test]
async fn a_read_names_the_bot_by_the_app_name_of_its_bot_info() {
  let readback = read_a_thread_with_bot_info(
    200,
    json!({"code": 0, "bot": {"app_name": "Synthetic Bot", "open_id": "ou_synthetic_bot"}}),
  )
  .await;
  assert_eq!(readback["bot_name"], json!("Synthetic Bot"));
}

#[tokio::test]
async fn a_failed_bot_info_lookup_leaves_the_read_usable_with_the_self_mark() {
  let readback =
    read_a_thread_with_bot_info(400, json!({"code": 11205, "msg": "app has no bot capability"}))
      .await;
  assert!(readback["bot_name"].is_null(), "{readback}");
  assert_eq!(view_of(&readback, "om_own")["self"], json!(true));
  assert!(view_of(&readback, "om_person").get("self").is_none(), "{readback}");
}
