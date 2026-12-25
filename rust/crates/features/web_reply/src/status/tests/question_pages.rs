//! The question-page tests: a status set that adds a decision item is refused while the decision items would link
//! three or more pages. The rule is in `decision_link`; these tests drive it through the status set and the unread
//! read.

use super::*;

/// The link of a synthetic waiting page of the session.
fn page(home: &Home, session_id: &str, name: &str) -> String {
  file_link(&session_artifact(home, session_id, &format!("waiting_{name}.html")))
}

fn question(text: &str, link: &str, context: &str) -> Value {
  json!({"text": text, "kind": "takeoff", "link": link, "context": context})
}

fn set_text(items: &[Value]) -> String {
  json!({"waiting": items}).to_string()
}

/// Seeds a stored list, as a session that piled up before the rule holds it.
async fn seed_list(home: &Home, session_id: &str, items: &[Value]) {
  let status =
    json!({"goal": null, "now": null, "waiting": items, "updated_at": UtcDateTime::now().to_str()});
  write_stored_status(home, session_id, status).await;
}

/// Records the cold reads that let `items` store: a first read, and the settle read of a kept item.
async fn record_reads(home: &Home, session_id: &str, items: &[Value]) {
  for item in items {
    record_ask(home, session_id, item, "continue is recommended.\nKIND: takeoff\nCODES: none")
      .await;
    record_item_check(
      &home.features,
      session_id,
      cold_read::SETTLE,
      item,
      "synthetic-haiku",
      "The record leaves the item open.",
    )
    .await
    .expect("the settle cold read records");
  }
}

#[tokio::test]
async fn a_third_question_page_is_refused_and_stores_nothing() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let links = ["a", "b", "c"].map(|name| page(&home, &sid, name));
  let stored_items =
    [question("Pick A", &links[0], "Open."), question("Pick B", &links[1], "Open.")];
  seed_list(&home, &sid, &stored_items).await;
  let before = stored(&home, &sid).await;
  let [first, second] = stored_items;
  let text = set_text(&[first, second, question("Pick C", &links[2], "Open.")]);

  let set = detail(set_status(&home.features, &sid, &text).await.expect_err("the set is refused"));
  let unread = detail(
    unread_waiting(&home.features, &sid, &text).await.expect_err("the unread read is refused"),
  );

  for refusal in [set, unread] {
    for (name, link) in ["Pick A", "Pick B", "Pick C"].iter().zip(&links) {
      assert!(refusal.contains(name) && refusal.contains(link), "{refusal}");
    }
  }
  assert_eq!(stored(&home, &sid).await, before);
  assert!(status_events(&home, &sid).is_empty());
}

#[tokio::test]
async fn one_page_a_read_item_and_an_action_link_add_no_question_page() {
  let home = Home::new();
  let one = page(&home, &home.manager("pages", None).await, "all");
  let other = page(&home, &home.manager("other", None).await, "other");
  let third = page(&home, &home.manager("third", None).await, "third");
  let merged: Vec<Value> = ["a", "b", "c"]
    .iter()
    .map(|id| question(&format!("Pick {id}"), &format!("{one}#{id}"), "Open."))
    .collect();
  let pair = [question("Pick A", &one, "Open."), question("Pick B", &other, "Open.")];
  let mut with_read = pair.to_vec();
  with_read.push(json!({"text": "Read it", "kind": "read", "link": third, "context": "New page."}));
  let mut with_sudo = pair.to_vec();
  with_sudo.push(question("Approve the command", "/host-auth#sudo:sr_a1b2c3d4e5f6", "Open."));

  for (name, items) in [("merged", merged), ("read", with_read), ("sudo", with_sudo)] {
    let sid = home.manager(name, None).await;
    let refusal = unread_waiting(&home.features, &sid, &set_text(&items)).await;
    assert!(refusal.is_ok(), "{name}: {refusal:?}");
  }
}

#[tokio::test]
async fn an_old_pile_can_still_be_reworded_and_dropped() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let items: Vec<Value> = ["a", "b", "c", "d"]
    .iter()
    .map(|id| question(&format!("Pick {id}"), &page(&home, &sid, id), "Open."))
    .collect();
  seed_list(&home, &sid, &items).await;
  let mut edited = items[..3].to_vec();
  edited[0]["context"] = json!("Still open, reworded.");
  record_reads(&home, &sid, &edited).await;

  let response = set_status(&home.features, &sid, &set_text(&edited))
    .await
    .expect("a set that adds no item stores");

  assert_eq!(response["waiting"].as_array().expect("the stored list").len(), 3);
}
