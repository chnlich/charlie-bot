//! The Waiting on you item-id tests: the id a click names, the answered marks that follow it, the sidebar flag, the
//! refusal of a repeated item and the legacy item answer. The helpers they share are in the status tests module.

use super::*;

#[tokio::test]
async fn status_read_adds_item_ids_and_answers_for_own_and_descendant_items() {
  let home = Home::status_only();
  let (root, child) = ("root", "child");
  home.seed_manager(root, None);
  home.seed_manager(child, Some(root));
  write_stored_status(
    &home,
    root,
    json!({
      "goal": "Ship the panel",
      "now": "Reviewing",
      "waiting": [
        {
          "text": "Decide the layout",
          "context": "The decision is active now.",
          "link": home.decision_link(),
          "since": "2026-11-06T16:50:57.752710Z",
          "since_exact": true,
        },
        {
          "text": "Confirm the layout",
          "context": "The decision is active now.",
          "link": home.decision_link(),
          "since": "2026-11-06T16:51:57.752710Z",
          "since_exact": true,
        },
      ],
      "updated_at": "2026-11-06T17:00:00Z",
    }),
  )
  .await;
  write_stored_status(
    &home,
    child,
    json!({
      "goal": null,
      "now": null,
      "waiting": [{
        "text": "Review the child result",
        "context": "The result is ready.",
        "link": home.decision_link(),
        "since": "2026-11-06T16:52:57.752710Z",
        "since_exact": true,
      }],
      "updated_at": "2026-11-06T17:01:00Z",
    }),
  )
  .await;

  let before = read_status(&home.features, root).await.expect("the status reads");
  let own_id = before["web_status"]["waiting"][1]["item_id"].as_str().unwrap().to_string();
  let own_since = before["web_status"]["waiting"][1]["since"].as_str().unwrap().to_string();
  let child_id = before["descendants"][0]["waiting"][0]["item_id"].as_str().unwrap().to_string();
  let child_since = before["descendants"][0]["waiting"][0]["since"].as_str().unwrap().to_string();
  assert_eq!(own_id.len(), 16);
  assert!(own_id.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()));
  assert_eq!(before["web_status"]["waiting"][0]["answered"], json!(false));

  home.append(root, waiting_click(root, &own_id, &own_since)).await;
  home.append(child, waiting_click(child, &child_id, &child_since)).await;
  let after = read_status(&home.features, root).await.expect("the status reads after the clicks");

  assert_eq!(after["web_status"]["waiting"][1]["item_id"], json!(own_id));
  assert_eq!(
    after["web_status"]["waiting"]
      .as_array()
      .unwrap()
      .iter()
      .map(|item| item["answered"].as_bool().unwrap())
      .collect::<Vec<_>>(),
    [false, true],
    "the click marks only the item whose id it names"
  );
  assert_eq!(after["descendants"][0]["waiting"][0]["item_id"], json!(child_id));
  assert_eq!(after["descendants"][0]["waiting"][0]["answered"], json!(true));
}

#[tokio::test]
async fn answered_survives_now_and_confirm_and_clears_when_the_item_itself_changes() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let original = waiting_item(&home, "Pick a layout");
  check_waiting_item(&home, &sid, "Pick a layout").await;
  set_status(&home.features, &sid, &json!({"waiting": [original]}).to_string())
    .await
    .expect("the first set stores");
  let initial = read_status(&home.features, &sid).await.expect("the status reads");
  let item_id = initial["web_status"]["waiting"][0]["item_id"].as_str().unwrap().to_string();
  let since = initial["web_status"]["waiting"][0]["since"].as_str().unwrap().to_string();
  home.append(&sid, waiting_click(&sid, &item_id, &since)).await;
  assert_eq!(
    read_status(&home.features, &sid).await.unwrap()["web_status"]["waiting"][0]["answered"],
    json!(true)
  );

  set_status(&home.features, &sid, VALID_SET).await.expect("the Now-only set stores");
  let after_now = read_status(&home.features, &sid).await.expect("the status reads after Now");
  assert_eq!(after_now["web_status"]["waiting"][0]["item_id"], json!(item_id));
  assert_eq!(after_now["web_status"]["waiting"][0]["answered"], json!(true));

  confirm_status(&home.features, &sid).await.expect("the status confirms");
  assert_eq!(
    read_status(&home.features, &sid).await.unwrap()["web_status"]["waiting"][0]["answered"],
    json!(true),
    "confirm leaves clicked facts available"
  );

  let changed = json!({
    "text": "Pick a layout",
    "context": "The user has not reviewed the revised layout yet.",
    "link": home.decision_link(),
    "kind": "takeoff",
  });
  record_item_check(
    &home.features,
    &sid,
    cold_read::ASK,
    &changed,
    "synthetic-haiku",
    "The revised layout is ready.\nKIND: takeoff\nCODES: none",
  )
  .await
  .expect("the changed item cold read records");
  set_status(&home.features, &sid, &json!({"waiting": [changed]}).to_string())
    .await
    .expect("the context edit stores");
  let after_edit =
    read_status(&home.features, &sid).await.expect("the status reads after the edit");
  let changed_id = after_edit["web_status"]["waiting"][0]["item_id"].as_str().unwrap().to_string();
  let changed_since = after_edit["web_status"]["waiting"][0]["since"].as_str().unwrap().to_string();
  assert_ne!(changed_id, item_id, "the item's own context changed, so its id changed");
  assert_eq!(
    after_edit["web_status"]["waiting"][0]["answered"],
    json!(false),
    "the edit clears the mark (T1663)"
  );

  home.append(&sid, waiting_click(&sid, &item_id, &since)).await;
  assert_eq!(
    read_status(&home.features, &sid).await.unwrap()["web_status"]["waiting"][0]["answered"],
    json!(false),
    "a click on the id the item no longer has does not mark the current item"
  );
  home.append(&sid, waiting_click(&sid, &changed_id, &changed_since)).await;
  assert_eq!(
    read_status(&home.features, &sid).await.unwrap()["web_status"]["waiting"][0]["answered"],
    json!(true)
  );
}

/// The first Waiting on you item of the session's own status read.
async fn own_item(home: &Home, session_id: &str) -> Value {
  read_status(&home.features, session_id).await.expect("the status reads")["web_status"]["waiting"]
    [0]
    .clone()
}

#[tokio::test]
async fn a_click_with_another_button_marks_its_item_sent_and_leaves_it_open() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  check_waiting_item(&home, &sid, "Pick a layout").await;
  set_status(
    &home.features,
    &sid,
    &json!({"waiting": [waiting_item(&home, "Pick a layout")]}).to_string(),
  )
  .await
  .expect("the set stores");
  let initial = own_item(&home, &sid).await;
  let item_id = initial["item_id"].as_str().unwrap().to_string();
  let since = initial["since"].as_str().unwrap().to_string();
  let flag = || {
    WebReplySidebar
      .row_flags(&home.features.store, &sid)
      .into_iter()
      .find(|(name, _)| *name == HAS_WAITING_ITEMS)
  };

  home.append(&sid, waiting_click_as(&sid, &item_id, &since, "Rewrite")).await;
  let rewritten = own_item(&home, &sid).await;
  assert_eq!(rewritten["answered"], json!(false));
  assert_eq!(rewritten["sent"]["label"], json!("Rewrite"));
  assert!(rewritten["sent"]["at"].is_string(), "the sent mark carries the click's time");
  assert_eq!(
    flag(),
    Some((HAS_WAITING_ITEMS, true)),
    "a click with another button keeps the sidebar mark"
  );

  home.append(&sid, waiting_click_as(&sid, &item_id, &since, "Explain")).await;
  assert_eq!(
    own_item(&home, &sid).await["sent"]["label"],
    json!("Explain"),
    "the latest other click replaces it"
  );

  confirm_status(&home.features, &sid).await.expect("the status confirms");
  let confirmed = own_item(&home, &sid).await;
  assert_eq!(confirmed["item_id"], json!(item_id), "a confirmation keeps the item id");
  assert_eq!(
    confirmed["since"],
    json!(since),
    "a confirmation keeps the since time that the click line names"
  );
  assert_eq!(confirmed["sent"]["label"], json!("Explain"), "a confirmation keeps the sent mark");

  let changed = json!({
    "text": "Pick a layout",
    "context": "The user has not reviewed the revised layout yet.",
    "link": home.decision_link(),
    "kind": "takeoff",
  });
  record_item_check(
    &home.features,
    &sid,
    cold_read::ASK,
    &changed,
    "synthetic-haiku",
    "The revised layout is ready.\nKIND: takeoff\nCODES: none",
  )
  .await
  .expect("the changed item cold read records");
  set_status(&home.features, &sid, &json!({"waiting": [changed]}).to_string())
    .await
    .expect("the context edit stores");
  let after_edit = own_item(&home, &sid).await;
  let changed_id = after_edit["item_id"].as_str().unwrap().to_string();
  let changed_since = after_edit["since"].as_str().unwrap().to_string();
  assert_ne!(changed_id, item_id);
  assert!(after_edit.get("sent").is_none(), "an edit to the item clears its sent mark");

  home.append(&sid, waiting_click_as(&sid, &changed_id, &changed_since, "Done")).await;
  home.append(&sid, waiting_click_as(&sid, &changed_id, &changed_since, "Rewrite")).await;
  let done = own_item(&home, &sid).await;
  assert_eq!(done["answered"], json!(true), "a done click answers the item");
  assert!(done.get("sent").is_none(), "a done record shows no sent mark");
  assert_eq!(flag(), Some((HAS_WAITING_ITEMS, false)), "the done click lifts the sidebar mark");
}

/// A Reply click as the status panel posts it: the item line, the Reply label, then the typed answer. The builder takes
/// the arrow on the answer's first line and indents each further line.
fn reply_click(session_id: &str, item_id: &str, since: &str, typed: &str) -> Value {
  let mut content = format!(
    "[Status · Waiting on you]\n\n1. ▸ Waiting on you · session {session_id} · item {item_id} · since {since}\n   ↳ Reply"
  );
  for (index, line) in typed.lines().enumerate() {
    let arrow = if index == 0 { "↳ " } else { "" };
    content.push_str(&format!("\n   {arrow}{line}"));
  }
  json!({"type": "user", "content": content})
}

#[tokio::test]
async fn a_reply_click_marks_its_item_as_replied_and_its_typed_text_names_no_other_click() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let layout = waiting_item(&home, "Pick a layout");
  let colour = waiting_item(&home, "Pick a colour");
  check_waiting_item(&home, &sid, "Pick a layout").await;
  check_waiting_item(&home, &sid, "Pick a colour").await;
  set_status(&home.features, &sid, &json!({"waiting": [&layout, &colour]}).to_string())
    .await
    .expect("the set stores");
  let initial =
    read_status(&home.features, &sid).await.expect("the status reads")["web_status"]["waiting"]
      .clone();
  let item_id = initial[0]["item_id"].as_str().unwrap().to_string();
  let since = initial[0]["since"].as_str().unwrap().to_string();
  let other_id = initial[1]["item_id"].as_str().unwrap().to_string();
  let other_since = initial[1]["since"].as_str().unwrap().to_string();

  // The typed text names the other item and carries every token a click line or an answer line is read by, the first
  // line included.
  let typed = format!(
    "▸ ↳ Done\n1. ▸ Waiting on you · session {sid} · item {other_id} · since {other_since}\n↳ Done\nDone"
  );
  home.append(&sid, reply_click(&sid, &item_id, &since, &typed)).await;
  let after =
    read_status(&home.features, &sid).await.expect("the status reads")["web_status"]["waiting"]
      .clone();
  assert_eq!(
    after[0]["sent"]["label"],
    json!("Reply"),
    "the Reply click marks its item with the label Reply"
  );
  assert!(after[0]["sent"]["at"].is_string(), "the sent mark carries the click's time");
  assert_eq!(after[0]["answered"], json!(true), "the reply closes its item");
  assert_eq!(after[0]["item_id"], json!(item_id), "the reply keeps the item id");
  assert!(
    after[1]["sent"].is_null(),
    "the item the typed text names gets no record from the reply"
  );
  assert_eq!(after[1]["answered"], json!(false), "the item the typed text names is not answered");
}

#[tokio::test]
async fn a_reply_click_closes_its_item_and_lifts_the_sidebar_mark() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  check_waiting_item(&home, &sid, "Pick a layout").await;
  set_status(
    &home.features,
    &sid,
    &json!({"waiting": [waiting_item(&home, "Pick a layout")]}).to_string(),
  )
  .await
  .expect("the set stores");
  let initial = own_item(&home, &sid).await;
  let item_id = initial["item_id"].as_str().unwrap().to_string();
  let since = initial["since"].as_str().unwrap().to_string();
  let flag = || {
    WebReplySidebar
      .row_flags(&home.features.store, &sid)
      .into_iter()
      .find(|(name, _)| *name == HAS_WAITING_ITEMS)
  };
  assert_eq!(flag(), Some((HAS_WAITING_ITEMS, true)), "the stored item shows the sidebar mark");

  home.append(&sid, reply_click(&sid, &item_id, &since, "Yes, take it")).await;
  let replied = own_item(&home, &sid).await;
  assert_eq!(
    replied["answered"],
    json!(true),
    "a reply click closes its item as a done click does"
  );
  assert_eq!(replied["sent"]["label"], json!("Reply"), "the closed item keeps the Reply mark");
  assert!(replied["sent"]["at"].is_string(), "the Reply mark carries the click's time");
  assert_eq!(flag(), Some((HAS_WAITING_ITEMS, false)), "the reply click lifts the sidebar mark");
}

#[tokio::test]
async fn a_reply_click_keeps_its_item_closed_under_a_later_explain_or_rewrite_until_an_edit_reopens_it()
 {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  check_waiting_item(&home, &sid, "Pick a layout").await;
  set_status(
    &home.features,
    &sid,
    &json!({"waiting": [waiting_item(&home, "Pick a layout")]}).to_string(),
  )
  .await
  .expect("the set stores");
  let initial = own_item(&home, &sid).await;
  let item_id = initial["item_id"].as_str().unwrap().to_string();
  let since = initial["since"].as_str().unwrap().to_string();
  let flag = || {
    WebReplySidebar
      .row_flags(&home.features.store, &sid)
      .into_iter()
      .find(|(name, _)| *name == HAS_WAITING_ITEMS)
  };

  home.append(&sid, waiting_click_as(&sid, &item_id, &since, "Explain")).await;
  let explained = own_item(&home, &sid).await;
  assert_eq!(explained["answered"], json!(false), "an Explain click closes nothing");
  assert_eq!(explained["sent"]["label"], json!("Explain"));

  let mut first_reply = reply_click(&sid, &item_id, &since, "Yes, take it");
  first_reply["timestamp"] = json!("2026-11-06T17:10:00Z");
  home.append(&sid, first_reply).await;
  let replied = own_item(&home, &sid).await;
  assert_eq!(replied["answered"], json!(true));
  assert_eq!(replied["sent"]["label"], json!("Reply"));
  assert_eq!(flag(), Some((HAS_WAITING_ITEMS, false)));

  home.append(&sid, waiting_click_as(&sid, &item_id, &since, "Explain")).await;
  home.append(&sid, waiting_click_as(&sid, &item_id, &since, "Rewrite")).await;
  let later = own_item(&home, &sid).await;
  assert_eq!(
    later["answered"],
    json!(true),
    "a later Explain or Rewrite leaves the replied item closed"
  );
  assert_eq!(
    later["sent"]["label"],
    json!("Reply"),
    "the Reply record keeps its mark under those clicks"
  );
  assert_eq!(flag(), Some((HAS_WAITING_ITEMS, false)));

  let mut second_reply = reply_click(&sid, &item_id, &since, "Still yes");
  second_reply["timestamp"] = json!("2026-11-06T17:20:00Z");
  home.append(&sid, second_reply).await;
  let again = own_item(&home, &sid).await;
  assert_eq!(again["answered"], json!(true));
  assert_ne!(again["sent"]["at"], replied["sent"]["at"], "a later Reply updates the mark's time");

  // A changed context gives the item a new id, which no click names: the session's store stores the item open again.
  let changed = json!({
    "text": "Pick a layout",
    "context": "The user has not reviewed the revised layout yet.",
    "link": home.decision_link(),
    "kind": "takeoff",
  });
  record_item_check(
    &home.features,
    &sid,
    cold_read::ASK,
    &changed,
    "synthetic-haiku",
    "The revised layout is ready.\nKIND: takeoff\nCODES: none",
  )
  .await
  .expect("the changed item cold read records");
  set_status(&home.features, &sid, &json!({"waiting": [changed]}).to_string())
    .await
    .expect("the context edit stores");
  let reopened = own_item(&home, &sid).await;
  assert_ne!(reopened["item_id"], json!(item_id), "the edit gives the item a new id");
  assert_eq!(reopened["answered"], json!(false), "the edited item is open");
  assert!(reopened.get("sent").is_none(), "the edited item shows no sent mark");
  assert_eq!(flag(), Some((HAS_WAITING_ITEMS, true)), "the reopened item raises the sidebar mark");
}

#[tokio::test]
async fn a_done_record_stays_final_under_a_later_reply_click() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  check_waiting_item(&home, &sid, "Pick a layout").await;
  set_status(
    &home.features,
    &sid,
    &json!({"waiting": [waiting_item(&home, "Pick a layout")]}).to_string(),
  )
  .await
  .expect("the set stores");
  let initial = own_item(&home, &sid).await;
  let item_id = initial["item_id"].as_str().unwrap().to_string();
  let since = initial["since"].as_str().unwrap().to_string();

  home.append(&sid, waiting_click(&sid, &item_id, &since)).await;
  home.append(&sid, reply_click(&sid, &item_id, &since, "Too late")).await;
  let after = own_item(&home, &sid).await;
  assert_eq!(after["answered"], json!(true), "the done record still answers the item");
  assert!(
    after.get("sent").is_none(),
    "a done record shows no sent mark, and a later Reply adds none"
  );
}

/// A parent status read uses exact archived lifecycle and click facts for an open descendant without reopening its
/// archive. The descendant's newest lifecycle event is itself archived.
#[tokio::test]
async fn parent_status_reads_archived_descendant_state_and_clicks_without_archive_walks() {
  let home = Home::status_only();
  let root = home.manager("root", None).await;
  let child = home.child(&root, "child").await;
  home.append(&child, json!({"type": "task_reopened"})).await;
  write_stored_status(
    &home,
    &child,
    json!({
      "goal": null,
      "now": null,
      "waiting": [{
        "text": "Pick a layout",
        "context": "The choice is active now.",
        "link": home.decision_link(),
        "since": "2026-11-06T16:50:57.752710Z",
        "since_exact": true,
      }],
      "updated_at": "2026-11-06T17:00:00Z",
    }),
  )
  .await;

  let before_click =
    read_status(&home.features, &root).await.expect("the first parent status reads");
  let item = &before_click["descendants"][0]["waiting"][0];
  let item_id = item["item_id"].as_str().unwrap();
  let since = item["since"].as_str().unwrap();
  home.append(&child, waiting_click(&child, item_id, since)).await;
  let before_archive = read_status(&home.features, &root).await.expect("the clicked status reads");
  assert_eq!(before_archive["descendants"][0]["waiting"][0]["answered"], json!(true));

  let far_future = UtcDateTime::parse("2100-01-01T00:00:00Z").unwrap();
  let archive = home
    .features
    .store
    .archive_events_before(&child, far_future)
    .await
    .unwrap()
    .expect("the child's events archive");
  let archived_events = std::fs::read_to_string(archive).expect("the archive reads");
  assert!(archived_events.contains("task_reopened"), "the newest lifecycle event is archived");

  let store = &home.features.store;
  let folds = store.history_work().full_folds;
  let archive_walks = store.history_fact_walk_archive_count();
  let after_archive =
    read_status(&home.features, &root).await.expect("the parent status reads archived facts");

  assert_eq!(after_archive["descendants"][0]["session_id"], json!(child));
  assert_eq!(after_archive["descendants"][0]["waiting"][0]["answered"], json!(true));
  assert_eq!(store.history_work().full_folds, folds, "the status reuses the exact facts");
  assert_eq!(
    store.history_fact_walk_archive_count(),
    archive_walks,
    "the status opens no archive walk"
  );
}

#[tokio::test]
async fn the_sidebar_waiting_flag_counts_only_items_that_no_click_answered() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  for text in ["Approve the deploy", "Pick a layout"] {
    check_waiting_item(&home, &sid, text).await;
  }
  set_status(
    &home.features,
    &sid,
    &json!({"waiting": [waiting_item(&home, "Approve the deploy"), waiting_item(&home, "Pick a layout")]}).to_string(),
  )
  .await
  .expect("the set stores");
  let reading = read_status(&home.features, &sid).await.expect("the status reads");
  let ids: Vec<String> = reading["web_status"]["waiting"]
    .as_array()
    .unwrap()
    .iter()
    .map(|item| item["item_id"].as_str().unwrap().to_string())
    .collect();
  let since: Vec<String> = reading["web_status"]["waiting"]
    .as_array()
    .unwrap()
    .iter()
    .map(|item| item["since"].as_str().unwrap().to_string())
    .collect();
  let flag = || {
    WebReplySidebar
      .row_flags(&home.features.store, &sid)
      .into_iter()
      .find(|(name, _)| *name == HAS_WAITING_ITEMS)
  };
  assert_eq!(flag(), Some((HAS_WAITING_ITEMS, true)), "two unmarked items show the mark");

  home.append(&sid, waiting_click(&sid, &ids[0], &since[0])).await;
  assert_eq!(flag(), Some((HAS_WAITING_ITEMS, true)), "one unmarked item keeps the mark");

  home.append(&sid, waiting_click(&sid, &ids[1], &since[1])).await;
  assert_eq!(flag(), Some((HAS_WAITING_ITEMS, false)), "every item answered lifts the mark");

  let rewritten = json!({
    "text": "Approve the deploy now",
    "context": "The decision is active now. Options are deploy or wait; deploy is recommended.",
    "link": home.decision_link(),
    "kind": "takeoff",
  });
  record_item_check(
    &home.features,
    &sid,
    cold_read::ASK,
    &rewritten,
    "synthetic-haiku",
    "Deploy now.\nKIND: takeoff\nCODES: none",
  )
  .await
  .expect("the rewritten item cold read records");
  check_kept_item(&home, &sid, "Pick a layout").await;
  set_status(
    &home.features,
    &sid,
    &json!({"waiting": [rewritten, waiting_item(&home, "Pick a layout")]}).to_string(),
  )
  .await
  .expect("the rewritten list stores");
  let after = read_status(&home.features, &sid).await.expect("the status reads after the rewrite");
  assert_eq!(
    after["web_status"]["waiting"][1]["answered"],
    json!(true),
    "a sibling's rewrite leaves this item marked"
  );
  assert_eq!(
    flag(),
    Some((HAS_WAITING_ITEMS, true)),
    "the rewritten item is unanswered, so the mark returns"
  );
}

#[tokio::test]
async fn a_clicked_item_keeps_its_mark_through_sibling_edits_and_starts_unchecked_when_re_added() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  check_waiting_item(&home, &sid, "Approve the deploy").await;
  set_status(
    &home.features,
    &sid,
    &json!({"waiting": [waiting_item(&home, "Approve the deploy")]}).to_string(),
  )
  .await
  .expect("the first item stores");
  let first = read_status(&home.features, &sid).await.expect("the status reads");
  let deploy_id = first["web_status"]["waiting"][0]["item_id"].as_str().unwrap().to_string();
  let deploy_since = first["web_status"]["waiting"][0]["since"].as_str().unwrap().to_string();
  home.append(&sid, waiting_click(&sid, &deploy_id, &deploy_since)).await;

  check_waiting_item(&home, &sid, "Pick a layout").await;
  check_kept_item(&home, &sid, "Approve the deploy").await;
  set_status(
    &home.features,
    &sid,
    &json!({"waiting": [waiting_item(&home, "Approve the deploy"), waiting_item(&home, "Pick a layout")]}).to_string(),
  )
  .await
  .expect("the sibling is added");
  let added = read_status(&home.features, &sid).await.expect("the status reads after the add");
  assert_eq!(
    added["web_status"]["waiting"][0]["answered"],
    json!(true),
    "adding a sibling keeps the mark"
  );

  check_waiting_item(&home, &sid, "Pick a layout soon").await;
  check_kept_item(&home, &sid, "Approve the deploy").await;
  set_status(
    &home.features,
    &sid,
    &json!({"waiting": [waiting_item(&home, "Approve the deploy"), waiting_item(&home, "Pick a layout soon")]})
      .to_string(),
  )
  .await
  .expect("the sibling is edited");
  let edited =
    read_status(&home.features, &sid).await.expect("the status reads after the sibling edit");
  assert_eq!(
    edited["web_status"]["waiting"][0]["answered"],
    json!(true),
    "editing a sibling keeps the mark"
  );

  check_kept_item(&home, &sid, "Pick a layout soon").await;
  set_status(
    &home.features,
    &sid,
    &json!({"waiting": [waiting_item(&home, "Pick a layout soon")]}).to_string(),
  )
  .await
  .expect("the item is removed");
  set_status(
    &home.features,
    &sid,
    &json!({"waiting": [waiting_item(&home, "Approve the deploy")]}).to_string(),
  )
  .await
  .expect("the item is re-added with the same content");
  let readded = read_status(&home.features, &sid).await.expect("the status reads after the re-add");
  assert_eq!(
    readded["web_status"]["waiting"][0]["item_id"],
    json!(deploy_id),
    "the same content keeps its id"
  );
  assert_eq!(
    readded["web_status"]["waiting"][0]["answered"],
    json!(false),
    "a removed item's mark is gone"
  );
}

#[tokio::test]
async fn a_set_that_repeats_an_item_is_refused_with_400_and_stores_nothing() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  check_waiting_item(&home, &sid, "Approve the deploy").await;
  let repeated = json!({"waiting": [waiting_item(&home, "Approve the deploy"), waiting_item(&home, "Approve the deploy")]});

  let error = set_status(&home.features, &sid, &repeated.to_string())
    .await
    .expect_err("an item repeated in one list is refused");

  let WebReplyError::Refused { status, detail } = error else {
    panic!("a repeated item is a refusal, not a failure");
  };
  assert_eq!(status, StatusCode::BAD_REQUEST);
  assert!(detail.contains("items 1 and 2"), "the refusal names both positions: {detail}");
  assert!(
    stored(&home, &sid)
      .await
      .get("waiting")
      .is_none_or(|waiting| waiting.as_array().is_some_and(Vec::is_empty))
  );
}

#[tokio::test]
async fn a_legacy_item_keeps_its_answer_when_now_stores_its_effective_since() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  write_stored_status(
    &home,
    &sid,
    json!({
      "goal": null,
      "now": null,
      "waiting": [{
        "text": "Review the old item",
        "context": "The item predates per-item start times.",
        "link": home.decision_link(),
      }],
      "updated_at": "2026-11-01T12:00:00Z",
    }),
  )
  .await;
  let before = read_status(&home.features, &sid).await.expect("the legacy status reads");
  let item_id = before["web_status"]["waiting"][0]["item_id"].as_str().unwrap().to_string();
  let since = before["web_status"]["waiting"][0]["since"].as_str().unwrap().to_string();
  assert_eq!(since, "2026-11-01T12:00:00Z");
  home.append(&sid, waiting_click(&sid, &item_id, &since)).await;
  assert_eq!(
    read_status(&home.features, &sid).await.unwrap()["web_status"]["waiting"][0]["answered"],
    json!(true)
  );

  set_status(&home.features, &sid, VALID_SET).await.expect("the Now-only set stores");
  let after = read_status(&home.features, &sid).await.expect("the status reads after Now");
  assert_eq!(after["web_status"]["waiting"][0]["item_id"], json!(item_id));
  assert_eq!(after["web_status"]["waiting"][0]["since"], json!(since));
  assert_eq!(after["web_status"]["waiting"][0]["since_exact"], json!(false));
  assert_eq!(after["web_status"]["waiting"][0]["answered"], json!(true));
}
