use super::*;
use crate::channel_service::ReplyBot;
use crate::platforms::feishu::adapter::composite_id;
use crate::platforms::feishu::test_support::{Answer, Home, Recorded, Stub, serve};
use crate::thread_entry::ThreadDetail;
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const CHAT_ID: &str = "oc_group";
const OTHER_CHAT_ID: &str = "oc_other_group";
const TOPIC_ID: &str = "omt_other_topic";
const SESSION_ID: &str = "00000000-0000-4000-8000-000000000001";
const USER_ID: &str = "ou_0000000000000000000000000000000000000001";

fn origin() -> Value {
  json!({"tenant_key": "tenant", "chat_id": CHAT_ID, "root_id": "om_summon", "thread_id": "omt_summon"})
}

fn message(
  id: &str,
  created_at: &str,
  chat_id: &str,
  thread_id: Option<&str>,
  root_id: Option<&str>,
  content: &str,
) -> Value {
  json!({
    "message_id": id,
    "chat_id": chat_id,
    "thread_id": thread_id,
    "root_id": root_id,
    "msg_type": "text",
    "create_time": created_at,
    "sender": {"sender_type": "user", "id": USER_ID},
    "body": {"content": json!({"text": content}).to_string()},
  })
}

fn list(items: Vec<Value>, more: bool, token: Option<&str>) -> Answer {
  Answer::json(json!({
    "code": 0,
    "data": {"items": items, "has_more": more, "page_token": token},
  }))
}

fn api_error(status: u16, code: i64, message: &str) -> Answer {
  Answer {
    status,
    content_type: "application/json",
    body: json!({"code": code, "msg": message}).to_string().into_bytes(),
  }
}

fn response_items(items: Vec<Value>) -> Answer {
  Answer::json(json!({"code": 0, "data": {"items": items}}))
}

#[test]
fn an_output_path_must_sit_inside_the_session_directory() {
  let dir = tempfile::tempdir().unwrap();
  let session = dir.path().join("session");
  std::fs::create_dir(&session).unwrap();
  let inside = output_inside(&session, &session.join("image.png").display().to_string()).unwrap();
  assert_eq!(inside.file_name().unwrap(), "image.png");
  let outside = dir.path().join("elsewhere.png");
  assert!(output_inside(&session, &outside.display().to_string()).is_err());
  assert!(output_inside(&session, "relative.png").is_err());
  assert!(
    output_inside(&session, &session.join("..").join("x.png").display().to_string()).is_err()
  );
}

#[test]
fn a_composite_id_names_its_message_for_the_download_check() {
  assert_eq!(message_id_of(&composite_id("1700000000000", "om_1")).unwrap(), "om_1");
}

#[tokio::test]
async fn group_chat_reads_are_newest_first_paged_and_leave_the_topic_read_point_untouched() {
  let home = Home::new();
  let read_point = "1700000000000-om_seen";
  let session_id = home.thread_session(SESSION_ID, origin(), Some(read_point)).await;
  let first = vec![
    message("om_new", "1700000002000", CHAT_ID, Some("omt_new_topic"), None, "newest"),
    message("om_middle", "1700000001000", CHAT_ID, None, None, "middle"),
  ];
  let older = vec![message("om_old", "1700000000000", CHAT_ID, None, None, "older")];
  let first_page = first.clone();
  let older_page = older.clone();
  let stub = serve(move |request| {
    if request.target.contains("/members") {
      Answer::json(json!({
        "code": 0,
        "data": {"items": [{"member_id": USER_ID, "member_id_type": "open_id", "name": "Reader"}], "has_more": false},
      }))
    } else if request.target.contains("/bot/v3/info") {
      Answer::json(json!({"code": 0, "data": {"bot": {"open_id": "ou_bot", "app_name": "BotName"}}}))
    } else if request.target.contains("page_token=older") {
      list(older_page.clone(), false, None)
    } else {
      list(first_page.clone(), true, Some("older"))
    }
  })
  .await;
  let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());
  let before = Some(json!(home.read_point(&session_id).await));

  let first_read = bot.read_chat(&session_id, None, 2, None).await.unwrap();
  assert_eq!(first_read["messages"].as_array().unwrap().len(), 2);
  assert_eq!(first_read["messages"][0]["content"], "newest");
  assert_eq!(first_read["messages"][0]["author_id"], USER_ID);
  assert_eq!(first_read["messages"][0]["person"], "Reader");
  assert_eq!(
    first_read["messages"][0]["timestamp"],
    crate::platforms::feishu::adapter::rfc3339_of_millis("1700000002000").unwrap()
  );
  assert_eq!(first_read["messages"][0]["thread_id"], "omt_new_topic");
  assert_eq!(first_read["messages"][1]["thread_id"], Value::Null);
  assert_eq!(first_read["next_page"], "older");
  assert_eq!(first_read["bot"]["name"], "BotName");
  assert_eq!(first_read["members"].as_array().unwrap().len(), 1);
  assert_eq!(first_read["members"][0]["name"], "Reader");
  assert_eq!(first_read["members"][0]["operator"], true);

  let second_read = bot.read_chat(&session_id, None, 2, Some("older")).await.unwrap();
  assert_eq!(second_read["messages"][0]["content"], "older");
  assert!(second_read.get("next_page").is_none());
  assert_eq!(Some(json!(home.read_point(&session_id).await)), before);

  let requests = stub.requests.lock().unwrap();
  let chat_reads: Vec<&Recorded> =
    requests.iter().filter(|request| request.target.contains("container_id_type=chat")).collect();
  assert_eq!(chat_reads.len(), 2);
  assert!(chat_reads[0].target.contains("sort_type=ByCreateTimeDesc"));
  assert!(chat_reads[0].target.contains("page_size=2"));
  assert!(chat_reads[1].target.contains("page_token=older"));
  assert!(requests.iter().all(|request| !request.target.contains("/reactions")));
}

#[tokio::test]
async fn group_chat_reads_fetch_a_second_api_page_to_fill_a_larger_limit() {
  let home = Home::new();
  let session_id = home.thread_session(SESSION_ID, origin(), Some("1700000000000-om_seen")).await;
  let first_page = (0..50)
    .map(|index| {
      message(&format!("om_first_{index}"), "1700000002000", CHAT_ID, None, None, "first page")
    })
    .collect::<Vec<_>>();
  let second_page = (0..10)
    .map(|index| {
      message(&format!("om_second_{index}"), "1700000001000", CHAT_ID, None, None, "second page")
    })
    .collect::<Vec<_>>();
  let first = first_page.clone();
  let second = second_page.clone();
  let stub = serve(move |request| {
    if request.target.contains("page_token=page_two") {
      list(second.clone(), true, Some("page_three"))
    } else {
      list(first.clone(), true, Some("page_two"))
    }
  })
  .await;
  let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());

  let readback = bot.read_chat(&session_id, None, 60, None).await.unwrap();
  assert_eq!(readback["messages"].as_array().unwrap().len(), 60);
  assert_eq!(readback["next_page"], "page_three");
  let requests = stub.requests.lock().unwrap();
  let chat_reads: Vec<&Recorded> =
    requests.iter().filter(|request| request.target.contains("container_id_type=chat")).collect();
  assert_eq!(chat_reads.len(), 2);
  assert!(chat_reads[0].target.contains("page_size=50"));
  assert!(chat_reads[1].target.contains("page_size=10"));
  assert!(chat_reads[1].target.contains("page_token=page_two"));
}

#[tokio::test]
async fn topic_reads_pages_without_changing_the_read_point() {
  let home = Home::new();
  let read_point = "1700000000000-om_seen";
  let session_id = home.thread_session(SESSION_ID, origin(), Some(read_point)).await;
  let reply_one = message(
    "om_reply_one",
    "1700000000000",
    CHAT_ID,
    Some(TOPIC_ID),
    Some("om_topic_root"),
    "reply one",
  );
  let reply_two = message(
    "om_reply_two",
    "1700000001000",
    CHAT_ID,
    Some(TOPIC_ID),
    Some("om_topic_root"),
    "reply two",
  );
  let reply_three = message(
    "om_reply_three",
    "1700000002000",
    CHAT_ID,
    Some(TOPIC_ID),
    Some("om_topic_root"),
    "reply three",
  );
  let first = vec![reply_one.clone(), reply_two.clone()];
  let second = reply_two.clone();
  let third = reply_three.clone();
  let stub = serve(move |request: &Recorded| {
    if request.target.contains("/members") {
      Answer::json(json!({
        "code": 0,
        "data": {"items": [{"member_id": USER_ID, "member_id_type": "open_id", "name": "Reader"}], "has_more": false},
      }))
    } else if request.target.contains("/bot/v3/info") {
      Answer::json(json!({"code": 0, "data": {"bot": {"open_id": "ou_bot", "app_name": "BotName"}}}))
    } else if request.target.starts_with("/open-apis/im/v1/messages/om_topic_root") {
      response_items(vec![message(
        "om_topic_root",
        "1699999999000",
        CHAT_ID,
        Some(TOPIC_ID),
        None,
        "topic root",
      )])
    } else if request.target.starts_with("/open-apis/im/v1/messages/om_reply_two") {
      response_items(vec![second.clone()])
    } else if request.target.contains("page_token=topic_two") {
      list(vec![third.clone()], false, None)
    } else {
      list(first.clone(), true, Some("topic_two"))
    }
  })
  .await;
  let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());

  let readback = bot.read_topic(&session_id, None, TOPIC_ID, 2, None).await.unwrap();
  assert_eq!(readback["bot"]["name"], "BotName");
  assert_eq!(readback["members"].as_array().unwrap().len(), 1);
  assert_eq!(
    readback["messages"]
      .as_array()
      .unwrap()
      .iter()
      .map(|message| message["content"].as_str().unwrap())
      .collect::<Vec<_>>(),
    vec!["topic root", "reply one"]
  );
  assert!(readback["messages"].as_array().unwrap().len() <= 2);
  assert_eq!(readback["messages"][0]["thread_id"], TOPIC_ID);
  let next_page = readback["next_page"].as_str().unwrap();
  assert!(next_page.starts_with(TOPIC_PAGE_TOKEN_PREFIX));
  let wrong_topic =
    bot.read_topic(&session_id, None, "omt_wrong_topic", 2, Some(next_page)).await.unwrap_err();
  assert_eq!(wrong_topic.status, StatusCode::UNPROCESSABLE_ENTITY);

  let second_read = bot.read_topic(&session_id, None, TOPIC_ID, 2, Some(next_page)).await.unwrap();
  assert_eq!(
    second_read["messages"]
      .as_array()
      .unwrap()
      .iter()
      .map(|message| message["content"].as_str().unwrap())
      .collect::<Vec<_>>(),
    vec!["reply two", "reply three"]
  );
  assert!(second_read.get("next_page").is_none());
  {
    let requests = stub.requests.lock().unwrap();
    assert!(requests.iter().any(|request| {
      request.target.contains("container_id_type=thread")
        && request.target.contains("sort_type=ByCreateTimeAsc")
    }));
    assert!(requests.iter().any(|request| request.target.contains("page_size=2")));
    assert!(requests.iter().any(|request| request.target.contains("page_token=topic_two")));
  }

  assert_eq!(Some(json!(home.read_point(&session_id).await)), Some(json!(read_point)));
}

#[tokio::test]
async fn topic_reads_reject_other_groups_and_feishu_errors() {
  let home = Home::new();
  let read_point = "1700000000000-om_seen";
  let session_id = home.thread_session(SESSION_ID, origin(), Some(read_point)).await;
  let other = message(
    "om_cross",
    "1700000000000",
    OTHER_CHAT_ID,
    Some("omt_cross"),
    Some("om_cross_root"),
    "private",
  );
  let stub = serve(move |request: &Recorded| {
    if request.target.contains("container_id=omt_cross") {
      list(vec![other.clone()], false, None)
    } else {
      api_error(400, 230027, "permission denied")
    }
  })
  .await;
  let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());

  let cross_error = bot.read_topic(&session_id, None, "omt_cross", 10, None).await.unwrap_err();
  assert_eq!(cross_error.status, StatusCode::NOT_FOUND);
  assert_eq!(error_text(&cross_error), "the message is not in this session's group");
  let feishu_error = bot.read_topic(&session_id, None, "omt_refused", 10, None).await.unwrap_err();
  assert_eq!(feishu_error.status, StatusCode::BAD_GATEWAY);
  assert!(error_text(&feishu_error).contains("permission denied"));
  assert_eq!(Some(json!(home.read_point(&session_id).await)), Some(json!(read_point)));
}

#[tokio::test]
async fn chat_and_default_topic_reads_refuse_messages_from_another_group() {
  let home = Home::new();
  let session_id = home.thread_session(SESSION_ID, origin(), Some("1700000000000-om_seen")).await;
  let foreign =
    message("om_foreign", "1700000001000", OTHER_CHAT_ID, Some("omt_foreign"), None, "private");
  let foreign_list = foreign.clone();
  let stub = serve(move |request| {
    if request.target.contains("container_id_type=chat") {
      list(vec![foreign_list.clone()], false, None)
    } else {
      list(vec![foreign.clone()], false, None)
    }
  })
  .await;
  let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());

  assert_eq!(
    bot.read_chat(&session_id, None, 10, None).await.unwrap_err().status,
    StatusCode::NOT_FOUND
  );
  assert_eq!(
    bot.read_thread(&session_id, None, 10).await.unwrap_err().status,
    StatusCode::NOT_FOUND
  );
}

#[tokio::test]
async fn a_default_read_maps_feishu_refusals_to_bad_gateway() {
  let home = Home::new();
  let session_id = home.thread_session(SESSION_ID, origin(), Some("1700000000000-om_seen")).await;
  let stub = serve(move |_| api_error(400, 230027, "permission denied")).await;
  let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());

  let error = bot.read_thread(&session_id, None, 10).await.unwrap_err();
  assert_eq!(error.status, StatusCode::BAD_GATEWAY);
  assert!(error_text(&error).contains("permission denied"));
}

#[tokio::test]
async fn a_default_read_checks_the_root_group_before_acknowledging_unread_replies() {
  let home = Home::new();
  let mut foreign_origin = origin();
  foreign_origin["root_id"] = json!("om_foreign_root");
  let session_id =
    home.thread_session(SESSION_ID, foreign_origin, Some("1699999999000-om_seen")).await;
  let reply = message(
    "om_reply",
    "1700000000000",
    CHAT_ID,
    Some("omt_summon"),
    Some("om_foreign_root"),
    "reply",
  );
  let foreign_root =
    message("om_foreign_root", "1699999998000", OTHER_CHAT_ID, Some("omt_summon"), None, "foreign");
  let root = foreign_root.clone();
  let stub = serve(move |request: &Recorded| {
    if request.target.starts_with("/open-apis/im/v1/messages/om_foreign_root") {
      response_items(vec![root.clone()])
    } else {
      list(vec![reply.clone()], false, None)
    }
  })
  .await;
  let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());
  let before = Some(json!(home.read_point(&session_id).await));

  let error = bot.read_thread(&session_id, None, 10).await.unwrap_err();
  assert_eq!(error.status, StatusCode::NOT_FOUND);
  assert_eq!(Some(json!(home.read_point(&session_id).await)), before);
}

#[tokio::test]
async fn downloads_accept_any_message_in_the_group_and_reject_another_group() {
  let home = Home::new();
  let session_id = home.thread_session(SESSION_ID, origin(), None).await;
  let session_dir = home.features.store.session_dir(&session_id);
  std::fs::create_dir_all(&session_dir).unwrap();
  let image = b"synthetic-image".to_vec();
  let response_image = image.clone();
  let stub = serve(move |request| {
    if request.target == "/open-apis/im/v1/messages/om_main" {
      response_items(vec![message("om_main", "1700000000000", CHAT_ID, None, None, "image")])
    } else if request.target == "/open-apis/im/v1/messages/om_other" {
      response_items(vec![message("om_other", "1700000000000", OTHER_CHAT_ID, None, None, "image")])
    } else {
      Answer { status: 200, content_type: "application/octet-stream", body: response_image.clone() }
    }
  })
  .await;
  let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());
  let output = session_dir.join("image.png");

  bot
    .download(
      &session_id,
      None,
      "1700000000000-om_main",
      "img_key",
      "image",
      &output.display().to_string(),
    )
    .await
    .unwrap();
  assert_eq!(std::fs::read(&output).unwrap(), image);
  let foreign = session_dir.join("foreign.png");
  assert_eq!(
    bot
      .download(
        &session_id,
        None,
        "1700000000000-om_other",
        "img_key",
        "image",
        &foreign.display().to_string()
      )
      .await
      .unwrap_err()
      .status,
    StatusCode::NOT_FOUND
  );
  assert!(!foreign.exists());
  assert_eq!(
    stub
      .requests
      .lock()
      .unwrap()
      .iter()
      .filter(|request| request.target.contains("/resources/"))
      .count(),
    1
  );
}

#[tokio::test]
async fn default_read_keeps_its_existing_fields_and_adds_thread_id() {
  let home = Home::new();
  let read_point = "1700000000000-om_plain";
  let mut plain_origin = origin();
  plain_origin["root_id"] = json!("om_plain");
  let session_id = home.thread_session(SESSION_ID, plain_origin, Some(read_point)).await;
  let item =
    message("om_plain", "1700000000000", CHAT_ID, Some("omt_summon"), None, "existing output");
  let response = item.clone();
  let stub = serve(move |request| {
    if request.target.contains("/members") {
      Answer::json(json!({
        "code": 0,
        "data": {"items": [
          {"member_id": USER_ID, "member_id_type": "open_id", "name": "Real Name"},
          {"member_id": "ou_synthetic_member", "member_id_type": "open_id", "name": "Member"},
        ], "has_more": false},
      }))
    } else if request.target.contains("/bot/v3/info") {
      Answer::json(
        json!({"code": 0, "data": {"bot": {"open_id": "ou_bot", "app_name": "BotName"}}}),
      )
    } else {
      list(vec![response.clone()], false, None)
    }
  })
  .await;
  let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());

  let readback = bot.read_thread(&session_id, None, 50).await.unwrap();
  assert_eq!(
    readback,
    json!({
      "messages": [{
        "id": "1700000000000-om_plain",
        "message_id": "om_plain",
        "message_type": "text",
        "thread_id": "omt_summon",
        "author_id": USER_ID,
        "person": "Real Name",
        "timestamp": crate::platforms::feishu::adapter::rfc3339_of_millis("1700000000000").unwrap(),
        "content": "existing output",
        "unread": false,
        "summon": false,
      }],
      "read_point_id": read_point,
      "more_unread": 0,
      "bot": {"app_id": "cli_synthetic", "open_id": "ou_bot", "name": "BotName"},
      "bot_name": "BotName",
      "members": [
        {"open_id": USER_ID, "name": "Real Name", "operator": true, "alias": "tester"},
        {"open_id": "ou_synthetic_member", "name": "Member", "operator": false},
      ],
    })
  );
}

#[tokio::test]
async fn a_refused_reply_is_released_by_the_read_and_the_resend_posts() {
  let home = Home::new();
  let session_id = home.thread_session(SESSION_ID, origin(), Some("1699999999000-om_seen")).await;
  home.store_summon(&session_id, CHAT_ID, "om_summon", "1699999998000-om_summon").await;
  let unread = message(
    "om_reply",
    "1700000000000",
    CHAT_ID,
    Some("omt_summon"),
    Some("om_summon"),
    "unread follow up",
  );
  let stub = serve(move |request: &Recorded| {
    if request.method == "POST" && request.target.ends_with("/reply") {
      Answer::json(json!({"code": 0, "data": {"message_id": "om_posted"}}))
    } else if request.target.starts_with("/open-apis/im/v1/messages/om_summon") {
      response_items(vec![message(
        "om_summon",
        "1699999998000",
        CHAT_ID,
        Some("omt_summon"),
        None,
        "summon",
      )])
    } else if request.target.contains("/members") {
      Answer::json(
        json!({"code": 0, "data": {"items": [{"member_id": USER_ID}], "has_more": false}}),
      )
    } else {
      list(vec![unread.clone()], false, None)
    }
  })
  .await;
  let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());
  let posted = |stub: &Stub| {
    stub
      .requests
      .lock()
      .expect("the request log is not poisoned")
      .iter()
      .any(|request| request.target.ends_with("/reply"))
  };

  let refused = bot
    .post_reply_with_caller_context(&session_id, "the answer", None, None, None, None, None)
    .await
    .unwrap_err();
  assert_eq!(refused.status, StatusCode::PRECONDITION_FAILED);
  assert!(!posted(&stub), "a refused reply posts nothing");

  let readback = bot.read_thread(&session_id, None, 10).await.unwrap();
  assert_eq!(readback["more_unread"], 0);

  bot
    .post_reply_with_caller_context(&session_id, "the answer", None, None, None, None, None)
    .await
    .unwrap();
  assert!(posted(&stub), "the resend posts after the read");
}

/// A reply whose language differs from the thread's is held (422 `wrong_language`) and posts nothing; the same reply
/// with `keep_language` posts.
#[tokio::test]
async fn a_reply_in_another_language_is_held_and_keep_language_posts() {
  let home = Home::new();
  let session_id =
    home.thread_session(SESSION_ID, origin(), Some("1700000001000-om_english")).await;
  home.store_summon(&session_id, CHAT_ID, "om_summon", "1699999998000-om_summon").await;
  let english = message(
    "om_english",
    "1700000001000",
    CHAT_ID,
    Some("omt_summon"),
    Some("om_summon"),
    "please check the deploy status for me",
  );
  let stub = serve(move |request: &Recorded| {
    if request.method == "POST" && request.target.ends_with("/reply") {
      Answer::json(json!({"code": 0, "data": {"message_id": "om_posted"}}))
    } else if request.target.starts_with("/open-apis/im/v1/messages/om_summon") {
      response_items(vec![message(
        "om_summon",
        "1699999998000",
        CHAT_ID,
        Some("omt_summon"),
        None,
        "summon",
      )])
    } else if request.target.contains("/members") {
      Answer::json(
        json!({"code": 0, "data": {"items": [{"member_id": USER_ID}], "has_more": false}}),
      )
    } else {
      list(vec![english.clone()], false, None)
    }
  })
  .await;
  let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());
  let reply = "部署已经完成，所有检查都通过了，请查收。";
  let posted = |stub: &Stub| {
    stub
      .requests
      .lock()
      .expect("the request log is not poisoned")
      .iter()
      .any(|request| request.method == "POST" && request.target.ends_with("/reply"))
  };

  let held = bot
    .post_reply_with_caller_context(&session_id, reply, None, None, None, None, None)
    .await
    .unwrap_err();
  assert_eq!(held.status, StatusCode::UNPROCESSABLE_ENTITY);
  let ThreadDetail::Structured(detail) = &held.detail else {
    panic!("the hold names its code: {held}")
  };
  assert_eq!(detail["error"], "wrong_language");
  assert_eq!(detail["expected"], "en");
  assert!(!posted(&stub), "a held reply posts nothing");

  bot
    .post_reply_with_caller_context(
      &session_id,
      reply,
      None,
      None,
      None,
      None,
      Some("the operator reads both languages"),
    )
    .await
    .expect("--keep-language posts the reply as written");
  assert!(posted(&stub), "the kept reply posts");
}

/// A rich-text question sets the reply's language by its text elements: the JSON around them and the mention of a
/// Chinese-named bot count for nothing, so a Chinese reply posts and an English one is held.
#[tokio::test]
async fn a_rich_text_question_sets_the_reply_language_by_its_prose() {
  let home = Home::new();
  let session_id = home.thread_session(SESSION_ID, origin(), Some("1700000001000-om_rich")).await;
  home.store_summon(&session_id, CHAT_ID, "om_summon", "1699999998000-om_summon").await;
  let mut rich =
    message("om_rich", "1700000001000", CHAT_ID, Some("omt_summon"), Some("om_summon"), "");
  rich["msg_type"] = json!("post");
  rich["body"]["content"] = json!(
    json!({"title": "", "content": [[
      {"tag": "at", "user_id": "@_user_1", "user_name": "测试机器人助手"},
      {"tag": "text", "text": "帮我看一下部署有没有完成"},
    ]]})
    .to_string()
  );
  let mut bare =
    message("om_summon", "1699999998000", CHAT_ID, Some("omt_summon"), None, "@_user_1");
  bare["mentions"] = json!([{"key": "@_user_1", "id": "ou_bot", "name": "测试机器人助手"}]);
  let stub = serve(move |request: &Recorded| {
    if request.method == "POST" && request.target.ends_with("/reply") {
      Answer::json(json!({"code": 0, "data": {"message_id": "om_posted"}}))
    } else if request.target.starts_with("/open-apis/im/v1/messages/om_summon") {
      response_items(vec![bare.clone()])
    } else if request.target.contains("/members") {
      Answer::json(
        json!({"code": 0, "data": {"items": [{"member_id": USER_ID}], "has_more": false}}),
      )
    } else {
      list(vec![rich.clone()], false, None)
    }
  })
  .await;
  let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());

  let held = bot
    .post_reply_with_caller_context(
      &session_id,
      "The deploy finished an hour ago and every check passed.",
      None,
      None,
      None,
      None,
      None,
    )
    .await
    .unwrap_err();
  let ThreadDetail::Structured(detail) = &held.detail else {
    panic!("the hold names its code: {held}")
  };
  assert_eq!(detail["expected"], "zh");
  assert_eq!(detail["basis"], "message");

  bot
    .post_reply_with_caller_context(
      &session_id,
      "部署已经完成，所有检查都通过了，请查收。",
      None,
      None,
      None,
      None,
      None,
    )
    .await
    .expect("a Chinese reply follows the Chinese rich-text question");
}

/// A top-level summon's first reply passes the gate. Its topic has no thread until the reply creates one, so the thread
/// listing is empty, and the answered message is the summon's root, which the gate reads from the root message.
#[tokio::test]
async fn a_top_level_summons_first_reply_passes_the_gate() {
  let home = Home::new();
  let top_level = json!({"tenant_key": "tenant", "chat_id": CHAT_ID, "root_id": "om_summon"});
  let session_id = home.thread_session(SESSION_ID, top_level, None).await;
  home.store_summon(&session_id, CHAT_ID, "om_summon", "1699999998000-om_summon").await;
  let posted = Arc::new(AtomicBool::new(false));
  let posted_in_stub = Arc::clone(&posted);
  let stub = serve(move |request: &Recorded| {
    if request.method == "POST" && request.target.ends_with("/reply") {
      posted_in_stub.store(true, Ordering::SeqCst);
      Answer::json(json!({"code": 0, "data": {"message_id": "om_posted"}}))
    } else if request.target.starts_with("/open-apis/im/v1/messages/om_summon") {
      // The root names its thread once the first reply has created it.
      let mut root = message("om_summon", "1699999998000", CHAT_ID, None, None, "summon");
      if posted_in_stub.load(Ordering::SeqCst) {
        root["thread_id"] = json!("omt_summon");
      }
      response_items(vec![root])
    } else if request.target.contains("/members") {
      Answer::json(
        json!({"code": 0, "data": {"items": [{"member_id": USER_ID}], "has_more": false}}),
      )
    } else {
      list(Vec::new(), false, None)
    }
  })
  .await;
  let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());

  bot
    .post_reply_with_caller_context(&session_id, "the answer", None, None, None, None, None)
    .await
    .expect("the first reply to a top-level summon passes the gate");

  assert!(posted.load(Ordering::SeqCst), "the reply posts");
}

/// A summon the topic's read does not hold is refused by name (409), and nothing is posted.
#[tokio::test]
async fn an_answered_summon_missing_from_the_topic_read_is_refused_by_name() {
  let home = Home::new();
  let session_id = home.thread_session(SESSION_ID, origin(), None).await;
  home.store_summon(&session_id, CHAT_ID, "om_summon", "1700000000000-om_newer").await;
  let stub = serve(|request: &Recorded| {
    if request.method == "POST" && request.target.ends_with("/reply") {
      Answer::json(json!({"code": 0, "data": {"message_id": "om_posted"}}))
    } else if request.target.starts_with("/open-apis/im/v1/messages/om_summon") {
      response_items(vec![message(
        "om_summon",
        "1699999998000",
        CHAT_ID,
        Some("omt_summon"),
        None,
        "summon",
      )])
    } else if request.target.contains("/members") {
      Answer::json(
        json!({"code": 0, "data": {"items": [{"member_id": USER_ID}], "has_more": false}}),
      )
    } else {
      list(Vec::new(), false, None)
    }
  })
  .await;
  let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());

  let refused = bot
    .post_reply_with_caller_context(&session_id, "the answer", None, None, None, None, None)
    .await
    .unwrap_err();

  assert_eq!(refused.status, StatusCode::CONFLICT);
  let ThreadDetail::Structured(detail) = &refused.detail else {
    panic!("the refusal names its code: {refused}")
  };
  assert_eq!(detail["error"], "answered_message_missing");
  let posted = stub
    .requests
    .lock()
    .expect("the request log is not poisoned")
    .iter()
    .any(|r| r.target.ends_with("/reply"));
  assert!(!posted, "no reply reaches Feishu");
}

#[tokio::test]
async fn the_bot_check_reports_the_app_name() {
  let stub = serve(|_| {
    Answer::json(json!({"code": 0, "data": {"bot": {"open_id": "ou_bot", "app_name": "BotName"}}}))
  })
  .await;
  let home = Home::new();
  let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());
  let client = bot.client().unwrap();
  assert_eq!(
    check_bot(&client).await,
    json!({"ok": true, "open_id": "ou_bot", "app_name": "BotName"})
  );
}

fn error_text(error: &ThreadReplyError) -> &str {
  match &error.detail {
    ThreadDetail::Text(text) => text,
    ThreadDetail::Structured(_) => panic!("expected a text error"),
  }
}

#[tokio::test]
async fn one_request_id_posts_once_in_each_feishu_topic_it_is_sent_to() {
  let home = Home::new();
  let session_id = home.thread_session(SESSION_ID, origin(), Some("1699999999000-om_seen")).await;
  let other = json!({"tenant_key": "tenant", "chat_id": CHAT_ID, "root_id": "om_other", "thread_id": TOPIC_ID});
  let key = (FEISHU.listener.key_of)(&other).expect("the origin names a place");
  let read_points = [("om_other".to_string(), "1699999999000-om_seen".to_string())].into();
  home.listen(&FEISHU, &key, &session_id, "other topic", read_points).await;
  let stub = serve(move |request: &Recorded| {
    if request.method == "POST" && request.target.ends_with("/reply") {
      Answer::json(json!({"code": 0, "data": {"message_id": "om_posted"}}))
    } else if request.target.starts_with("/open-apis/im/v1/messages/om_summon") {
      let root = message("om_summon", "1699999998000", CHAT_ID, Some("omt_summon"), None, "root");
      response_items(vec![root])
    } else if request.target.starts_with("/open-apis/im/v1/messages/om_other") {
      let root = message("om_other", "1699999998000", CHAT_ID, Some(TOPIC_ID), None, "root");
      response_items(vec![root])
    } else if request.target.contains("/members") {
      Answer::json(
        json!({"code": 0, "data": {"items": [{"member_id": USER_ID}], "has_more": false}}),
      )
    } else {
      list(Vec::new(), false, None)
    }
  })
  .await;
  let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());
  let send = async |thread: &str| {
    bot
      .post_reply_with_caller_context(
        &session_id,
        "the answer",
        Some(thread),
        Some("reply-run"),
        None,
        None,
        None,
      )
      .await
      .unwrap()
  };

  send("om_summon").await;
  let check = crate::thread_entry::check_reply_to_thread(
    &bot.adapter(),
    &home.handles,
    &session_id,
    "the answer",
    Some("om_other"),
    None,
    Some("reply-run"),
  )
  .await
  .unwrap();
  assert_eq!(check.get("posted"), None, "{check}");
  send("om_other").await;
  send("om_summon").await;

  let requests = stub.requests.lock().expect("the request log is not poisoned");
  let posts: Vec<(&str, &Value)> = requests
    .iter()
    .filter(|request| request.target.ends_with("/reply"))
    .map(|request| (request.target.as_str(), &request.body["uuid"]))
    .collect();
  assert_eq!(posts.len(), 2, "{posts:?}");
  assert!(posts[0].0.contains("om_summon") && posts[1].0.contains("om_other"), "{posts:?}");
  // Feishu drops a second post under one uuid.
  assert_ne!(posts[0].1, posts[1].1);
}
