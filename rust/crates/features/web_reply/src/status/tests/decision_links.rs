//! The decision-link tests: a status set stores a Waiting on you item only when its link is a decision page or one of
//! the action links that stay as they are. A set that names any other link is refused before any cold read, and it
//! stores nothing. The rule is in `decision_link`; these tests drive it through the status set and the unread read.

use super::*;

/// A waiting item that links `link`, with the context and kind that pass the other gates of a status set.
fn linked_item(text: &str, link: &str) -> Value {
  json!({
    "text": text,
    "kind": "takeoff",
    "link": link,
    "context": "The decision is active now. Options are continue or stop; continue is recommended.",
  })
}

#[tokio::test]
async fn a_status_set_refuses_a_pull_request_or_a_session_link_and_stores_nothing() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let text = json!({"waiting": [
    linked_item("Set the View line rule", "https://github.com/example/project/pull/1"),
    linked_item("Approve the copy deletion", "/?session=0c9f3a2e-5d1b-5e7a-9a3c-000000000001"),
  ]})
  .to_string();

  let refusal =
    detail(set_status(&home.features, &sid, &text).await.expect_err("the set is refused"));
  let unread = detail(
    unread_waiting(&home.features, &sid, &text).await.expect_err("the unread read is refused"),
  );

  for refusal in [&refusal, &unread] {
    assert!(refusal.contains("waiting.0") && refusal.contains("waiting.1"), "{refusal}");
    assert!(
      refusal.contains("artifacts/waiting_<slug>.html"),
      "the refusal names the page to add: {refusal}"
    );
  }
  assert_eq!(stored(&home, &sid).await, Value::Null);
  assert!(status_events(&home, &sid).is_empty());
}

#[tokio::test]
async fn a_status_set_stores_items_that_link_a_decision_page_of_each_genre() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let mut items = Vec::new();
  for name in [
    "waiting_release.html",
    "plan_01_v1.html",
    "understanding_panel_v1.html",
    "debug_cache_v1.html",
    "sitrep_wave_v1.html",
  ] {
    let page = session_artifact(&home, &sid, name);
    let item = linked_item(&format!("Decide with {name}"), &file_link(&page));
    record_ask(&home, &sid, &item, "The page holds the decision.\nKIND: takeoff\nCODES: none")
      .await;
    items.push(item);
  }

  let response = set_status(&home.features, &sid, &json!({"waiting": items}).to_string())
    .await
    .expect("the decision pages store");

  assert_eq!(response["waiting"].as_array().expect("the stored list").len(), 5);
}

#[tokio::test]
async fn a_status_set_and_the_unread_read_refuse_a_draft_card_link_and_store_nothing() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let text = json!({"waiting": [
    linked_item("Send the drafted reply", &format!("/?session={sid}#draft-d1")),
  ]})
  .to_string();

  let set = set_status(&home.features, &sid, &text).await.expect_err("the set is refused");
  let unread = unread_waiting(&home.features, &sid, &text).await.expect_err("the read is refused");

  for error in [&set, &unread] {
    let WebReplyError::Refused { status, detail: refusal } = error else {
      panic!("expected a refusal, got {error:?}");
    };
    assert_eq!(*status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
      refusal.contains("waiting.0") && refusal.contains("Send the drafted reply"),
      "{refusal}"
    );
    assert!(refusal.contains("full message"), "{refusal}");
    assert!(refusal.contains("copy button"), "{refusal}");
    assert!(refusal.contains("link to the draft card"), "{refusal}");
  }
  assert_eq!(stored(&home, &sid).await, Value::Null);
  assert!(status_events(&home, &sid).is_empty());
}

#[tokio::test]
async fn a_diff_link_is_refused_and_names_the_delivery_sitrep_page() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let text = json!({"waiting": [linked_item(
    "Review the patch",
    "/diff?repo=~/workspace/project&base=abc~1&head=abc",
  )]})
  .to_string();

  let refusal =
    detail(set_status(&home.features, &sid, &text).await.expect_err("the set is refused"));

  assert!(refusal.contains("waiting.0") && refusal.contains("sitrep page"), "{refusal}");
  assert_eq!(stored(&home, &sid).await, Value::Null);
  assert!(status_events(&home, &sid).is_empty());
}

#[tokio::test]
async fn an_explain_page_an_unnamed_page_and_an_item_with_no_link_are_refused_together() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let explain = session_artifact(&home, &sid, "explain_cache_v1.html");
  let plain = session_artifact(&home, &sid, "notes.html");
  let no_link = json!({
    "text": "Decide later",
    "kind": "takeoff",
    "link": null,
    "context": "The decision is active now. Options are continue or stop; continue is recommended.",
  });
  let text = json!({"waiting": [
    linked_item("Read the explanation", &file_link(&explain)),
    linked_item("Read the notes", &file_link(&plain)),
    no_link,
  ]})
  .to_string();

  let refusal =
    detail(set_status(&home.features, &sid, &text).await.expect_err("the set is refused"));

  assert!(
    refusal.contains("waiting.0") && refusal.contains("a page of genre explain"),
    "{refusal}"
  );
  assert!(refusal.contains("waiting.1") && refusal.contains("notes.html"), "{refusal}");
  assert!(refusal.contains("waiting.2") && refusal.contains("has no link"), "{refusal}");
  assert_eq!(stored(&home, &sid).await, Value::Null);
}
