//! The login-wait tests: the write gate's refusals and the stored login items, the read's hiding of answered items and
//! the tree merge, and the sidebar's exclusion of login items. The helpers they share are in the status tests module.

use std::time::Duration;

use super::*;
use crate::test_support::{StubCheck, check_runs, set_derived_waiting, set_login_rows, set_stub_check};
use charliebot_registry::host_row::{Finding, HostLoginRow, ProbeStatus, RowState};
use charliebot_registry::registry::OpenWaitingRow;

const RANCHER_LINK: &str = "/host-auth#login:rancher";

fn login_row(name: &str, state: RowState, approved_at: Option<&str>) -> HostLoginRow {
  HostLoginRow {
    name: name.to_string(),
    alias: Some(name.to_string()),
    state,
    detail: "Synthetic check output".to_string(),
    approved_at: approved_at.map(str::to_string),
  }
}

fn context_of(text: &str) -> String {
  format!("{text} waits for the user to approve the login.")
}

/// The Waiting on you item JSON that a status set names.
fn item(text: &str, link: &str) -> Value {
  json!({"text": text, "context": context_of(text), "link": link, "kind": "user_action"})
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

/// Records the settle read of a kept item, so a second status set may keep it.
async fn settle_item(home: &Home, session_id: &str, text: &str, link: &str) {
  let raw = item(text, link);
  record_item_check(&home.features, session_id, cold_read::SETTLE, &raw, "synthetic-haiku", "The item stays open.")
    .await
    .expect("the kept item's settle read records");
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

fn confirmed_check() -> StubCheck {
  StubCheck { answer: Some((RowState::NeedsUser, Finding::Check { exit: Some(1) })), delay: Duration::ZERO }
}

#[tokio::test]
async fn a_bare_host_auth_link_is_not_a_decision_page_and_an_unknown_login_row_is_refused_with_400() {
  let home = Home::new();
  let sid = home.manager("login-owner", None).await;
  set_login_rows(&home.root(), vec![login_row("rancher", RowState::NeedsUser, None)]);
  for link in ["/host-auth", "https://host.example.internal:18498/host-auth"] {
    read_item(&home, &sid, "Approve the login", link).await;
    let (status, detail) =
      refused_with(set_items(&home, &sid, json!([item("Approve the login", link)])).await.unwrap_err());
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{link}: {detail}");
    assert!(detail.contains("is not a decision page"), "{link}: {detail}");
  }
  let unknown = "/host-auth#login:okta";
  read_item(&home, &sid, "Approve the login", unknown).await;
  let (status, detail) =
    refused_with(set_items(&home, &sid, json!([item("Approve the login", unknown)])).await.unwrap_err());
  assert_eq!(status, StatusCode::BAD_REQUEST, "{detail}");
  let read = read_status(&home.features, &sid).await.expect("the status reads");
  assert!(read["web_status"].is_null(), "nothing was stored: {read}");
}

#[tokio::test]
async fn a_login_the_check_finds_valid_is_refused_with_409_and_nothing_is_stored() {
  let home = Home::new();
  let sid = home.manager("valid-owner", None).await;
  set_login_rows(&home.root(), vec![login_row("rancher", RowState::Ok, None)]);
  set_stub_check(
    &home.root(),
    "rancher",
    StubCheck { answer: Some((RowState::Ok, Finding::Check { exit: Some(0) })), delay: Duration::ZERO },
  );
  read_item(&home, &sid, "Approve the login", RANCHER_LINK).await;
  let (status, _) =
    refused_with(set_items(&home, &sid, json!([item("Approve the login", RANCHER_LINK)])).await.unwrap_err());
  assert_eq!(status, StatusCode::CONFLICT);
  assert!(read_status(&home.features, &sid).await.unwrap()["web_status"].is_null());
}

#[tokio::test]
async fn a_check_that_cannot_run_is_refused_with_409_and_a_timed_out_check_with_503() {
  let home = Home::new();
  let sid = home.manager("failing-owner", None).await;
  set_login_rows(&home.root(), vec![login_row("rancher", RowState::Broken, None)]);
  set_stub_check(
    &home.root(),
    "rancher",
    StubCheck { answer: Some((RowState::Broken, Finding::CannotRun)), delay: Duration::ZERO },
  );
  read_item(&home, &sid, "Approve the login", RANCHER_LINK).await;
  let (status, detail) =
    refused_with(set_items(&home, &sid, json!([item("Approve the login", RANCHER_LINK)])).await.unwrap_err());
  assert_eq!(status, StatusCode::CONFLICT);
  assert!(detail.contains("rancher"), "the refusal names the login: {detail}");

  set_stub_check(
    &home.root(),
    "rancher",
    StubCheck { answer: Some((RowState::NeedsUser, Finding::Check { exit: None })), delay: Duration::ZERO },
  );
  let (status, detail) =
    refused_with(set_items(&home, &sid, json!([item("Approve the login", RANCHER_LINK)])).await.unwrap_err());
  assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
  assert!(detail.contains("rancher") && detail.contains("timed out"), "{detail}");
  assert!(read_status(&home.features, &sid).await.unwrap()["web_status"].is_null());
}

#[tokio::test]
async fn an_unreachable_host_is_refused_with_503_so_the_caller_retries() {
  let home = Home::new();
  let sid = home.manager("unreachable-owner", None).await;
  set_login_rows(&home.root(), vec![login_row("rancher", RowState::Unreachable, None)]);
  set_stub_check(
    &home.root(),
    "rancher",
    StubCheck {
      answer: Some((RowState::Unreachable, Finding::Probe(ProbeStatus::Unreachable))),
      delay: Duration::ZERO,
    },
  );
  read_item(&home, &sid, "Approve the login", RANCHER_LINK).await;
  let (status, _) =
    refused_with(set_items(&home, &sid, json!([item("Approve the login", RANCHER_LINK)])).await.unwrap_err());
  assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn a_login_the_check_confirms_as_needing_approval_is_stored_and_listed_as_one_row() {
  let home = Home::new();
  let sid = home.manager("confirmed-owner", None).await;
  set_login_rows(&home.root(), vec![login_row("rancher", RowState::NeedsUser, None)]);
  set_stub_check(&home.root(), "rancher", confirmed_check());
  read_item(&home, &sid, "Approve the login", RANCHER_LINK).await;
  set_items(&home, &sid, json!([item("Approve the login", RANCHER_LINK)])).await.expect("the confirmed login stores");

  let read = read_status(&home.features, &sid).await.expect("the status reads");
  assert_eq!(read["web_status"]["waiting"][0]["login_target"], json!("rancher"));
  let rows = read["login_waiting"].as_array().expect("the login view lists rows");
  assert_eq!(rows.len(), 1, "{rows:?}");
  assert_eq!(rows[0]["link"], json!(RANCHER_LINK));
  assert_eq!(rows[0]["own_item"]["text"], json!("Approve the login"));
  assert_eq!(rows[0]["own_item"]["answered"], json!(false));
}

#[tokio::test]
async fn an_unchanged_stored_login_item_is_not_probed_again_by_a_later_set() {
  let home = Home::new();
  let sid = home.manager("unchanged-owner", None).await;
  set_login_rows(&home.root(), vec![login_row("rancher", RowState::NeedsUser, None)]);
  set_stub_check(&home.root(), "rancher", confirmed_check());
  read_item(&home, &sid, "Approve the login", RANCHER_LINK).await;
  set_items(&home, &sid, json!([item("Approve the login", RANCHER_LINK)])).await.expect("the login stores");

  read_item(&home, &sid, "Review the plan", &home.decision_link()).await;
  settle_item(&home, &sid, "Approve the login", RANCHER_LINK).await;
  set_items(
    &home,
    &sid,
    json!([item("Approve the login", RANCHER_LINK), item("Review the plan", &home.decision_link())]),
  )
  .await
  .expect("the set keeps the login item and adds a plain one");
  let probes = check_runs(&home.root()).into_iter().filter(|(name, ..)| name == "rancher").count();
  assert_eq!(probes, 1, "only the first write probed the unchanged login item");
}

#[tokio::test]
async fn the_login_checks_of_one_write_run_concurrently() {
  let home = Home::new();
  let sid = home.manager("concurrent-owner", None).await;
  let slow = |answer| StubCheck { answer: Some(answer), delay: Duration::from_millis(25) };
  set_login_rows(
    &home.root(),
    vec![login_row("rancher", RowState::NeedsUser, None), login_row("okta", RowState::NeedsUser, None)],
  );
  let confirmed = (RowState::NeedsUser, Finding::Check { exit: Some(1) });
  set_stub_check(&home.root(), "rancher", slow(confirmed));
  set_stub_check(&home.root(), "okta", slow(confirmed));
  let okta_link = "/host-auth#login:okta";
  read_item(&home, &sid, "Approve rancher", RANCHER_LINK).await;
  read_item(&home, &sid, "Approve okta", okta_link).await;
  set_items(&home, &sid, json!([item("Approve rancher", RANCHER_LINK), item("Approve okta", okta_link)]))
    .await
    .expect("both logins store");

  let runs = check_runs(&home.root());
  let overlap = runs.iter().any(|a| runs.iter().any(|b| a.0 != b.0 && a.1 < b.2 && b.1 < a.2));
  assert!(overlap, "the two checks ran one after the other: {runs:?}");
}

#[tokio::test]
async fn a_stored_login_item_leaves_the_read_once_its_login_is_valid_or_approved_after_it() {
  let home = Home::new();
  let sid = home.manager("hidden-owner", None).await;
  set_login_rows(&home.root(), vec![login_row("rancher", RowState::NeedsUser, None)]);
  set_stub_check(&home.root(), "rancher", confirmed_check());
  read_item(&home, &sid, "Approve the login", RANCHER_LINK).await;
  set_items(&home, &sid, json!([item("Approve the login", RANCHER_LINK)])).await.expect("the login stores");
  assert_eq!(read_status(&home.features, &sid).await.unwrap()["login_waiting"].as_array().unwrap().len(), 1);

  set_login_rows(&home.root(), vec![login_row("rancher", RowState::NeedsUser, Some("2099-01-01T00:00:00+00:00"))]);
  let read = read_status(&home.features, &sid).await.unwrap();
  assert!(read["login_waiting"].as_array().unwrap().is_empty(), "a later approval answers the item: {read}");
  assert_eq!(read["web_status"]["waiting"].as_array().unwrap().len(), 0);

  set_login_rows(&home.root(), vec![login_row("rancher", RowState::Ok, None)]);
  let read = read_status(&home.features, &sid).await.unwrap();
  assert!(read["login_waiting"].as_array().unwrap().is_empty(), "a valid login answers the item: {read}");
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
        {"text": "Approve the login", "context": context_of("Approve the login"), "link": RANCHER_LINK,
         "since": "2026-12-04T09:10:00Z", "since_exact": true},
        {"text": "Review the plan", "context": "The plan is ready.", "link": home.decision_link(),
         "since": "2026-12-04T09:00:00Z", "since_exact": true},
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
      "waiting": [{"text": "Rancher for the child", "context": "The child waits.", "link": RANCHER_LINK,
                   "since": "2026-12-04T09:20:00Z", "since_exact": true}],
      "updated_at": "2026-12-04T09:20:00Z",
    }),
  )
  .await;
  set_derived_waiting(
    &home.root(),
    vec![OpenWaitingRow {
      session_id: child.to_string(),
      text: "Approve the ssh login to rancher on /host-auth".to_string(),
      context: Some("Synthetic login check".to_string()),
      link: Some(RANCHER_LINK.to_string()),
      since: UtcDateTime::parse("2026-12-04T09:30:00Z").expect("the fixture time parses"),
      task: Some("nightly-rancher".to_string()),
    }],
  );

  let read = read_status(&home.features, root).await.expect("the status reads");
  let rows = read["login_waiting"].as_array().expect("the login view lists rows");
  assert_eq!(rows.len(), 1, "{rows:?}");
  let sources = rows[0]["sources"].as_array().unwrap();
  assert_eq!(sources.len(), 3, "own, descendant and cron source: {sources:?}");
  assert_eq!(sources[2]["task"], json!("nightly-rancher"));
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
  set_stub_check(&home.root(), "rancher", confirmed_check());
  let flag =
    || WebReplySidebar.row_flags(&home.features.store, &sid).into_iter().find(|(name, _)| *name == HAS_WAITING_ITEMS);
  read_item(&home, &sid, "Approve the login", RANCHER_LINK).await;
  set_items(&home, &sid, json!([item("Approve the login", RANCHER_LINK)])).await.expect("the login stores");
  assert_eq!(flag(), Some((HAS_WAITING_ITEMS, false)), "a login item keeps the sidebar dark");

  read_item(&home, &sid, "Review the plan", &home.decision_link()).await;
  settle_item(&home, &sid, "Approve the login", RANCHER_LINK).await;
  set_items(
    &home,
    &sid,
    json!([item("Approve the login", RANCHER_LINK), item("Review the plan", &home.decision_link())]),
  )
  .await
  .expect("the plain item stores beside the login item");
  assert_eq!(flag(), Some((HAS_WAITING_ITEMS, true)), "a plain item lights the sidebar");
}
