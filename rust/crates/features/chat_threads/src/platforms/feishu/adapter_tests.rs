use super::*;
use crate::platforms::feishu::event::Inbound;
use crate::platforms::feishu::listener_intake::route_inbound;
use crate::platforms::feishu::members::LabelContext;
use crate::platforms::feishu::test_support::{Answer, Home, Stub, serve};
use crate::thread_entry::IdOrdering;
use charliebot_compat::http_client;
use charliebot_compat::http_client::Settings;
use charliebot_tasks::archive_scanner;
use charliebot_tasks::session_archive;
use charliebot_tasks::session_archive::ArchiveMode;
use indexmap::IndexMap;
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn a_composite_id_splits_into_its_message_id() {
  let composite = composite_id("1700000000000", "om_abc-1");
  assert_eq!(composite, "1700000000000-om_abc-1");
  assert_eq!(message_id_of(&composite).unwrap(), "om_abc-1");
  assert!(message_id_of("om_100").is_err());
  assert!(message_id_of("abc-om_100").is_err());
}

#[test]
fn composite_ids_order_by_milliseconds_then_message_id() {
  assert!(
    IdOrdering::TimeThenId.key("1700000000000-om_b")
      < IdOrdering::TimeThenId.key("1700000000001-om_a")
  );
  assert!(
    IdOrdering::TimeThenId.key("1700000000000-om_a")
      < IdOrdering::TimeThenId.key("1700000000000-om_b")
  );
}

#[test]
fn only_a_reaction_the_app_added_counts_as_its_ack() {
  let own =
    json!({"reaction_id": "r1", "operator": {"operator_type": "app", "operator_id": "cli_me"}});
  let user = json!({"reaction_id": "r2", "operator": {"operator_type": "user", "operator_id": {"open_id": "ou_1"}}});
  let other_app =
    json!({"reaction_id": "r3", "operator": {"operator_type": "app", "operator_id": "cli_other"}});
  assert!(is_own_app_reaction(&own, "cli_me"));
  assert!(!is_own_app_reaction(&user, "cli_me"));
  assert!(!is_own_app_reaction(&other_app, "cli_me"));
}

#[test]
fn the_session_id_derives_from_tenant_chat_and_root() {
  let first = summon_session_id("tk_1", "oc_1", "om_root");
  assert_eq!(first, "151036e3-6544-5978-ab8d-267c9c58a5fc");
  assert_eq!(first, summon_session_id("tk_1", "oc_1", "om_root"));
  assert_ne!(first, summon_session_id("tk_1", "oc_1", "om_other"));
  assert_ne!(first, summon_session_id("tk_2", "oc_1", "om_root"));
  assert_ne!(first, summon_session_id("tk_1", "oc_2", "om_root"));
}

#[tokio::test]
async fn a_reply_into_a_chat_with_no_listed_person_is_refused_before_the_post() {
  let members = json!({
    "code": 0,
    "data": {"items": [{"member_id": "ou_synthetic_member", "member_id_type": "open_id"}], "has_more": false},
  });
  let stub = serve(move |_| Answer::json(members.clone())).await;
  let home = Home::new();
  let http = http_client::client(&Settings::from_env()).expect("the HTTP client builds");
  let client =
    FeishuClient::new(http, stub.base_url.clone(), "cli_adapter_post", "synthetic-secret");
  let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());
  let adapter = FeishuThreadAdapter::with_client(bot, client);
  let address = json!({"chat_id": "oc_synthetic_post", "root_id": "om_root"});
  let error = adapter
    .post(&address, "hello", "post-key-1", "synthetic-session")
    .await
    .expect_err("the reply is refused");
  assert!(error.to_string().contains("oc_synthetic_post"), "the error names the chat: {error}");
  let requests = stub.requests.lock().unwrap();
  assert!(requests.iter().all(|request| !request.target.contains("/reply")), "no reply was posted");
}

#[tokio::test]
async fn a_reply_rewrites_at_names_into_native_mentions_with_one_member_read() {
  let members = members_page(vec![
    member("ou_0000000000000000000000000000000000000001", "Owner"),
    member("ou_synthetic_alice", "Alice"),
    member("ou_synthetic_bob", "Bob"),
  ]);
  let created = json!({"code": 0, "data": {"message_id": "om_replied", "root_id": "om_root", "msg_type": "text"}});
  let stub = serve(move |request| {
    if request.target.contains("/members") {
      Answer::json(members.clone())
    } else {
      Answer::json(created.clone())
    }
  })
  .await;
  let home = Home::new();
  let adapter = name_adapter(&home, &stub, "cli_post_mentions");
  let address = json!({"chat_id": "oc_synthetic_post", "root_id": "om_root"});
  adapter
    .post(
      &address,
      "@Alice and @tester, @all a@alice.com",
      "post-key-mentions",
      "synthetic-session",
    )
    .await
    .unwrap();
  let requests = stub.requests.lock().unwrap();
  assert_eq!(
    requests.iter().filter(|request| request.target.contains("/members")).count(),
    1,
    "the reply reads the member list once"
  );
  let reply =
    requests.iter().find(|request| request.target.contains("/reply")).expect("the reply posted");
  let content: Value =
    serde_json::from_str(reply.body["content"].as_str().expect("the content is a JSON string"))
      .unwrap();
  assert_eq!(
    content["text"].as_str().unwrap(),
    "<at user_id=\"ou_synthetic_alice\">Alice</at> and \
     <at user_id=\"ou_0000000000000000000000000000000000000001\">Owner</at>, @all a@alice.com"
  );
}

#[tokio::test]
async fn a_summon_backlog_labels_senders_by_their_group_names() {
  let page =
    members_page(vec![member("ou_synthetic_alice", "Alice"), member("ou_synthetic_bob", "Bob")]);
  let stub = serve(move |_| Answer::json(page.clone())).await;
  let home = Home::new();
  let adapter = name_adapter(&home, &stub, "cli_backlog_labels");
  let backlog = vec![person_message("ou_synthetic_alice"), person_message("ou_synthetic_bob")];
  let labels = adapter.backlog_labels(&backlog).await.unwrap();
  assert_eq!(labels.join(","), "Alice,Bob");
  let requests = stub.requests.lock().unwrap();
  assert_eq!(
    requests.iter().filter(|request| request.target.contains("/members")).count(),
    1,
    "the whole backlog reads the member list once"
  );
}

/// The adapter of the app `app_id`, whose Open API is `stub`.
fn name_adapter(home: &Home, stub: &Stub, app_id: &str) -> FeishuThreadAdapter {
  let http = http_client::client(&Settings::from_env()).expect("the HTTP client builds");
  let client = FeishuClient::new(http, stub.base_url.clone(), app_id, "synthetic-secret");
  let bot = Bot::new(Arc::clone(&home.handles), stub.base_url.clone());
  FeishuThreadAdapter::with_client(bot, client)
}

/// A message one person wrote, as the thread reads it: the person's open id, the chat whose member list names
/// them, and no bot id.
fn person_message(open_id: &str) -> ThreadMessage {
  ThreadMessage {
    id: "om_person".to_string(),
    user: Some(open_id.to_string()),
    text: "hello".to_string(),
    created_at: None,
    metadata: Some(json!({(CHAT_ID): "oc_synthetic_labels"})),
    bot_id: None,
    author_name: None,
  }
}

/// One member-list item as the members endpoint returns it.
fn member(open_id: &str, name: &str) -> Value {
  json!({"member_id": open_id, "member_id_type": "open_id", "name": name})
}

/// A members-endpoint page holding `items`.
fn members_page(items: Vec<Value>) -> Value {
  json!({"code": 0, "data": {"items": items, "has_more": false}})
}

#[tokio::test]
async fn a_feishu_person_label_fetch_reads_members_fresh_each_time() {
  let page = members_page(vec![member("ou_synthetic_person", "Synthetic Person")]);
  let stub = serve(move |_| Answer::json(page.clone())).await;
  let home = Home::new();
  let adapter = name_adapter(&home, &stub, "cli_name_refresh");
  let first = adapter.sender_label(&person_message("ou_synthetic_person")).await.unwrap();
  let second = adapter.sender_label(&person_message("ou_synthetic_person")).await.unwrap();
  assert_eq!((first.as_str(), second.as_str()), ("Synthetic Person", "Synthetic Person"));
  let requests = stub.requests.lock().unwrap();
  assert_eq!(
    requests.iter().filter(|request| request.target.contains("/members")).count(),
    2,
    "each sender-label fetch reads the member list"
  );
}

#[tokio::test]
async fn label_context_fetch_resolves_a_member_added_since_the_previous_call() {
  let first_page = members_page(vec![member("ou_synthetic_alice", "Alice")]);
  let second_page =
    members_page(vec![member("ou_synthetic_alice", "Alice"), member("ou_synthetic_bob", "Bob")]);
  let member_reads = Arc::new(AtomicUsize::new(0));
  let member_reads_for_server = Arc::clone(&member_reads);
  let stub = serve(move |request| {
    if request.target.contains("/members") {
      match member_reads_for_server.fetch_add(1, Ordering::SeqCst) {
        0 => Answer::json(first_page.clone()),
        1 => Answer::json(second_page.clone()),
        _ => panic!("the label contexts each read members once"),
      }
    } else {
      panic!("a person label fetch only reads group members")
    }
  })
  .await;
  let http = http_client::client(&Settings::from_env()).expect("the HTTP client builds");
  let client =
    FeishuClient::new(http, stub.base_url.clone(), "cli_label_refresh", "synthetic-secret");
  let message = person_message("ou_synthetic_bob");

  let first = LabelContext::fetch(
    &client,
    std::slice::from_ref(&message),
    IndexMap::new(),
    "cli_label_refresh".to_string(),
  )
  .await;
  assert_eq!(first.label(&message).as_deref(), Some("ou_synthetic_bob"));

  let second = LabelContext::fetch(
    &client,
    std::slice::from_ref(&message),
    IndexMap::new(),
    "cli_label_refresh".to_string(),
  )
  .await;
  assert_eq!(second.label(&message).as_deref(), Some("Bob"));
  assert_eq!(member_reads.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_feishu_person_the_member_list_does_not_name_is_labeled_by_their_alias() {
  let page = members_page(vec![member("ou_0000000000000000000000000000000000000001", "")]);
  let stub = serve(move |_| Answer::json(page.clone())).await;
  let home = Home::new();
  let adapter = name_adapter(&home, &stub, "cli_name_alias");
  let label = adapter
    .sender_label(&person_message("ou_0000000000000000000000000000000000000001"))
    .await
    .unwrap();
  assert_eq!(label, "tester", "an empty group name falls back to the configured alias");
}

#[tokio::test]
async fn a_feishu_person_whose_member_read_fails_is_labeled_by_id() {
  let stub = serve(|_| Answer::json(json!({"code": 99991672, "msg": "no permission"}))).await;
  let home = Home::new();
  let adapter = name_adapter(&home, &stub, "cli_name_failed");
  let label = adapter.sender_label(&person_message("ou_failed_person")).await.unwrap();
  assert_eq!(label, "ou_failed_person", "a failed member read leaves the id as the label");
}

#[tokio::test]
async fn a_feishu_app_post_is_labeled_by_the_bot_name() {
  let bot_info = json!({"code": 0, "data": {"bot": {"open_id": "ou_bot", "app_name": "BotName"}}});
  let members = members_page(vec![member("ou_synthetic_member", "Member")]);
  let stub = serve(move |request| {
    if request.target.contains("/members") {
      Answer::json(members.clone())
    } else {
      Answer::json(bot_info.clone())
    }
  })
  .await;
  let home = Home::new();
  let adapter = name_adapter(&home, &stub, "cli_synthetic");
  let app_post = ThreadMessage {
    id: "om_app_post".to_string(),
    user: None,
    text: "bot post".to_string(),
    created_at: None,
    metadata: Some(json!({(CHAT_ID): "oc_synthetic_labels"})),
    bot_id: Some("cli_synthetic".to_string()),
    author_name: None,
  };
  assert_eq!(adapter.sender_label(&app_post).await.unwrap(), "BotName");
  let requests = stub.requests.lock().unwrap();
  assert!(
    requests.iter().all(|request| !request.target.contains("/members")),
    "a batch with no person reads no member list"
  );
}

#[tokio::test]
async fn another_apps_post_is_labeled_by_its_app_id() {
  let stub = serve(|_| Answer::json(json!({"code": 0, "data": {}}))).await;
  let home = Home::new();
  let adapter = name_adapter(&home, &stub, "cli_synthetic");
  let app_post = ThreadMessage {
    id: "om_app_post".to_string(),
    user: None,
    text: "bot post".to_string(),
    created_at: None,
    metadata: None,
    bot_id: Some("cli_other_app".to_string()),
    author_name: None,
  };
  assert_eq!(adapter.sender_label(&app_post).await.unwrap(), "cli_other_app");
  assert!(stub.requests.lock().unwrap().is_empty(), "another app's post reads nothing");
}

fn thread_item(message_id: &str, create_time: &str, text: &str) -> Value {
  json!({
    "message_id": message_id,
    "create_time": create_time,
    "thread_id": "omt_thread",
    "chat_id": "oc_chat",
    "sender": {"id": "ou_synthetic_member", "sender_type": "user"},
    "msg_type": "text",
    "body": {"content": json!({"text": text}).to_string()},
  })
}

fn thread_event(message_id: &str, create_time: &str, text: &str) -> Message {
  Message {
    tenant_key: "tk_synthetic".to_string(),
    chat_id: "oc_chat".to_string(),
    message_id: message_id.to_string(),
    root_id: Some("om_root".to_string()),
    thread_id: Some("omt_thread".to_string()),
    create_time: create_time.to_string(),
    sender_id: "ou_synthetic_member".to_string(),
    bot: false,
    mentions: Vec::new(),
    text: Some(text.to_string()),
  }
}

#[tokio::test]
async fn a_ttl_archived_thread_skips_an_unmentioned_follow_up_and_an_at_reopens_it_with_the_follow_up()
 {
  // The window clock reads a fixed time, so the create times are recent by that clock and not by the wall clock. The
  // backfill window reads a thread by its newest message, and a reopen catches up only inside it. The fixed time
  // sits well after the thread's root, so both replies are newer than the read point the reopen starts from.
  const NOW_MILLIS: i64 = 1_800_000_000_000;
  let _clock = crate::listener::clock::inject_now_millis(NOW_MILLIS);
  let (follow_time, mention_time) =
    ((NOW_MILLIS - 2_000).to_string(), (NOW_MILLIS - 1_000).to_string());
  let history = json!({
    "code": 0,
    "data": {
      "items": [
        thread_item("om_root", "1700000000000", "first question"),
        thread_item("om_follow", &follow_time, "follow-up without a mention"),
        thread_item("om_mention", &mention_time, "please answer"),
      ],
      "has_more": false,
    },
  });
  let stub = serve(move |request| {
    if request.target.contains("/messages") {
      Answer::json(history.clone())
    } else {
      Answer::json(json!({"code": 0, "data": {}}))
    }
  })
  .await;
  let home = Home::with_api(&stub);
  let session_id = summon_session_id("tk_synthetic", "oc_chat", "om_root");
  let origin = json!({
    "tenant_key": "tk_synthetic", "chat_id": "oc_chat", "root_id": "om_root", "thread_id": "omt_thread",
  });
  home.thread_session(&session_id, origin, Some("1700000000000-om_root")).await;
  let ttl_since = UtcDateTime::parse("2020-01-01T00:00:00Z").expect("the fixed timestamp parses");
  session_archive::write_fields(&home.features.store, &session_id, "ttl", Some(ttl_since))
    .await
    .unwrap();
  assert_eq!(archive_scanner::scan_once(&home.handles.tasks).await.unwrap(), 1);
  assert_eq!(home.features.store.task_state(&session_id).unwrap(), "archived");
  let http = http_client::client(&Settings::from_env()).expect("the HTTP client builds");
  let client = FeishuClient::new(http, stub.base_url.clone(), "cli_thread", "synthetic-secret");
  let adapter: Arc<dyn ThreadAdapter> = Arc::new(FeishuThreadAdapter::with_client(
    Bot::new(Arc::clone(&home.handles), stub.base_url.clone()),
    client.clone(),
  ));
  let allowed = IndexMap::new();

  let follow =
    Inbound::Listened(thread_event("om_follow", &follow_time, "follow-up without a mention"));
  assert_eq!(route_inbound(&adapter, &home.handles, &allowed, follow).await.unwrap(), None);
  assert_eq!(home.features.store.task_state(&session_id).unwrap(), "archived");

  let mention = Inbound::Summon(thread_event("om_mention", &mention_time, "please answer"));
  assert_eq!(
    route_inbound(&adapter, &home.handles, &allowed, mention).await.unwrap(),
    Some(session_id.clone())
  );

  assert_eq!(home.features.store.task_state(&session_id).unwrap(), "open");
  let meta = home.features.store.get_session(&session_id).await.unwrap().unwrap();
  assert_eq!(session_archive::mode_of(&meta).unwrap(), ArchiveMode::Ttl);
  let stored: String = home
    .features
    .store
    .load_chat_events_sync(&session_id)
    .unwrap()
    .iter()
    .map(|event| event.to_value().to_string())
    .collect();
  assert!(stored.contains("follow-up without a mention"), "{stored}");

  // The reopening `@` is stored once, as a mention; the follow-up it overtook landed first as a plain arrival.
  let follow_id = composite_id(&follow_time, "om_follow");
  let mention_id = composite_id(&mention_time, "om_mention");
  assert_reopening_mention(&home.events(&session_id), &follow_id, &mention_id);
}

/// Asserts the reopening `@` `mention_id` is stored once, as a mention, after the follow-up `follow_id` that landed
/// first as a plain arrival.
fn assert_reopening_mention(events: &[Value], follow_id: &str, mention_id: &str) {
  let at = |id: &str| {
    events
      .iter()
      .position(|event| event[FEISHU.name]["message_id"].as_str() == Some(id))
      .unwrap_or_else(|| panic!("{id} is stored: {events:?}"))
  };
  let (follow_at, mention_at) = (at(follow_id), at(mention_id));
  assert!(follow_at < mention_at, "the follow-up lands before the @: {events:?}");
  let follow = &events[follow_at];
  assert_eq!(follow[FEISHU.name]["listener_arrival"].as_str(), Some("thread"), "{follow}");
  assert!(follow[FEISHU.name].get("mention_id").is_none(), "{follow}");
  let mentions: Vec<&Value> = events
    .iter()
    .filter(|event| event[FEISHU.name]["message_id"].as_str() == Some(mention_id))
    .collect();
  assert_eq!(mentions.len(), 1, "the @ is stored once: {events:?}");
  assert_eq!(
    mentions[0][FEISHU.name]["listener_arrival"].as_str(),
    Some("mention"),
    "{mentions:?}"
  );
  assert_eq!(mentions[0][FEISHU.name]["mention_id"].as_str(), Some(mention_id), "{mentions:?}");
}

#[test]
fn any_human_message_in_a_thread_names_its_sender() {
  let item = json!({
    "message_id": "om_human",
    "create_time": "1700000000000",
    "sender": {"id": "ou_synthetic_stranger", "sender_type": "user"},
    "msg_type": "text",
    "body": {"content": "{\"text\":\"hi\"}"},
  });
  let message = thread_message(&item).unwrap();
  assert_eq!(message.user.as_deref(), Some("ou_synthetic_stranger"));
}

#[test]
fn a_deleted_history_item_is_not_a_thread_message() {
  let mut item = thread_item("om_deleted", "1700000000000", "removed");
  item["deleted"] = json!(true);
  assert!(live_thread_message(&item).unwrap().is_none());

  let live =
    live_thread_message(&thread_item("om_live", "1700000000001", "kept")).unwrap().unwrap();
  assert_eq!(live.text, "kept");
}

#[test]
fn a_merged_forward_with_plain_text_content_is_a_thread_message_without_prose() {
  let mut item = thread_item("om_forward", "1700000000000", "");
  item["msg_type"] = json!("merge_forward");
  item["body"]["content"] = json!("Merged and Forwarded Message");

  let message = thread_message(&item).unwrap();

  assert_eq!(message.text, "Merged and Forwarded Message");
  assert_eq!(message.metadata.unwrap()[LANGUAGE_TEXT], "");
}
