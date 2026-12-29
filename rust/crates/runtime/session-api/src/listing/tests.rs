use super::*;
use crate::listing::page_rows::{
  COLUMN_ENCODING_KEY, DELTA_ENCODING, FIRST_SCREEN_KEY, MOVE_FIELDS, PageFirstScreen,
  UNREAD_PAGE_FIELDS, UUID_ENCODING, display_backend, drop_falsy_fields, page_client_value,
};
use axum::http::{StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use charliebot_services::FeatureContext;
use charliebot_store::CreateTask;
use charliebot_store::TaskCaller;
use charliebot_store::metadata::TaskApprover;
use charliebot_store::metadata::TaskType;
use charliebot_store::metadata::{ROUND_RATINGS, UtcDateTime};
use charliebot_store::metadata::{
  RoundRating, RoundRatings, SessionMetadata, TaskProfile, TaskSpec,
};
use serde_json::json;
use uuid::Uuid;

async fn list_body(
  features: &FeatureContext,
  rows: &[Arc<SessionMetadata>],
  derived: &Arc<DerivedSidebarMap>,
  sequence_fields: &HashMap<String, Map<String, Value>>,
  memos: &SessionsListMemos,
) -> Value {
  let request = Request::builder().uri("/api/sessions/").body(Body::empty()).unwrap();
  let response =
    sessions_list_response(&request, &features.store, rows, None, derived, sequence_fields, memos);
  serde_json::from_slice(&axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap())
    .unwrap()
}

/// A listed row leaves out the fields it holds at null and keeps every field with a value, a false flag included.
#[test]
fn a_listed_row_leaves_out_the_fields_it_holds_at_null() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let row = RowInputs {
    meta: Arc::new(SessionMetadata::new("synthetic", "Null fields", TaskProfile::Manager)),
    derived: None,
    thinking_since: Value::Null,
    run_backend: None,
    display_backend: None,
    pool: None,
    listing: None,
  };
  let value = render_row(&features.store, &row, LISTING_PROJECTION).unwrap();
  let fields = value.as_object().expect("a listed row is an object");

  for field in ["cc_session_id", "task", "task_parent_id", "next_trigger_at", "thinking_since"] {
    assert!(!fields.contains_key(field), "{field} holds null, so the row leaves it out");
  }
  assert_eq!(fields["name"], "Null fields");
  assert_eq!(fields["has_unread"], false);
  assert!(fields.contains_key("created_at"));
}

/// `auto` is a pool over two options. `solo` is a single option that the pool does not name.
const POOL_ROW_CONFIG: &str = "\
backends:
  options:
    - {id: synthetic-a, label: Synthetic A, type: synthetic, model: model-a, billing: subscription}
    - {id: synthetic-b, label: Synthetic B, type: synthetic, model: model-b, billing: payg}
    - {id: solo, label: Solo, type: synthetic, model: model-solo, billing: subscription}
  pools:
    - id: auto
      label: Auto
      members: [synthetic-a, synthetic-b]
";

/// A thread-bound session's row carries its platform in the first paint's page form and in the refreshed listing.
/// A session bound to no thread carries none.
#[tokio::test]
async fn a_thread_bound_row_carries_its_platform_in_the_page_form_and_the_listing() {
  charliebot_services::thread_origin::register_origin_field("slack", "slack_origin");
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let mut thread = SessionMetadata::new("platform-thread", "Slack thread", TaskProfile::Manager);
  thread
    .extra
    .insert("slack_origin".to_string(), json!({"channel_id": "C0SYNTHETIC", "thread_ts": "1.5"}));
  let plain = SessionMetadata::new("platform-plain", "Plain", TaskProfile::Manager);
  for meta in [&thread, &plain] {
    let path = features.store.metadata_path(&meta.id);
    std::fs::create_dir_all(path.parent().expect("a metadata file has a directory"))
      .expect("a session directory");
    std::fs::write(&path, meta.to_json_string(&[], true)).expect("a metadata file");
  }
  let thread_row = Arc::new(features.store.get_session(&thread.id).await.unwrap().unwrap());
  let plain_row = Arc::new(features.store.get_session(&plain.id).await.unwrap().unwrap());
  for schema in [RowSchema::Page, RowSchema::Listing] {
    assert_eq!(schema.value(&features.store, &thread_row).unwrap()[CHANNEL_PLATFORM], "slack");
    assert!(schema.value(&features.store, &plain_row).unwrap().get(CHANNEL_PLATFORM).is_none());
  }
}

#[tokio::test]
async fn a_worker_row_names_its_pool_and_shows_a_recorded_member_only_inside_it() {
  let (_home, handles) = crate::test_support::feature_context_with_auto(POOL_ROW_CONFIG);
  let features = Arc::clone(&handles.features);
  let cases = [
    ("pooled", "auto", Some("synthetic-a")),
    ("outside", "auto", Some("solo")),
    ("single", "solo", None),
  ];
  let mut rows = Vec::new();
  for (name, backend, member) in cases {
    let meta = features
      .store
      .create_task(
        CreateTask {
          request_id: name.to_string(),
          task_parent_id: None,
          profile: TaskProfile::Worker,
          task: Some(TaskSpec { goal: name.to_string(), ..TaskSpec::default() }),
          name: Some(name.to_string()),
          backend: Some(backend.to_string()),
          group: None,
          session_id: None,
        },
        TaskCaller::System,
        Map::new(),
      )
      .await
      .expect("the worker row is created");
    if let Some(member) = member {
      let slot = Map::from_iter([(POOL_MEMBER_FIELD.to_string(), json!(member))]);
      features
        .store
        .update_slot_fields(&meta.id, charliebot_agents::model_pool::OWNER, slot)
        .await
        .expect("the member is recorded");
    }
    rows.push(Arc::new(features.store.get_session(&meta.id).await.unwrap().unwrap()));
  }

  let values = listed_values(
    &features.store,
    &rows,
    &DerivedSidebarMap::new(),
    &HashMap::new(),
    LISTING_PROJECTION,
  )
  .unwrap();
  assert_eq!(values[0]["pool"], "auto");
  assert_eq!(values[0][POOL_MEMBER_FIELD], "synthetic-a");
  // The recorded member outside the pool shows no member; the pool name alone stays.
  assert_eq!(values[1]["pool"], "auto");
  assert!(values[1].get(POOL_MEMBER_FIELD).is_none());
  // A single-option worker names no pool.
  assert!(values[2].get("pool").is_none());
  // The first-screen page rows apply the same member filter.
  let paged = RowSchema::Page.value(&features.store, &rows[0]).unwrap();
  assert_eq!(paged[POOL_MEMBER_FIELD], "synthetic-a");
  let paged = RowSchema::Page.value(&features.store, &rows[1]).unwrap();
  assert!(paged[POOL_MEMBER_FIELD].is_null());
}

#[tokio::test]
async fn the_list_body_renders_again_when_a_row_input_moves() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let node =
    crate::test_support::create_node(&features.store, "memo-row", None, TaskProfile::Manager).await;
  let mut rows = vec![Arc::new(features.store.get_session(&node.id).await.unwrap().unwrap())];
  let memos = SessionsListMemos::default();
  let mut derived = Arc::new(DerivedSidebarMap::new());
  Arc::make_mut(&mut derived).insert(
    node.id.clone(),
    Arc::new(Map::from_iter([
      (HAS_RUNNING_TASKS.to_string(), Value::Bool(false)),
      (WORK_STATE.to_string(), json!("idle")),
    ])),
  );
  let sequence_fields = HashMap::new();

  let first = list_body(&features, &rows, &derived, &sequence_fields, &memos).await;
  assert_eq!(memos.state.lock().unwrap().render_calls, 1);
  assert_eq!(list_body(&features, &rows, &derived, &sequence_fields, &memos).await, first);
  assert_eq!(memos.state.lock().unwrap().render_calls, 1);
  assert_eq!(first[0]["work_state"], "idle");

  // A sidebar move rebuilds the derived map, so the memo follows the rows to their new overlays.
  let mut moved = (*derived).clone();
  moved.insert(
    node.id.clone(),
    Arc::new(Map::from_iter([
      (HAS_RUNNING_TASKS.to_string(), Value::Bool(false)),
      (WORK_STATE.to_string(), json!("waiting")),
    ])),
  );
  derived = Arc::new(moved);
  assert_eq!(
    list_body(&features, &rows, &derived, &sequence_fields, &memos).await[0]["work_state"],
    "waiting"
  );
  assert_eq!(memos.state.lock().unwrap().render_calls, 2);

  let renamed = (*rows[0]).clone();
  rows[0] = Arc::new(SessionMetadata { name: "renamed".to_string(), ..renamed });
  assert_eq!(
    list_body(&features, &rows, &derived, &sequence_fields, &memos).await[0]["name"],
    "renamed"
  );
  assert_eq!(memos.state.lock().unwrap().render_calls, 3);
}

/// The page's text expands to the row values the client reads, and a row keeps its value until an input moves.
#[tokio::test]
async fn page_text_expands_to_the_row_values_and_reuses_unchanged_rows() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let first =
    crate::test_support::create_node(&features.store, "page-text-a", None, TaskProfile::Manager)
      .await;
  crate::test_support::create_node(&features.store, "page-text-b", None, TaskProfile::Manager)
    .await;
  let memo = PageRowsMemo::default();

  let page = active_page_rows(&features.store, &features.hooks).unwrap();
  let text = active_page_json_text_timed(&features.store, &page, None, None, &memo, None).unwrap();
  assert_eq!(page_rows_of(text.as_str()), page_row_values(&features.store, &page, None));
  let rendered = memo.render_calls();
  assert_eq!(rendered, page.rows.len());

  let page = active_page_rows(&features.store, &features.hooks).unwrap();
  assert_eq!(
    active_page_json_text_timed(&features.store, &page, None, None, &memo, None).unwrap().as_str(),
    text.as_str()
  );
  assert_eq!(memo.render_calls(), rendered);

  let page = active_page_rows(&features.store, &features.hooks).unwrap();
  let active = active_page_json_text_timed(
    &features.store,
    &page,
    Some(&first.id),
    Some(&first.id),
    &memo,
    None,
  )
  .unwrap();
  assert_eq!(
    page_rows_of(active.as_str()),
    page_row_values(&features.store, &page, Some(&first.id))
  );
  assert_eq!(memo.render_calls(), rendered + 1);
}

/// A row refresh answers the rows it names in listing order, once each, and names the ids the page lost.
#[tokio::test]
async fn a_row_refresh_answers_the_named_rows_in_listing_order() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  for name in ["refresh-a", "refresh-b", "refresh-c"] {
    crate::test_support::create_node(&features.store, name, None, TaskProfile::Manager).await;
  }
  let page = active_page_rows(&features.store, &features.hooks).unwrap();
  let listed: Vec<String> = page.rows().iter().map(|row| row.id.clone()).collect();
  // The ids arrive in the order the sidebar queued them, which need not be the page's order.
  let named =
    vec![listed[2].clone(), listed[0].clone(), listed[2].clone(), "no-such-session".to_string()];

  let text = row_refresh_text(&features.store, &page, &named).unwrap();
  let body: Value = serde_json::from_str(&text).expect("the refresh body is JSON");
  let sessions = serde_json::to_string(&body["sessions"]).expect("the refresh's rows serialize");
  let answered: Vec<String> = page_rows_of(&sessions)
    .into_iter()
    .map(|row| row["id"].as_str().expect("a row names its id").to_string())
    .collect();
  assert_eq!(answered, vec![listed[0].clone(), listed[2].clone()]);
  assert_eq!(body["gone"], json!(["no-such-session"]));

  // The route reads the controller fields of the rows it names alone.
  let page = active_page_rows_for(&features.store, &features.hooks, &named).unwrap();
  assert!(page.sequence_fields().keys().all(|id| named.contains(id)));
}

/// One synthetic page: the rows in listing order, with the controller row fields the selection reads.
fn synthetic_page(
  rows: Vec<SessionMetadata>,
  sequence_fields: HashMap<String, Map<String, Value>>,
) -> PageRows {
  let rows: Arc<Vec<Arc<SessionMetadata>>> = Arc::new(rows.into_iter().map(Arc::new).collect());
  PageRows {
    index: page_row_index(&rows),
    rows,
    derived: Arc::new(DerivedSidebarMap::new()),
    sequence_fields,
  }
}

/// One session's metadata, carrying the fields the page's tree and group selection read.
fn synthetic_session(id: &str, group: Option<&str>, parent: Option<&str>) -> SessionMetadata {
  serde_json::from_value(json!({
    "id": id,
    "name": id,
    "profile": "manager",
    "group": group,
    "task_parent_id": parent,
  }))
  .expect("synthetic session metadata")
}

fn kept_ids<'a>(screen: &PageFirstScreen, page: &'a PageRows) -> Vec<&'a str> {
  screen.kept.iter().map(|&index| page.rows[index].id.as_str()).collect()
}

/// The page carries the roots a group's first screen may draw with their descendants, and each group's whole row
/// count.
#[test]
fn the_page_carries_the_roots_each_group_paints_and_each_groups_count() {
  let mut rows: Vec<SessionMetadata> =
    (1..=25).map(|n| synthetic_session(&format!("grouped-{n}"), Some("g1"), None)).collect();
  rows.push(synthetic_session("grouped-1-child", Some("g1"), Some("grouped-1")));
  rows.push(synthetic_session("keyless-1", None, None));
  let page = synthetic_page(rows, HashMap::new());

  let screen_memo = Mutex::new(None);
  let screen = PageFirstScreen::of(&page, None, &screen_memo);

  let mut expected: Vec<String> = (1..=20).map(|n| format!("grouped-{n}")).collect();
  expected.push("grouped-1-child".to_string());
  expected.push("keyless-1".to_string());
  assert_eq!(kept_ids(&screen, &page), expected);
  assert_eq!(screen.counts.get("g1"), Some(&26));
  assert_eq!(screen.counts.get(""), Some(&1));
  assert!(screen.partial);
}

/// A root with a bound schedule task always shows, and so do the open session's root and subtree.
#[test]
fn a_scheduled_root_and_the_open_sessions_tree_stay_past_the_preview() {
  let mut rows: Vec<SessionMetadata> =
    (1..=25).map(|n| synthetic_session(&format!("plain-{n}"), None, None)).collect();
  rows.push(synthetic_session("plain-24-child", None, Some("plain-24")));
  let mut scheduled = Map::new();
  scheduled.insert(SCHEDULE_TASK.to_string(), json!("nightly"));
  let sequence_fields = HashMap::from([("plain-23".to_string(), scheduled)]);
  let page = synthetic_page(rows, sequence_fields);

  let screen_memo = Mutex::new(None);
  let screen = PageFirstScreen::of(&page, Some("plain-24"), &screen_memo);

  let mut expected: Vec<String> = (1..=20).map(|n| format!("plain-{n}")).collect();
  expected.push("plain-23".to_string());
  expected.push("plain-24".to_string());
  expected.push("plain-24-child".to_string());
  assert_eq!(kept_ids(&screen, &page), expected);
  assert_eq!(screen.counts.get(""), Some(&26));
  assert!(screen.partial);
  // The shape the first render built follows the corpus, so another open session picks another root from it.
  let other = PageFirstScreen::of(&page, Some("plain-25"), &screen_memo);
  let mut other_expected: Vec<String> = (1..=20).map(|n| format!("plain-{n}")).collect();
  other_expected.push("plain-23".to_string());
  other_expected.push("plain-25".to_string());
  assert_eq!(kept_ids(&other, &page), other_expected);
  assert_eq!(other.counts.get(""), Some(&26));
}

/// A tree with a waiting row stays past the preview, so the sidebar holds every row whose leaving it must notice.
#[test]
fn a_tree_with_a_waiting_row_stays_past_the_preview() {
  let mut rows: Vec<SessionMetadata> =
    (1..=25).map(|n| synthetic_session(&format!("plain-{n}"), None, None)).collect();
  rows.push(synthetic_session("plain-24-child", None, Some("plain-24")));
  let mut page = synthetic_page(rows, HashMap::new());
  let waiting = Map::from_iter([(HAS_WAITING_ITEMS.to_string(), Value::Bool(true))]);
  page.derived =
    Arc::new(DerivedSidebarMap::from([("plain-24-child".to_string(), Arc::new(waiting))]));

  let screen = PageFirstScreen::of(&page, None, &Mutex::new(None));

  let mut expected: Vec<String> = (1..=20).map(|n| format!("plain-{n}")).collect();
  expected.push("plain-24".to_string());
  expected.push("plain-24-child".to_string());
  assert_eq!(kept_ids(&screen, &page), expected);
}

/// A sidebar with nothing hidden carries every row, and its text says the listing is complete.
#[test]
fn a_sidebar_with_nothing_hidden_carries_every_row_and_says_so() {
  let rows: Vec<SessionMetadata> =
    (1..=3).map(|n| synthetic_session(&format!("small-{n}"), None, None)).collect();
  let page = synthetic_page(rows, HashMap::new());

  let screen = PageFirstScreen::of(&page, None, &Mutex::new(None));
  assert_eq!(kept_ids(&screen, &page), vec!["small-1", "small-2", "small-3"]);
  assert_eq!(screen.counts.get(""), Some(&3));
  assert!(!screen.partial);

  let row = Arc::new(PageRowText::of(json!({"id": "small-1", "name": "small-1", "updated_at": 1})));
  let text = page_columns_text(&[row], Some(&screen), None);
  let columns: Value = serde_json::from_str(&text).expect("the page text is JSON");
  assert_eq!(columns[FIRST_SCREEN_KEY]["partial"], false);
  assert_eq!(columns[FIRST_SCREEN_KEY]["counts"][""], 3);
}

/// The compact listing carries the listing projection's columns, so the sidebar's expander restores the rows the
/// full listing sends. A repeat gzip request serves the compressed body the first one built.
#[tokio::test]
async fn the_compact_listing_carries_the_listing_columns_and_reuses_its_gzip_body() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  crate::test_support::create_node(&features.store, "compact-a", None, TaskProfile::Manager).await;
  crate::test_support::create_node(&features.store, "compact-b", None, TaskProfile::Worker).await;
  let memo = CompactListingMemo::default();
  let page = active_page_rows(&features.store, &features.hooks).unwrap();

  let identity = Request::builder().uri("/api/sessions/?compact=1").body(Body::empty()).unwrap();
  let response =
    memo.response(&identity, &features.store, &page, ListingForm::Sidebar, false, None);
  assert_eq!(response.status(), StatusCode::OK);
  let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
  let text = std::str::from_utf8(&body).expect("the identity body is UTF-8");
  assert_eq!(
    page_rows_of(text),
    projection_row_values(&features.store, &page, None, LISTING_PROJECTION, RowSchema::Listing)
  );

  let gzip_request = Request::builder()
    .uri("/api/sessions/?compact=1")
    .header(header::ACCEPT_ENCODING, "gzip")
    .body(Body::empty())
    .unwrap();
  let first = axum::body::to_bytes(
    memo
      .response(&gzip_request, &features.store, &page, ListingForm::Sidebar, false, None)
      .into_body(),
    usize::MAX,
  )
  .await
  .unwrap();
  let second = axum::body::to_bytes(
    memo
      .response(&gzip_request, &features.store, &page, ListingForm::Sidebar, false, None)
      .into_body(),
    usize::MAX,
  )
  .await
  .unwrap();
  assert_eq!(first, second, "a repeat request serves the compressed body the memo holds");
  assert_eq!(
    memo.body.lock().unwrap().as_ref().unwrap().compressed.as_ref().map(|c| &c.bytes),
    Some(&first)
  );

  let zstd_request = Request::builder()
    .uri("/api/sessions/?compact=1")
    .header(header::ACCEPT_ENCODING, "gzip, zstd")
    .body(Body::empty())
    .unwrap();
  let zstd_response =
    memo.response(&zstd_request, &features.store, &page, ListingForm::Sidebar, false, None);
  assert_eq!(zstd_response.headers()[header::CONTENT_ENCODING], "zstd");
  let zstd_body = axum::body::to_bytes(zstd_response.into_body(), usize::MAX).await.unwrap();
  let kept = memo.body.lock().unwrap();
  let kept = kept.as_ref().unwrap().compressed.as_ref().unwrap();
  assert_eq!(kept.encoding, CompressedEncoding::Zstd);
  assert_eq!(kept.bytes, zstd_body);
}

/// The move picker's column form carries the four fields its candidate walk reads, and nothing else.
#[tokio::test]
async fn the_move_listing_carries_the_fields_the_picker_reads() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let parent =
    crate::test_support::create_node(&features.store, "move-parent", None, TaskProfile::Manager)
      .await;
  let child = crate::test_support::create_node(
    &features.store,
    "move-child",
    Some(&parent.id),
    TaskProfile::Manager,
  )
  .await;
  let memo = CompactListingMemo::default();
  let page = active_page_rows(&features.store, &features.hooks).unwrap();

  let request = Request::builder().uri("/api/sessions/?compact=move").body(Body::empty()).unwrap();
  let response = memo.response(&request, &features.store, &page, ListingForm::Move, false, None);
  assert_eq!(response.status(), StatusCode::OK);
  let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
  let text = std::str::from_utf8(&body).expect("the move body is UTF-8");
  let rows = page_rows_of(text);
  let names: Vec<&str> = rows.iter().filter_map(|row| row["name"].as_str()).collect();
  assert!(
    names.contains(&"move-parent") && names.contains(&"move-child"),
    "both rows travel: {names:?}"
  );
  for row in &rows {
    let fields: Vec<&str> =
      row.as_object().expect("a row is an object").keys().map(String::as_str).collect();
    assert!(
      fields.iter().all(|field| MOVE_FIELDS.contains(field)),
      "the picker reads its own fields and the waiting flag alone: {fields:?}"
    );
    assert!(fields.contains(&"id") && fields.contains(&"name") && fields.contains(&"profile"));
    assert!(
      row["has_waiting_items"].is_boolean(),
      "every listing shape carries a boolean waiting flag"
    );
  }
  let parent_row =
    rows.iter().find(|row| row["name"] == "move-parent").expect("the parent travels");
  assert!(parent_row.get("task_parent_id").is_none(), "a root row leaves its absent parent out");
  let child_row = rows.iter().find(|row| row["name"] == "move-child").expect("the child travels");
  assert_eq!(child_row["id"], child.id);
  assert_eq!(child_row["task_parent_id"], parent.id);
}

/// A repeat page request serves the corpus the previous one built, and a session created after it joins the next
/// page. The gate every sidebar-moving fixture holds (`test_support`) keeps the other tests of this binary out of
/// the window the pointer assertions read. The test build never spawns the self-heal sweep.
#[tokio::test]
async fn a_repeat_page_read_serves_the_corpus_it_built_and_a_new_session_joins_it() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  crate::test_support::create_node(&features.store, "corpus-first", None, TaskProfile::Manager)
    .await;
  // The first read probes the new session and moves the sidebar generation, so it stores nothing. The read after it
  // resolves the overlays with every probe settled.
  let _ = active_page_rows(&features.store, &features.hooks).unwrap();
  let page = active_page_rows(&features.store, &features.hooks).unwrap();
  assert_eq!(page.rows.len(), 1);

  let again = active_page_rows(&features.store, &features.hooks).unwrap();
  assert!(
    Arc::ptr_eq(&page.rows, &again.rows),
    "a repeat read serves the row vector it already built"
  );
  assert!(
    Arc::ptr_eq(&page.derived, &again.derived),
    "a repeat read serves the overlays it already resolved"
  );

  // A rebuilt index holds an equal archive list in a new allocation. The page still serves the corpus it built.
  features.store.invalidate_tree_index();
  let rebuilt = active_page_rows(&features.store, &features.hooks).unwrap();
  assert!(
    Arc::ptr_eq(&page.rows, &rebuilt.rows),
    "a rebuilt index with the same archive ids serves the corpus the previous read built"
  );

  let late =
    crate::test_support::create_node(&features.store, "corpus-late", None, TaskProfile::Manager)
      .await;

  let page = active_page_rows(&features.store, &features.hooks).unwrap();
  assert!(
    page.rows.iter().any(|row| row.id == late.id),
    "the page corpus lists the session created after it was read"
  );
}

/// A repeat listing read serves the corpus the previous one built, and a session created after it joins the next
/// listing. The gate every sidebar-moving fixture holds (`test_support`) keeps the other tests of this binary out
/// of the window the pointer assertions read. The test build never spawns the self-heal sweep.
#[tokio::test]
async fn a_repeat_listing_read_serves_the_corpus_it_built_and_a_new_session_joins_it() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  crate::test_support::create_node(&features.store, "active-first", None, TaskProfile::Manager)
    .await;
  // The first read probes the new session and moves the sidebar generation, so it stores nothing. The read after it
  // resolves the overlays with every probe settled.
  let _ = active_listing_corpus(&features.store, &features.hooks).unwrap();
  let corpus = active_listing_corpus(&features.store, &features.hooks).unwrap();
  assert_eq!(corpus.rows.len(), 1);

  let again = active_listing_corpus(&features.store, &features.hooks).unwrap();
  assert!(
    Arc::ptr_eq(&corpus.derived, &again.derived),
    "a repeat read serves the overlays it already resolved"
  );
  assert!(
    Arc::ptr_eq(&corpus.rows[0], &again.rows[0]),
    "a repeat read serves the rows it already built"
  );

  let late =
    crate::test_support::create_node(&features.store, "active-late", None, TaskProfile::Manager)
      .await;

  let corpus = active_listing_corpus(&features.store, &features.hooks).unwrap();
  assert!(
    corpus.rows.iter().any(|row| row.id == late.id),
    "the listing corpus lists the session created after it was read"
  );
}

/// The page corpus over given rows, with the controller fields that a listing supplies for each row.
fn page_rows_over(rows: Vec<Arc<SessionMetadata>>) -> PageRows {
  let sequence_fields = rows.iter().map(|row| (row.id.clone(), Map::new())).collect();
  let rows: Arc<Vec<Arc<SessionMetadata>>> = Arc::new(rows);
  PageRows {
    index: page_row_index(&rows),
    rows,
    derived: Arc::new(DerivedSidebarMap::new()),
    sequence_fields,
  }
}

/// A page row keeps its values and leaves out every field the client reads as falsy.
#[tokio::test]
async fn a_page_row_omits_the_falsy_fields_and_keeps_the_rest() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let meta =
    crate::test_support::create_node(&features.store, "falsy-row", None, TaskProfile::Manager)
      .await;
  let memo = PageRowsMemo::default();
  let rows: Arc<Vec<Arc<SessionMetadata>>> = Arc::new(vec![Arc::new(meta.clone())]);
  let page = PageRows {
    index: page_row_index(&rows),
    rows,
    derived: Arc::new(DerivedSidebarMap::new()),
    sequence_fields: HashMap::new(),
  };

  let text = active_page_json_text_timed(&features.store, &page, None, None, &memo, None).unwrap();
  let rows = page_rows_of(text.as_str());
  let row = rows[0].as_object().expect("a page row is an object");
  // The row writer fills these with null, false or zero, so the client would read them as falsy either way.
  for omitted in [SCHEDULE_TASK, "cc_session_id", "has_unread", "pending_trigger_count"] {
    assert!(!row.contains_key(omitted), "{omitted} is falsy and stays out of the page row");
  }
  // No page client reads these. The sidebar and session views never touch a row's creation time or schema
  // version, and an absent rating map reads like the empty one this row holds.
  let omitted_fields = UNREAD_PAGE_FIELDS.iter().copied().chain([ROUND_RATINGS]);
  for omitted in omitted_fields {
    assert!(!row.contains_key(omitted), "{omitted} is not a field the page's client reads");
  }
  assert_eq!(row["id"], json!(meta.id));
  assert_eq!(row["name"], json!("falsy-row"));
  assert_eq!(row["profile"], json!("manager"));
  // The waiting flag is a boolean on every page row, and the client reads it for the waiting marker, so a false
  // flag stays in the row.
  assert_eq!(
    row[HAS_WAITING_ITEMS],
    json!(false),
    "the page row carries the waiting flag as a boolean"
  );
  // The page lists active sessions only, and the client reads an absent status as active.
  assert!(!row.contains_key("status"), "the page's rows carry the status its listing fixes");
  assert_eq!(
    row[UPDATED_AT_FIELD],
    json!(meta.updated_at.into_inner().unix_timestamp().div_euclid(60)),
    "the page carries a row's time as epoch minutes"
  );
}

/// The full listing and the first screen both carry a viewed row's view time, which the sidebar's quiet fold reads.
#[tokio::test]
async fn the_full_and_first_screen_listings_carry_a_rows_view_time() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  crate::test_support::create_node(&features.store, "viewed-row", None, TaskProfile::Manager).await;
  let page = active_page_rows(&features.store, &features.hooks).unwrap();
  let id = page.rows[0].id.clone();
  let viewed = features.store.record_viewed(&id).await.unwrap().unwrap();
  let minute = viewed.last_viewed_at.unwrap().into_inner().unix_timestamp().div_euclid(60);
  let page = active_page_rows(&features.store, &features.hooks).unwrap();

  for scope in [PageRowsScope::EveryRow, PageRowsScope::FirstScreen { active: None }] {
    let text = page_json_text(
      &features.store,
      &page,
      None,
      scope,
      &PageRowsMemo::default(),
      PAGE_PROJECTION,
      RowSchema::Page,
      None,
    )
    .unwrap();
    assert_eq!(page_rows_of(text.as_str())[0]["last_viewed_at"], json!(minute));
  }
}

/// The first page and the starred list carry the plan flag, and a flag that changes alone gives a new body.
#[tokio::test]
async fn a_page_row_carries_the_plan_flag_and_follows_a_change_of_it_alone() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let meta =
    crate::test_support::create_node(&features.store, "plan-row", None, TaskProfile::Manager).await;
  let mut page = page_rows_over(vec![Arc::new(meta.clone())]);

  for projection in [PAGE_PROJECTION, STARRED_PROJECTION] {
    let memo = PageRowsMemo::default();
    for pending in [false, true, false] {
      let fields = Map::from_iter([(HAS_PENDING_PLAN_APPROVAL.to_string(), json!(pending))]);
      page.derived = Arc::new(HashMap::from([(meta.id.clone(), Arc::new(fields))]));
      let text = page_json_text(
        &features.store,
        &page,
        None,
        PageRowsScope::FirstScreen { active: None },
        &memo,
        projection,
        RowSchema::Page,
        None,
      )
      .unwrap();
      let cell = page_rows_of(text.as_str())[0].get(HAS_PENDING_PLAN_APPROVAL).cloned();
      assert_eq!(cell, pending.then(|| json!(true)));
    }
  }
}

/// The page's own form of a row's time and defaults.
#[test]
fn a_page_row_time_is_epoch_minutes_and_an_idle_work_state_stays_out() {
  let updated_at = UtcDateTime::parse("2026-03-19T23:54:31Z").unwrap();
  let mut meta = SessionMetadata::new("synthetic", "row", TaskProfile::Manager);
  meta.updated_at = updated_at;
  meta.created_at = updated_at;
  let mut row = json!({"id": "synthetic", "status": "active", "work_state": "idle"});

  compact_page_fields(&mut row, &meta);

  assert_eq!(
    row,
    json!({"id": "synthetic", "updated_at": 29_566_074_i64, "created_at": 29_566_074_i64})
  );

  let mut moving = json!({"id": "synthetic", "status": "active", "work_state": "waiting"});
  compact_page_fields(&mut moving, &meta);
  assert_eq!(
    moving["work_state"],
    json!("waiting"),
    "a moving row keeps the state its indicator paints"
  );
}

/// A session the user rated keeps its ratings: only an empty map is left out of the page row.
#[tokio::test]
async fn a_page_row_keeps_the_round_ratings_it_holds() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let meta =
    crate::test_support::create_node(&features.store, "rated-row", None, TaskProfile::Manager)
      .await;
  let mut round_ratings = RoundRatings::default();
  round_ratings.set("round-a".to_string(), Some(RoundRating::ThumbsUp));
  let page = page_rows_over(vec![Arc::new(SessionMetadata { round_ratings, ..meta })]);
  let memo = PageRowsMemo::default();

  let text = active_page_json_text_timed(&features.store, &page, None, None, &memo, None).unwrap();
  let rows = page_rows_of(text.as_str());
  assert_eq!(rows[0][ROUND_RATINGS], json!({"round-a": "thumbs_up"}));
}

/// The fields the client reads by value stay when their value is falsy.
#[test]
fn the_page_keeps_a_falsy_name_and_a_disabled_schedule() {
  let mut row = json!({
    "id": "synthetic",
    "name": "",
    "schedule_enabled": false,
    "has_unread": false,
    "pending_trigger_count": 0,
    "next_trigger_at": null,
  });

  drop_falsy_fields(&mut row);

  assert_eq!(row, json!({"id": "synthetic", "name": "", "schedule_enabled": false}));
}

/// A row whose inputs move while it is the active session does not serve its older text to a later request.
#[tokio::test]
async fn a_moved_active_row_does_not_serve_its_older_text() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let meta = crate::test_support::create_node(
    &features.store,
    "moved-active-row",
    None,
    TaskProfile::Manager,
  )
  .await;
  let memo = PageRowsMemo::default();

  let page = page_rows_over(vec![Arc::new(meta.clone())]);
  active_page_json_text_timed(&features.store, &page, None, None, &memo, None).unwrap();

  let renamed =
    SessionMetadata { name: "renamed while active".to_string(), has_unread: true, ..meta.clone() };
  let changed = page_rows_over(vec![Arc::new(renamed)]);
  let active_text = active_page_json_text_timed(
    &features.store,
    &changed,
    Some(&meta.id),
    Some(&meta.id),
    &memo,
    None,
  )
  .unwrap();
  let active = page_rows_of(active_text.as_str());
  assert_eq!(active[0]["name"], "renamed while active");
  assert!(active[0].get("has_unread").is_none(), "the active row renders without its unread mark");

  let ordinary_text =
    active_page_json_text_timed(&features.store, &changed, None, None, &memo, None).unwrap();
  let ordinary = page_rows_of(ordinary_text.as_str());
  assert_eq!(ordinary[0]["name"], "renamed while active");
  assert_eq!(ordinary[0]["has_unread"], true);
}

/// A run backend that lands after the page text was memoized still reaches the row, though the corpus pointers do
/// not move. The backend change bumps the derived generation, which rebuilds the overlay map the memo compares.
#[tokio::test]
async fn a_changed_run_backend_renders_into_the_page_text() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let meta = crate::test_support::create_node(
    &features.store,
    "run-backend-row",
    None,
    TaskProfile::Manager,
  )
  .await;
  let memo = PageRowsMemo::default();

  let page = active_page_rows(&features.store, &features.hooks).unwrap();
  let text = active_page_json_text_timed(&features.store, &page, None, None, &memo, None).unwrap();
  let row_of = |text: &str| -> Value {
    page_rows_of(text)
      .into_iter()
      .find(|row| row["id"] == json!(meta.id))
      .expect("the created row is in the page")
  };
  assert_eq!(row_of(text.as_str())["run_backend"], Value::Null);

  features.store.note_run_backend(&meta.id, "synthetic-backend");

  let page = active_page_rows(&features.store, &features.hooks).unwrap();
  let text = active_page_json_text_timed(&features.store, &page, None, None, &memo, None).unwrap();
  assert_eq!(row_of(text.as_str())["run_backend"], "synthetic-backend");
}

/// A page opened without a session shows the row that the rendered page puts first.
#[tokio::test]
async fn the_no_session_row_is_the_rendered_page_first_row() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  crate::test_support::create_node(&features.store, "redirect-first", None, TaskProfile::Manager)
    .await;
  crate::test_support::create_node(&features.store, "redirect-second", None, TaskProfile::Manager)
    .await;

  let page = active_page_rows(&features.store, &features.hooks).unwrap();
  let first_row = page.rows.first().map(|row| row.id.as_str());
  assert_eq!(first_page_row_id(&features.store).unwrap().as_deref(), first_row);
}

/// The row values the page's client reads, as the page's columns expand to them.
fn page_row_values(store: &Store, page: &PageRows, clear_unread: Option<&str>) -> Vec<Value> {
  projection_row_values(store, page, clear_unread, PAGE_PROJECTION, RowSchema::Page)
}

/// The row values one projection over one schema renders, as its columns expand to them.
fn projection_row_values(
  store: &Store,
  page: &PageRows,
  clear_unread: Option<&str>,
  projection: SidebarProjection,
  schema: RowSchema,
) -> Vec<Value> {
  let inputs =
    row_inputs(store, page.rows.as_slice(), &page.derived, &page.sequence_fields, projection)
      .unwrap();
  inputs
    .iter()
    .map(|row| {
      page_client_value(store, row, clear_unread == Some(row.meta.id.as_str()), projection, schema)
        .unwrap()
    })
    .collect()
}

/// The row values the page's column text carries, with each declared encoding expanded.
fn page_rows_of(text: &str) -> Vec<Value> {
  let columns: Map<String, Value> =
    serde_json::from_str(text).expect("the page text is a column object");
  let encodings =
    columns.get(COLUMN_ENCODING_KEY).and_then(Value::as_object).cloned().unwrap_or_default();
  let count = columns
    .iter()
    .filter(|(field, _)| !field.starts_with('$'))
    .map(|(_, cells)| match cells {
      Value::Array(cells) => cells.len(),
      // The `id` column's string form carries one 16-byte id per row.
      Value::String(blob) => {
        URL_SAFE_NO_PAD.decode(blob).expect("the id blob is base64url").len() / 16
      }
      Value::Null | Value::Bool(_) | Value::Number(_) | Value::Object(_) => 0,
    })
    .max()
    .unwrap_or(0);
  let mut rows = vec![Map::new(); count];
  for (field, cells) in columns {
    if field.starts_with('$') {
      continue;
    }
    let encoding = encodings.get(&field).and_then(Value::as_str);
    if encoding == Some(UUID_ENCODING)
      && let Some(blob) = cells.as_str()
    {
      let bytes = URL_SAFE_NO_PAD.decode(blob).expect("the id blob is base64url");
      for index in 0..count {
        let id = Uuid::from_slice(&bytes[index * 16..(index + 1) * 16])
          .expect("the id blob holds 16 bytes per row");
        rows[index].insert(field.clone(), Value::String(id.to_string()));
      }
      continue;
    }
    let mut running = 0i64;
    let indexed_cells = cells.as_array().expect("a column is an array").iter().enumerate();
    for (index, cell) in indexed_cells {
      if cell.is_null() {
        continue;
      }
      let value = match encoding {
        Some(UUID_ENCODING) => {
          Value::String(expand_session_id(cell.as_str().expect("an id cell is a string")))
        }
        Some(DELTA_ENCODING) => {
          running += cell.as_i64().expect("a delta cell is an integer");
          Value::from(running)
        }
        None => cell.clone(),
        Some(other) => unreachable!("the page declares no column encoding named {other}"),
      };
      rows[index].insert(field.clone(), value);
    }
  }
  rows.into_iter().map(Value::Object).collect()
}

/// The session id a [`UUID_ENCODING`] cell carries: a UUID decoded from its base64url bytes, or a `~` text id.
fn expand_session_id(cell: &str) -> String {
  let Some(encoded) = cell.strip_prefix('~') else {
    let bytes = URL_SAFE_NO_PAD.decode(cell).expect("a UUID id cell is base64url");
    return Uuid::from_slice(&bytes).expect("a UUID id cell holds 16 bytes").to_string();
  };
  encoded.to_string()
}

/// A home whose ids are all canonical UUIDs carries them as one base64url string of the 16-byte values, and the
/// expansion restores each id's text.
#[test]
fn canonical_uuid_ids_travel_as_one_base64url_string() {
  let ids = ["e870f19c-96c6-40e7-8da7-71f02b2622e3", "994a3ec8-c930-4c2c-9009-5b75d17b823d"];
  let rows: Vec<Arc<PageRowText>> = ids
    .into_iter()
    .enumerate()
    .map(|(index, id)| {
      Arc::new(PageRowText::of(json!({"id": id, "updated_at": 29_566_074 + index as i64})))
    })
    .collect();

  let text = page_columns_text(&rows, None, None);
  let bytes: Vec<u8> = ids.iter().flat_map(|id| *Uuid::parse_str(id).unwrap().as_bytes()).collect();
  assert_eq!(
    text,
    format!(
      r#"{{"$encoded":{{"id": "{UUID_ENCODING}", "updated_at": "{DELTA_ENCODING}"}},"id":"{}","updated_at":[29566074,1]}}"#,
      URL_SAFE_NO_PAD.encode(&bytes)
    )
  );
  assert_eq!(
    page_rows_of(&text),
    vec![
      json!({"id": ids[0], "updated_at": 29_566_074}),
      json!({"id": ids[1], "updated_at": 29_566_075})
    ]
  );
}

/// A home whose ids are not all canonical UUIDs carries one cell per row. A canonical UUID takes 22 base64url
/// characters, and any other id takes `~` and its text. The expansion restores both.
#[test]
fn a_canonical_uuid_id_travels_as_its_bytes_and_any_other_id_as_text() {
  let uuid = "e870f19c-96c6-40e7-8da7-71f02b2622e3";
  let rows: Vec<Arc<PageRowText>> = [uuid, "imported-chat", "E870F19C-96C6-40E7-8DA7-71F02B2622E3"]
    .into_iter()
    .enumerate()
    .map(|(index, id)| {
      Arc::new(PageRowText::of(json!({"id": id, "updated_at": 29_566_074 + index as i64})))
    })
    .collect();

  let text = page_columns_text(&rows, None, None);
  assert_eq!(
    text,
    format!(
      r#"{{"$encoded":{{"id": "{UUID_ENCODING}", "updated_at": "{DELTA_ENCODING}"}},"id":["{}","~imported-chat","~E870F19C-96C6-40E7-8DA7-71F02B2622E3"],"updated_at":[29566074,1,1]}}"#,
      URL_SAFE_NO_PAD.encode(Uuid::parse_str(uuid).unwrap().as_bytes())
    )
  );
  assert_eq!(
    page_rows_of(&text),
    vec![
      json!({"id": uuid, "updated_at": 29_566_074}),
      json!({"id": "imported-chat", "updated_at": 29_566_075}),
      json!({"id": "E870F19C-96C6-40E7-8DA7-71F02B2622E3", "updated_at": 29_566_076})
    ]
  );
}

#[tokio::test]
async fn backend_display_falls_back_to_metadata_without_reading_run_records() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let meta = crate::test_support::create_node(
    &features.store,
    "backend-read-count",
    None,
    TaskProfile::Manager,
  )
  .await;
  let record = features.store.run_metadata_path(&meta.id, "synthetic-run");
  std::fs::create_dir_all(record.parent().unwrap()).unwrap();
  std::fs::write(&record, b"this metadata must not be read").unwrap();

  let before = features.store.run_record_read_count();
  assert_eq!(run_backend(&features.store, &meta).unwrap(), None);
  assert_eq!(display_backend(&features.store, &meta).unwrap(), Some(meta.backend.clone()));
  assert_eq!(features.store.run_record_read_count() - before, 0);
}

#[test]
fn listing_fields_remove_schedule_values_and_append_controller_fields() {
  let mut value = json!({"schedule_cron": null, "name": "Synthetic", "schedule_enabled": null});
  let mut fields = Map::new();
  fields.insert("schedule_cron".to_string(), json!("0 8 * * *"));
  fields.insert("sequence_state".to_string(), json!("ready"));
  apply_listing_fields(&mut value, fields);
  let mut expected = json!({
    "name": "Synthetic",
    "schedule_cron": "0 8 * * *",
    "sequence_state": "ready"
  });
  expected[SCHEDULE_TASK] = Value::Null;
  assert_eq!(value, expected);
}

#[test]
fn response_projection_removes_only_task_goal() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  let mut meta = SessionMetadata::new("synthetic", "Synthetic", TaskProfile::Manager);
  meta.task = Some(TaskSpec {
    task_type: Some(TaskType::Implement),
    goal: "private goal".to_string(),
    repo_path: None,
    base_branch: None,
    keep_worktree: false,
    cold_read: None,
    approver: TaskApprover::User,
    improve_host: None,
    needs_images: false,
    force_push_branch: None,
  });
  let value = metadata_value(&features.store, &meta).unwrap();
  assert!(value["task"].get("goal").is_none());
  assert_eq!(value["task"]["task_type"], "implement");
  // The page row drops the goal too, and keeps the rest of the stored task.
  let page = RowSchema::Page.value(&features.store, &meta).unwrap();
  assert!(page["task"].get("goal").is_none());
  assert_eq!(page["task"]["task_type"], "implement");
}

#[test]
fn the_whole_listing_form_compresses_with_the_state_unlocked_and_keeps_it() {
  let memos = SessionsListMemos::default();
  let derived: Arc<DerivedSidebarMap> = Arc::default();
  let body = Bytes::from_static(b"[{\"name\":\"a\"}]");
  memos.state.lock().expect("the test holds the only lock").whole_body = Some(WholeListingBody {
    source: ListingSource::of(&[], None, &derived, &HashMap::new()),
    inputs: Vec::new(),
    body: body.clone(),
    tag: entity_tag(&body),
    compressed: None,
  });
  let state = memos.state.lock().expect("the test holds the only lock");
  let form = kept_whole_form(&memos, state, CompressedEncoding::Gzip, |plain| {
    assert!(memos.state.try_lock().is_ok(), "the state lock is free while the form compresses");
    gzip_memoized_body(plain)
  });
  assert_eq!(form.as_ref(), gzip_memoized_body(&body).as_slice());
  let kept = memos
    .state
    .lock()
    .expect("the test holds the only lock")
    .whole_body
    .as_ref()
    .and_then(|whole| CachedEncoding::held(&whole.compressed, CompressedEncoding::Gzip));
  assert_eq!(kept, Some(form));
}

/// The session list reads its rows inside the slow-request line's record, so the read leaves that record armed.
#[tokio::test]
async fn the_row_read_notes_into_the_callers_request_record() {
  let (_home, handles) = crate::test_support::feature_context();
  let features = Arc::clone(&handles.features);
  crate::test_support::create_node(&features.store, "probed", None, TaskProfile::Manager).await;

  let (page, probe) =
    charliebot_store::request_probe::collect(|| active_page_rows(&features.store, &features.hooks));
  page.unwrap();

  assert!(probe.sidebar_rows_probed.is_some(), "the probe parts reach the caller's record");
  assert!(probe.sequence_fields.is_some(), "a lap after the corpus read still records");
}
