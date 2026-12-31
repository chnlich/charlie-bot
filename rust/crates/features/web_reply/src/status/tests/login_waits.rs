//! The login-wait tests: the write gate's refusal of stored login items, the read's hiding of answered stored
//! items and the tree merge, and the sidebar's exclusion of login items. The helpers they share are in the status
//! tests module.

use super::*;
use crate::test_support::{set_derived_waiting, set_login_rows};
use charliebot_services::hooks::OpenWaitingRow;
use charliebot_services::host_row::{HostLoginRow, RowState};

const RANCHER_LINK: &str = "/host-auth#login:rancher";

fn login_row(name: &str, state: RowState, approved_at: Option<&str>) -> HostLoginRow {
  HostLoginRow {
    name: name.to_string(),
    label: name.to_string(),
    alias: Some(name.to_string()),
    state,
    detail: "Synthetic check output".to_string(),
    approved_at: approved_at.map(str::to_string),
    renewal: None,
  }
}

fn context_of(text: &str) -> String {
  format!("{text} waits for the user to approve the login.")
}

/// The Waiting on you item JSON that a status set names.
fn item(text: &str, link: &str) -> Value {
  json!({"text": text, "context": context_of(text), "link": link, "kind": "user_action"})
}

/// One stored waiting item of a `write_stored_status` fixture.
fn stored_item(text: &str, link: &str, since: &str) -> Value {
  json!({"text": text, "context": context_of(text), "link": link, "kind": "user_action",
         "since": since, "since_exact": true})
}

/// Records the ask cold read of one item, as a status set requires before it stores the item.
async fn read_item(home: &Home, session_id: &str, text: &str, link: &str) {
  let raw = item(text, link);
  record_item_check(
    &home.features,
    session_id,
    cold_read::ASK,
    &raw,
    "synthetic-haiku",
    "The login waits.\nKIND: user_action\nCODES: none",
  )
  .await
  .expect("the item's cold read records");
}

async fn set_items(home: &Home, session_id: &str, items: Value) -> Result<Value, WebReplyError> {
  set_status(&home.features, session_id, &json!({"waiting": items}).to_string()).await
}

fn refused_with(error: WebReplyError) -> (StatusCode, String) {
  match error {
    WebReplyError::Refused { status, detail } => (status, detail),
    WebReplyError::Failed(error) => panic!("a refusal is expected, not a failure: {error:#}"),
  }
}

#[tokio::test]
async fn a_bare_host_auth_link_is_not_a_decision_page_and_a_login_link_is_refused_with_the_watch_command()
 {
  let home = Home::new();
  let sid = home.manager("login-owner", None).await;
  set_login_rows(&home.root(), vec![login_row("rancher", RowState::NeedsUser, None)]);
  for link in ["/host-auth", "https://host.example.internal:18498/host-auth"] {
    read_item(&home, &sid, "Approve the login", link).await;
    let (status, detail) = refused_with(
      set_items(&home, &sid, json!([item("Approve the login", link)])).await.unwrap_err(),
    );
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{link}: {detail}");
    assert!(detail.contains("is not a decision page"), "{link}: {detail}");
  }
  // A login link is refused whatever the row's state: the login waits through its watch, not a stored item.
  for link in [RANCHER_LINK, "/host-auth#login:okta"] {
    read_item(&home, &sid, "Approve the login", link).await;
    let (status, detail) = refused_with(
      set_items(&home, &sid, json!([item("Approve the login", link)])).await.unwrap_err(),
    );
    assert_eq!(status, StatusCode::BAD_REQUEST, "{link}: {detail}");
    let name = link.rsplit(':').next().expect("a login link names its row");
    assert!(
      detail
        .contains(&format!("charliebot session trigger --watch login:{name} --max-wait 604800")),
      "{link}: the refusal names the registration command: {detail}"
    );
  }
  let read = read_status(&home.features, &sid).await.expect("the status reads");
  assert!(read["web_status"].is_null(), "nothing was stored: {read}");
}

#[tokio::test]
async fn a_set_that_carries_a_stored_login_item_is_refused_and_stores_nothing() {
  let home = Home::new();
  let sid = home.manager("kept-owner", None).await;
  set_login_rows(&home.root(), vec![login_row("rancher", RowState::NeedsUser, None)]);
  write_stored_status(
    &home,
    &sid,
    json!({
      "goal": null, "now": null,
      "waiting": [stored_item("Approve the login", RANCHER_LINK, "2026-12-04T09:10:00Z")],
      "updated_at": "2026-12-04T09:10:00Z",
    }),
  )
  .await;

  read_item(&home, &sid, "Approve the login again", RANCHER_LINK).await;
  read_item(&home, &sid, "Review the plan", &home.decision_link()).await;
  let (status, detail) = refused_with(
    set_items(
      &home,
      &sid,
      json!([
        item("Approve the login again", RANCHER_LINK),
        item("Review the plan", &home.decision_link())
      ]),
    )
    .await
    .unwrap_err(),
  );
  assert_eq!(status, StatusCode::BAD_REQUEST, "{detail}");
  assert!(detail.contains("--watch login:rancher --max-wait 604800"), "{detail}");

  let read = read_status(&home.features, &sid).await.expect("the status reads");
  let waiting = read["web_status"]["waiting"].as_array().expect("the stored list stays");
  assert_eq!(waiting.len(), 1, "the refused set stored nothing: {read}");
}

#[tokio::test]
async fn a_stored_login_item_is_listed_as_one_row_with_its_sources() {
  let home = Home::new();
  let sid = home.manager("confirmed-owner", None).await;
  set_login_rows(&home.root(), vec![login_row("rancher", RowState::NeedsUser, None)]);
  write_stored_status(
    &home,
    &sid,
    json!({
      "goal": null, "now": null,
      "waiting": [stored_item("Approve the login", RANCHER_LINK, "2026-12-04T09:10:00Z")],
      "updated_at": "2026-12-04T09:10:00Z",
    }),
  )
  .await;

  let read = read_status(&home.features, &sid).await.expect("the status reads");
  assert_eq!(read["web_status"]["waiting"][0]["login_target"], json!("rancher"));
  let rows = read["login_waiting"].as_array().expect("the login view lists rows");
  assert_eq!(rows.len(), 1, "{rows:?}");
  assert_eq!(rows[0]["link"], json!(RANCHER_LINK));
  assert_eq!(rows[0]["own_item"]["text"], json!("Approve the login"));
  assert_eq!(rows[0]["own_item"]["answered"], json!(false));
}

#[tokio::test]
async fn a_stored_login_item_leaves_the_read_once_its_login_is_valid_or_approved_after_it() {
  let home = Home::new();
  let sid = home.manager("hidden-owner", None).await;
  set_login_rows(&home.root(), vec![login_row("rancher", RowState::NeedsUser, None)]);
  write_stored_status(
    &home,
    &sid,
    json!({
      "goal": null, "now": null,
      "waiting": [stored_item("Approve the login", RANCHER_LINK, "2026-12-04T09:10:00Z")],
      "updated_at": "2026-12-04T09:10:00Z",
    }),
  )
  .await;
  assert_eq!(
    read_status(&home.features, &sid).await.unwrap()["login_waiting"].as_array().unwrap().len(),
    1
  );

  set_login_rows(
    &home.root(),
    vec![login_row("rancher", RowState::NeedsUser, Some("2099-01-01T00:00:00+00:00"))],
  );
  let read = read_status(&home.features, &sid).await.unwrap();
  assert!(
    read["login_waiting"].as_array().unwrap().is_empty(),
    "a later approval answers the item: {read}"
  );
  assert_eq!(read["web_status"]["waiting"].as_array().unwrap().len(), 0);

  set_login_rows(&home.root(), vec![login_row("rancher", RowState::Ok, None)]);
  let read = read_status(&home.features, &sid).await.unwrap();
  assert!(
    read["login_waiting"].as_array().unwrap().is_empty(),
    "a valid login answers the item: {read}"
  );
}

#[tokio::test]
async fn one_login_across_the_tree_is_one_row_that_names_every_source_and_plain_items_stay_apart() {
  let home = Home::new();
  let root = "tree-root";
  let child = "tree-child";
  home.seed_manager(root, None);
  home.seed_manager(child, Some(root));
  set_login_rows(&home.root(), vec![login_row("rancher", RowState::NeedsUser, None)]);
  write_stored_status(
    &home,
    root,
    json!({
      "goal": null, "now": null,
      "waiting": [
        stored_item("Approve the login", RANCHER_LINK, "2026-12-04T09:10:00Z"),
        stored_item("Review the plan", &home.decision_link(), "2026-12-04T09:00:00Z"),
      ],
      "updated_at": "2026-12-04T09:00:00Z",
    }),
  )
  .await;
  write_stored_status(
    &home,
    child,
    json!({
      "goal": null, "now": null,
      "waiting": [stored_item("Rancher for the child", RANCHER_LINK, "2026-12-04T09:20:00Z")],
      "updated_at": "2026-12-04T09:20:00Z",
    }),
  )
  .await;
  set_derived_waiting(
    &home.root(),
    vec![
      OpenWaitingRow {
        session_id: child.to_string(),
        text: "Approve the ssh login to rancher on /host-auth".to_string(),
        context: Some("Synthetic login check".to_string()),
        link: Some(RANCHER_LINK.to_string()),
        since: UtcDateTime::parse("2026-12-04T09:30:00Z").expect("the fixture time parses"),
        task: Some("nightly-rancher".to_string()),
      },
      OpenWaitingRow {
        session_id: child.to_string(),
        text: "Approve the rancher login".to_string(),
        context: Some("Readback: Synthetic check output\nAlso waiting (1):".to_string()),
        link: Some(RANCHER_LINK.to_string()),
        since: UtcDateTime::parse("2026-12-04T09:40:00Z").expect("the fixture time parses"),
        task: None,
      },
    ],
  );

  let read = read_status(&home.features, root).await.expect("the status reads");
  let rows = read["login_waiting"].as_array().expect("the login view lists rows");
  assert_eq!(rows.len(), 1, "{rows:?}");
  let sources = rows[0]["sources"].as_array().unwrap();
  assert_eq!(sources.len(), 4, "own, descendant and two derived sources: {sources:?}");
  assert_eq!(sources[2]["task"], json!("nightly-rancher"));
  assert_eq!(sources[2]["kind"], json!("cron"));
  assert_eq!(sources[3]["kind"], json!("login_watch"));
  assert_eq!(sources[3]["task"], Value::Null);
  assert_eq!(rows[0]["own_item"]["text"], json!("Approve the login"));
  let plain: Vec<&str> = read["web_status"]["waiting"]
    .as_array()
    .unwrap()
    .iter()
    .filter(|item| item["login_target"].is_null())
    .map(|item| item["text"].as_str().unwrap())
    .collect();
  assert_eq!(plain, ["Review the plan"]);
  assert_eq!(read["descendants"][0]["waiting"][0]["login_target"], json!("rancher"));
}

#[tokio::test]
async fn a_login_item_does_not_light_the_sidebar_and_a_plain_item_does() {
  let home = Home::new();
  let sid = home.manager("sidebar-owner", None).await;
  set_login_rows(&home.root(), vec![login_row("rancher", RowState::NeedsUser, None)]);
  let flag = || {
    WebReplySidebar
      .row_flags(&home.features.store, &sid)
      .into_iter()
      .find(|(name, _)| *name == HAS_WAITING_ITEMS)
  };
  write_stored_status(
    &home,
    &sid,
    json!({
      "goal": null, "now": null,
      "waiting": [stored_item("Approve the login", RANCHER_LINK, "2026-12-04T09:10:00Z")],
      "updated_at": "2026-12-04T09:10:00Z",
    }),
  )
  .await;
  assert_eq!(flag(), Some((HAS_WAITING_ITEMS, false)), "a login item keeps the sidebar dark");

  write_stored_status(
    &home,
    &sid,
    json!({
      "goal": null, "now": null,
      "waiting": [
        stored_item("Approve the login", RANCHER_LINK, "2026-12-04T09:10:00Z"),
        stored_item("Review the plan", &home.decision_link(), "2026-12-04T09:20:00Z"),
      ],
      "updated_at": "2026-12-04T09:20:00Z",
    }),
  )
  .await;
  assert_eq!(flag(), Some((HAS_WAITING_ITEMS, true)), "a plain item lights the sidebar");
}
