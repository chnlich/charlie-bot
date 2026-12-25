//! The text-basis write gate and the stale-rule read mark of a Waiting on you item, with `web_reply.basis_checks` on and
//! off.

use std::fs;

use axum::http::StatusCode;
use charliebot_core::home::memory_entries_dir;
use charliebot_store::metadata::UtcDateTime;
use time::{Duration, OffsetDateTime};

use super::*;
use crate::basis::{mark_recheck, mark_recheck_item, refuse_missing_basis};
use crate::cli::render_status;
use crate::metadata::WaitingItem;
use crate::status_record::WebStatus;
use crate::test_support::{
  FAILING_DERIVED_READER, OTHER_DERIVED_READER, set_derived_failure, set_derived_waiting_from,
};
use crate::waiting_id;

const SWITCH_ON: &str = "web_reply:\n  basis_checks:\n    require_waiting_basis: true\n";

/// A waiting item whose context names no basis reference.
fn uncited(home: &Home) -> WaitingItem {
  WaitingItem {
    text: "Pick a layout".to_string(),
    context: Some("The decision is active now.".to_string()),
    link: Some(home.decision_link()),
    kind: Some("takeoff".to_string()),
    since: None,
    since_exact: None,
  }
}

#[tokio::test]
async fn an_uncited_new_item_is_refused_with_422_and_stores_nothing_when_the_switch_is_on() {
  let home = Home::with_config(SWITCH_ON);
  let sid = home.manager("session", None).await;
  let set = json!({"waiting": [uncited(&home)]}).to_string();
  match set_status(&home.features, &sid, &set).await.expect_err("an uncited item is refused") {
    WebReplyError::Refused { status, detail } => {
      assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
      assert!(detail.contains("basis reference"), "{detail}");
    }
    other => panic!("expected a refusal, got {other:?}"),
  }
  assert!(stored(&home, &sid).await.is_null());
}

#[tokio::test]
async fn with_the_switch_off_an_uncited_item_gets_no_basis_refusal() {
  let home = Home::new();
  let sid = home.manager("session", None).await;
  let set = json!({"waiting": [uncited(&home)]}).to_string();
  let refusal =
    detail(set_status(&home.features, &sid, &set).await.expect_err("the cold read still refuses"));
  assert!(!refusal.contains("basis reference"), "{refusal}");
}

#[tokio::test]
async fn an_untouched_stored_item_passes_and_a_changed_context_is_checked() {
  let home = Home::with_config(SWITCH_ON);
  let legacy = uncited(&home);
  let stored_status = WebStatus {
    keep_improving: false,
    goal: None,
    now: None,
    waiting: vec![legacy.clone()],
    remaining: Vec::new(),
    updated_at: UtcDateTime::now(),
    confirmed_at: None,
  };
  let config = home.features.store.config();
  refuse_missing_basis(config, Some(&stored_status), std::slice::from_ref(&legacy))
    .await
    .expect("an untouched stored item passes");
  let reworded = WaitingItem { text: "Choose a layout".to_string(), ..legacy.clone() };
  refuse_missing_basis(config, Some(&stored_status), &[reworded])
    .await
    .expect("a reworded item with the same context passes");
  let changed = WaitingItem { context: Some("Changed, and still uncited.".to_string()), ..legacy };
  assert!(refuse_missing_basis(config, Some(&stored_status), &[changed]).await.is_err());
}

#[tokio::test]
async fn a_login_panel_row_is_exempt_from_the_basis_gate() {
  let home = Home::with_config(SWITCH_ON);
  let login = WaitingItem {
    text: "Sign in".to_string(),
    context: Some("The login is needed.".to_string()),
    link: Some("/host-auth#login:synthetic".to_string()),
    kind: None,
    since: None,
    since_exact: None,
  };
  refuse_missing_basis(home.features.store.config(), None, &[login])
    .await
    .expect("a login row passes");
}

#[tokio::test]
async fn a_rule_file_newer_than_since_is_marked_and_the_stored_item_is_untouched() {
  let home = Home::with_config(SWITCH_ON);
  let entries = memory_entries_dir(&home.root());
  fs::create_dir_all(entries.join("policy")).expect("a topic directory");
  fs::write(entries.join("policy").join("rules.md"), "one\ntwo\n").expect("the rule file");
  let item = WaitingItem {
    text: "Pick a layout".to_string(),
    context: Some("Waits on memory/entries/policy/rules.md:1 for the rule.".to_string()),
    link: Some(home.decision_link()),
    kind: None,
    since: Some(UtcDateTime::from(OffsetDateTime::now_utc() - Duration::hours(1))),
    since_exact: Some(true),
  };
  let row = || json!({"item_id": waiting_id::item_id(&item), "text": "Pick a layout"});

  let mut marked = json!({"waiting": [row()]});
  mark_recheck(home.features.store.config(), &mut marked, std::slice::from_ref(&item));
  assert_eq!(marked["waiting"][0]["stale_rule_files"], json!(["memory/entries/policy/rules.md"]));

  let mut derived = json!({"context": item.context, "since": item.since.unwrap().to_str()});
  mark_recheck_item(
    home.features.store.config(),
    &mut derived,
    item.context.as_deref(),
    item.since.unwrap(),
  );
  assert_eq!(derived["stale_rule_files"], json!(["memory/entries/policy/rules.md"]));

  let since_later = WaitingItem {
    since: Some(UtcDateTime::from(OffsetDateTime::now_utc() + Duration::hours(1))),
    ..item.clone()
  };
  let mut unmarked = json!({"waiting": [row()]});
  mark_recheck(home.features.store.config(), &mut unmarked, std::slice::from_ref(&since_later));
  assert!(unmarked["waiting"][0].get("stale_rule_files").is_none());

  let off = Home::new();
  let mut untouched = json!({"waiting": [row()]});
  mark_recheck(off.features.store.config(), &mut untouched, std::slice::from_ref(&item));
  assert!(
    untouched["waiting"][0].get("stale_rule_files").is_none(),
    "the switch off marks nothing"
  );
}

#[test]
fn status_show_renders_stale_rule_files_for_stored_and_derived_items() {
  let rule_file = "memory/entries/policy/rules.md";
  let result = json!({
    "web_status": {
      "goal": "Review the rule",
      "now": "Waiting",
      "remaining": [],
      "updated_at": "2026-11-02T03:10:00Z",
      "waiting": [{
        "text": "Review the rule",
        "item_id": "0123456789abcdef",
        "since": "2026-11-02T03:00:00Z",
        "since_exact": true,
        "link": null,
        "context": "See memory/entries/policy/rules.md:1",
        "stale_rule_files": [rule_file]
      }]
    },
    "descendants": [],
    "children": [],
    "derived_waiting": [{
      "text": "Review the derived rule",
      "since": "2026-11-02T03:00:00Z",
      "link": null,
      "context": "See memory/entries/policy/rules.md:1",
      "stale_rule_files": [rule_file]
    }]
  });

  let text = render_status(&result).expect("the status renders");
  let recheck = format!("recheck: rule files changed after this item's since: {rule_file}");
  assert_eq!(text.matches(&recheck).count(), 2, "{text}");
}

#[tokio::test]
async fn another_sources_derived_rows_follow_the_host_rows_which_keep_their_content_and_order() {
  let home = Home::new();
  let login = |session_id: &str, text: &str| OpenWaitingRow {
    session_id: session_id.to_string(),
    text: text.to_string(),
    context: Some("Synthetic login check".to_string()),
    link: Some("/host-auth".to_string()),
    since: UtcDateTime::parse("2026-12-16T09:00:00Z").expect("the fixture time parses"),
    task: None,
  };
  set_derived_waiting(
    &home.root(),
    vec![
      login("host-a", "Approve the ssh login to host-a on /host-auth"),
      login("host-b", "Approve the ssh login to host-b on /host-auth"),
    ],
  );
  let alone =
    derived_items(&home.features, "manager", None, None).await.expect("the host rows read");

  set_derived_waiting_from(
    OTHER_DERIVED_READER,
    &home.root(),
    vec![login("slack-1", "2 Slack messages need you")],
  );
  let joined = derived_items(&home.features, "manager", None, None).await.expect("the rows read");

  let contents = |rows: &[OpenWaitingItem]| {
    rows
      .iter()
      .map(|row| (row.session_id.clone(), row.text.clone(), row.link.clone()))
      .collect::<Vec<_>>()
  };
  assert_eq!(joined.len(), alone.len() + 1);
  assert_eq!(contents(&joined[..alone.len()]), contents(&alone));
  assert_eq!(joined[alone.len()].session_id, "slack-1");
}

#[tokio::test]
async fn a_failing_source_gives_one_row_naming_it_and_the_other_rows_stay() {
  let home = Home::new();
  let login = OpenWaitingRow {
    session_id: "host-a".to_string(),
    text: "Approve the ssh login to host-a on /host-auth".to_string(),
    context: Some("Synthetic login check".to_string()),
    link: Some("/host-auth".to_string()),
    since: UtcDateTime::parse("2026-12-16T09:00:00Z").expect("the fixture time parses"),
    task: None,
  };
  set_derived_waiting(&home.root(), vec![login]);
  set_derived_failure(&home.root(), "the reminder store is unreadable");

  let read = derived_items(&home.features, "manager", None, None);
  let items = read.await.expect("a failing source does not fail the read");

  assert_eq!(items.len(), 2, "the other source's row and one row for the failed source");
  let approval =
    items.iter().find(|item| item.session_id == "host-a").expect("the host approval row stays");
  assert_eq!(approval.text, "Approve the ssh login to host-a on /host-auth");
  let failed: Vec<&OpenWaitingItem> =
    items.iter().filter(|item| item.text.contains(FAILING_DERIVED_READER)).collect();
  assert_eq!(failed.len(), 1, "the failed source gives one row that names it");
  assert_eq!(failed[0].session_id, "manager", "the row is held by the session being read");
  assert!(
    failed[0].context.as_deref().unwrap_or_default().contains("the reminder store is unreadable")
  );
}
