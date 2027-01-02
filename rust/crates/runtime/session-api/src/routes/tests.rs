use crate::test_support::GatedHome;
use axum::extract::Path;
use charliebot_services::FeatureContext;
use charliebot_services::RuntimeHooks;
use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::File;
use std::fs::OpenOptions;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
use tokio::task::JoinHandle;

use super::{StatusBody, status_memo};
use axum::body::{Bytes, to_bytes};
use axum::http::StatusCode;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use charliebot_compat::compression::{gzip_memoized_body, zstd_dynamic_body};
use charliebot_services::route_claims::RouteClaims;
use charliebot_store::Store;
use charliebot_store::metadata::{SessionMetadata, SessionStatus, TaskProfile};
use charliebot_store::trigger_files::{PendingTrigger, TriggerStatus};

use super::*;

#[test]
fn the_status_answer_takes_gzip_alone_and_the_identity_body_is_handler_negotiated() {
  // A client that takes only zstd gets the identity body the parent served. The marker keeps the transport from
  // compressing it with zstd, which it would do to an identity response of this size.
  let body = StatusBody::new(Bytes::from(vec![b' '; 2048]));
  let zstd_only =
    Request::builder().header(header::ACCEPT_ENCODING, "zstd").body(Body::empty()).unwrap();
  let identity = status_response(&zstd_only, &body);
  assert!(identity.headers().get(header::CONTENT_ENCODING).is_none());
  assert!(identity.extensions().get::<HandlerNegotiated>().is_some());
  let gzip =
    Request::builder().header(header::ACCEPT_ENCODING, "gzip, zstd").body(Body::empty()).unwrap();
  let gzipped = status_response(&gzip, &body);
  assert_eq!(gzipped.headers()[header::CONTENT_ENCODING], "gzip");
}

#[test]
fn route_claims_follow_the_mounted_patterns_and_refuse_an_unrouted_sub_path() {
  // Starlette redirects a slash-toggled path only when a route matches it, so an unrouted sub-path answers 404.
  let claims = RouteClaims::new(ROUTE_PATTERNS).expect("the session route patterns are distinct");
  for path in
    ["/api/sessions/", "/api/sessions/groups/rename", "/api/sessions/s1", "/api/sessions/s1/read"]
  {
    assert!(claims.claims(path), "{path} should be claimed");
  }
  for path in ["/api/sessions/s1/resource-class", "/api/sessions/s1/unknown"] {
    assert!(!claims.claims(path), "{path} should not be claimed");
  }
}

#[test]
fn session_ids_trim_drop_empty_and_keep_first_occurrence() {
  assert_eq!(parse_session_ids(" alpha, ,beta,alpha, beta "), ["alpha", "beta"]);
}

#[tokio::test]
async fn active_list_rebuilds_one_metadata_corpus_per_call() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  crate::test_support::create_node(&features.store, "listing-first", None, TaskProfile::Manager)
    .await;
  let (_, before_generation) =
    features.store.load_session_metas_snapshot_versioned(Some(SessionStatus::Active)).unwrap();
  crate::test_support::create_node(&features.store, "listing-added", None, TaskProfile::Manager)
    .await;

  let request = Request::builder().uri("/api/sessions/").body(Body::empty()).unwrap();
  let response = list_active(State(Arc::clone(&features)), request).await;
  assert_eq!(response.status(), StatusCode::OK);
  let (_, after_generation) =
    features.store.load_session_metas_snapshot_versioned(Some(SessionStatus::Active)).unwrap();

  assert_eq!(after_generation, before_generation + 1);
}

/// The Workspace route keeps its row array by default and answers `compact=1` with the page's column object.
#[tokio::test]
async fn the_active_list_answers_compact_requests_with_the_page_columns() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  crate::test_support::create_node(&features.store, "compact-route", None, TaskProfile::Manager)
    .await;

  let compact = Request::builder().uri("/api/sessions/?compact=1").body(Body::empty()).unwrap();
  let response = list_active(State(Arc::clone(&features)), compact).await;
  assert_eq!(response.status(), StatusCode::OK);
  let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
  let payload: Value = serde_json::from_slice(&body).unwrap();
  assert!(payload.get("$encoded").is_some(), "the compact listing declares its column encodings");

  let rows = Request::builder().uri("/api/sessions/").body(Body::empty()).unwrap();
  let response = list_active(State(features), rows).await;
  assert_eq!(response.status(), StatusCode::OK);
  let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
  let payload: Value = serde_json::from_slice(&body).unwrap();
  assert!(payload.is_array(), "a request without compact keeps the row array");
}

/// `screen=1` answers the sidebar's first-screen form: the page's columns with each group's whole row count under
/// `$screen`. The every-row form carries that key only when it leaves rows out, so the pair differs by the key
/// alone here. A request naming a screen on another form is refused.
#[tokio::test]
async fn a_screen_request_answers_the_first_screen_form_and_another_form_refuses_one() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  crate::test_support::create_node(&features.store, "screen-route", None, TaskProfile::Manager)
    .await;

  let screen =
    Request::builder().uri("/api/sessions/?compact=1&screen=1").body(Body::empty()).unwrap();
  let (status, payload) =
    crate::test_support::answer(list_active(State(Arc::clone(&features)), screen).await).await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(payload["$screen"]["partial"], json!(false), "one row fits the first screen");
  assert_eq!(payload["$screen"]["counts"][""], json!(1), "the keyless group counts its whole tree");
  assert_eq!(payload["name"], json!(["screen-route"]));

  let every = Request::builder().uri("/api/sessions/?compact=1").body(Body::empty()).unwrap();
  let (status, payload) =
    crate::test_support::answer(list_active(State(Arc::clone(&features)), every).await).await;
  assert_eq!(status, StatusCode::OK);
  assert!(payload.get("$screen").is_none(), "the every-row form carries no first-screen key");
  assert_eq!(payload["name"], json!(["screen-route"]), "both forms carry the one row");

  let move_screen =
    Request::builder().uri("/api/sessions/?compact=move&screen=1").body(Body::empty()).unwrap();
  let response = list_active(State(features), move_screen).await;
  assert_eq!(
    response.status(),
    StatusCode::UNPROCESSABLE_ENTITY,
    "only the sidebar form carries counts"
  );
}

/// The list is read before the switch too, so the read after it has a kept body to replace.
#[tokio::test]
async fn a_backend_switch_shows_in_the_list_and_keeps_the_session_order() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let older =
    crate::test_support::create_node(&features.store, "switch-older", None, TaskProfile::Manager)
      .await;
  let newer =
    crate::test_support::create_node(&features.store, "switch-newer", None, TaskProfile::Manager)
      .await;
  let list = || async {
    let request = Request::builder().uri("/api/sessions/").body(Body::empty()).unwrap();
    let response = list_active(State(Arc::clone(&features)), request).await;
    let (status, rows) = crate::test_support::answer(response).await;
    assert_eq!(status, StatusCode::OK);
    rows
      .as_array()
      .unwrap()
      .iter()
      .map(|row| (row["id"].clone(), row["backend"].clone()))
      .collect::<Vec<_>>()
  };
  assert_eq!(
    list().await,
    [(json!(newer.id), json!("synthetic-a")), (json!(older.id), json!("synthetic-a"))]
  );

  let (headers, body) = crate::test_support::json_request(json!({"backend": "synthetic-b"}));
  let response = crate::write_routes::switch_backend(
    State(Arc::clone(&features)),
    State(SessionRouteState(Arc::clone(&handles))),
    Path(older.id.clone()),
    headers,
    body,
  )
  .await;
  assert_eq!(response.status(), StatusCode::OK);

  assert_eq!(
    list().await,
    [(json!(newer.id), json!("synthetic-a")), (json!(older.id), json!("synthetic-b"))]
  );
}

/// A row refresh answers the named rows in the compact form, and names each id the Workspace no longer lists.
#[tokio::test]
async fn a_row_refresh_answers_the_named_rows_and_the_ids_the_list_no_longer_holds() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let kept =
    crate::test_support::create_node(&features.store, "refresh-kept", None, TaskProfile::Manager)
      .await;
  crate::test_support::create_node(&features.store, "refresh-other", None, TaskProfile::Manager)
    .await;
  let request = Request::builder()
    .uri(format!("/api/sessions/?compact=1&ids={},missing-session", kept.id))
    .body(Body::empty())
    .unwrap();

  let (status, payload) =
    crate::test_support::answer(list_active(State(features), request).await).await;

  assert_eq!(status, StatusCode::OK);
  assert_eq!(payload["gone"], json!(["missing-session"]));
  assert_eq!(payload["sessions"]["name"], json!(["refresh-kept"]), "only the named row answers");
}

/// A group list read over the corpus the previous read used answers the list that read built. A read over a
/// rebuilt corpus answers the rows' current groups.
#[tokio::test]
async fn a_group_list_repeats_its_names_over_the_corpus_it_read_and_rereads_a_rebuilt_corpus() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let first =
    crate::test_support::create_node(&features.store, "group-first", None, TaskProfile::Manager)
      .await;
  features
    .store
    .set_group(&first.id, Some("alpha"))
    .await
    .expect("the first session takes a group");

  let names = list_group_names(&features).expect("the corpus answers its names");
  assert_eq!(names.as_slice(), ["alpha".to_string()]);
  let repeated = list_group_names(&features).expect("the same corpus answers its names");
  assert!(
    Arc::ptr_eq(&names, &repeated),
    "the corpus the last call read answers the list that call built"
  );

  let second =
    crate::test_support::create_node(&features.store, "group-second", None, TaskProfile::Manager)
      .await;
  features
    .store
    .set_group(&second.id, Some("beta"))
    .await
    .expect("the second session takes a group");
  let rebuilt = list_group_names(&features).expect("the rebuilt corpus answers its names");
  assert_eq!(rebuilt.as_slice(), ["alpha".to_string(), "beta".to_string()]);
  assert!(!Arc::ptr_eq(&names, &rebuilt), "a rebuilt corpus reads the rows again");
}

/// `filter=all` names the Workspace's rows and answers the same rows those ids name. An unknown filter is refused.
#[tokio::test]
async fn a_status_filter_names_the_workspace_rows_and_answers_as_their_ids_do() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let first =
    crate::test_support::create_node(&features.store, "status-first", None, TaskProfile::Manager)
      .await;
  let second =
    crate::test_support::create_node(&features.store, "status-second", None, TaskProfile::Manager)
      .await;
  let status = |uri: String| {
    let features = Arc::clone(&features);
    async move {
      let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
      crate::test_support::answer(session_status(State(features), request).await).await
    }
  };

  let (code, by_filter) = status("/api/sessions/status?filter=all".to_string()).await;
  let (_, by_ids) = status(format!("/api/sessions/status?ids={},{}", first.id, second.id)).await;

  assert_eq!(code, StatusCode::OK);
  assert_eq!(by_filter["rows"], by_ids["rows"]);
  assert!(
    by_filter["rows"].get(&first.id).is_some() && by_filter["rows"].get(&second.id).is_some()
  );
  let (code, _) = status("/api/sessions/status?filter=unknown-filter".to_string()).await;
  assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY);
}

/// `answer=ids` answers the rows the request names while the filter still names the set membership follows. A page
/// that paints its first screen therefore does not download every row of the Workspace.
#[tokio::test]
async fn a_named_status_answer_carries_the_named_rows_alone() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let painted =
    crate::test_support::create_node(&features.store, "named-painted", None, TaskProfile::Manager)
      .await;
  let other =
    crate::test_support::create_node(&features.store, "named-other", None, TaskProfile::Manager)
      .await;
  let status = |uri: String| {
    let features = Arc::clone(&features);
    async move {
      let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
      crate::test_support::answer(session_status(State(features), request).await).await
    }
  };

  let (code, named) =
    status(format!("/api/sessions/status?filter=all&answer=ids&ids={}", painted.id)).await;
  assert_eq!(code, StatusCode::OK);
  assert_eq!(
    named["rows"].as_object().expect("rows are an object").keys().collect::<Vec<_>>(),
    vec![&painted.id],
    "the answer carries the named row, not every Workspace row"
  );
  assert!(named["rows"].get(&other.id).is_none(), "the unnamed Workspace row stays out");

  // The filter still names the set: a session that leaves it is reported gone to a page that carries a token, even
  // though the page never named that session.
  let token =
    named["token"].as_str().expect("a full answer names the state it answers").to_string();
  let (_, filtered) =
    status(format!("/api/sessions/status?filter=all&answer=ids&since={token}&ids={}", painted.id))
      .await;
  assert_eq!(filtered["gone"], json!([]), "a row still in the filter is not gone");
  assert!(filtered["rows"].as_object().expect("rows are an object").len() <= 1);

  let (code, _) = status("/api/sessions/status?filter=all&answer=unknown&ids=x".to_string()).await;
  assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY);
}

/// The parse memo answers one request's ids to another request only when its string names them. A repeat poll
/// answers the same rows. The same set named in another order answers those rows too, rather than the list the
/// memo kept for the first string.
#[tokio::test]
async fn a_status_poll_naming_its_ids_answers_those_rows_whatever_order_the_string_names_them_in() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let first =
    crate::test_support::create_node(&features.store, "ids-first", None, TaskProfile::Manager)
      .await;
  let second =
    crate::test_support::create_node(&features.store, "ids-second", None, TaskProfile::Manager)
      .await;
  let status = |uri: String| {
    let features = Arc::clone(&features);
    async move {
      let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
      crate::test_support::answer(session_status(State(features), request).await).await
    }
  };

  let (code, canonical) =
    status(format!("/api/sessions/status?ids={},{}", first.id, second.id)).await;
  assert_eq!(code, StatusCode::OK);
  let (_, repeated) = status(format!("/api/sessions/status?ids={},{}", first.id, second.id)).await;
  assert_eq!(
    repeated["rows"], canonical["rows"],
    "a repeat poll reads the answer the first poll built"
  );
  let (_, permuted) = status(format!("/api/sessions/status?ids={},{}", second.id, first.id)).await;
  assert_eq!(
    permuted["rows"], canonical["rows"],
    "another order names the same rows, not another string's list"
  );
}

/// A poll that carries the token of the answer before it names only the row whose state moved. A task-tree change
/// then costs one row rather than the whole body.
#[tokio::test]
async fn a_status_poll_with_a_token_answers_only_the_rows_that_moved() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let moved =
    crate::test_support::create_node(&features.store, "delta-moved", None, TaskProfile::Manager)
      .await;
  let quiet =
    crate::test_support::create_node(&features.store, "delta-quiet", None, TaskProfile::Manager)
      .await;
  let status = |uri: String| {
    let features = Arc::clone(&features);
    async move {
      let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
      crate::test_support::answer(session_status(State(features), request).await).await
    }
  };

  let (_, full) = status(format!("/api/sessions/status?ids={},{}", moved.id, quiet.id)).await;
  let token = full["token"].as_str().expect("a full answer names the state it answers").to_string();
  assert_eq!(full["rows"].as_object().expect("rows are an object").len(), 2);

  features.store.mark_busy(&moved.id, UtcDateTime::parse("2026-11-06T06:00:00Z").unwrap()).unwrap();
  let (_, delta) =
    status(format!("/api/sessions/status?ids={},{}&since={token}", moved.id, quiet.id)).await;
  let rows = delta["rows"].as_object().expect("rows are an object");
  assert_eq!(rows.keys().collect::<Vec<_>>(), vec![&moved.id], "only the busy row answers");
  assert_eq!(rows[&moved.id]["thinking_since"], json!("2026-11-06T06:00:00+00:00"));

  let token = delta["token"].as_str().expect("a delta names its state").to_string();
  let (_, repeat) =
    status(format!("/api/sessions/status?ids={},{}&since={token}", moved.id, quiet.id)).await;
  assert!(
    repeat["rows"].as_object().expect("rows are an object").is_empty(),
    "nothing moved since the delta"
  );
}

/// A token names a state this process published. Without one, or with one a restart left behind, the answer is the
/// whole row set.
#[tokio::test]
async fn a_status_poll_answers_every_row_without_a_token_from_this_process() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let node =
    crate::test_support::create_node(&features.store, "delta-token", None, TaskProfile::Manager)
      .await;
  let status = |uri: String| {
    let features = Arc::clone(&features);
    async move {
      let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
      crate::test_support::answer(session_status(State(features), request).await).await
    }
  };

  let (_, stale) = status(format!("/api/sessions/status?ids={}&since=1-7", node.id)).await;
  assert_eq!(stale["rows"].as_object().expect("rows are an object").len(), 1);
  let (_, absent) = status(format!("/api/sessions/status?ids={}", node.id)).await;
  assert_eq!(absent["rows"].as_object().expect("rows are an object").len(), 1);
}

/// The starred view's row refresh answers the named rows in the compact form and names the ids it no longer holds.
#[tokio::test]
async fn a_starred_row_refresh_answers_the_named_rows_and_the_ids_the_view_no_longer_holds() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let kept =
    crate::test_support::create_node(&features.store, "starred-kept", None, TaskProfile::Manager)
      .await;
  crate::test_support::create_node(&features.store, "starred-other", None, TaskProfile::Manager)
    .await;
  features.store.star_session(&kept.id).await.unwrap();
  let request = Request::builder()
    .uri(format!("/api/sessions/starred?ids={},missing-session", kept.id))
    .body(Body::empty())
    .unwrap();

  let (status, payload) =
    crate::test_support::answer(list_starred(State(features), request).await).await;

  assert_eq!(status, StatusCode::OK);
  assert_eq!(payload["gone"], json!(["missing-session"]));
  assert_eq!(payload["sessions"]["name"], json!(["starred-kept"]), "only the named row answers");
}

/// The status answer's bytes do not follow the order the caller named the ids in. A row that moved in the listing
/// must not change the body, or the poll answers 200 with no row's state changed.
#[tokio::test]
async fn the_status_body_ignores_the_order_the_caller_named_the_ids_in() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let first =
    crate::test_support::create_node(&features.store, "order-first", None, TaskProfile::Manager)
      .await;
  let second =
    crate::test_support::create_node(&features.store, "order-second", None, TaskProfile::Manager)
      .await;
  let body = |uri: String| {
    let features = Arc::clone(&features);
    async move {
      let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
      let response = session_status(State(features), request).await;
      to_bytes(response.into_body(), usize::MAX).await.unwrap()
    }
  };

  let forward = body(format!("/api/sessions/status?ids={},{}", first.id, second.id)).await;
  let reverse = body(format!("/api/sessions/status?ids={},{}", second.id, first.id)).await;

  assert_eq!(forward, reverse);
}

/// A repeat `filter=all` poll that carries the token of its last answer answers the listing as it stands now. It
/// answers the row whose fact moved and the row that appeared, and not the rows that stand.
#[tokio::test]
async fn a_repeat_status_filter_answers_the_listing_as_it_stands_now() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let status = |uri: String| {
    let features = Arc::clone(&features);
    async move {
      let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
      crate::test_support::answer(session_status(State(features), request).await).await
    }
  };

  let listed =
    crate::test_support::create_node(&features.store, "status-listed", None, TaskProfile::Manager)
      .await;
  let (_, first) = status("/api/sessions/status?filter=all".to_string()).await;
  let token =
    first["token"].as_str().expect("a full answer names the state it answers").to_string();
  assert_eq!(first["rows"][&listed.id][HAS_UNREAD], json!(false));

  features.store.mark_unread(&listed.id).await.expect("the row is marked unread");
  let later =
    crate::test_support::create_node(&features.store, "status-later", None, TaskProfile::Manager)
      .await;
  let (_, repeat) = status(format!("/api/sessions/status?filter=all&since={token}")).await;

  assert_eq!(
    repeat["rows"][&listed.id][HAS_UNREAD],
    json!(true),
    "the repeat poll answers the row's new state"
  );
  assert!(repeat["rows"].get(&later.id).is_some(), "the repeat poll answers the row that appeared");
  let answered = repeat["rows"].as_object().expect("rows are an object");
  assert_eq!(answered.len(), 2, "the repeat poll answers only the rows that moved");
}

/// A repeat poll without a token answers the state as it stands now rather than the body an earlier poll kept. The
/// memo answers only while the row corpus and the sidebar state it was built from still hold.
#[tokio::test]
async fn a_repeat_status_poll_answers_the_state_as_it_stands_now() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let status = |uri: String| {
    let features = Arc::clone(&features);
    async move {
      let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
      crate::test_support::answer(session_status(State(features), request).await).await
    }
  };

  let listed =
    crate::test_support::create_node(&features.store, "status-repeat", None, TaskProfile::Manager)
      .await;
  let (_, first) = status("/api/sessions/status?filter=all".to_string()).await;
  assert_eq!(first["rows"][&listed.id][HAS_UNREAD], json!(false));

  features.store.mark_unread(&listed.id).await.expect("the row is marked unread");
  let (_, repeated) = status("/api/sessions/status?filter=all".to_string()).await;

  assert_eq!(
    repeated["rows"][&listed.id][HAS_UNREAD],
    json!(true),
    "the repeat poll answers the row's new state"
  );
}

#[tokio::test]
async fn groups_route_lists_each_nonempty_name_once_in_order() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  for (name, group) in [
    ("group alpha one", Some("Alpha")),
    ("group beta", Some("Beta")),
    ("group alpha two", Some("Alpha")),
    ("ungrouped", None),
  ] {
    let payload = match group {
      Some(group) => json!({"name": name, "group": group}),
      None => json!({"name": name}),
    };
    let (headers, body) = crate::test_support::json_request(payload);
    let created =
      crate::write_routes::create_session(State(Arc::clone(&features)), headers, body).await;
    assert_eq!(created.status(), StatusCode::OK, "{name} should be created");
  }

  let response = list_groups(State(Arc::clone(&features))).await;

  let (status, groups) = crate::test_support::answer(response).await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(groups, json!(["Alpha", "Beta"]));
}

#[tokio::test]
async fn a_repeat_search_answers_with_its_built_body_until_the_derived_state_moves() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let meta =
    crate::test_support::create_node(&features.store, "search-body", None, TaskProfile::Manager)
      .await;
  let events = features.store.chat_events_path(&meta.id);
  std::fs::create_dir_all(events.parent().unwrap()).unwrap();
  std::fs::write(&events, "{\"content\":\"walrus in the events\"}\n").unwrap();
  let search =
    || Request::builder().uri("/api/sessions/search?q=walrus").body(Body::empty()).unwrap();

  let quiet =
    to_bytes(session_search(State(Arc::clone(&features)), search()).await.into_body(), usize::MAX)
      .await
      .unwrap();
  let repeat =
    to_bytes(session_search(State(Arc::clone(&features)), search()).await.into_body(), usize::MAX)
      .await
      .unwrap();
  assert_eq!(quiet, repeat, "a repeat query answers with the body it built");
  let gzipped = Request::builder()
    .uri("/api/sessions/search?q=walrus")
    .header(header::ACCEPT_ENCODING, "gzip")
    .body(Body::empty())
    .unwrap();
  let compressed =
    to_bytes(session_search(State(Arc::clone(&features)), gzipped).await.into_body(), usize::MAX)
      .await
      .unwrap();
  assert_eq!(
    compressed.as_ref(),
    charliebot_compat::compression::gzip_memoized_body(&quiet),
    "the memo keeps the compressed form, so the answer takes the smaller kept-body level"
  );
  let zstd = Request::builder()
    .uri("/api/sessions/search?q=walrus")
    .header(header::ACCEPT_ENCODING, "gzip, zstd")
    .body(Body::empty())
    .unwrap();
  let zstd_response = session_search(State(Arc::clone(&features)), zstd).await;
  assert_eq!(zstd_response.headers().get(header::CONTENT_ENCODING).unwrap(), "zstd");
  assert_eq!(
    to_bytes(zstd_response.into_body(), usize::MAX).await.unwrap().as_ref(),
    zstd_dynamic_body(&quiet)
  );
  let quiet: Value = serde_json::from_slice(&quiet).unwrap();
  assert_eq!(quiet["thinking_since"][0], Value::Null);

  features.store.mark_busy(&meta.id, UtcDateTime::now()).unwrap();
  let busy =
    to_bytes(session_search(State(Arc::clone(&features)), search()).await.into_body(), usize::MAX)
      .await
      .unwrap();
  let busy: Value = serde_json::from_slice(&busy).unwrap();
  assert_ne!(
    busy["thinking_since"][0],
    Value::Null,
    "a moved derived-state generation renders the row again"
  );
}

/// The search answer is the sidebar's column form over exactly the search fields. Its two flags are booleans on every
/// row, and the archived row keeps its status while the active row drops it.
#[tokio::test]
async fn the_search_answer_is_the_27_column_form_with_boolean_flags_and_archived_status() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  crate::test_support::create_node(
    &features.store,
    "search-shape-active",
    None,
    TaskProfile::Manager,
  )
  .await;
  let archived = crate::test_support::create_node(
    &features.store,
    "search-shape-archived",
    None,
    TaskProfile::Manager,
  )
  .await;
  features.store.archive_session(&archived.id).await.unwrap();

  let request =
    Request::builder().uri("/api/sessions/search?q=search-shape").body(Body::empty()).unwrap();
  let body =
    to_bytes(session_search(State(Arc::clone(&features)), request).await.into_body(), usize::MAX)
      .await
      .unwrap();
  let body: Value = serde_json::from_slice(&body).unwrap();

  let mut fields: Vec<&str> = body
    .as_object()
    .expect("the search answer is a column object")
    .keys()
    .filter(|field| !field.starts_with('$'))
    .map(String::as_str)
    .collect();
  fields.sort_unstable();
  let mut expected = crate::listing::SEARCH_FIELDS.to_vec();
  expected.sort_unstable();
  assert_eq!(fields, expected, "the search answer carries exactly its 27 columns");
  for flag in ["has_waiting_items", "has_pending_plan_approval"] {
    let cells = body[flag].as_array().expect("a flag is a column");
    assert_eq!(cells.len(), 2, "one flag cell per row");
    assert!(cells.iter().all(|cell| cell.is_boolean()), "{flag} is a boolean on every row");
  }
  let names = body["name"].as_array().expect("the name column is an array");
  let row_of =
    |name: &str| names.iter().position(|cell| cell == name).expect("the search answers the row");
  assert_eq!(body["status"][row_of("search-shape-archived")], "archived");
  assert_eq!(body["status"][row_of("search-shape-active")], Value::Null);
}

/// The archived list and both search answers name the state of a cancelled archived worker, and of no other row.
#[tokio::test]
async fn only_a_cancelled_archived_worker_row_carries_its_task_state() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let rows = [
    ("zqx-state-cancelled", TaskProfile::Worker, Some("cancelled")),
    ("zqx-state-completed", TaskProfile::Worker, Some("completed")),
    ("zqx-state-manager", TaskProfile::Manager, Some("cancelled")),
    ("zqx-state-active", TaskProfile::Worker, None),
  ];
  for (name, profile, outcome) in rows {
    let node = crate::test_support::create_node(&features.store, name, None, profile).await;
    if let Some(outcome) = outcome {
      let closed =
        json!({"id": name, "type": "task_closed", "request_id": name, "outcome": outcome});
      features.store.append_chat_event(&node.id, closed).await.unwrap();
    }
  }

  let request = Request::builder().uri("/api/sessions/archived").body(Body::empty()).unwrap();
  let response = list_archived(State(Arc::clone(&features)), request).await;
  let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
  let body: Value = serde_json::from_slice(&body).unwrap();
  let listed: BTreeMap<&str, Option<&str>> = body["sessions"]
    .as_array()
    .unwrap()
    .iter()
    .map(|row| (row["name"].as_str().unwrap(), row["task_state"].as_str()))
    .collect();
  let expected = BTreeMap::from([
    ("zqx-state-cancelled", Some("cancelled")),
    ("zqx-state-completed", None),
    ("zqx-state-manager", None),
  ]);
  assert_eq!(listed, expected);

  for uri in ["/api/sessions/search?q=zqx-state&phase=titles", "/api/sessions/search?q=zqx-state"] {
    let found = search_rows_by_name(&search_answer(&features, uri).await);
    assert_eq!(found["zqx-state-cancelled"]["task_state"], json!("cancelled"), "{uri}");
    assert_eq!(found["zqx-state-completed"]["status"], json!("archived"), "{uri}");
    assert_eq!(
      found["zqx-state-manager"]["status"],
      Value::Null,
      "{uri} a manager keeps its stored status"
    );
    for name in ["zqx-state-completed", "zqx-state-manager", "zqx-state-active"] {
      assert_eq!(found[name]["task_state"], Value::Null, "{uri} {name}");
    }
  }
}

/// The `has_waiting_items` cells of a listing body in any shape: a row array, a column object, a row refresh's
/// `sessions`, or the archived view's `sessions` array.
fn waiting_cells(body: &Value) -> Vec<Value> {
  if let Some(sessions) = body.get("sessions") {
    return waiting_cells(sessions);
  }
  match body.as_array() {
    Some(rows) => rows.iter().map(|row| row["has_waiting_items"].clone()).collect(),
    None => {
      body["has_waiting_items"].as_array().expect("a column object carries the flag column").clone()
    }
  }
}

async fn waiting_cells_of(response: Response) -> Vec<Value> {
  assert_eq!(response.status(), StatusCode::OK);
  let body: Value =
    serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
  let cells = waiting_cells(&body);
  assert!(!cells.is_empty(), "the shape answers its row");
  assert!(
    cells.iter().all(|cell| cell.is_boolean()),
    "every row carries a boolean waiting flag: {cells:?}"
  );
  cells
}

/// Every listing shape answers each row's `has_waiting_items` as a boolean. The shapes are the row array, the
/// Workspace's and the move picker's column forms, a row refresh, the starred view and the archived view.
#[tokio::test]
async fn every_listing_shape_answers_a_boolean_waiting_flag() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let active =
    crate::test_support::create_node(&features.store, "shape-active", None, TaskProfile::Manager)
      .await;
  let archived =
    crate::test_support::create_node(&features.store, "shape-archived", None, TaskProfile::Manager)
      .await;
  features.store.star_session(&active.id).await.unwrap();
  features.store.archive_session(&archived.id).await.unwrap();
  let get = |uri: String| Request::builder().uri(uri).body(Body::empty()).unwrap();
  let state = || State(Arc::clone(&features));

  waiting_cells_of(list_active(state(), get("/api/sessions/".to_string())).await).await;
  waiting_cells_of(list_active(state(), get("/api/sessions/?compact=1".to_string())).await).await;
  waiting_cells_of(list_active(state(), get("/api/sessions/?compact=move".to_string())).await)
    .await;
  waiting_cells_of(list_active(state(), get(format!("/api/sessions/?ids={}", active.id))).await)
    .await;
  waiting_cells_of(list_starred(state(), get("/api/sessions/starred".to_string())).await).await;
  waiting_cells_of(
    list_starred(state(), get(format!("/api/sessions/starred?ids={}", active.id))).await,
  )
  .await;
  let archived_rows =
    waiting_cells_of(list_archived(state(), get("/api/sessions/archived".to_string())).await).await;
  assert_eq!(archived_rows.len(), 1, "the archived view lists the archived session");
}

#[tokio::test]
async fn a_tree_page_answers_gzip_with_the_bytes_the_transport_would_send() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let long_tree_name = format!("tree-gzip-{}", "g".repeat(1200));
  crate::test_support::create_node(&features.store, &long_tree_name, None, TaskProfile::Manager)
    .await;
  let page = |accept_encoding: &str| {
    Request::builder()
      .uri(api::SESSION_TREE_PATH)
      .header(header::ACCEPT_ENCODING, accept_encoding)
      .body(Body::empty())
      .unwrap()
  };
  let answer = |accept_encoding: &'static str| {
    let handles = Arc::clone(&handles);
    async move { session_tree(State(SessionRouteState(handles)), page(accept_encoding)).await }
  };

  let identity = answer("identity").await;
  assert_eq!(identity.headers().get(header::CONTENT_ENCODING), None);
  let identity = to_bytes(identity.into_body(), usize::MAX).await.unwrap();
  assert!(
    identity.len() >= TRANSPORT_GZIP_MINIMUM_SIZE,
    "the page is large enough for the transport to deflate"
  );

  let gzip = answer("gzip").await;
  assert_eq!(gzip.headers().get(header::CONTENT_ENCODING).unwrap(), "gzip");
  assert_eq!(gzip.headers().get(header::VARY).unwrap(), "Accept-Encoding");
  let content_length: usize =
    gzip.headers().get(header::CONTENT_LENGTH).unwrap().to_str().unwrap().parse().unwrap();
  let compressed = to_bytes(gzip.into_body(), usize::MAX).await.unwrap();
  assert_eq!(compressed.len(), content_length);
  assert_eq!(compressed.as_ref(), charliebot_compat::compression::gzip_memoized_body(&identity));

  let repeat = answer("gzip").await;
  let repeat = to_bytes(repeat.into_body(), usize::MAX).await.unwrap();
  assert_eq!(
    repeat, compressed,
    "a repeat page answers with the compressed body the memo already holds"
  );

  let zstd = answer("gzip, zstd").await;
  assert_eq!(zstd.headers().get(header::CONTENT_ENCODING).unwrap(), "zstd");
  assert_eq!(zstd.headers().get(header::VARY).unwrap(), "Accept-Encoding");
  let zstd_compressed = to_bytes(zstd.into_body(), usize::MAX).await.unwrap();
  assert_eq!(zstd_compressed.as_ref(), zstd_dynamic_body(&identity));
  assert_eq!(
    to_bytes(answer("zstd").await.into_body(), usize::MAX).await.unwrap(),
    zstd_compressed
  );
}

#[tokio::test]
async fn a_tree_page_below_the_transport_minimum_answers_uncompressed() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  crate::test_support::create_node(&features.store, "tree-small", None, TaskProfile::Manager).await;
  let request = Request::builder()
    .uri(api::SESSION_TREE_PATH)
    .header(header::ACCEPT_ENCODING, "gzip")
    .body(Body::empty())
    .unwrap();

  let response = session_tree(State(SessionRouteState(handles)), request).await;

  assert_eq!(
    response.headers().get(header::CONTENT_ENCODING),
    None,
    "the transport leaves a short body alone"
  );
  let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
  assert!(body.len() < TRANSPORT_GZIP_MINIMUM_SIZE);
}

#[tokio::test]
async fn stale_tree_cursor_uses_the_shared_task_conflict_shape() {
  let home = tempfile::tempdir().unwrap();
  let registry = Arc::new(RuntimeHooks::new());
  let config = registry.load_config(home.path()).unwrap();
  let store = Store::new(config, registry.metadata_slots(), registry.store_hooks()).unwrap();
  let meta = SessionMetadata::new("synthetic-tree-session", "Synthetic tree", TaskProfile::Manager);
  let metadata_path = store.metadata_path(&meta.id);
  std::fs::create_dir_all(metadata_path.parent().unwrap()).unwrap();
  std::fs::write(&metadata_path, meta.to_json_string(&[], true)).unwrap();
  let cursor = URL_SAFE_NO_PAD
    .encode(br#"{"r":"stale-revision","a":"2026-10-18T10:00:00Z","i":"synthetic-tree-session"}"#);
  let error = tree::tree_page(&store, &[], None, false, 1, Some(&cursor)).unwrap_err();
  let detail = "task tree changed during pagination; refresh and re-paginate";
  assert_eq!(error.to_string(), detail);
  let response = task_http_error(error);
  assert_eq!(response.status(), StatusCode::CONFLICT);
  let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
  assert_eq!(
    serde_json::from_slice::<Value>(&body).unwrap(),
    json!({"detail": {"message": detail, "blockers": [detail]}})
  );
}

#[test]
fn the_status_form_compresses_with_the_memo_unlocked() {
  // session_status writes the global status memo, and every test that calls it holds the sidebar gate through its
  // fixture. This probe holds the gate too, so no such test holds the memo while the probe reads its lock.
  let _gate = crate::test_support::hold_sidebar_gate();
  let memo = status_memo();
  let plain = Bytes::from_static(b"{\"sessions\":[]}");
  let form = StatusBody::new(plain.clone()).gzip_bytes(|bytes| {
    assert!(memo.try_lock().is_ok(), "the status memo lock is free while the form compresses");
    gzip_memoized_body(bytes)
  });
  assert_eq!(form.as_ref(), gzip_memoized_body(&plain).as_slice());
}

/// A chat file that is a FIFO with no writer, so a read of it waits in `open` until a writer arrives. Dropping the
/// guard opens that writer without waiting, and only a read parked on the FIFO accepts it.
struct ParkedChatFile(PathBuf);

impl Drop for ParkedChatFile {
  fn drop(&mut self) {
    use std::os::unix::fs::OpenOptionsExt;
    let writer = OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(&self.0);
    match writer {
      // The parked reader sees end of file once this writer closes.
      Ok(_) => {}
      // No read is parked on the FIFO: the search never reached the sweep, so there is nothing to release.
      Err(error) if error.raw_os_error() == Some(libc::ENXIO) => {}
      Err(error) => eprintln!("releasing the parked chat file failed: {error}"),
    }
  }
}

/// Replaces the session's chat file with a FIFO that has no writer. A reader of that file waits until the guard drops.
fn park_chat_file(store: &Store, session_id: &str) -> ParkedChatFile {
  let events = store.chat_events_path(session_id);
  // Creating the task wrote the session's first chat event; the FIFO takes that file's place.
  std::fs::remove_file(&events).unwrap();
  let c_path = CString::new(events.as_os_str().as_encoded_bytes()).unwrap();
  // SAFETY: `c_path` is a NUL-terminated path that lives through the call.
  let made = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
  assert_eq!(made, 0, "the chat file FIFO is created");
  ParkedChatFile(events)
}

/// A title search answers from the session metadata and the probe snapshots, so it returns while a read of a chat
/// file is parked. Both the matching session's chat file and an unrelated session's are parked: a title phase that
/// read the history of its rows, or of any other session, would wait on the FIFO.
#[tokio::test]
async fn a_title_search_answers_while_chat_file_reads_are_parked() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let titled =
    crate::test_support::create_node(&features.store, "zqx-titled", None, TaskProfile::Manager)
      .await;
  let _parked_titled = park_chat_file(&features.store, &titled.id);
  let blocked = crate::test_support::create_node(
    &features.store,
    "blocked-session",
    None,
    TaskProfile::Manager,
  )
  .await;
  let _parked_blocked = park_chat_file(&features.store, &blocked.id);

  let request =
    Request::builder().uri("/api/sessions/search?q=zqx&phase=titles").body(Body::empty()).unwrap();
  let response = tokio::time::timeout(
    Duration::from_secs(5),
    session_search(State(Arc::clone(&features)), request),
  )
  .await
  .expect("the title phase waited on a chat file read");
  let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
  assert!(String::from_utf8_lossy(&body).contains("\"zqx-titled\""));
}

/// A search answer's body, parsed.
async fn search_answer(features: &Arc<FeatureContext>, uri: &str) -> Value {
  search_answer_with_state(features, uri).await.0
}

/// A search answer's body, parsed, and the title state its response names, when it names one.
async fn search_answer_with_state(
  features: &Arc<FeatureContext>,
  uri: &str,
) -> (Value, Option<String>) {
  let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
  let response = session_search(State(Arc::clone(features)), request).await;
  let state =
    response.headers().get("x-search-title-state").map(|value| value.to_str().unwrap().to_string());
  let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
  (serde_json::from_slice(&body).unwrap(), state)
}

/// Sessions whose chat files are FIFOs, so a search blocks at each open until the test feeds it.
struct FifoChats {
  _home: GatedHome,
  features: Arc<FeatureContext>,
  unread: Vec<PathBuf>,
  /// The holders of the store while no search runs. A search's blocking work holds it once more until it ends.
  idle_holders: usize,
}

impl FifoChats {
  async fn new() -> Self {
    let (home, handles) = crate::test_support::feature_context();
    let features = Arc::clone(&handles.features);
    let mut unread = Vec::new();
    for number in 0..6 {
      let name = format!("talk-{number}");
      let meta =
        crate::test_support::create_node(&features.store, &name, None, TaskProfile::Manager).await;
      let path = features.store.chat_events_path(&meta.id);
      std::fs::create_dir_all(path.parent().unwrap()).unwrap();
      let _ = std::fs::remove_file(&path);
      let name = CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
      // SAFETY: `name` is a live C string.
      assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
      unread.push(path);
    }
    let idle_holders = Arc::strong_count(&features.store);
    Self { _home: home, features, unread, idle_holders }
  }

  /// A writer on a file a search is waiting to read, or `None` once no search runs.
  async fn reader(&mut self) -> Option<File> {
    let waited_from = Instant::now();
    loop {
      let open = |path: &PathBuf| {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(path).ok()
      };
      let waiting = self.unread.iter().enumerate().find_map(|(at, path)| Some((at, open(path)?)));
      if let Some((at, writer)) = waiting {
        self.unread.remove(at);
        return Some(writer);
      }
      if Arc::strong_count(&self.features.store) == self.idle_holders {
        return None;
      }
      assert!(waited_from.elapsed().as_secs() < 5, "a search neither opens a chat file nor ends");
      tokio::time::sleep(Duration::from_millis(1)).await;
    }
  }

  /// The writer on the first file the search just spawned opens.
  async fn first_reader(&mut self) -> File {
    // Until the search takes the store, `reader` sees no search running.
    while Arc::strong_count(&self.features.store) == self.idle_holders {
      tokio::time::sleep(Duration::from_millis(1)).await;
    }
    self.reader().await.expect("the search opens a chat file")
  }

  /// Feed `first` and every file a search opens after it. Returns how many it opened after `first`.
  async fn drain(&mut self, first: File) -> usize {
    use std::io::Write;
    let mut writer = first;
    let mut later = 0;
    loop {
      // A stopped search may close its end before this write, which then fails.
      let _ = Write::write_all(&mut writer, b"filler\n");
      drop(writer);
      match self.reader().await {
        Some(next) => writer = next,
        None => return later,
      }
      later += 1;
    }
  }

  fn search(&self, uri: &'static str) -> JoinHandle<Value> {
    let features = Arc::clone(&self.features);
    tokio::spawn(async move { search_answer(&features, uri).await })
  }
}

#[tokio::test]
async fn a_chat_search_reads_no_further_file_once_its_caller_is_gone() {
  for uri in ["/api/sessions/search?q=zqxgone&find=true", "/api/sessions/search?q=zqxgone"] {
    let mut chats = FifoChats::new().await;
    let search = chats.search(uri);
    let reading = chats.first_reader().await;
    search.abort();
    assert!(search.await.unwrap_err().is_cancelled());
    assert_eq!(chats.drain(reading).await, 0, "{uri}");
  }
}

#[tokio::test]
async fn a_second_find_reads_no_chat_file_while_one_is_reading() {
  let mut chats = FifoChats::new().await;
  let first = chats.search("/api/sessions/search?q=zqxfirst&find=true");
  let reading = chats.first_reader().await;
  let second = chats.search("/api/sessions/search?q=zqxsecond&find=true");
  let second = tokio::time::timeout(Duration::from_secs(5), second).await;
  // Feed the first search to its end before any assertion, so a failure leaves no blocked thread behind.
  let later = chats.drain(reading).await;
  first.await.unwrap();
  let second = second.expect("the second search answers while the first one reads").unwrap();
  assert_eq!(second["left_out"]["reason"], json!("busy"));
  assert_eq!(later, 5, "every other file was read once, by the first search");
}

/// Each row of a search answer's column body, keyed by the row's name: the row's cell in every column.
fn search_rows_by_name(body: &Value) -> BTreeMap<String, Value> {
  let columns = body.as_object().expect("the search answer is a column object");
  let names = body["name"].as_array().expect("the name column is an array");
  names
    .iter()
    .enumerate()
    .map(|(row, name)| {
      let cells = columns
        .iter()
        .filter(|(field, _)| !field.starts_with('$'))
        .map(|(field, column)| (field.clone(), column[row].clone()))
        .collect();
      (name.as_str().expect("a name cell is a string").to_string(), Value::Object(cells))
    })
    .collect()
}

/// A title row carries the same cells, its status marks included, in the title phase and in the full answer. The
/// active row has a pending trigger and no stored probe: the full answer's probe would mark it, so the title row must
/// not gain that mark when the full answer arrives. The archived row has no waiting history. The waiting row's flag
/// comes from the waiting source a probe reads, and a probe stores that flag between the two requests, as the sweep or
/// a poll does; the full answer still shows the cells its title phase showed.
#[tokio::test]
async fn a_title_row_has_the_same_marks_in_both_search_answers() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let active = crate::test_support::create_node(
    &features.store,
    "zqx-marks-active",
    None,
    TaskProfile::Manager,
  )
  .await;
  let trigger = PendingTrigger {
    delegate: None,
    delegate_claimed_at: None,
    id: "zqx-marks-trigger".to_string(),
    session_id: active.id.clone(),
    fire_at: UtcDateTime::parse("2026-12-18T12:00:00Z").unwrap(),
    message: "zqx wake".to_string(),
    created_at: UtcDateTime::parse("2026-12-18T09:00:00Z").unwrap(),
    status: TriggerStatus::Pending,
    fired_at: None,
    watch_targets: Vec::new(),
    fire_reason: None,
    renewed_at: Vec::new(),
  };
  charliebot_store::trigger_files::write_trigger(&features.store.session_dir(&active.id), &trigger)
    .unwrap();
  let archived = crate::test_support::create_node(
    &features.store,
    "zqx-marks-archived",
    None,
    TaskProfile::Manager,
  )
  .await;
  features.store.archive_session(&archived.id).await.unwrap();
  let waiting = crate::test_support::create_node(
    &features.store,
    "zqx-marks-waiting",
    None,
    TaskProfile::Manager,
  )
  .await;
  std::fs::write(
    features.store.session_dir(&waiting.id).join(crate::test_support::WAITING_MARKER),
    "",
  )
  .unwrap();

  let (title_body, state) =
    search_answer_with_state(&features, "/api/sessions/search?q=zqx&phase=titles").await;
  let titles = search_rows_by_name(&title_body);
  assert_eq!(titles.len(), 3, "the title phase answers the three zqx rows");
  assert_eq!(
    titles["zqx-marks-waiting"]["has_waiting_items"],
    json!(false),
    "no probe has read the row yet"
  );
  // A probe stores the waiting row's state after the title phase read it, as the sweep or a poll does.
  let rows: Vec<Arc<SessionMetadata>> =
    features.store.load_session_metas(None).unwrap().into_iter().map(Arc::new).collect();
  crate::sidebar::resolve_sidebar_state(
    &features.store,
    &features.hooks,
    &rows,
    crate::sidebar::SEARCH_ROW_FIELDS,
    true,
  )
  .unwrap();
  let probed =
    search_rows_by_name(&search_answer(&features, "/api/sessions/search?q=zqx&phase=titles").await);
  assert_eq!(
    probed["zqx-marks-waiting"]["has_waiting_items"],
    json!(true),
    "the probe stores the waiting state"
  );

  // The full request names the title state the title phase named.
  let full_uri = match &state {
    Some(state) => format!("/api/sessions/search?q=zqx&title_state={state}"),
    None => "/api/sessions/search?q=zqx".to_string(),
  };
  let full = search_rows_by_name(&search_answer(&features, &full_uri).await);
  for (name, cells) in &titles {
    assert_eq!(full.get(name), Some(cells), "{name} carries the same cells in both answers");
  }
}

/// A waiting row that no sidebar poll reads, because the sidebar lists only unscheduled sessions, gets its waiting
/// flag from the full answer's probe. The full answer keeps its title rows at the state their title phase answered,
/// so the first query shows no mark in either answer; the next title phase then reads the probe's stored state, as
/// base's full answer did for every row.
#[tokio::test]
async fn a_full_answer_probes_its_title_rows_for_the_next_title_phase() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let waiting = crate::test_support::create_node(
    &features.store,
    "zqx-probe-waiting",
    None,
    TaskProfile::Manager,
  )
  .await;
  std::fs::write(
    features.store.session_dir(&waiting.id).join(crate::test_support::WAITING_MARKER),
    "",
  )
  .unwrap();

  let (title_body, state) =
    search_answer_with_state(&features, "/api/sessions/search?q=zqx-probe&phase=titles").await;
  assert_eq!(
    search_rows_by_name(&title_body)["zqx-probe-waiting"]["has_waiting_items"],
    json!(false),
    "no probe has read the row yet"
  );
  let state = state.expect("the title phase names its state");
  let full = search_rows_by_name(
    &search_answer(&features, &format!("/api/sessions/search?q=zqx-probe&title_state={state}"))
      .await,
  );
  assert_eq!(
    full["zqx-probe-waiting"]["has_waiting_items"],
    json!(false),
    "the full answer keeps the state its title phase answered"
  );
  let next = search_rows_by_name(
    &search_answer(&features, "/api/sessions/search?q=zqx-probe&phase=titles").await,
  );
  assert_eq!(
    next["zqx-probe-waiting"]["has_waiting_items"],
    json!(true),
    "the full answer's probe stores the waiting state for the next title phase"
  );
}

/// A title state token names the process that issued it. Before the boot id a token was the counter alone, and a server
/// that restarted holds that counter for whichever search it answers first. A full answer that names the bare counter
/// is refused, not read from the state this process holds under it.
#[tokio::test]
async fn a_full_answer_refuses_a_title_state_token_without_this_boot() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  crate::test_support::create_node(&features.store, "zqx-boot-state", None, TaskProfile::Manager)
    .await;
  let (_, state) =
    search_answer_with_state(&features, "/api/sessions/search?q=zqx-boot&phase=titles").await;
  let state = state.expect("the title phase names its state");
  let counter = state.rsplit_once('-').map_or(state.as_str(), |(_, counter)| counter);
  let request = Request::builder()
    .uri(format!("/api/sessions/search?q=zqx-boot&title_state={counter}"))
    .body(Body::empty())
    .unwrap();
  let response = session_search(State(Arc::clone(&features)), request).await;
  assert_eq!(
    response.status(),
    StatusCode::UNPROCESSABLE_ENTITY,
    "a counter without this process's boot id names no title state"
  );
}

/// A status poll naming a config the server has moved past gets the current fingerprint and tables. A poll naming the
/// current one, or none, gets neither, and a body memoized for it does not answer the stale page.
#[tokio::test]
async fn a_status_poll_behind_the_config_gets_the_current_model_tables() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let node =
    crate::test_support::create_node(&features.store, "status-config", None, TaskProfile::Manager)
      .await;
  let status = |query: String| {
    let features = Arc::clone(&features);
    let uri = format!("/api/sessions/status?ids={}{query}", node.id);
    async move {
      let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
      crate::test_support::answer(session_status(State(features), request).await).await.1
    }
  };
  let current = crate::shell_config::shell_config(&features).expect("the shell config builds");

  let unnamed = status(String::new()).await;
  let level = status(format!("&config={}", current.fingerprint)).await;
  let behind = status("&config=behind".to_string()).await;

  assert!(unnamed.get("config").is_none() && level.get("config").is_none());
  assert_eq!(behind["config"]["fingerprint"], current.fingerprint.as_str());
  assert_eq!(behind["config"]["tables"], current.tables);
}

/// `find=true` matches names and goals over archived sessions too, leaves those out of its chat-text answer, and gives
/// one line per row.
#[tokio::test]
async fn find_matches_names_goals_and_chat_text_with_archived_sessions() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let create = async |name: &str, profile| {
    crate::test_support::create_node(&features.store, name, None, profile).await
  };
  let named = create("zqx-named", TaskProfile::Manager).await;
  // A worker's task goal is its creation name, so the rename leaves the word in the goal alone.
  let goal = create("zqx-goal", TaskProfile::Worker).await;
  features.store.rename_session(&goal.id, "plain").await.unwrap();
  features.store.archive_session(&named.id).await.unwrap();
  let chat = create("talker", TaskProfile::Manager).await;
  let message = json!({"type": "user", "content": "please look at the ZQX-said thing"});
  features.store.append_chat_event(&chat.id, message).await.unwrap();

  let titles = search_answer(&features, "/api/sessions/search?q=zqx&find=true&phase=titles").await;
  let found: Vec<(&str, &str)> = titles["matches"]
    .as_array()
    .unwrap()
    .iter()
    .map(|row| (row["id"].as_str().unwrap(), row["state"].as_str().unwrap()))
    .collect();
  assert_eq!(found, [(named.id.as_str(), "archived"), (goal.id.as_str(), "idle")]);
  assert_eq!(titles["matches"][1]["text"], json!("zqx-goal"));
  assert_eq!(titles["total"], json!(2));
  let stored = features.store.get_session(&goal.id).await.unwrap().unwrap();
  assert_ne!(stored.updated_at.to_str(), stored.created_at.to_str());
  assert_eq!(titles["matches"][1]["created_at"], json!(stored.created_at.to_str()));

  let said = search_answer(&features, "/api/sessions/search?q=zqx-said&find=true").await;
  assert_eq!(said["total"], json!(1));
  assert_eq!(said["matches"][0]["id"], json!(chat.id));
  assert_eq!(said["matches"][0]["text"], json!("please look at the ZQX-said thing"));

  for uri in ["&phase=titles", ""] {
    let none =
      search_answer(&features, &format!("/api/sessions/search?q=absent&find=true{uri}")).await;
    assert_eq!(none["total"], json!(0), "{uri}");
  }
}
