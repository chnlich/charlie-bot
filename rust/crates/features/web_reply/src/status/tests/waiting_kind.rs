//! The Waiting on you kind tests: a status set refuses an item whose declared kind is not user-only or is missing, and
//! an item whose cold read judges another kind than the declared one or a kind that is not user-only. An item whose
//! cold read names no kind is read again once, then refused. It stores each user-only item that its cold read judges
//! the same. The helpers they share are in the status tests module.

use super::*;
use crate::cold_read_record::{self, CheckRecord};

#[tokio::test]
async fn a_status_set_refuses_an_item_of_a_kind_that_is_not_user_only_and_names_the_user_only_kinds()
 {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let wording = json!({
    "text": "Pick the heading wording",
    "context": "Both headings read the same. Options: 'Ship panel' or 'Release panel'; 'Ship panel' is recommended.",
    "link": home.decision_link(),
    "kind": "wording_choice",
  });
  let text = json!({"waiting": [waiting_item(&home, "Deploy the release"), wording]}).to_string();

  let refusal =
    detail(set_status(&home.features, &sid, &text).await.expect_err("the set is refused"));

  assert!(refusal.contains("waiting.1") && refusal.contains("\"wording_choice\""), "{refusal}");
  assert!(!refusal.contains("waiting.0"), "{refusal}");
  for kind in ["takeoff", "user_action", "review", "read"] {
    assert!(refusal.contains(kind), "{refusal}");
  }
  assert_eq!(stored(&home, &sid).await, Value::Null);
  assert!(status_events(&home, &sid).is_empty());
}

#[tokio::test]
async fn a_status_set_refuses_an_open_cause_item_and_names_the_user_only_kinds() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let open_cause = json!({
    "text": "Pick the cause to pursue",
    "context": "The investigation stopped at two causes. Options: the cache or the parser; the cache is recommended.",
    "link": home.decision_link(),
    "kind": "open_cause",
  });
  let text = json!({"waiting": [open_cause]}).to_string();

  let refusal =
    detail(set_status(&home.features, &sid, &text).await.expect_err("the set is refused"));

  assert!(refusal.contains("waiting.0") && refusal.contains("\"open_cause\""), "{refusal}");
  for kind in ["takeoff", "user_action", "review", "read"] {
    assert!(refusal.contains(kind), "{refusal}");
  }
  assert_eq!(stored(&home, &sid).await, Value::Null);
  assert!(status_events(&home, &sid).is_empty());
}

#[tokio::test]
async fn a_stored_open_cause_item_still_loads_shows_and_takes_its_click() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let item = waiting_item(&home, "Pick a layout");
  record_ask(&home, &sid, &item, "The options are continue or stop.\nKIND: takeoff\nCODES: none")
    .await;
  set_status(&home.features, &sid, &json!({"waiting": [item]}).to_string())
    .await
    .expect("the takeoff item stores");
  let mut web_status = stored(&home, &sid).await;
  web_status["waiting"][0]["kind"] = json!("open_cause");
  write_stored_status(&home, &sid, web_status).await;

  let shown = read_status(&home.features, &sid)
    .await
    .expect("the status with a stored open_cause item reads");
  let shown_item = &shown["web_status"]["waiting"][0];
  assert_eq!(shown_item["kind"], json!("open_cause"));
  assert_eq!(shown_item["text"], json!("Pick a layout"));
  assert_eq!(shown_item["answered"], json!(false));
  let item_id = shown_item["item_id"].as_str().expect("the item has an id").to_string();
  let since = shown_item["since"].as_str().expect("the item has its since time").to_string();

  home.append(&sid, waiting_click(&sid, &item_id, &since)).await;

  assert_eq!(
    read_status(&home.features, &sid).await.unwrap()["web_status"]["waiting"][0]["answered"],
    json!(true)
  );
}

#[tokio::test]
async fn a_status_set_refuses_an_item_with_no_kind_and_says_it_has_none() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let no_kind = json!({
    "text": "Pick the heading wording",
    "context": "Both headings read the same. 'Ship panel' is recommended.",
    "link": home.decision_link(),
  });

  let refusal = detail(
    set_status(&home.features, &sid, &json!({"waiting": [no_kind]}).to_string())
      .await
      .expect_err("refused"),
  );

  assert!(refusal.contains("waiting.0") && refusal.contains("has no kind"), "{refusal}");
  assert_eq!(stored(&home, &sid).await, Value::Null);
}

#[tokio::test]
async fn a_takeoff_item_whose_cold_read_judges_a_reversible_wording_choice_is_refused() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let wording = json!({
    "text": "Pick the heading wording",
    "context": "Both headings read the same. Options: 'Ship panel' or 'Release panel'; 'Ship panel' is recommended.",
    "link": home.decision_link(),
    "kind": "takeoff",
  });
  let answer =
    "Both headings read the same, so the choice is a wording choice.\nKIND: other\nCODES: none";
  record_item_check(&home.features, &sid, cold_read::ASK, &wording, "synthetic-haiku", answer)
    .await
    .expect("the item's cold read records");

  let text = json!({"waiting": [wording]}).to_string();
  let refusal =
    detail(set_status(&home.features, &sid, &text).await.expect_err("the set is refused"));

  assert!(
    refusal.contains("waiting.0")
      && refusal.contains("\"takeoff\"")
      && refusal.contains("\"other\""),
    "{refusal}"
  );
  for kind in ["takeoff", "user_action", "review", "read"] {
    assert!(refusal.contains(kind), "{refusal}");
  }
  assert_eq!(stored(&home, &sid).await, Value::Null);
  assert!(status_events(&home, &sid).is_empty());
}

#[tokio::test]
async fn a_review_item_whose_cold_read_judges_another_user_only_kind_is_refused_and_names_both() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let review = json!({
    "text": "Review the panel",
    "context": "The panel demo is ready. Options are accept or change; accept is recommended.",
    "link": home.decision_link(),
    "kind": "review",
  });
  let answer = "The panel is ready for the user to check.\nKIND: user_action\nCODES: none";
  record_item_check(&home.features, &sid, cold_read::ASK, &review, "synthetic-haiku", answer)
    .await
    .expect("the item's cold read records");

  let text = json!({"waiting": [review]}).to_string();
  let refusal =
    detail(set_status(&home.features, &sid, &text).await.expect_err("the set is refused"));

  assert!(refusal.contains("\"review\"") && refusal.contains("\"user_action\""), "{refusal}");
  assert_eq!(stored(&home, &sid).await, Value::Null);
}

#[tokio::test]
async fn a_cold_read_that_names_no_single_kind_is_refused_and_records_nothing() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let before = home.events(&sid);
  let item = waiting_item(&home, "Deploy the release");

  for answer in [
    "Deploy is recommended.",
    "KIND: takeoff\nKIND: review\nCODES: none",
    "KIND: wording_choice\nCODES: none",
    "KIND: open_cause\nCODES: none",
  ] {
    let error =
      record_item_check(&home.features, &sid, cold_read::ASK, &item, "synthetic-haiku", answer)
        .await
        .expect_err("the answer names no single kind");

    assert!(detail(error).contains("KIND:"), "{answer:?}");
  }
  assert_eq!(home.events(&sid), before);
}

#[tokio::test]
async fn a_status_set_stores_a_user_action_item_a_take_off_item_and_a_review_item_with_their_kinds()
{
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let action = json!({
    "text": "Approve the credential rotation",
    "context": "The rotation waits for the user's approval. Approve it to continue.",
    "link": home.decision_link(),
    "kind": "user_action",
  });
  let takeoff = json!({
    "text": "Deploy the release",
    "context": "The deploy is a high-consequence step. Options are deploy now or wait; wait is recommended.",
    "link": home.decision_link(),
    "kind": "takeoff",
  });
  let review = json!({
    "text": "Review the panel",
    "context": "The panel demo is ready. Options are accept or change; accept is recommended.",
    "link": home.decision_link(),
    "kind": "review",
  });
  for (item, kind) in [(&action, "user_action"), (&takeoff, "takeoff"), (&review, "review")] {
    let answer = format!("The item waits for the user.\nKIND: {kind}\nCODES: none");
    record_item_check(&home.features, &sid, cold_read::ASK, item, "synthetic-haiku", &answer)
      .await
      .expect("the item's cold read records");
  }

  set_status(&home.features, &sid, &json!({"waiting": [action, takeoff, review]}).to_string())
    .await
    .expect("the user-only items store");

  let kinds: Vec<Value> = stored(&home, &sid).await["waiting"]
    .as_array()
    .expect("a stored waiting list")
    .iter()
    .map(|item| item["kind"].clone())
    .collect();
  assert_eq!(kinds, [json!("user_action"), json!("takeoff"), json!("review")]);
}

#[tokio::test]
async fn a_chinese_takeoff_item_whose_cold_read_numbers_its_kind_line_stores_with_its_kind() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let item = json!({
    "text": "批准把当前版本上线到生产服务器",
    "context": "上线会替换正在运行的服务进程，服务中断约两分钟。选项：立即上线，或等待周六维护窗口；推荐立即上线。",
    "link": home.decision_link(),
    "kind": "takeoff",
  });
  let answer = "8. NOT STATED: 回滚方案未写明。\n9. KIND: takeoff\nCODES: none";
  record_item_check(&home.features, &sid, cold_read::ASK, &item, "synthetic-haiku", answer)
    .await
    .expect("the item's cold read records");

  set_status(&home.features, &sid, &json!({"waiting": [item]}).to_string())
    .await
    .expect("the takeoff item stores");

  assert_eq!(stored(&home, &sid).await["waiting"][0]["kind"], json!("takeoff"));
}

#[tokio::test]
async fn an_ask_read_without_a_kind_line_is_read_again_and_then_refused() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let item = waiting_item(&home, "Deploy the release");
  let digest = item_sha256(&parse_item(&item).expect("the item parses")).expect("the item digests");
  let link = item["link"].as_str().map(str::to_string);
  let text = json!({"waiting": [item]}).to_string();

  legacy_ask_read(&home, &sid, &digest, link.as_deref(), "Deploy is recommended.\nCODES: none")
    .await;
  let first =
    detail(set_status(&home.features, &sid, &text).await.expect_err("the first set is refused"));
  assert!(first.contains("needs a cold read"), "{first}");
  assert_eq!(stored(&home, &sid).await, Value::Null);

  legacy_ask_read(
    &home,
    &sid,
    &digest,
    link.as_deref(),
    "Deploy is still recommended.\nCODES: none",
  )
  .await;
  let second =
    detail(set_status(&home.features, &sid, &text).await.expect_err("the second set is refused"));
  assert!(second.contains("waiting.0") && second.contains("named no kind"), "{second}");
  assert_eq!(stored(&home, &sid).await, Value::Null);
  assert!(status_events(&home, &sid).is_empty());
}

/// A `read` item links the page or document the session handed the user: a file-server page of any genre, a Feishu or
/// Lark document, or a Google document. It skips the decision judgements, so a set whose only new item is `read`
/// stores it with no cold read.
#[tokio::test]
async fn a_status_set_stores_read_items_for_the_pages_the_session_handed_over() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  // An explain page: a file-server page of a genre the decision rule does not know.
  let page = home.root().join("artifacts/explain_hand_over.html");
  std::fs::create_dir_all(page.parent().expect("the page has a directory")).expect("the directory");
  std::fs::write(&page, "<html></html>").expect("the page writes");
  let file_link = format!(
    "https://synthetic.invalid{}{}",
    charliebot_compat::file_urls::FILE_SERVER_MOUNT,
    page.display()
  );
  let read_item = |text: &str, link: &str| {
    json!({"text": text, "context": "The page explains the change. Done settles the item.",
      "link": link, "kind": "read"})
  };
  let items = [
    read_item("Read the hand-over page", &file_link),
    read_item("Read the Feishu doc", "https://team.feishu.cn/docx/AbC123"),
    read_item("Read the Lark doc", "https://team.larksuite.com/wiki/AbC123"),
    read_item("Read the Google doc", "https://docs.google.com/document/d/AbC123/edit"),
  ];

  set_status(&home.features, &sid, &json!({"waiting": items}).to_string())
    .await
    .expect("the read items store");

  let kinds: Vec<Value> = stored(&home, &sid).await["waiting"]
    .as_array()
    .expect("a stored waiting list")
    .iter()
    .map(|item| item["kind"].clone())
    .collect();
  assert_eq!(kinds, [json!("read"), json!("read"), json!("read"), json!("read")]);
}

/// A `read` item with no link, or a link that names no page or document the hand-over rule recognizes, is refused.
#[tokio::test]
async fn a_status_set_refuses_a_read_item_with_no_link_or_no_page_link() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let read_item = |text: &str, link: Option<&str>| {
    let mut item = json!({"text": text, "context": "The page explains the change. Done settles the item.",
      "kind": "read"});
    if let Some(link) = link {
      item["link"] = json!(link);
    }
    item
  };
  for item in [
    read_item("Read the page", None),
    read_item("Read the pull request", Some("https://github.com/o/r/pull/1")),
    read_item("Read the site", Some("https://example.com/page")),
  ] {
    let refusal = detail(
      set_status(&home.features, &sid, &json!({"waiting": [item]}).to_string())
        .await
        .expect_err("the set is refused"),
    );
    assert!(refusal.contains("waiting.0"), "{refusal}");
    assert_eq!(stored(&home, &sid).await, Value::Null);
  }
  assert!(status_events(&home, &sid).is_empty());
}

/// Writes an ask read of the item `digest` the way a record from before the KIND check did: with no `KIND:` line.
async fn legacy_ask_read(
  home: &Home,
  session_id: &str,
  digest: &str,
  link: Option<&str>,
  answer: &str,
) {
  let read = CheckRecord {
    name: cold_read::ASK,
    backend: "synthetic-haiku",
    answer: Some(answer),
    digest_field: ITEM_SHA256,
    digest,
    findings: None,
    passed: None,
    run: None,
    link,
    target: None,
  };
  cold_read_record::record(&home.features, session_id, read)
    .await
    .expect("the legacy read records");
}
