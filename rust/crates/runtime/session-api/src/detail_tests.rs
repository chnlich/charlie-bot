use charliebot_services::held_run_hooks::HeldRunReason;
use charliebot_store::metadata::TaskProfile;
use flate2::read::GzDecoder;
use std::collections::HashMap;
use std::fs;
use std::fs::OpenOptions;
use std::io::Write;
use tokio::runtime::Builder;
use uuid::Uuid;

use charliebot_artifacts::plans;
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types::is_user_or_summon_message;
use charliebot_core::test_support::{RecordedEvents, install_events};
use charliebot_services::RuntimeHooks;

use charliebot_store::for_you::{self, FOR_YOU_MAX_JSON_BYTES, FOR_YOU_MAX_ROWS};
use charliebot_store::run_records::RunKind;
use charliebot_store::trigger_files::{PendingTrigger, TriggerStatus};
use charliebot_store::{CompactValue, CreateTask, SESSION_NOT_FOUND_DETAIL, TaskCaller};

use charliebot_compat::compression::{gzip_level_four, zstd_request_body};

use super::*;
use crate::Handles;
use crate::test_support::{
  answer, create_node, feature_context, feature_context_with_auto,
  feature_context_with_production_plans,
};

const AUTO_CONFIG: &str = "\
backends:
  options:
    - {id: synthetic-a, label: Synthetic A, type: synthetic, model: model-a, billing: subscription}
    - {id: synthetic-b, label: Synthetic B, type: synthetic, model: model-b, billing: payg}
  pools:
    - id: auto
      label: Auto
      rule: priority
      members:
        - synthetic-a
        - synthetic-b
";

#[tokio::test]
async fn the_session_detail_returns_the_pool_member_and_lists_the_pools_switchable() {
  let (_home, handles) = feature_context_with_auto(AUTO_CONFIG);
  let features = Arc::clone(&handles.features);
  let meta = features
    .store
    .create_task(
      CreateTask {
        request_id: "auto-detail".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Auto detail".to_string()),
        backend: Some("auto".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      Map::new(),
    )
    .await
    .expect("the auto session is created");
  features
    .store
    .update_slot_fields(
      &meta.id,
      charliebot_agents::model_pool::OWNER,
      Map::from_iter([("pool_member".to_string(), json!("synthetic-a"))]),
    )
    .await
    .expect("the member is recorded");

  let payload = charliebot_agents::pool_display::session_detail_shown(&features.store, &meta.id)
    .expect("the detail reads");
  assert_eq!(payload["backend"], "auto");
  assert_eq!(payload["pool_member"], "synthetic-a");

  // A recorded member the pool no longer lists is not shown; the pool name still is.
  features
    .store
    .update_slot_fields(
      &meta.id,
      charliebot_agents::model_pool::OWNER,
      Map::from_iter([("pool_member".to_string(), json!("retired"))]),
    )
    .await
    .expect("the member is recorded");
  let payload = charliebot_agents::pool_display::session_detail_shown(&features.store, &meta.id)
    .expect("the detail reads");
  assert_eq!(payload["backend"], "auto");
  assert_eq!(payload["pool_member"], Value::Null);

  let cfg = features.config.get().expect("the test config loads");
  let backend = active_backend_payload(&features.store, &meta, &cfg).expect("the backend reads");
  assert_eq!(backend["active_backend"], "auto");
  assert_eq!(backend["switchable_backends"], json!(["synthetic-a", "synthetic-b", "auto"]));
}

#[tokio::test]
async fn a_session_on_a_plain_option_lists_the_pools_when_pools_are_configured() {
  let (_home, handles) = feature_context_with_auto(AUTO_CONFIG);
  let features = Arc::clone(&handles.features);
  let meta = create_node(&features.store, "plain-option-node", None, TaskProfile::Manager).await;
  let cfg = features.config.get().expect("the test config loads");

  let backend = active_backend_payload(&features.store, &meta, &cfg).expect("the backend reads");
  assert_eq!(backend["active_backend"], "synthetic-a");
  assert_eq!(backend["switchable_backends"], json!(["synthetic-a", "synthetic-b", "auto"]));
}

/// A config with two pools: the priority pool `auto` and the rotate pool `light`.
const TWO_POOLS_CONFIG: &str = "\
backends:
  options:
    - {id: synthetic-a, label: Synthetic A, type: synthetic, model: model-a, billing: subscription}
    - {id: synthetic-b, label: Synthetic B, type: synthetic, model: model-b, billing: payg}
  pools:
    - id: auto
      label: Auto
      rule: priority
      members:
        - synthetic-a
        - synthetic-b
    - id: light
      label: Light
      rule: rotate
      members: [synthetic-b]
";

#[tokio::test]
async fn a_session_on_a_plain_option_lists_every_pool_as_switchable() {
  let (_home, handles) = feature_context_with_auto(TWO_POOLS_CONFIG);
  let features = Arc::clone(&handles.features);
  let meta = create_node(&features.store, "two-pools-node", None, TaskProfile::Manager).await;
  let cfg = features.config.get().expect("the test config loads");

  let backend = active_backend_payload(&features.store, &meta, &cfg).expect("the backend reads");
  assert_eq!(backend["active_backend"], "synthetic-a");
  assert_eq!(
    backend["switchable_backends"],
    json!(["synthetic-a", "synthetic-b", "auto", "light"])
  );
}

/// The two-pools config with one option and one pool hidden from the pickers.
const VISIBILITY_CONFIG: &str = "\
backends:
  options:
    - {id: synthetic-a, label: Synthetic A, type: synthetic, model: model-a, billing: subscription}
    - {id: synthetic-b, label: Synthetic B, type: synthetic, model: model-b, billing: payg, visible: false}
  pools:
    - id: auto
      label: Auto
      rule: priority
      members:
        - synthetic-a
        - synthetic-b
    - id: light
      label: Light
      rule: rotate
      visible: false
      members: [synthetic-b]
";

/// The pickers list only the visible entries: the hidden option and the hidden pool stay out, and the
/// visible option and pool stay in config order.
#[tokio::test]
async fn a_switch_list_drops_the_hidden_option_and_the_hidden_pool() {
  let (_home, handles) = feature_context_with_auto(VISIBILITY_CONFIG);
  let features = Arc::clone(&handles.features);
  let meta = create_node(&features.store, "visibility-node", None, TaskProfile::Manager).await;
  let cfg = features.config.get().expect("the test config loads");

  let backend = active_backend_payload(&features.store, &meta, &cfg).expect("the backend reads");
  assert_eq!(backend["active_backend"], "synthetic-a");
  assert_eq!(backend["switchable_backends"], json!(["synthetic-a", "auto"]));
}

/// A session whose active backend is a hidden entry still shows it. The hidden active stays in the
/// list as the current value, while the other hidden entries stay out.
#[tokio::test]
async fn a_session_on_a_hidden_option_still_shows_it_as_its_current_value() {
  let (_home, handles) = feature_context_with_auto(VISIBILITY_CONFIG);
  let features = Arc::clone(&handles.features);
  let meta = features
    .store
    .create_task(
      CreateTask {
        request_id: "hidden-active-node".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Hidden active".to_string()),
        backend: Some("synthetic-b".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      Map::new(),
    )
    .await
    .expect("the hidden-active node");
  let cfg = features.config.get().expect("the test config loads");

  let backend = active_backend_payload(&features.store, &meta, &cfg).expect("the backend reads");
  assert_eq!(backend["active_backend"], "synthetic-b");
  assert_eq!(backend["switchable_backends"], json!(["synthetic-a", "synthetic-b", "auto"]));
}

/// The same exemption covers a hidden pool: a session running it lists it as current, and the visible
/// pool stays offered.
#[tokio::test]
async fn a_session_on_a_hidden_pool_still_shows_it_as_its_current_value() {
  let (_home, handles) = feature_context_with_auto(VISIBILITY_CONFIG);
  let features = Arc::clone(&handles.features);
  let meta = features
    .store
    .create_task(
      CreateTask {
        request_id: "hidden-pool-node".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Hidden pool".to_string()),
        backend: Some("light".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      Map::new(),
    )
    .await
    .expect("the hidden-pool node");
  let cfg = features.config.get().expect("the test config loads");

  let backend = active_backend_payload(&features.store, &meta, &cfg).expect("the backend reads");
  assert_eq!(backend["active_backend"], "light");
  assert_eq!(backend["switchable_backends"], json!(["synthetic-a", "auto", "light"]));
}

#[tokio::test]
async fn without_pools_the_switch_list_holds_the_options_only() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta = create_node(&features.store, "plain-no-pool-node", None, TaskProfile::Manager).await;
  let cfg = features.config.get().expect("the test config loads");

  let backend = active_backend_payload(&features.store, &meta, &cfg).expect("the backend reads");
  assert_eq!(backend["switchable_backends"], json!(["synthetic-a", "synthetic-b"]));
}

#[tokio::test]
async fn a_session_on_an_unconfigured_backend_lists_its_id_first() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta = features
    .store
    .create_task(
      CreateTask {
        request_id: "unconfigured-backend-node".to_string(),
        task_parent_id: None,
        profile: TaskProfile::Manager,
        task: None,
        name: Some("Unconfigured backend".to_string()),
        backend: Some("gone-id".to_string()),
        group: None,
        session_id: None,
      },
      TaskCaller::System,
      Map::new(),
    )
    .await
    .expect("the node");
  let cfg = features.config.get().expect("the test config loads");

  let backend = active_backend_payload(&features.store, &meta, &cfg).expect("the backend reads");
  assert_eq!(backend["active_backend"], "gone-id");
  assert_eq!(backend["switchable_backends"], json!(["gone-id", "synthetic-a", "synthetic-b"]));
}

fn run(id: &str, inputs: &[&str], pid: Option<u32>) -> RunRecord {
  RunRecord {
    charliebot_home: None,
    id: id.to_string(),
    session_id: "worker".to_string(),
    kind: RunKind::Work,
    input_event_ids: inputs.iter().map(|id| id.to_string()).collect(),
    task_spec_hash: None,
    task_spec_ref: None,
    prompt_snapshot_ref: None,
    retry_of_run_id: None,
    review_of_run_id: None,
    backend: None,
    model: None,
    native_session_id: None,
    pid,
    pid_start: None,
    started_at: None,
    ended_at: None,
    exit_code: None,
    error: None,
    repo_path: None,
    base_branch: None,
    branch_name: None,
    worktree_path: None,
    work_commits: None,
    review_start_sha: None,
    force_push_start_sha: None,
    sequence_ref: None,
    raw_log_ref: None,
    events_ref: None,
    result_ref: None,
    claimed_at: None,
    held_since: None,
  }
}

/// The body a bootstrap request answers with.
pub(super) async fn bootstrap_body(
  handles: &Arc<Handles>,
  session_id: &str,
  gzip: bool,
) -> Vec<u8> {
  let mut request = Request::builder().uri("/bootstrap");
  if gzip {
    request = request.header(header::ACCEPT_ENCODING, "gzip");
  }
  let response = session_bootstrap(
    State(Arc::clone(&handles.features)),
    State(SessionRouteState(Arc::clone(handles))),
    AxumPath(session_id.to_string()),
    request.body(Body::empty()).expect("the bootstrap request builds"),
  )
  .await;
  axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("bootstrap body").to_vec()
}

/// The payload object a fresh bootstrap request answers with: the payload with the live state the route reads now.
fn fresh_payload(
  handles: &Arc<Handles>,
  cfg: &Arc<CharlieBotConfig>,
  meta: &SessionMetadata,
) -> Value {
  let mut value =
    build_bootstrap_payload(&handles.features.store, &handles.features.hooks, cfg, meta)
      .unwrap()
      .value;
  live_state(&handles.usage, &handles.features, meta)
    .unwrap()
    .insert_into(value.as_object_mut().expect("the bootstrap payload is an object"));
  value
}

/// The bootstrap's body memo: a repeat serves the body it built until an event moves the projection. The first
/// gzip answer deflates that body once, while later ones reuse the stored gzip.
#[tokio::test]
async fn a_repeat_bootstrap_serves_its_body_until_an_event_moves_the_projection() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let cfg = features.config.get().expect("the test config loads");
  let meta =
    crate::test_support::create_node(&features.store, "gzip-bootstrap", None, TaskProfile::Manager)
      .await;
  features
    .store
    .append_chat_event(&meta.id, json!({"type": "user", "content": "a question for the gzip memo"}))
    .await
    .unwrap();
  let plain = bootstrap_body(&handles, &meta.id, false).await;
  assert_eq!(
    bootstrap_body(&handles, &meta.id, false).await,
    plain,
    "an unchanged payload keeps its body"
  );

  let before = charliebot_compat::compression::level_one_bytes_deflated();
  let first = bootstrap_body(&handles, &meta.id, true).await;
  assert_eq!(
    charliebot_compat::compression::level_one_bytes_deflated() - before,
    plain.len() as u64,
    "the first gzip answer deflates exactly the plain body"
  );

  let before = charliebot_compat::compression::level_one_bytes_deflated();
  let second = bootstrap_body(&handles, &meta.id, true).await;
  assert_eq!(charliebot_compat::compression::level_one_bytes_deflated() - before, 0);
  assert_eq!(first, second, "the memo serves the stored gzip bytes");

  let zstd_request = Request::builder()
    .uri("/bootstrap")
    .header(header::ACCEPT_ENCODING, "gzip, zstd")
    .body(Body::empty())
    .expect("the zstd bootstrap request builds");
  let zstd_response = session_bootstrap(
    State(Arc::clone(&features)),
    State(SessionRouteState(Arc::clone(&handles))),
    AxumPath(meta.id.clone()),
    zstd_request,
  )
  .await;
  assert_eq!(zstd_response.headers()[header::CONTENT_ENCODING], "zstd");
  let zstd_bytes =
    axum::body::to_bytes(zstd_response.into_body(), usize::MAX).await.expect("zstd body");
  assert_eq!(
    zstd_bytes.as_ref(),
    zstd_request_body(&plain),
    "the bootstrap answer is served at the request level"
  );
  assert_eq!(zstd::decode_all(&zstd_bytes[..]).unwrap(), plain);

  features
    .store
    .append_chat_event(
      &meta.id,
      json!({"type": "assistant", "content": "a reply that moves the projection"}),
    )
    .await
    .unwrap();
  let after = bootstrap_body(&handles, &meta.id, false).await;
  let fresh = charliebot_compat::json::fast_json_bytes(&fresh_payload(&handles, &cfg, &meta));
  assert_ne!(after, plain, "a new event rebuilds the body");
  assert_eq!(after, fresh, "the rebuilt body matches a fresh payload");
}

/// A bootstrap request leaves one `bootstrap_phases` event per request: the spawn, live-state, payload and
/// compression phases, the memo states and the byte counts — and no session content.
#[tokio::test]
async fn a_bootstrap_request_leaves_a_bootstrap_phases_event() {
  let recorded = RecordedEvents::default();
  let _capture = install_events(Arc::new(recorded.clone()));
  let (_home, handles) = feature_context();
  let meta = crate::test_support::create_node(
    &handles.features.store,
    "phases-bootstrap",
    None,
    TaskProfile::Manager,
  )
  .await;
  handles
    .features
    .store
    .append_chat_event(&meta.id, json!({"type": "user", "content": "a question for the phases"}))
    .await
    .unwrap();

  let built = bootstrap_body(&handles, &meta.id, false).await;
  let held = bootstrap_body(&handles, &meta.id, false).await;
  assert_eq!(held, built, "the memo hit answers with the built response");

  let events = recorded.events();
  let phases = events
    .iter()
    .filter(|event| event.get("message").is_some_and(|name| name == "bootstrap_phases"))
    .collect::<Vec<_>>();
  assert_eq!(phases.len(), 2, "each request leaves one event: {events:?}");
  for name in [
    "session_id",
    "spawn_queue_ms",
    "blocking_return_ms",
    "total_blocking_ms",
    "live_state_ms",
    "bootstrap_inputs_ms",
    "bootstrap_status_lock_wait_ms",
    "bootstrap_memo_wait_ms",
    "bootstrap_memo_hit",
    "bootstrap_build_ms",
    "bootstrap_body_ms",
    "bootstrap_bytes",
    "compression_ms",
    "encoding",
    "identity_bytes",
    "compressed_bytes",
    "error",
  ] {
    assert!(phases[0].contains_key(name), "the event has no {name} field: {:?}", phases[0]);
  }
  // The recorder debug-formats every field, so the id arrives quoted.
  assert_eq!(phases[0]["session_id"], format!("\"{}\"", meta.id));
  assert_eq!(phases[0]["bootstrap_memo_hit"], "Some(false)", "a fresh session misses the memo");
  assert_eq!(phases[0]["error"], "None");
  assert_eq!(phases[0]["encoding"], "Some(\"identity\")");
  assert_eq!(phases[1]["error"], "None");
}

/// The page bootstrap memo serves the text it built until an event moves the projection, then rebuilds it.
///
/// The text is the payload's Jinja `tojson` bytes, so a page that substitutes it carries the bytes the template's
/// `tojson` filter would have written.
#[tokio::test]
async fn a_page_bootstrap_keeps_its_text_until_an_event_moves_the_projection() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta =
    crate::test_support::create_node(&features.store, "page-bootstrap", None, TaskProfile::Manager)
      .await;
  features
    .store
    .append_chat_event(&meta.id, json!({"type": "user", "content": "a question for the page"}))
    .await
    .unwrap();
  let memo = PageBootstrapMemo::default();
  let cfg = features.config.get().expect("the test config loads");
  let page_bootstrap_text = |memo: &PageBootstrapMemo| {
    let live = live_state(&handles.usage, &features, &meta).unwrap();
    page_bootstrap(memo, &features.store, &features.hooks, &cfg, &meta, &live).unwrap()
  };

  let first = page_bootstrap_text(&memo);
  let payload = fresh_payload(&handles, &cfg, &meta);
  assert_eq!(first.text.as_str(), charliebot_compat::jinja::tojson_text(&payload));
  assert_eq!(*first.session, payload["session"]);

  let repeat = page_bootstrap_text(&memo);
  assert!(Arc::ptr_eq(&first.text, &repeat.text), "an unchanged payload keeps its text");
  assert_eq!(repeat.pending_draft, first.pending_draft);

  features
    .store
    .append_chat_event(&meta.id, json!({"type": "assistant", "content": "an answer for the page"}))
    .await
    .unwrap();
  let after = page_bootstrap_text(&memo);
  let payload_after = fresh_payload(&handles, &cfg, &meta);
  assert_eq!(after.text.as_str(), charliebot_compat::jinja::tojson_text(&payload_after));
  assert_ne!(after.text.as_str(), first.text.as_str(), "a new event rebuilds the text");
}

/// A reader who moves between two sessions and comes back is served the payload the page built before, because one
/// session's payload no longer displaces the other's.
#[tokio::test]
async fn a_page_bootstrap_keeps_the_sessions_it_served_before() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let first = crate::test_support::create_node(
    &features.store,
    "page-bootstrap-a",
    None,
    TaskProfile::Manager,
  )
  .await;
  let second = crate::test_support::create_node(
    &features.store,
    "page-bootstrap-b",
    None,
    TaskProfile::Manager,
  )
  .await;
  let memo = PageBootstrapMemo::default();
  let cfg = features.config.get().expect("the test config loads");
  let served = |session: &SessionMetadata| {
    let live = live_state(&handles.usage, &features, session).unwrap();
    page_bootstrap(&memo, &features.store, &features.hooks, &cfg, session, &live)
  };

  let first_a = served(&first).unwrap();
  let first_b = served(&second).unwrap();
  let again_a = served(&first).unwrap();
  let again_b = served(&second).unwrap();
  assert!(!Arc::ptr_eq(&first_a.text, &first_b.text), "the two sessions build different payloads");
  assert!(
    Arc::ptr_eq(&first_a.text, &again_a.text),
    "the session opened before another one is still kept"
  );
  assert!(Arc::ptr_eq(&first_b.text, &again_b.text));
  assert!(
    Arc::ptr_eq(&first_a.session, &again_a.session)
      && Arc::ptr_eq(&first_b.session, &again_b.session),
    "a served-again payload shares the session object it built instead of copying it"
  );
}

/// Deterministic incompressible-ish text: a fixed LCG over a 62-character alphabet. The gzip of one
/// slot is then a real share of its raw size, so the fixture's wire tracks its raw bytes.
fn fixture_text(seed: u64, length: usize) -> String {
  const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
  let mut state = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
  (0..length)
    .map(|_| {
      state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
      ALPHABET[(state >> 33) as usize % ALPHABET.len()] as char
    })
    .collect()
}

/// The fit drops whole turns only: the kept slots are the tail's largest turn-aligned suffix
/// whose wire fits the budget, and the newest turn always survives.
#[test]
fn a_first_screen_fit_keeps_the_largest_turn_aligned_tail_the_budget_holds() {
  let slots = 40usize;
  let turn_slots = 5usize;
  let slot_text = |index: usize| fixture_text(index as u64 + 1, 1_600);
  // `build` keeps the tail from slot `drop` on, as the payload builder's trim step does.
  let mut build = |drop: usize| -> StoreResult<Value> {
    let messages: Vec<Value> =
      (drop..slots).map(|index| json!({"role": "user", "content": slot_text(index)})).collect();
    Ok(json!({"messages": messages}))
  };
  let next_drop =
    |drop: usize| if drop + turn_slots <= slots { Some(drop + turn_slots) } else { None };
  let newest = NewestTurn { start: slots - turn_slots, last_row: slots - 1 };
  let (payload, untrimmed) = fit_first_screen_payload(&mut build, &next_drop, newest).unwrap();
  assert!(
    untrimmed > FIRST_SCREEN_WIRE_BUDGET_BYTES,
    "the fixture's full payload must exceed the budget"
  );
  let served_wire = gzip_level_one(&charliebot_compat::json::fast_json_bytes(&payload)).len();
  assert!(served_wire <= FIRST_SCREEN_WIRE_BUDGET_BYTES, "served {served_wire} over the budget");
  let kept = payload["messages"].as_array().unwrap().len();
  assert!(kept > 0 && kept < slots, "kept {kept} of {slots} slots");
  assert_eq!(kept % turn_slots, 0, "the kept slots are whole turns");
  let last = payload["messages"][kept - 1]["content"].as_str().unwrap();
  assert_eq!(last, slot_text(slots - 1), "the kept slots are the tail's last ones");
  let first = payload["messages"][0]["content"].as_str().unwrap();
  assert_eq!(first, slot_text(slots - kept), "the kept slots start at a turn boundary");
  // One turn fewer would not fit: the fit is the largest turn-aligned suffix that does.
  let one_turn_more: Vec<Value> = ((slots - kept - turn_slots)..slots)
    .map(|index| json!({"role": "user", "content": slot_text(index)}))
    .collect();
  let one_turn_more_wire = gzip_level_one(&charliebot_compat::json::fast_json_bytes(
    &json!({ "messages": one_turn_more }),
  ))
  .len();
  assert!(one_turn_more_wire > FIRST_SCREEN_WIRE_BUDGET_BYTES, "a turn more would also fit");
  let all: Vec<Value> =
    (0..slots).map(|index| json!({"role": "user", "content": slot_text(index)})).collect();
  assert_eq!(
    untrimmed,
    gzip_level_one(&charliebot_compat::json::fast_json_bytes(&json!({ "messages": all }))).len()
  );
}

/// A turn larger than the whole budget still renders whole: it is the first screen.
#[test]
fn a_single_turn_over_the_budget_still_renders() {
  let oversized = fixture_text(7, 20_000);
  let mut build = |drop: usize| -> StoreResult<Value> {
    Ok(
      json!({"messages": (drop..1).map(|_| json!({"role": "user", "content": oversized})).collect::<Vec<_>>()}),
    )
  };
  let newest = NewestTurn { start: 0, last_row: 0 };
  let (payload, untrimmed) = fit_first_screen_payload(&mut build, &|_| None, newest).unwrap();
  assert_eq!(payload["messages"].as_array().unwrap().len(), 1);
  assert!(untrimmed > FIRST_SCREEN_WIRE_BUDGET_BYTES);
}

/// Inside the newest turn, the cut keeps the largest suffix of its rows that fits, and the last row always survives.
#[test]
fn a_cut_inside_the_newest_turn_keeps_the_largest_row_suffix_that_fits() {
  let rows = 10usize;
  let row_text = |index: usize| fixture_text(index as u64 + 500, 1_600);
  let suffix = |from: usize| -> Value {
    json!({"messages": (from..rows).map(|index| json!({"role": "user", "content": row_text(index)})).collect::<Vec<_>>()})
  };
  let mut build = |drop: usize| -> StoreResult<Value> { Ok(suffix(drop)) };
  let newest = NewestTurn { start: 0, last_row: rows - 1 };
  let (payload, _) = fit_first_screen_payload(&mut build, &|_| None, newest).unwrap();
  let wire_of =
    |value: &Value| gzip_level_one(&charliebot_compat::json::fast_json_bytes(value)).len();
  let kept = payload["messages"].as_array().unwrap().len();
  assert!(wire_of(&suffix(rows - kept)) <= FIRST_SCREEN_WIRE_BUDGET_BYTES, "the kept rows fit");
  assert!(
    wire_of(&suffix(rows - kept - 1)) > FIRST_SCREEN_WIRE_BUDGET_BYTES,
    "one row more would not fit"
  );
  assert_eq!(
    payload["messages"][kept - 1]["content"],
    json!(row_text(rows - 1)),
    "the last row renders"
  );
}

/// A worker's run closes with its delivery row after the separator, so the next run starts past that row.
#[test]
fn a_worker_run_starts_past_its_delivery_row() {
  let messages = [
    json!({"role": "assistant"}),
    json!({"role": "separator"}),
    json!({"role": "run_delivery"}),
    json!({"role": "user"}),
  ];
  assert_eq!(worker_turn_start_after(&messages, 1), 3);
  assert_eq!(worker_turn_start_after(&messages[..2], 1), 2);
}

/// A last row that is over the budget alone is the first screen: the cut keeps that row and nothing older.
#[test]
fn a_last_row_over_the_budget_alone_is_kept_past_the_budget() {
  let rows = [fixture_text(1, 900), fixture_text(2, 900), fixture_text(3, 20_000)];
  let mut build = |drop: usize| -> StoreResult<Value> {
    Ok(
      json!({"messages": rows[drop..].iter().map(|text| json!({"role": "user", "content": text})).collect::<Vec<_>>()}),
    )
  };
  let newest = NewestTurn { start: 0, last_row: 2 };
  let (payload, _) = fit_first_screen_payload(&mut build, &|_| None, newest).unwrap();
  assert_eq!(payload["messages"].as_array().unwrap().len(), 1);
  assert_eq!(payload["messages"][0]["content"], json!(rows[2]));
}

/// A tail over the budget trims through the route's payload, whole turns only. The newest turn's
/// user message stays on the first screen, and the paging cursor moves onto the first kept turn,
/// where scroll-up paging picks the dropped history up.
#[tokio::test]
async fn a_bootstrap_over_the_first_screen_budget_trims_whole_turns_and_keeps_the_newest_marker() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta =
    crate::test_support::create_node(&features.store, "trim-bootstrap", None, TaskProfile::Manager)
      .await;
  let mut events = Vec::new();
  for turn in 1..=8usize {
    events.push(json!({"type": "user", "content": fixture_text(turn as u64, 1_600)}));
    let reply = fixture_text(turn as u64 + 100, 1_600);
    events.push(
      json!({"type": "assistant", "message": {"content": [{"type": "text", "text": reply}]}}),
    );
    events.push(json!({"type": "master_done"}));
    events.push(json!({"type": "run_finished", "run_id": format!("run-{turn}")}));
  }
  append_all(&features, &meta.id, events);
  let payload =
    build_bootstrap_payload(&features.store, &features.hooks, &cfg_of(&features), &meta).unwrap();
  let messages = payload.value["messages"].as_array().unwrap();
  let kept = messages.len();
  let total_events = features.store.load_chat_events_sync(&meta.id).unwrap().len();
  assert!(kept > 0 && kept < 24, "kept {kept} of the tail's 40 events");
  let served_wire = first_screen_wire(&payload.value);
  assert!(served_wire <= FIRST_SCREEN_WIRE_BUDGET_BYTES, "served {served_wire} over the budget");
  assert!(payload.untrimmed_wire_bytes > FIRST_SCREEN_WIRE_BUDGET_BYTES);
  assert_eq!(payload.value["has_more"], json!(true));
  // A turn is four events: user, assistant and separator fold to one message each, and the run's `run_finished`
  // folds to none. The kept suffix therefore starts at a turn's user message, and the newest turn's user message is
  // on the first screen.
  assert_eq!(kept % 3, 0, "the kept events are whole turns");
  assert_eq!(payload.value["oldest_message_ordinal"], json!(total_events - 4 * (kept / 3)));
  assert_eq!(messages[0]["role"], "user", "a kept turn starts at its user message");
  let newest_marker =
    messages.iter().find(|message| message["content"] == json!(fixture_text(8, 1_600)));
  assert!(newest_marker.is_some(), "the newest turn's user message renders on the first screen");
}

/// The events of one turn as a real log writes them: a user message of `user_chars`, an assistant reply when
/// `with_reply`, the turn's separator, and the run's `run_finished` after it.
fn fixture_turn_events(turn: usize, user_chars: usize, with_reply: bool) -> Vec<Value> {
  let mut events = vec![json!({"type": "user", "content": fixture_text(turn as u64, user_chars)})];
  if with_reply {
    let reply = fixture_text(turn as u64 + 100, 700);
    events.push(
      json!({"type": "assistant", "message": {"content": [{"type": "text", "text": reply}]}}),
    );
  }
  events.push(json!({"type": "master_done"}));
  events.push(json!({"type": "run_finished", "run_id": format!("run-{turn}")}));
  events
}

/// A tail that starts past the history's first event trims in its own indexes. The kept events are the tail's last
/// whole turns, and the paging cursor is the absolute ordinal of the first kept event. A turn here is a user message,
/// an assistant reply, its separator and its `run_finished`. The first three fold to one message each and
/// `run_finished` folds to none. The log holds more events than the first read's 40, so the read stops short of the
/// log's first event, which a cursor past zero needs.
///
/// The log is loaded before the turns are appended, so each append takes the warm path: it pushes into the store's
/// parsed-event cache, and the test's turn starts and event total read that cache. A trim that walked the history's
/// turn starts as the tail's own indexes would land between turns at every step.
///
/// Each warm append fsyncs the chat log, so the test takes about 0.3 s when TMPDIR is on disk, past the unit-time
/// bound. It runs with the integration suite.
#[tokio::test]
#[ignore = "integration"]
async fn a_first_screen_trim_past_the_history_start_keeps_whole_turns_at_absolute_ordinals() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta = crate::test_support::create_node(
    &features.store,
    "trim-long-bootstrap",
    None,
    TaskProfile::Manager,
  )
  .await;
  features.store.load_chat_events_sync(&meta.id).unwrap();
  let turns = 11usize;
  let mut turn_starts = Vec::new();
  for turn in 1..=turns {
    turn_starts.push(features.store.get_chat_event_count_sync(&meta.id).unwrap());
    let reply = fixture_text(turn as u64 + 100, 700);
    let turn_events = [
      json!({"type": "user", "content": fixture_text(turn as u64, 700)}),
      json!({"type": "assistant", "message": {"content": [{"type": "text", "text": reply}]}}),
      json!({"type": "master_done"}),
      json!({"type": "run_finished", "run_id": format!("run-{turn}")}),
    ];
    for event in turn_events {
      features.store.append_chat_event(&meta.id, event).await.unwrap();
    }
  }
  let total = features.store.load_chat_events_sync(&meta.id).unwrap().len();
  let payload =
    build_bootstrap_payload(&features.store, &features.hooks, &cfg_of(&features), &meta).unwrap();
  let messages = payload.value["messages"].as_array().unwrap();
  let start = payload.value["oldest_message_ordinal"].as_u64().unwrap() as usize;
  assert!(start > 0, "the tail starts past the history's first event");
  let first_turn = turn_starts.iter().position(|turn_start| *turn_start == start);
  let first_turn = first_turn.expect("the kept events start at a turn boundary") + 1;
  // Each kept turn's `run_finished` is kept too, and it folds to no message.
  let kept_closes = features.store.load_chat_events_sync(&meta.id).unwrap()[start..]
    .iter()
    .filter(|event| event["type"] == "run_finished")
    .count();
  assert_eq!(
    start + messages.len() + kept_closes,
    total,
    "the kept events run to the history's end"
  );
  assert_eq!(
    messages[0]["content"],
    json!(fixture_text(first_turn as u64, 700)),
    "the first kept event is its turn's user message"
  );
  let served_wire = first_screen_wire(&payload.value);
  assert!(served_wire <= FIRST_SCREEN_WIRE_BUDGET_BYTES, "served {served_wire} over the budget");
  assert!(payload.untrimmed_wire_bytes > FIRST_SCREEN_WIRE_BUDGET_BYTES);
  assert_eq!(payload.value["has_more"], json!(true));
  assert!(
    messages.iter().any(|message| message["content"] == json!(fixture_text(turns as u64, 700))),
    "the newest turn renders on the first screen"
  );
}

/// A malformed line inside the bootstrap window spaces the tail vec's positions from the global
/// indices. The trim's paging cursor is the first kept event's own stamped index, not the window's
/// start plus the drop count: the sum would leave the trimmed events between the cursor and the kept
/// window where no older page reaches them.
#[tokio::test]
async fn a_first_screen_trim_past_a_malformed_line_names_the_first_kept_events_index() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta =
    crate::test_support::create_node(&features.store, "trim-malformed", None, TaskProfile::Manager)
      .await;
  let mut events = Vec::new();
  for turn in 1..=8usize {
    events.push(json!({"type": "user", "content": fixture_text(turn as u64, 1_600)}));
    let reply = fixture_text(turn as u64 + 100, 1_600);
    events.push(
      json!({"type": "assistant", "message": {"content": [{"type": "text", "text": reply}]}}),
    );
    events.push(json!({"type": "master_done"}));
    events.push(json!({"type": "run_finished", "run_id": format!("run-{turn}")}));
  }
  append_all(&features, &meta.id, events);
  // One malformed physical line inside the window, ahead of the turns the trim keeps: it takes an
  // index and parses to nothing, so positions and indices part by one from here on.
  let path = features.store.chat_events_path(&meta.id);
  let mut lines: Vec<String> =
    fs::read_to_string(&path).unwrap().lines().map(str::to_string).collect();
  lines.insert(5, "{malformed line".to_string());
  fs::write(&path, lines.join("\n") + "\n").unwrap();
  let payload =
    build_bootstrap_payload(&features.store, &features.hooks, &cfg_of(&features), &meta).unwrap();
  let messages = payload.value["messages"].as_array().unwrap();
  let served_wire = first_screen_wire(&payload.value);
  assert!(payload.untrimmed_wire_bytes > FIRST_SCREEN_WIRE_BUDGET_BYTES);
  assert!(served_wire <= FIRST_SCREEN_WIRE_BUDGET_BYTES, "served {served_wire} over the budget");
  assert!(payload.value["has_more"] == json!(true));
  // The trim ran, so the cursor names the first kept event: the kept turn's user message carries
  // that event's stamp, and `oldest + drop` would answer one less past the malformed line.
  assert_eq!(
    payload.value["oldest_message_ordinal"],
    messages[0][charliebot_core::event_types::EVENT_INDEX],
    "the paging cursor names the first kept event's own index"
  );
  // The page the cursor opens reaches the turn the trim dropped ahead of the kept one.
  let live_events = features.store.get_chat_event_count_sync(&meta.id).unwrap();
  let ordinal = payload.value["oldest_message_ordinal"].as_u64().unwrap() as usize;
  let (page, _, _) =
    events_range_messages(&features.store, &meta.id, 0, live_events, ordinal, 40).unwrap();
  let kept_turn = (1..=8usize)
    .find(|turn| messages[0]["content"] == json!(fixture_text(*turn as u64, 1_600)))
    .expect("the first kept message is a fixture turn's user message");
  assert!(
    page
      .iter()
      .any(|message| message["content"] == json!(fixture_text(kept_turn as u64 - 1, 1_600))),
    "the older page before the cursor holds the trimmed-away turn"
  );
}

/// The plan registry of a session with `count` plans, in the shape the artifacts feature persists:
/// each plan carries its registry fields, and each version its file, base and note. Odd plans are
/// approved and every fourth one is closed.
fn synthetic_plan_registry(count: u64) -> Value {
  let base = json!({
    "repo": "workspace/synthetic",
    "branch": "main",
    "sha": "0123456789abcdef0123456789abcdef01234567",
  });
  let plans: Vec<Value> = (1..=count)
    .map(|id| {
      let versions: Vec<Value> = (1..=2u64)
        .map(|v| {
          json!({
            "v": v,
            "file": format!("artifacts/plan_{id}_render_v{v}.html"),
            "created_at": format!("2026-12-10T{id:02}:00:00+00:00"),
            "trigger": if v == 1 { "initial" } else { "feedback" },
            "base": base,
            "note": if v == 1 { Value::Null } else { json!("split the executor into two workers") },
          })
        })
        .collect();
      let takeoff =
        if id % 2 == 1 { json!({"v": 2, "at": "2026-12-10T12:00:00+00:00"}) } else { Value::Null };
      let closed = if id % 4 == 0 {
        json!({"as": "completed", "at": "2026-12-11T09:00:00+00:00"})
      } else {
        Value::Null
      };
      json!({
        "id": id,
        "title": format!("Plan {id}: split the executor"),
        "versions": versions,
        "takeoff": takeoff,
        "closed": closed,
      })
    })
    .collect();
  json!({"plans": plans})
}

/// A manager session with fourteen plans keeps its registry on the first screen: the registry the production reader
/// serves is within the wire cap, so the answer carries it as read, and the trim still keeps at least five turns with
/// the newest one rendered.
#[tokio::test]
async fn a_fourteen_plan_registry_within_the_cap_stays_on_the_first_screen_and_keeps_five_turns() {
  let (_home, handles) = feature_context_with_production_plans();
  let features = Arc::clone(&handles.features);
  let meta = create_node(&features.store, "registry-trim", None, TaskProfile::Manager).await;
  let plans_path = features.store.session_dir(&meta.id).join("plans.json");
  fs::write(&plans_path, synthetic_plan_registry(14).to_string()).unwrap();
  let served_registry =
    plans::read_plan_answer(&features.store.session_dir(&meta.id), &meta.id).unwrap();
  let registry_wire =
    gzip_level_one(&charliebot_compat::json::fast_json_bytes(&served_registry)).len();
  assert!(
    registry_wire <= PLAN_REGISTRY_WIRE_CAP_BYTES,
    "the fourteen-plan registry is {registry_wire} gzip bytes"
  );
  let mut events = Vec::new();
  for turn in 1..=8usize {
    events.extend(fixture_turn_events(turn, 700, true));
  }
  append_all(&features, &meta.id, events);
  let payload =
    build_bootstrap_payload(&features.store, &features.hooks, &cfg_of(&features), &meta).unwrap();
  let messages = payload.value["messages"].as_array().unwrap();
  assert_eq!(
    payload.value[PLAN_REGISTRY_FIELD], served_registry,
    "a registry within the cap is carried as read"
  );
  let served_wire = first_screen_wire(&payload.value);
  assert!(served_wire <= FIRST_SCREEN_WIRE_BUDGET_BYTES, "served {served_wire} over the budget");
  assert!(
    payload.untrimmed_wire_bytes > FIRST_SCREEN_WIRE_BUDGET_BYTES,
    "the untrimmed answer is over the budget"
  );
  assert_eq!(payload.value["has_more"], json!(true));
  // A turn is three messages: its user message, its reply and its separator. The kept messages are whole turns, and
  // the first one starts at its user message.
  assert_eq!(messages.len() % 3, 0, "the kept messages are whole turns");
  assert!(
    messages.len() / 3 >= 5,
    "the first screen keeps {} turns, under the floor of five",
    messages.len() / 3
  );
  assert_eq!(messages[0]["role"], "user", "a kept turn starts at its user message");
  let total_events = features.store.load_chat_events_sync(&meta.id).unwrap().len();
  assert_eq!(
    payload.value["oldest_message_ordinal"],
    json!(total_events - 4 * (messages.len() / 3))
  );
  assert!(
    messages.iter().any(|message| message["content"] == json!(fixture_text(8, 700))),
    "the newest turn renders on the first screen"
  );
}

/// A manager session with a hundred plans leaves its registry to the page's `/plans` path: the first screen carries no
/// registry, its turns fit the budget and the newest renders, and the registry's own read answers every plan with its
/// state, the answer the page draws its cards from.
#[tokio::test]
async fn a_hundred_plan_session_leaves_its_registry_to_the_plans_path() {
  let (_home, handles) = feature_context_with_production_plans();
  let features = Arc::clone(&handles.features);
  let meta = create_node(&features.store, "registry-hundred", None, TaskProfile::Manager).await;
  let plans_path = features.store.session_dir(&meta.id).join("plans.json");
  fs::write(&plans_path, synthetic_plan_registry(100).to_string()).unwrap();
  let served_registry =
    plans::read_plan_answer(&features.store.session_dir(&meta.id), &meta.id).unwrap();
  let registry_wire =
    gzip_level_one(&charliebot_compat::json::fast_json_bytes(&served_registry)).len();
  assert!(
    registry_wire > PLAN_REGISTRY_WIRE_CAP_BYTES,
    "the hundred-plan registry is {registry_wire} gzip bytes"
  );
  let mut events = Vec::new();
  for turn in 1..=8usize {
    events.extend(fixture_turn_events(turn, 700, true));
  }
  append_all(&features, &meta.id, events);
  let payload =
    build_bootstrap_payload(&features.store, &features.hooks, &cfg_of(&features), &meta).unwrap();
  assert!(
    payload.value.get(PLAN_REGISTRY_FIELD).is_none(),
    "a registry of a hundred plans is over the cap"
  );
  let served_wire = first_screen_wire(&payload.value);
  assert!(served_wire <= FIRST_SCREEN_WIRE_BUDGET_BYTES, "served {served_wire} over the budget");
  let messages = payload.value["messages"].as_array().unwrap();
  assert_eq!(messages.len() % 3, 0, "the kept messages are whole turns");
  assert!(
    messages.iter().any(|message| message["content"] == json!(fixture_text(8, 700))),
    "the newest turn renders on the first screen"
  );
  // The page asks `/plans` when the field is missing. That answer is the registry's read, with every
  // plan and its state.
  let plans_answer = plans::read_plans_tolerant(&plans_path, &meta.id).unwrap().into_json();
  let served_plans = plans_answer["plans"].as_array().unwrap();
  assert_eq!(served_plans.len(), 100, "the /plans answer carries all hundred plans");
  assert!(
    served_plans.iter().all(|plan| plan.get("state").is_some()),
    "each plan carries its derived state"
  );
  assert_eq!(plans_answer["errors"], json!([]));
}

/// The next read covers the events the message budget needs at the fold's own ratio, and it grows by at least
/// half and never past the log's line count.
#[test]
fn a_bootstrap_read_grows_to_the_budget_and_no_further_than_the_log() {
  // 40 events folding to 20 messages need 80 events for the budget's 40 messages.
  assert_eq!(next_bootstrap_read(40, 20, 1_000), 80);
  // A tail that folds to no message grows by the eightfold bound instead of dividing by zero.
  assert_eq!(next_bootstrap_read(40, 0, 1_000), 320);
  // The log's own line count caps the read.
  assert_eq!(next_bootstrap_read(40, 20, 60), 60);
  // The read always grows, so the loop reaches the log's end.
  assert_eq!(next_bootstrap_read(90, 45, 100), 100);
}

/// A log whose events fold to fewer messages than the budget needs a second read. The second read serves the
/// budget's messages, and the cursor names the first of their events inside the log.
#[tokio::test]
async fn a_log_past_the_first_read_budget_reads_again_for_the_message_budget() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta = crate::test_support::create_node(
    &features.store,
    "two-read-bootstrap",
    None,
    TaskProfile::Manager,
  )
  .await;
  // Each turn is a user event and a note that folds to nothing, so the first read of the budget's count of events
  // folds to half the budget's messages. The loop then reads again.
  let turns = 100usize;
  let mut events = Vec::new();
  for turn in 1..=turns {
    let user = json!({"type": "user", "content": fixture_text(turn as u64, 40)});
    let note = json!({"type": "unrendered_note", "content": "filler"});
    for (kind, mut event) in [("user", user), ("note", note)] {
      event["id"] = json!(format!("fixture-{kind}-{turn}"));
      event["timestamp"] = json!("2100-01-01T00:00:00+00:00");
      events.push(event);
    }
  }
  append_all(&features, &meta.id, events);
  let total = features.store.load_chat_events_sync(&meta.id).unwrap().len();
  assert_eq!(
    total,
    2 * turns + 1,
    "the fixture's log is its two events per turn and the node's own event"
  );
  let payload =
    build_bootstrap_payload(&features.store, &features.hooks, &cfg_of(&features), &meta).unwrap();
  let messages = payload.value["messages"].as_array().unwrap();
  assert_eq!(messages.len(), BOOTSTRAP_MESSAGE_LIMIT, "the second read fills the message budget");
  let start = payload.value["oldest_message_ordinal"].as_u64().unwrap() as usize;
  assert!(start > 0, "the kept events start past the log's first event");
  assert!(start + messages.len() <= total, "the cursor names events inside the log");
  assert!(
    messages.iter().any(|message| message["content"] == json!(fixture_text(turns as u64, 40))),
    "the newest turn renders on the first screen"
  );
  let served_wire = first_screen_wire(&payload.value);
  assert!(served_wire <= FIRST_SCREEN_WIRE_BUDGET_BYTES, "served {served_wire} over the budget");
}

/// A closed newest turn over the budget keeps the newest events that fit and always its last reply. Its 20,000-
/// character user message cannot fit, so the cut lands on the reply, and the separator and `run_finished` follow it.
#[tokio::test]
async fn a_closed_newest_turn_over_the_budget_keeps_its_last_reply() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta = crate::test_support::create_node(
    &features.store,
    "trim-oversized-turn",
    None,
    TaskProfile::Manager,
  )
  .await;
  append_all(&features, &meta.id, fixture_turn_events(1, 1_600, true));
  append_all(&features, &meta.id, fixture_turn_events(2, 20_000, true));
  let payload =
    build_bootstrap_payload(&features.store, &features.hooks, &cfg_of(&features), &meta).unwrap();
  let messages = payload.value["messages"].as_array().unwrap();
  assert_eq!(messages.len(), 2, "the reply and its separator render");
  assert!(renders(messages, &fixture_text(102, 700)), "the newest turn's reply renders");
  let total = features.store.load_chat_events_sync(&meta.id).unwrap().len();
  assert_eq!(
    payload.value["oldest_message_ordinal"],
    json!(total - 3),
    "the cursor is the reply's event"
  );
  assert!(payload.untrimmed_wire_bytes > FIRST_SCREEN_WIRE_BUDGET_BYTES);
}

/// Whether one of `messages` carries `text` anywhere in its JSON, whatever shape its renderer gave the content.
fn renders(messages: &[Value], text: &str) -> bool {
  messages.iter().any(|message| message.to_string().contains(text))
}

/// A running session's newest turn is the running one. When it fits the budget with the last finished reply, the reply
/// renders above the running turn.
#[tokio::test]
async fn a_running_session_keeps_the_last_finished_reply_when_both_fit() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta =
    crate::test_support::create_node(&features.store, "trim-running", None, TaskProfile::Manager)
      .await;
  let finished_reply = fixture_text(201, 700);
  features
    .store
    .append_chat_event(&meta.id, json!({"type": "user", "content": fixture_text(1, 1_600)}))
    .await
    .unwrap();
  features
    .store
    .append_chat_event(
      &meta.id,
      json!({"type": "assistant", "message": {"content": [{"type": "text", "text": finished_reply}]}}),
    )
    .await
    .unwrap();
  features.store.append_chat_event(&meta.id, json!({"type": "master_done"})).await.unwrap();
  features
    .store
    .append_chat_event(&meta.id, json!({"type": "run_finished", "run_id": "run-1"}))
    .await
    .unwrap();
  // The running turn: its user message and an assistant reply still in progress, with no separator yet.
  features
    .store
    .append_chat_event(&meta.id, json!({"type": "user", "content": fixture_text(2, 1_600)}))
    .await
    .unwrap();
  features
    .store
    .append_chat_event(
      &meta.id,
      json!({"type": "assistant", "message": {"content": [{"type": "text", "text": fixture_text(202, 700)}]}}),
    )
    .await
    .unwrap();
  let payload =
    build_bootstrap_payload(&features.store, &features.hooks, &cfg_of(&features), &meta).unwrap();
  let messages = payload.value["messages"].as_array().unwrap();
  assert!(
    payload.untrimmed_wire_bytes <= FIRST_SCREEN_WIRE_BUDGET_BYTES,
    "the fixture's tail fits the budget"
  );
  assert!(renders(messages, &finished_reply), "the last finished reply renders");
  assert!(renders(messages, &fixture_text(2, 1_600)), "the running turn's user message renders");
  assert!(
    payload.value["pending_draft"].to_string().contains(&fixture_text(202, 700)),
    "the running draft renders"
  );
}

/// A running turn over the budget is the newest turn, so the cut lands inside it and keeps its newest replies that
/// fit. The last finished reply drops: the first screen shows the running turn, and its size stays bounded.
#[tokio::test]
async fn a_running_turn_over_the_budget_keeps_its_newest_row() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta = crate::test_support::create_node(
    &features.store,
    "trim-running-over",
    None,
    TaskProfile::Manager,
  )
  .await;
  append_all(&features, &meta.id, fixture_turn_events(1, 700, true));
  features
    .store
    .append_chat_event(&meta.id, json!({"type": "user", "content": fixture_text(2, 1_600)}))
    .await
    .unwrap();
  // Four replies of 4,000 characters: the running turn alone is over the budget, and no separator closes it. Each
  // reply folds to a row once the next one starts, so the last reply is the running draft, which the payload carries
  // beside the rows.
  let replies: Vec<String> = (0..4).map(|index| fixture_text(400 + index, 4_000)).collect();
  for reply in &replies {
    features
      .store
      .append_chat_event(
        &meta.id,
        json!({"type": "assistant", "message": {"content": [{"type": "text", "text": reply}]}}),
      )
      .await
      .unwrap();
  }
  let payload =
    build_bootstrap_payload(&features.store, &features.hooks, &cfg_of(&features), &meta).unwrap();
  let messages = payload.value["messages"].as_array().unwrap();
  // The For-you catch-up rides outside the first screen's wire budget, so the budget measures the trim's product
  // alone; the payload still carries the older rows the trim's cursor makes room for.
  let mut served = payload.value.clone();
  let older_for_you = served.as_object_mut().unwrap().remove(OLDER_FOR_YOU_FIELD);
  let served_wire = gzip_level_one(&charliebot_compat::json::fast_json_bytes(&served)).len();
  assert!(
    payload.untrimmed_wire_bytes > FIRST_SCREEN_WIRE_BUDGET_BYTES,
    "the running turn is over the budget"
  );
  assert!(served_wire <= FIRST_SCREEN_WIRE_BUDGET_BYTES, "served {served_wire} over the budget");
  assert!(
    older_for_you.is_some_and(|rows| rows.as_array().is_some_and(|rows| !rows.is_empty())),
    "the payload carries the trimmed rows back as the For-you catch-up"
  );
  assert!(renders(messages, &replies[2]), "the running turn's newest row renders");
  assert!(
    payload.value["pending_draft"].to_string().contains(&replies[3]),
    "the running draft renders"
  );
  assert!(
    !renders(messages, &fixture_text(101, 700)),
    "the last finished reply drops for the running turn"
  );
  let total = features.store.load_chat_events_sync(&meta.id).unwrap().len();
  let start = payload.value["oldest_message_ordinal"].as_u64().unwrap() as usize;
  // The events are the node's, the finished turn's four, the running user message, and four replies.
  assert!(
    start > 5 && start < total,
    "the cursor lands inside the running turn at {start} of {total}"
  );
}

/// A newest turn over the budget keeps the newest of its events that fit, so its cursor lands inside the turn. The
/// reply and the separator still render, and the trim keeps more than the last row.
#[tokio::test]
async fn a_newest_turn_over_the_budget_keeps_the_newest_events_that_fit() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta =
    crate::test_support::create_node(&features.store, "trim-mid-turn", None, TaskProfile::Manager)
      .await;
  let mut events = fixture_turn_events(1, 700, true);
  // Ten user messages in one turn: each folds to one row, and together they are over the budget.
  let turn_users: Vec<String> = (0..10).map(|index| fixture_text(300 + index, 1_600)).collect();
  for user in &turn_users {
    events.push(json!({"type": "user", "content": user}));
  }
  let reply = fixture_text(399, 700);
  events
    .push(json!({"type": "assistant", "message": {"content": [{"type": "text", "text": reply}]}}));
  events.push(json!({"type": "master_done"}));
  events.push(json!({"type": "run_finished", "run_id": "run-2"}));
  append_all(&features, &meta.id, events);
  let payload =
    build_bootstrap_payload(&features.store, &features.hooks, &cfg_of(&features), &meta).unwrap();
  let messages = payload.value["messages"].as_array().unwrap();
  // The For-you catch-up rides outside the first screen's wire budget, so the budget measures the trim's product
  // alone; the payload still carries the older rows the trim's cursor makes room for.
  let mut served = payload.value.clone();
  let older_for_you = served.as_object_mut().unwrap().remove(OLDER_FOR_YOU_FIELD);
  let served_wire = gzip_level_one(&charliebot_compat::json::fast_json_bytes(&served)).len();
  assert!(served_wire <= FIRST_SCREEN_WIRE_BUDGET_BYTES, "served {served_wire} over the budget");
  assert!(
    older_for_you.is_some_and(|rows| rows.as_array().is_some_and(|rows| !rows.is_empty())),
    "the payload carries the trimmed rows back as the For-you catch-up"
  );
  assert!(renders(messages, &reply), "the newest turn's reply renders");
  assert!(renders(messages, &turn_users[9]), "the newest user message renders");
  assert!(!renders(messages, &turn_users[0]), "the oldest user messages of the turn do not fit");
  let kept_users = turn_users.iter().filter(|user| renders(messages, user)).count();
  assert!(
    kept_users >= 2,
    "the trim keeps the newest events that fit, not only the last row: kept {kept_users}"
  );
  let total = features.store.load_chat_events_sync(&meta.id).unwrap().len();
  let start = payload.value["oldest_message_ordinal"].as_u64().unwrap() as usize;
  assert!(
    start > 0 && start < total - 1,
    "the cursor lands inside the newest turn at {start} of {total}"
  );
}

/// `session.web_status` counts against the budget. When it alone is over the budget, the newest reply still renders.
#[tokio::test]
async fn a_payload_whose_web_status_alone_exceeds_the_budget_keeps_the_newest_reply() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let mut meta = crate::test_support::create_node(
    &features.store,
    "trim-web-status",
    None,
    TaskProfile::Manager,
  )
  .await;
  append_all(&features, &meta.id, fixture_turn_events(1, 700, true));
  append_all(&features, &meta.id, fixture_turn_events(2, 700, true));
  meta
    .set_extra("web_status", json!({"goal": fixture_text(9, 17_000), "now": null, "waiting": []}));
  let payload =
    build_bootstrap_payload(&features.store, &features.hooks, &cfg_of(&features), &meta).unwrap();
  assert!(
    payload.value["session"]["web_status"].is_object(),
    "the session object carries web_status"
  );
  assert!(
    payload.untrimmed_wire_bytes > FIRST_SCREEN_WIRE_BUDGET_BYTES,
    "web_status alone is over the budget"
  );
  let messages = payload.value["messages"].as_array().unwrap();
  assert!(renders(messages, &fixture_text(102, 700)), "the newest reply renders past the budget");
  assert!(messages.len() <= 2, "only the reply and its separator render: {} rows", messages.len());
}

/// A log whose last line does not parse names the tail's first line as the paging cursor. The cursor counts the
/// lines the tail covers, so the next page starts where the bootstrap's messages do instead of past them.
#[tokio::test]
async fn a_malformed_line_does_not_advance_the_first_screen_cursor() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta =
    crate::test_support::create_node(&features.store, "malformed-tail", None, TaskProfile::Manager)
      .await;
  for turn in 1..=3usize {
    append_all(&features, &meta.id, fixture_turn_events(turn, 700, true));
  }
  let path = features.store.chat_events_path(&meta.id);
  let mut lines = fs::read_to_string(&path).unwrap();
  lines.push_str("{malformed\n");
  fs::write(&path, lines).unwrap();
  features.store.clear_chat_events_cache(&meta.id);

  let payload =
    build_bootstrap_payload(&features.store, &features.hooks, &cfg_of(&features), &meta).unwrap();
  assert_eq!(
    payload.value["oldest_message_ordinal"],
    json!(0),
    "the tail starts at the log's first line"
  );
  assert_eq!(payload.value["has_more"], json!(false));
  let messages = payload.value["messages"].as_array().unwrap();
  assert!(
    messages.iter().any(|message| message["content"] == json!(fixture_text(3 + 100, 700))),
    "the newest turn renders on the first screen"
  );
}

/// A log whose turns carry more events than messages still fills the first screen's message budget. The read walks
/// past the budget's count of events until the tail folds to the budget, and the trim keeps its last messages.
#[tokio::test]
async fn the_first_screen_fills_its_message_budget_from_turns_of_many_events() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta = crate::test_support::create_node(
    &features.store,
    "budget-bootstrap",
    None,
    TaskProfile::Manager,
  )
  .await;
  // 45 turns of two events that fold to one message. The budget's count of events folds to 20 messages, so the read
  // doubles to 80 and stops at the budget, leaving events older than the kept tail.
  let mut events = Vec::new();
  for turn in 1..=45usize {
    events.push(json!({"type": "user", "content": fixture_text(turn as u64, 40)}));
    events.push(json!({"type": "unrendered_note", "content": "filler"}));
  }
  append_all(&features, &meta.id, events);
  let payload =
    build_bootstrap_payload(&features.store, &features.hooks, &cfg_of(&features), &meta).unwrap();
  let messages = payload.value["messages"].as_array().unwrap();
  assert_eq!(
    messages.len(),
    BOOTSTRAP_MESSAGE_LIMIT,
    "the first screen carries the budget's messages"
  );
  let total_events = features.store.load_chat_events_sync(&meta.id).unwrap().len();
  let start = payload.value["oldest_message_ordinal"].as_u64().unwrap() as usize;
  assert!(start > 0, "the kept messages start past the log's first event");
  assert!(start + messages.len() <= total_events, "the cursor names events inside the log");
  assert_eq!(payload.value["has_more"], json!(true));
}

/// The route's answer carries the untrimmed wire size in its header.
#[tokio::test]
async fn the_bootstrap_route_names_the_untrimmed_wire_size() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta = crate::test_support::create_node(
    &features.store,
    "header-bootstrap",
    None,
    TaskProfile::Manager,
  )
  .await;
  features
    .store
    .append_chat_event(&meta.id, json!({"type": "user", "content": "a question for the header"}))
    .await
    .unwrap();
  let response = session_bootstrap(
    State(Arc::clone(&features)),
    State(SessionRouteState(Arc::clone(&handles))),
    AxumPath(meta.id.clone()),
    Request::builder().uri("/bootstrap").body(Body::empty()).expect("the bootstrap request builds"),
  )
  .await;
  let untrimmed = response
    .headers()
    .get(BOOTSTRAP_UNTRIMMED_BYTES_HEADER)
    .expect("the header names the untrimmed size")
    .to_str()
    .unwrap()
    .parse::<usize>()
    .unwrap();
  let payload =
    build_bootstrap_payload(&features.store, &features.hooks, &cfg_of(&features), &meta).unwrap();
  assert_eq!(untrimmed, payload.untrimmed_wire_bytes);
}

/// Writes `events` to the session's chat log in one write. A store append syncs the log after each event, and on a disk
/// each sync waits for the drive's flush, so a fixture of many events would cost a flush per event. These tests read
/// the log the way the routes do, and the store's own tests cover the append. Each line takes the id and the log
/// time that the store's append fills in when the event leaves them out. The store caches a log once a read loads it,
/// and only its own appends update that cache, so a fixture is written before the test first loads the log.
pub(crate) fn append_all(features: &FeatureContext, session_id: &str, events: Vec<Value>) {
  let mut lines = Vec::new();
  for mut event in events {
    let object = event.as_object_mut().expect("a fixture event is a JSON object");
    object.entry("id").or_insert_with(|| json!(Uuid::new_v4().to_string()));
    object.entry("timestamp").or_insert_with(|| json!(UtcDateTime::now().to_isoformat_text()));
    serde_json::to_writer(&mut lines, &event).expect("a fixture event serializes");
    lines.push(b'\n');
  }
  OpenOptions::new()
    .append(true)
    .create(true)
    .open(features.store.chat_events_path(session_id))
    .expect("the session's chat log opens")
    .write_all(&lines)
    .expect("the chat log takes the fixture's events");
}

/// The gzip bytes of a bootstrap's first screen: the payload without the For-you rows, which ride outside the budget.
fn first_screen_wire(value: &Value) -> usize {
  let mut first_screen = value.clone();
  first_screen.as_object_mut().expect("the payload is an object").remove(OLDER_FOR_YOU_FIELD);
  gzip_level_one(&charliebot_compat::json::fast_json_bytes(&first_screen)).len()
}

fn row_contents(rows: &[Value]) -> Vec<String> {
  rows.iter().map(|row| row["content"].as_str().expect("a row has text").to_string()).collect()
}

fn hidden_filler() -> Value {
  json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "hidden"}]}})
}

/// A web session's bootstrap carries the newest For-you rows before its first screen, oldest first, ten at most.
/// The user's messages and the error rows show; the assistant's reply between them does not.
#[tokio::test]
async fn a_web_session_bootstrap_carries_the_newest_for_you_rows_before_its_first_screen() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta =
    crate::test_support::create_node(&features.store, "for-you-rows", None, TaskProfile::Manager)
      .await;
  let base = features.store.get_chat_event_count_sync(&meta.id).unwrap();
  let mut events = Vec::new();
  // Each shown event with its event index and the content its row carries.
  let mut shown = Vec::new();
  for turn in 0..30usize {
    shown.push((base + events.len(), format!("user {turn}")));
    events.push(json!({"type": "user", "content": format!("user {turn}")}));
    events.push(hidden_filler());
    if turn % 3 == 0 {
      shown.push((base + events.len(), format!("Error: error {turn}")));
      events.push(json!({"type": "error", "content": format!("error {turn}")}));
    }
    events.push(json!({"type": "master_done"}));
  }
  append_all(&features, &meta.id, events);

  let payload =
    build_bootstrap_payload(&features.store, &features.hooks, &cfg_of(&features), &meta).unwrap();
  let start = payload.value[api::OLDEST_MESSAGE_ORDINAL_FIELD].as_u64().unwrap() as usize;
  let before_start: Vec<String> =
    shown.iter().filter(|(index, _)| *index < start).map(|(_, content)| content.clone()).collect();
  let expected = before_start[before_start.len().saturating_sub(FOR_YOU_MAX_ROWS)..].to_vec();
  assert_eq!(
    expected.len(),
    FOR_YOU_MAX_ROWS,
    "the fixture has more rows before the first screen than the cap"
  );
  let older =
    payload.value[OLDER_FOR_YOU_FIELD].as_array().expect("the bootstrap carries the older rows");
  assert_eq!(row_contents(older), expected);
  assert!(older.iter().all(for_you::is_for_you_row));
}

/// The bootstrap's `new_since_seen_count` is the marker's exact count over the whole history: the
/// events after the stored `last_seen_seq` whose render is one of the rows the unread dot counts —
/// web replies, reply notices and the three error kinds — and the field is absent without a stored
/// position. `web_reply_check` folds to no row the marker counts, so it stays out.
#[tokio::test]
async fn the_bootstrap_counts_the_rows_the_marker_counts_after_the_stored_position() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta = crate::test_support::create_node(
    &features.store,
    "new-since-count",
    None,
    TaskProfile::Manager,
  )
  .await;
  // `create_node` seeds index 0 with the task_created fact, which the count never counts.
  append_all(
    &features,
    &meta.id,
    vec![
      json!({"type": "user", "content": "q"}),       // 1
      json!({"type": "web_reply", "content": "r1"}), // 2 counted
      json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "a"}]}}),
      json!({"type": "web_reply_notice", "content": "n"}), // 4 counted
      json!({"type": "error", "content": "boom"}),         // 5 counted
      json!({"type": "run_error", "content": "run"}),      // 6 counted
      json!({"type": "assistant_error", "content": "asst"}), // 7 counted
      json!({"type": "web_reply_check", "content": "check"}), // 8 not counted
      json!({"type": "user", "content": "q2"}),            // 9
    ],
  );
  let payload =
    build_bootstrap_payload(&features.store, &features.hooks, &cfg_of(&features), &meta).unwrap();
  assert!(payload.value.get("new_since_seen_count").is_none(), "no stored position, no count");

  // A position before the log counts every counted row; the check event stays out.
  features.store.mark_read_seen(&meta.id, Some(0)).await.unwrap();
  let meta = features.store.read_metadata_fresh(&meta.id).unwrap().unwrap();
  let payload =
    build_bootstrap_payload(&features.store, &features.hooks, &cfg_of(&features), &meta).unwrap();
  assert_eq!(payload.value["new_since_seen_count"], json!(5));

  // A position inside the counted rows counts only what follows it.
  features.store.mark_read_seen(&meta.id, Some(4)).await.unwrap();
  let meta = features.store.read_metadata_fresh(&meta.id).unwrap().unwrap();
  let payload =
    build_bootstrap_payload(&features.store, &features.hooks, &cfg_of(&features), &meta).unwrap();
  assert_eq!(payload.value["new_since_seen_count"], json!(3), "the three error rows follow 4");

  // A position past the last counted row still answers: zero, not an absent field.
  features.store.mark_read_seen(&meta.id, Some(8)).await.unwrap();
  let meta = features.store.read_metadata_fresh(&meta.id).unwrap().unwrap();
  let payload =
    build_bootstrap_payload(&features.store, &features.hooks, &cfg_of(&features), &meta).unwrap();
  assert_eq!(payload.value["new_since_seen_count"], json!(0));
}

/// The count spans the archived lines as well as the live log: a stored position inside the archive
/// still counts the counted rows the archive holds after it, plus the live ones.
#[tokio::test]
async fn the_new_since_count_spans_the_archived_lines_and_the_live_log() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta = crate::test_support::create_node(
    &features.store,
    "new-since-archive",
    None,
    TaskProfile::Manager,
  )
  .await;
  // `create_node` seeds the log with a task_created fact stamped at the wall clock, and the archive
  // moves only the consecutive prefix before its cutoff, so the cutoff must sit past now for the old
  // rows to move; the live rows append after the recycle instead.
  let mut events = Vec::new();
  for index in 0..4usize {
    events.push(json!({
      "type": "web_reply",
      "content": format!("old {index}"),
      "timestamp": format!("2025-01-0{}T00:00:00+00:00", index + 1),
    }));
  }
  append_all(&features, &meta.id, events);
  let archive = features
    .store
    .archive_events_before(&meta.id, UtcDateTime::parse("2099-01-01T00:00:00Z").unwrap())
    .await
    .unwrap();
  assert!(archive.is_some(), "the old events archived");
  let mut events = Vec::new();
  for index in 0..2usize {
    events.push(json!({
      "type": "web_reply",
      "content": format!("new {index}"),
      "timestamp": format!("2026-01-0{}T00:00:00+00:00", index + 1),
    }));
  }
  append_all(&features, &meta.id, events);
  // The archive holds indices 0-4 (the task_created fact and the four old rows) and the live log 5-6;
  // a position of 2 counts the two old rows after it and the two live ones.
  features.store.mark_read_seen(&meta.id, Some(2)).await.unwrap();
  let meta = features.store.read_metadata_fresh(&meta.id).unwrap().unwrap();
  assert_eq!(meta.archive_offset, 5, "the archive took the seeded and old events");
  let payload =
    build_bootstrap_payload(&features.store, &features.hooks, &cfg_of(&features), &meta).unwrap();
  assert_eq!(payload.value["new_since_seen_count"], json!(4));
}

/// A malformed live line consumes its physical index and parses to nothing, so the count still lands
/// on the counted rows after the stored position — the index space never compacts around it.
#[tokio::test]
async fn the_new_since_count_numbers_physical_lines_past_a_malformed_live_line() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta = crate::test_support::create_node(
    &features.store,
    "new-since-malformed",
    None,
    TaskProfile::Manager,
  )
  .await;
  let path = features.store.chat_events_path(&meta.id);
  std::fs::create_dir_all(path.parent().unwrap()).unwrap();
  std::fs::write(
    &path,
    concat!(
      "{malformed line\n",
      "{\"type\": \"web_reply\", \"content\": \"r\", \"id\": \"w1\", \"timestamp\": \"2026-01-01T00:00:00+00:00\"}\n",
      "\n",
      "{\"type\": \"user\", \"content\": \"q\", \"id\": \"u1\", \"timestamp\": \"2026-01-01T00:00:01+00:00\"}\n",
      "{\"type\": \"error\", \"content\": \"boom\", \"id\": \"e1\", \"timestamp\": \"2026-01-01T00:00:02+00:00\"}\n",
    ),
  )
  .unwrap();
  // Physical indices: 0 malformed, 1 web_reply, 2 blank, 3 user, 4 error. A position of 1 counts the
  // error at 4; a compacted index space would call the web_reply 0 and the error 2.
  features.store.mark_read_seen(&meta.id, Some(1)).await.unwrap();
  let meta = features.store.read_metadata_fresh(&meta.id).unwrap().unwrap();
  let payload =
    build_bootstrap_payload(&features.store, &features.hooks, &cfg_of(&features), &meta).unwrap();
  assert_eq!(payload.value["new_since_seen_count"], json!(1));
}

/// The rows and the count number physical lines the same way in every window. A log of `lines` lines
/// starts with a malformed line 0; line `i` is a blank at every seventh index, a web reply on even
/// indices and a user message otherwise. A 120-line log's bootstrap window leaves line 0 out, and a
/// 9-line log's keeps it in, so the same row must carry the same index in both.
#[tokio::test]
async fn the_rows_and_the_count_agree_on_physical_indices_in_every_window() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let log_of = |lines: usize| -> String {
    let mut body = String::from("{malformed line\n");
    for index in 1..lines {
      if index % 7 == 0 {
        body.push('\n');
      } else if index % 2 == 0 {
        body.push_str(&format!(
          "{{\"type\": \"web_reply\", \"content\": \"r{index}\", \"id\": \"w{index}\", \"timestamp\": \"2026-01-01T00:00:00+00:00\"}}\n"
        ));
      } else {
        body.push_str(&format!(
          "{{\"type\": \"user\", \"content\": \"u{index}\", \"id\": \"u{index}\", \"timestamp\": \"2026-01-01T00:00:00+00:00\"}}\n"
        ));
      }
    }
    body
  };
  // The counted rows after `after`: the web replies, which are the even physical indices past it.
  let counted_after = |lines: usize, after: usize| -> u64 {
    (after + 1..lines).filter(|index| index % 7 != 0 && index % 2 == 0).count() as u64
  };
  for (name, lines, positions) in [
    ("new-since-window-long", 120usize, vec![10usize, 100]),
    ("new-since-window-short", 9usize, vec![3usize]),
  ] {
    for position in positions {
      let meta =
        crate::test_support::create_node(&features.store, name, None, TaskProfile::Manager).await;
      let path = features.store.chat_events_path(&meta.id);
      std::fs::create_dir_all(path.parent().unwrap()).unwrap();
      std::fs::write(&path, log_of(lines)).unwrap();
      features.store.mark_read_seen(&meta.id, Some(position as u64)).await.unwrap();
      let meta = features.store.read_metadata_fresh(&meta.id).unwrap().unwrap();
      let payload =
        build_bootstrap_payload(&features.store, &features.hooks, &cfg_of(&features), &meta)
          .unwrap();
      assert_eq!(
        payload.value["new_since_seen_count"],
        json!(counted_after(lines, position)),
        "{name}: the count after position {position} spans the whole log"
      );
      let messages = payload.value["messages"].as_array().expect("the bootstrap carries messages");
      let mut rows = 0usize;
      let mut lowest = usize::MAX;
      for message in messages {
        let Some(content) = message["content"].as_str() else { continue };
        let Some(digits) = content.strip_prefix(['r', 'u']) else { continue };
        let Ok(physical) = digits.parse::<usize>() else { continue };
        let index = message[charliebot_core::event_types::EVENT_INDEX]
          .as_u64()
          .unwrap_or_else(|| panic!("{name}: row {content} carries no event index"));
        assert_eq!(index as usize, physical, "{name}: row {content} sits at its physical line");
        rows += 1;
        lowest = lowest.min(physical);
      }
      assert!(rows > 0, "{name}: the window holds rows to place");
      if lines > 100 {
        assert!(lowest > 1, "{name}: the window leaves the malformed line out");
      } else {
        assert_eq!(lowest, 1, "{name}: the window keeps the first line after the malformed one");
      }
    }
  }
}

/// The bootstrap carries the session's plan answer. A repeat serves the answer of the plan file it
/// reads now, because the memo's key holds the plan file's signature.
#[tokio::test]
async fn a_repeat_bootstrap_carries_the_plan_answer_of_the_plan_file_it_reads() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta =
    crate::test_support::create_node(&features.store, "plan-answer", None, TaskProfile::Manager)
      .await;
  let plans_path = features.store.session_dir(&meta.id).join("plans.json");
  let plan_registry = |body: Vec<u8>| -> Value {
    serde_json::from_slice::<Value>(&body).unwrap()["plan_registry"].clone()
  };

  let without_plans = plan_registry(bootstrap_body(&handles, &meta.id, false).await);
  assert_eq!(
    without_plans,
    json!({"plans": [], "errors": []}),
    "a session without plans carries the empty answer"
  );

  let answer = json!({"plans": [{"id": 1, "title": "Plan one"}], "errors": []});
  std::fs::write(&plans_path, answer.to_string()).unwrap();
  let with_plans = plan_registry(bootstrap_body(&handles, &meta.id, false).await);
  assert_eq!(
    with_plans, answer,
    "a changed plan file moves the memo's key, so the answer follows the file"
  );
}

/// A plans file that does not load leaves the plan registry out of the bootstrap, which still
/// answers, and logs the read error at warning level with the file's path.
#[tokio::test]
async fn an_unreadable_plans_file_omits_the_plan_registry_and_logs_its_path() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta = crate::test_support::create_node(
    &features.store,
    "plan-unreadable",
    None,
    TaskProfile::Manager,
  )
  .await;
  let plans_path = features.store.session_dir(&meta.id).join("plans.json");
  std::fs::create_dir(&plans_path).unwrap();

  let body: Value =
    serde_json::from_slice(&bootstrap_body(&handles, &meta.id, false).await).unwrap();
  assert!(
    body.get(PLAN_REGISTRY_FIELD).is_none(),
    "a plans file that does not load leaves the field out"
  );
  assert!(
    body[OLDER_FOR_YOU_FIELD].is_array(),
    "the bootstrap still answers the rest of its payload"
  );

  let events = RecordedEvents::default();
  let _capture = install_events(Arc::new(events.clone()));
  build_bootstrap_payload(&features.store, &features.hooks, &cfg_of(&features), &meta).unwrap();
  let warnings: Vec<_> = events
    .events()
    .into_iter()
    .filter(|event| event.get("message").is_some_and(|message| message == "plan_registry_omitted"))
    .collect();
  assert_eq!(warnings.len(), 1, "one warning per omitted field");
  assert!(warnings[0]["error"].contains(&plans_path.display().to_string()), "{:?}", warnings[0]);
}

/// The scan keeps the newest ten rows, and within 16 KiB of JSON the newest row is kept whatever its size.
#[tokio::test]
async fn the_for_you_scan_keeps_the_newest_ten_rows_within_16_kib() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta =
    crate::test_support::create_node(&features.store, "for-you-cap", None, TaskProfile::Manager)
      .await;
  let base = features.store.get_chat_event_count_sync(&meta.id).unwrap();
  let events =
    (0..30usize).map(|turn| json!({"type": "user", "content": format!("cap {turn}")})).collect();
  append_all(&features, &meta.id, events);
  let rows = features.store.for_you_rows_before(&meta.id, base + 30).unwrap();
  assert_eq!(row_contents(&rows), (20..30).map(|turn| format!("cap {turn}")).collect::<Vec<_>>());

  // Each row takes about 5 KB, so three fit under 16 KiB and a fourth would pass it.
  let bulky = |turn: usize, size: usize| json!({"type": "user", "content": format!("{turn} {}", "x".repeat(size))});
  let meta =
    crate::test_support::create_node(&features.store, "for-you-bytes", None, TaskProfile::Manager)
      .await;
  let base = features.store.get_chat_event_count_sync(&meta.id).unwrap();
  append_all(&features, &meta.id, (0..6usize).map(|turn| bulky(turn, 5_000)).collect());
  let rows = features.store.for_you_rows_before(&meta.id, base + 6).unwrap();
  assert_eq!(
    row_contents(&rows).iter().map(|c| c.split(' ').next().unwrap()).collect::<Vec<_>>(),
    ["3", "4", "5"]
  );

  let meta =
    crate::test_support::create_node(&features.store, "for-you-newest", None, TaskProfile::Manager)
      .await;
  let base = features.store.get_chat_event_count_sync(&meta.id).unwrap();
  append_all(&features, &meta.id, vec![bulky(0, 5_000), bulky(1, 20_000)]);
  let rows = features.store.for_you_rows_before(&meta.id, base + 2).unwrap();
  assert_eq!(rows.len(), 1, "the newest row alone is over the cap, and it is kept");
  assert_eq!(rows[0]["content"].as_str().unwrap().split(' ').next(), Some("1"));
}

/// The JSON cap counts the array brackets and commas, so an array one byte over the cap drops its older row.
#[tokio::test]
async fn the_for_you_json_cap_counts_the_array_delimiters() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta = crate::test_support::create_node(
    &features.store,
    "for-you-json-boundary",
    None,
    TaskProfile::Manager,
  )
  .await;
  let base = features.store.get_chat_event_count_sync(&meta.id).unwrap();
  let mut events = vec![
    json!({"type": "user", "content": "x"}),
    json!({"type": "master_done"}),
    json!({"type": "user", "content": "x"}),
    json!({"type": "master_done"}),
  ];
  let compact_events: Vec<CompactValue> = events.iter().map(CompactValue::from_value).collect();
  let projected = features.store.events_to_messages_at(&compact_events, base).unwrap();
  let reply_rows: Vec<&Value> =
    projected.iter().filter(|message| for_you::is_reply_row(message)).collect();
  assert_eq!(reply_rows.len(), 2);
  // The old accounting adds one byte per row, but omits the brackets; make it land exactly on the cap.
  let old_accounting =
    reply_rows.iter().map(|message| message.to_string().len() + 1).sum::<usize>();
  let extra = FOR_YOU_MAX_JSON_BYTES - old_accounting;
  events[2]["content"] = json!("x".repeat(extra + 1));
  append_all(&features, &meta.id, events);

  let rows = features.store.for_you_rows_before(&meta.id, base + 4).unwrap();
  assert_eq!(rows.len(), 1, "the oldest row would make the serialized array one byte too large");
  assert_eq!(rows[0]["content"].as_str().unwrap().len(), extra + 1);
  assert!(serde_json::to_vec(&rows).unwrap().len() <= FOR_YOU_MAX_JSON_BYTES);
}

/// The scan renders 2,000 event lines back from the line it starts at and no further. A progress line renders no row
/// and does not count against that bound. The fixture writes its 2,600 event lines in one write.
#[tokio::test]
async fn the_for_you_scan_stops_at_its_2000_line_bound() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta =
    crate::test_support::create_node(&features.store, "for-you-bound", None, TaskProfile::Manager)
      .await;
  let base = features.store.get_chat_event_count_sync(&meta.id).unwrap();
  let mut events = vec![json!({"type": "user", "content": "far"})];
  events.extend((1..700).map(|_| hidden_filler()));
  events.push(json!({"type": "user", "content": "mid"}));
  events.extend((701..2_500).map(|_| hidden_filler()));
  events.push(json!({"type": "user", "content": "last"}));
  events.extend((2_501..2_600).map(|_| hidden_filler()));
  append_all(&features, &meta.id, events);
  // Two thousand lines back from line 2,600 starts at line 600: "mid" at 700 is in, "far" at 0 is out.
  let rows = features.store.for_you_rows_before(&meta.id, base + 2_600).unwrap();
  assert_eq!(row_contents(&rows), ["mid", "last"]);
}

/// The scan reads the archived lines behind a session's first screen.
#[tokio::test]
async fn the_for_you_scan_reads_rows_from_the_archive() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta = crate::test_support::create_node(
    &features.store,
    "for-you-archive",
    None,
    TaskProfile::Manager,
  )
  .await;
  let mut events = Vec::new();
  for index in 0..60usize {
    let mut event = if index % 20 == 0 {
      json!({"type": "user", "content": format!("archived {index}")})
    } else {
      hidden_filler()
    };
    event["timestamp"] = json!("2025-02-01T00:00:00+00:00");
    events.push(event);
  }
  for _ in 0..60usize {
    let stamp = json!("2100-01-01T00:00:00+00:00");
    events.push(
      json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "live"}]}, "timestamp": stamp}),
    );
    events.push(json!({"type": "master_done", "timestamp": stamp}));
  }
  // This test covers the archive scan, so seed the log in one write instead of syncing each fixture event.
  let mut log = Vec::new();
  let indexed_events = events.into_iter().enumerate();
  for (index, mut event) in indexed_events {
    event["id"] = json!(format!("fixture-{index}"));
    serde_json::to_writer(&mut log, &event).unwrap();
    log.push(b'\n');
  }
  std::fs::write(features.store.chat_events_path(&meta.id), log).unwrap();
  let archived = features
    .store
    .archive_events_before(&meta.id, UtcDateTime::parse("2099-01-01T00:00:00Z").unwrap())
    .await
    .unwrap();
  assert!(archived.is_some(), "the lines before the cutoff move to the archive");
  // The bootstrap reads the session's own archive offset, which the archive moved.
  let meta = features.store.require_session(&meta.id).await.unwrap();

  let payload =
    build_bootstrap_payload(&features.store, &features.hooks, &cfg_of(&features), &meta).unwrap();
  let start = payload.value[api::OLDEST_MESSAGE_ORDINAL_FIELD].as_u64().unwrap() as usize;
  assert!(start > 60, "the first screen starts past the archived lines, at {start}");
  let older = payload.value[OLDER_FOR_YOU_FIELD].as_array().unwrap();
  assert_eq!(
    row_contents(older),
    (0..3usize).map(|slot| format!("archived {}", slot * 20)).collect::<Vec<_>>()
  );
}

/// Only a manager session carries older For-you rows: a worker's bootstrap carries none even with such rows in its
/// events, and a manager session with no For-you rows carries none.
#[tokio::test]
async fn only_a_manager_session_carries_older_for_you_rows() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let worker =
    crate::test_support::create_node(&features.store, "for-you-worker", None, TaskProfile::Worker)
      .await;
  let events =
    (0..3usize).map(|turn| json!({"type": "user", "content": format!("worker {turn}")})).collect();
  append_all(&features, &worker.id, events);
  let payload =
    build_bootstrap_payload(&features.store, &features.hooks, &cfg_of(&features), &worker).unwrap();
  assert_eq!(payload.value[OLDER_FOR_YOU_FIELD], json!([]));

  let empty =
    crate::test_support::create_node(&features.store, "for-you-empty", None, TaskProfile::Manager)
      .await;
  let payload =
    build_bootstrap_payload(&features.store, &features.hooks, &cfg_of(&features), &empty).unwrap();
  assert_eq!(payload.value[OLDER_FOR_YOU_FIELD], json!([]));
}

fn cfg_of(features: &Arc<FeatureContext>) -> Arc<CharlieBotConfig> {
  features.config.get().expect("the test config loads")
}

#[tokio::test]
async fn pending_inputs_read_run_stop_facts_from_the_shared_fold() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  features
    .store
    .append_chat_event("worker", json!({"type": "run_stop_requested", "run_id": "stopped"}))
    .await
    .unwrap();
  let facts = TaskFacts {
    task_state: "open".to_string(),
    run_outcomes: HashMap::new(),
    run_outcome_string_none_ids: HashSet::new(),
    run_finish_positions: HashMap::new(),
    confirmed_input_ids: HashSet::new(),
    input_candidates: vec![
      Arc::new(json!({"id": "held"}).into()),
      Arc::new(json!({"id": "free"}).into()),
    ],
    imported_pending_ids: HashSet::new(),
    boundary_index: Some(0),
    boundary_open: true,
    close_events: Vec::new(),
    close_requests: Vec::new(),
    page_handed_over: false,
    user_spoke_after_page: false,
    close_request_ids: HashSet::new(),
    first_close_by_request: HashMap::new(),
    delivered_reports: HashSet::new(),
    linked_pages: Default::default(),
    clicked: Vec::new(),
    model_switches: Vec::new(),
    events_by_id: Default::default(),
    covered: 0,
  };
  let run_facts = features.store.run_facts("worker").unwrap();
  let pending =
    pending_input_events(&facts, &[run("stopped", &["held"], None)], &run_facts, "worker").unwrap();
  assert_eq!(pending.len(), 2);
  assert_eq!(pending[0]["id"], "held");
  assert_eq!(pending[1]["id"], "free");
}

#[test]
fn pending_inputs_remove_confirmed_and_claimed_ids() {
  let mut facts = TaskFacts {
    task_state: "open".to_string(),
    run_outcomes: HashMap::new(),
    run_outcome_string_none_ids: HashSet::new(),
    run_finish_positions: HashMap::new(),
    confirmed_input_ids: HashSet::new(),
    input_candidates: vec![
      Arc::new(json!({"id": "confirmed"}).into()),
      Arc::new(json!({"id": "claimed"}).into()),
      Arc::new(json!({"id": "pending"}).into()),
    ],
    imported_pending_ids: HashSet::new(),
    boundary_index: Some(0),
    boundary_open: true,
    close_events: Vec::new(),
    close_requests: Vec::new(),
    page_handed_over: false,
    user_spoke_after_page: false,
    close_request_ids: HashSet::new(),
    first_close_by_request: HashMap::new(),
    delivered_reports: HashSet::new(),
    linked_pages: Default::default(),
    clicked: Vec::new(),
    model_switches: Vec::new(),
    events_by_id: Default::default(),
    covered: 0,
  };
  facts.confirmed_input_ids.insert("confirmed".to_string());
  let pending = pending_input_events(
    &facts,
    &[run("live", &["claimed"], Some(12))],
    &RunFacts::default(),
    "worker",
  )
  .unwrap();
  assert_eq!(pending.len(), 1);
  assert_eq!(pending[0]["id"], "pending");
}

#[tokio::test]
async fn pending_inputs_fold_the_history_once_per_cache_generation() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta = crate::test_support::create_node(
    &features.store,
    "pending-inputs-count",
    None,
    TaskProfile::Manager,
  )
  .await;
  features
    .store
    .append_chat_event(&meta.id, json!({"type": "user", "content": "a pending question"}))
    .await
    .unwrap();
  let before = features.store.history_work();

  let (status, body) = crate::test_support::answer(
    pending_task_inputs(State(Arc::clone(&features)), AxumPath(meta.id.clone())).await,
  )
  .await;

  assert_eq!(status, StatusCode::OK);
  assert_eq!(body["items"].as_array().unwrap().len(), 1);
  let after_first = features.store.history_work();
  assert_eq!(
    after_first.file_reads - before.file_reads,
    0,
    "the cold fold scans the log and loads none of it"
  );
  assert_eq!(after_first.full_folds - before.full_folds, 1);
  let (second_status, _) = crate::test_support::answer(
    pending_task_inputs(State(Arc::clone(&features)), AxumPath(meta.id)).await,
  )
  .await;
  assert_eq!(second_status, StatusCode::OK);
  assert_eq!(features.store.history_work(), after_first);
}

/// An undelivered `--no-wake` message is listed with its mark, so a reader can tell it from an input that starts a turn.
#[tokio::test]
async fn pending_inputs_list_a_no_wake_message_with_its_mark() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let profile = TaskProfile::Manager;
  let meta =
    crate::test_support::create_node(&features.store, "pending-inputs-held", None, profile).await;
  let held =
    json!({"type": "agent_message", "content": "fyi", "from_session": "s", "no_wake": true});
  features.store.append_chat_event(&meta.id, held).await.unwrap();
  features
    .store
    .append_chat_event(&meta.id, json!({"type": "user", "content": "a question"}))
    .await
    .unwrap();
  let answer = pending_task_inputs(State(Arc::clone(&features)), AxumPath(meta.id)).await;
  let (status, body) = crate::test_support::answer(answer).await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(body["items"][0]["no_wake"], json!(true), "{body}");
  assert_eq!(body["items"][1]["no_wake"], Value::Null, "{body}");
}

/// The /runs page of a session with no fact checkpoint reads from a cold event cache the page and run states a warm
/// read reads, and the cold read loads no history. No scan has run for the session, so no checkpoint exists before
/// the read.
#[tokio::test]
async fn runs_of_a_cold_session_without_a_checkpoint_answer_what_a_warm_read_answers() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta = create_node(&features.store, "cold-runs", None, TaskProfile::Manager).await;
  features
    .store
    .append_chat_event(&meta.id, json!({"id": "ask", "type": "user", "content": "do the work"}))
    .await
    .unwrap();
  features
    .store
    .append_chat_event(
      &meta.id,
      json!({"id": "finish-1", "type": "run_finished", "run_id": "run-1", "outcome": "success",
             "input_event_ids": ["ask"]}),
    )
    .await
    .unwrap();
  let mut record = run("run-1", &["ask"], None);
  record.session_id = meta.id.clone();
  let run_dir = features.store.run_dir(&meta.id, "run-1");
  std::fs::create_dir_all(&run_dir).unwrap();
  std::fs::write(
    features.store.run_metadata_path(&meta.id, "run-1"),
    charliebot_store::run_records::run_record_text(&record),
  )
  .unwrap();
  features.store.clear_chat_events_cache(&meta.id);

  let page = |handles: &Arc<Handles>, id: &str| {
    let request = Request::builder()
      .uri(format!("/api/sessions/{id}/runs?order=asc&limit=500"))
      .body(Body::empty())
      .unwrap();
    session_runs(State(SessionRouteState(Arc::clone(handles))), AxumPath(id.to_string()), request)
  };
  let reads = features.store.history_work().file_reads;
  let (cold_status, cold) = crate::test_support::answer(page(&handles, &meta.id).await).await;
  assert_eq!(features.store.history_work().file_reads, reads, "the cold read loads no history");
  features.store.load_chat_events_shared_sync(&meta.id).unwrap();
  let (warm_status, warm) = crate::test_support::answer(page(&handles, &meta.id).await).await;

  assert_eq!(cold_status, StatusCode::OK);
  assert_eq!((cold_status, &cold), (warm_status, &warm), "the cold page equals the warm page");
  assert_eq!(cold["items"][0]["id"], "run-1");
  assert_eq!(cold["items"][0]["state"], "success");
  assert!(
    cold["items"][0].get("held_reason").is_none(),
    "a run that was never held carries no held_reason"
  );
}

/// A run carries its held reason only when the held list names that run in that session, so a run that is not in the
/// list, a run of another session with the same id, and every run under an empty list carry none.
#[test]
fn only_a_run_the_held_list_names_carries_its_held_reason() {
  let reason =
    "low disk: 9.6 GiB free, a start needs 10.5 GiB; 0 held runs ahead; checked every 5 minutes";
  let held = vec![HeldRunReason {
    session_id: "task-1".to_string(),
    run_id: "run-1".to_string(),
    held_reason: reason.to_string(),
  }];

  assert_eq!(held_reason_of(&held, "task-1", "run-1"), Some(reason));
  assert_eq!(
    held_reason_of(&held, "task-1", "run-2"),
    None,
    "a run the list does not name is not held"
  );
  assert_eq!(
    held_reason_of(&held, "task-2", "run-1"),
    None,
    "the same run id in another session is not held"
  );
  assert_eq!(held_reason_of(&[], "task-1", "run-1"), None, "an empty list names no held run");
}

/// The /runs page carries `review_start_sha` on a review run whose record holds one, and omits the key on a record
/// that holds none, so a record written before the field reads the same.
#[tokio::test]
async fn the_runs_page_carries_the_review_start_sha_only_when_the_record_holds_one() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta = create_node(&features.store, "runs-sha", None, TaskProfile::Manager).await;
  let mut reviewed = run("run-reviewed", &[], None);
  reviewed.session_id = meta.id.clone();
  reviewed.kind = RunKind::Review;
  reviewed.review_start_sha = Some("d".repeat(40));
  let mut plain = run("run-plain", &[], None);
  plain.session_id = meta.id.clone();
  for record in [reviewed, plain] {
    let run_dir = features.store.run_dir(&meta.id, &record.id);
    std::fs::create_dir_all(&run_dir).unwrap();
    std::fs::write(
      features.store.run_metadata_path(&meta.id, &record.id),
      charliebot_store::run_records::run_record_text(&record),
    )
    .unwrap();
  }
  let request = Request::builder()
    .uri(format!("/api/sessions/{}/runs?order=asc&limit=500", meta.id))
    .body(Body::empty())
    .unwrap();
  let (status, body) = crate::test_support::answer(
    session_runs(State(SessionRouteState(handles)), AxumPath(meta.id.clone()), request).await,
  )
  .await;

  assert_eq!(status, StatusCode::OK);
  let items = body["items"].as_array().expect("the page lists runs");
  let reviewed =
    items.iter().find(|item| item["id"] == "run-reviewed").expect("the review run is listed");
  assert_eq!(reviewed["review_start_sha"], json!("d".repeat(40)));
  let plain = items.iter().find(|item| item["id"] == "run-plain").expect("the plain run is listed");
  assert!(plain.get("review_start_sha").is_none(), "{plain}");
}

#[test]
fn displayed_backend_uses_worker_map_and_metadata_fallback() {
  let mut manager =
    SessionMetadata::new("synthetic-manager", "Synthetic manager", TaskProfile::Manager);
  manager.backend = "synthetic-configured-backend".to_string();
  manager.run_backend = Some("synthetic-retired-backend".to_string());
  assert_eq!(
    displayed_backend_id(&manager, Some("synthetic-retired-backend")).as_deref(),
    Some("synthetic-configured-backend")
  );

  let mut worker =
    SessionMetadata::new("synthetic-worker", "Synthetic worker", TaskProfile::Worker);
  worker.backend = "synthetic-configured-backend".to_string();
  worker.run_backend = Some("synthetic-retired-backend".to_string());
  assert_eq!(displayed_backend_id(&worker, None).as_deref(), Some("synthetic-configured-backend"));
  assert_eq!(
    displayed_backend_id(&worker, Some("synthetic-retired-backend")).as_deref(),
    Some("synthetic-retired-backend")
  );

  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  features.store.note_run_backend(&worker.id, "synthetic-retired-backend");
  let cfg = features.config.get().expect("the test config loads");
  let payload = active_backend_payload(&features.store, &worker, &cfg).unwrap();
  assert_eq!(payload["active_backend"], "synthetic-retired-backend");
  assert_eq!(payload["active_backend_type"], "");
  assert_eq!(
    payload["switchable_backends"],
    json!(["synthetic-retired-backend", "synthetic-a", "synthetic-b"])
  );
}

pub(super) const TRIGGER_SESSION_ID: &str = "synthetic-trigger-session";

pub(super) fn add_trigger_session(features: &FeatureContext) {
  let metadata =
    SessionMetadata::new(TRIGGER_SESSION_ID, "Synthetic trigger session", TaskProfile::Manager);
  let path = features.store.metadata_path(TRIGGER_SESSION_ID);
  std::fs::create_dir_all(path.parent().unwrap()).unwrap();
  std::fs::write(&path, metadata.to_json_string(&features.hooks.metadata_slots(), true)).unwrap();
}

pub(super) fn trigger_record(
  id: &str,
  status: TriggerStatus,
  fire_at: &str,
  created_at: &str,
) -> PendingTrigger {
  PendingTrigger {
    id: id.to_string(),
    session_id: TRIGGER_SESSION_ID.to_string(),
    fire_at: UtcDateTime::parse(fire_at).unwrap(),
    message: format!("synthetic wake {id}"),
    created_at: UtcDateTime::parse(created_at).unwrap(),
    status,
    fired_at: None,
    watch_targets: Vec::new(),
    fire_reason: None,
    renewed_at: Vec::new(),
  }
}

pub(super) fn write_trigger(features: &FeatureContext, trigger: &PendingTrigger) {
  let directory = features.store.session_dir(&trigger.session_id).join("triggers");
  std::fs::create_dir_all(&directory).unwrap();
  std::fs::write(
    directory.join(format!("{}.json", trigger.id)),
    serde_json::to_vec_pretty(trigger).unwrap(),
  )
  .unwrap();
}

pub(super) async fn pending_triggers_response(
  handles: &Arc<Handles>,
  session_id: &str,
) -> (StatusCode, Value) {
  let response = pending_triggers(
    State(Arc::clone(&handles.features)),
    State(SessionRouteState(Arc::clone(handles))),
    AxumPath(session_id.to_string()),
  )
  .await;
  let status = response.status();
  let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
  (status, serde_json::from_slice(&body).unwrap())
}

#[tokio::test]
async fn pending_triggers_are_empty_without_trigger_records() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  add_trigger_session(&features);
  let (status, body) = pending_triggers_response(&handles, TRIGGER_SESSION_ID).await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(body, json!([]));
}

#[tokio::test]
async fn pending_triggers_list_only_pending_records_by_fire_at() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  add_trigger_session(&features);
  // Creation order runs opposite to fire order, so `soon` leads only because the route sorts by `fire_at`.
  for trigger in [
    trigger_record("late", TriggerStatus::Pending, "2026-10-18T12:00:00Z", "2026-10-18T09:30:00Z"),
    trigger_record("fired", TriggerStatus::Fired, "2026-10-18T10:00:00Z", "2026-10-18T09:20:00Z"),
    trigger_record("soon", TriggerStatus::Pending, "2026-10-18T10:30:00Z", "2026-10-18T09:00:00Z"),
    trigger_record(
      "cancelled",
      TriggerStatus::Cancelled,
      "2026-10-18T10:15:00Z",
      "2026-10-18T09:10:00Z",
    ),
    trigger_record("mid", TriggerStatus::Pending, "2026-10-18T11:00:00Z", "2026-10-18T09:05:00Z"),
  ] {
    write_trigger(&features, &trigger);
  }
  let (status, body) = pending_triggers_response(&handles, TRIGGER_SESSION_ID).await;
  assert_eq!(status, StatusCode::OK);
  let records = body.as_array().unwrap();
  let ids: Vec<&str> = records.iter().map(|record| record["id"].as_str().unwrap()).collect();
  assert_eq!(ids, ["soon", "mid", "late"]);
  assert!(records.iter().all(|record| record["status"] == "pending"));
}

#[tokio::test]
async fn pending_triggers_refuse_a_missing_session() {
  let (_home, handles) = feature_context();
  let _features = Arc::clone(&handles.features);
  let (status, body) = pending_triggers_response(&handles, "synthetic-missing-session").await;
  assert_eq!(status, StatusCode::NOT_FOUND);
  assert_eq!(body, json!({"detail": SESSION_NOT_FOUND_DETAIL}));
}

#[test]
fn fallback_events_pages_keep_cold_physical_line_indexes() {
  let home = tempfile::tempdir().unwrap();
  let registry = Arc::new(RuntimeHooks::new());
  let config = registry.load_config(home.path()).unwrap();
  let slots = registry.metadata_slots();
  let store = Store::new(config, slots.clone(), registry.store_hooks()).unwrap();
  let session_id = "synthetic-lines";
  let meta = SessionMetadata::new(session_id, "Synthetic lines", TaskProfile::Manager);
  let metadata_path = store.metadata_path(session_id);
  fs::create_dir_all(metadata_path.parent().unwrap()).unwrap();
  fs::write(&metadata_path, meta.to_json_string(&slots, true)).unwrap();

  let events_path = store.chat_events_path(session_id);
  fs::create_dir_all(events_path.parent().unwrap()).unwrap();
  fs::write(
    &events_path,
    concat!(
      "{\"type\":\"user\",\"id\":\"line-0\",\"content\":\"Question zero\"}\n",
      "\n",
      "{malformed\n",
      "{\"type\":\"assistant\",\"id\":\"line-3\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"Answer three\"}]}}\n",
      "{\"type\":\"master_done\",\"id\":\"line-4\"}\n",
      "{\"type\":\"user\",\"id\":\"line-5\",\"content\":\"Question five\"}\n",
      "\n",
      "{malformed\n",
      "{\"type\":\"assistant\",\"id\":\"line-8\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"Answer eight\"}]}}\n",
      "{\"type\":\"master_done\",\"id\":\"line-9\"}"
    ),
  )
  .unwrap();

  let cases = [
    (4, 2, 2, vec!["Answer three"]),
    (8, 3, 5, vec!["Question five"]),
    (10, 4, 6, vec!["Answer eight", ""]),
    (3, 5, 0, vec!["Question zero"]),
    (u32::MAX as i64, 4, 6, vec!["Answer eight", ""]),
  ];
  for (before, limit, next_before, expected_content) in cases {
    let page = events_range_page(&store, session_id, 0, before, limit).unwrap();
    let content: Vec<&str> = page["messages"]
      .as_array()
      .unwrap()
      .iter()
      .map(|message| message["content"].as_str().unwrap_or(""))
      .collect();
    assert_eq!(content, expected_content, "before={before}, limit={limit}");
    assert_eq!(page["next_before"], next_before, "before={before}, limit={limit}");
    assert_eq!(page["has_more"], next_before > 0, "before={before}, limit={limit}");
  }
}

async fn events_page_body(features: &Arc<FeatureContext>, session_id: &str, query: &str) -> Value {
  let response = session_events(
    State(Arc::clone(features)),
    AxumPath(session_id.to_string()),
    Request::builder()
      .uri(format!("/api/sessions/{session_id}/events?{query}"))
      .body(Body::empty())
      .expect("the events request builds"),
  )
  .await;
  let (status, body) = answer(response).await;
  assert_eq!(status, StatusCode::OK);
  body
}

/// A first screen whose cursor lands inside its newest turn pages back from that cursor with no gap and no duplicate:
/// the older page holds the events before the cursor, and the first screen holds the events from it on.
#[tokio::test]
async fn an_events_page_before_a_mid_turn_cursor_joins_the_first_screen_with_no_gap() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta = crate::test_support::create_node(
    &features.store,
    "mid-cursor-join",
    None,
    TaskProfile::Manager,
  )
  .await;
  let mut events = fixture_turn_events(1, 700, true);
  let turn_users: Vec<String> = (0..10).map(|index| fixture_text(300 + index, 1_600)).collect();
  for user in &turn_users {
    events.push(json!({"type": "user", "content": user}));
  }
  events.push(json!({"type": "master_done"}));
  events.push(json!({"type": "run_finished", "run_id": "run-2"}));
  append_all(&features, &meta.id, events);
  let bootstrap =
    build_bootstrap_payload(&features.store, &features.hooks, &cfg_of(&features), &meta).unwrap();
  let cursor = bootstrap.value["oldest_message_ordinal"].as_u64().unwrap() as usize;
  let first_screen = bootstrap.value["messages"].as_array().unwrap();
  assert!(!renders(first_screen, &turn_users[0]), "the cursor lands inside the newest turn");
  assert!(renders(first_screen, &turn_users[9]), "the newest turn's last user message renders");
  let page = events_page_body(&features, &meta.id, &format!("before={cursor}&limit=40")).await;
  let older = page["messages"].as_array().unwrap();
  assert_eq!(
    page["next_before"],
    json!(cursor.saturating_sub(40)),
    "the page starts 40 events before the cursor"
  );
  let mut all_users = vec![fixture_text(1, 700)];
  all_users.extend(turn_users.iter().cloned());
  for user in &all_users {
    assert!(
      renders(older, user) ^ renders(first_screen, user),
      "a user message sits on exactly one page"
    );
  }
}

/// The events page memo: a repeat request serves the body it built until the live log grows past what the page
/// covers, then the page rebuilds. A `before` past the log's end names the newest page, so an appended event lands
/// in it.
#[tokio::test]
async fn a_repeat_events_page_serves_its_body_until_the_log_grows() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta = create_node(&features.store, "events-page-memo", None, TaskProfile::Manager).await;
  for turn in 0..3 {
    features
      .store
      .append_chat_event(
        &meta.id,
        json!({"type": "user", "id": format!("u{turn}"), "content": format!("question {turn}")}),
      )
      .await
      .unwrap();
  }
  let page = events_page_body(&features, &meta.id, "before=1000&limit=40").await;
  assert_eq!(page["messages"].as_array().unwrap().len(), 3);
  assert_eq!(
    events_page_body(&features, &meta.id, "before=1000&limit=40").await,
    page,
    "an unchanged log keeps the body it built"
  );

  features
    .store
    .append_chat_event(&meta.id, json!({"type": "user", "id": "u3", "content": "question 3"}))
    .await
    .unwrap();
  let grown = events_page_body(&features, &meta.id, "before=1000&limit=40").await;
  assert_eq!(grown["messages"].as_array().unwrap().len(), 4, "a grown log rebuilds the page");
}

/// The page's limit clamp admits the seek's gap-sized asks: a request past the old 200-event page
/// returns the whole span in one answer, which is what bounds the "new since" seek to two requests.
#[tokio::test]
async fn an_events_page_serves_a_limit_past_the_old_page_size() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta =
    create_node(&features.store, "events-page-large-limit", None, TaskProfile::Manager).await;
  let events = (0..300)
    .map(
      |index| json!({"type": "user", "id": format!("u{index}"), "content": format!("question {index}")}),
    )
    .collect();
  append_all(&features, &meta.id, events);
  let page = events_page_body(&features, &meta.id, "before=1000&limit=400").await;
  assert_eq!(page["messages"].as_array().unwrap().len(), 300);
  assert_eq!(page["has_more"], json!(false));
  assert_eq!(page["next_before"], json!(0));
}

/// One event of the `from=user` fixture: a real user message, an assistant reply, a platform summon, a platform nudge,
/// and a user-role tool-result echo that carries its payload under `message`, in turn.
fn user_answer_fixture_event(index: usize) -> Value {
  match index % 5 {
    0 => json!({"type": "user", "content": format!("question {index}")}),
    1 => json!({"type": "assistant", "content": format!("answer {index}")}),
    2 => {
      json!({"type": "agent_message", "content": format!("summon {index}"), "slack": {"event_id": format!("Ev{index}")}})
    }
    3 => json!({
      "type": "agent_message",
      "content": format!("nudge {index}"),
      "slack": {"event_id": format!("Ev{index}"), "nudge_of": "Ev0"}
    }),
    _ => json!({
      "type": "user",
      "message": {"content": [{"type": "tool_result", "tool_use_id": format!("toolu_{index}")}]}
    }),
  }
}

/// The messages of each page of a full walk back from the newest event, newest page first, at `limit` events a page.
async fn walk_pages(
  features: &Arc<FeatureContext>,
  session_id: &str,
  limit: usize,
) -> Vec<Vec<Value>> {
  let mut pages = Vec::new();
  let mut before = 1_000_000usize;
  loop {
    let page =
      events_page_body(features, session_id, &format!("before={before}&limit={limit}")).await;
    pages.push(page["messages"].as_array().unwrap().clone());
    if page["has_more"] != json!(true) {
      return pages;
    }
    before = page["next_before"].as_u64().unwrap() as usize;
  }
}

/// The `from=user` answer of a history that spans more than 1,000 one-event pages: the walk that a full read takes,
/// filtered to the dialog's messages, gives the answer's messages in order, and one answer covers the history.
#[ignore = "integration"]
#[tokio::test]
async fn a_user_answer_keeps_the_dialog_messages_of_a_history_of_more_than_a_thousand_pages() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta = create_node(&features.store, "from-user-long", None, TaskProfile::Manager).await;
  append_all(&features, &meta.id, (0..1_100).map(user_answer_fixture_event).collect());

  let pages = walk_pages(&features, &meta.id, 1).await;
  assert!(pages.len() > 1_000, "the fixture spans {} pages", pages.len());
  let expected: Vec<Value> = pages
    .iter()
    .rev()
    .flatten()
    .filter(|message| is_user_or_summon_message(message))
    .cloned()
    .collect();
  assert!(expected.len() > 400, "the fixture holds dialog messages on many pages");

  let answer = events_page_body(&features, &meta.id, "before=1000000&limit=1&from=user").await;
  assert_eq!(answer["messages"], json!(expected));
  assert_eq!(answer["has_more"], json!(false));
  assert_eq!(answer["next_before"], json!(0));
}

/// One event of the deferral fixture: each attached run opens with a `session_attached` marker and closes with a
/// `master_done` 100 events later, and the user events inside it move to its end. The runs straddle the 200-event page
/// boundaries, so a page sees a run's user events before or after its closing marker.
fn deferral_fixture_event(index: usize) -> Value {
  match index % 120 {
    0 => json!({"type": "session_attached", "session_id": format!("run-{index}")}),
    100 => json!({"type": "master_done"}),
    _ => user_answer_fixture_event(index),
  }
}

/// The `from=user` answer at the CLI's page size of 200 keeps the dialog messages the page walk keeps, including the
/// user events that a run defers across a page boundary.
#[tokio::test]
async fn a_user_answer_defers_the_user_events_of_a_run_across_pages_as_the_page_walk_does() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta = create_node(&features.store, "from-user-deferral", None, TaskProfile::Manager).await;
  append_all(&features, &meta.id, (0..1_000).map(deferral_fixture_event).collect());

  let pages = walk_pages(&features, &meta.id, 200).await;
  let expected: Vec<Value> = pages
    .iter()
    .rev()
    .flatten()
    .filter(|message| is_user_or_summon_message(message))
    .cloned()
    .collect();
  assert!(expected.len() > 100, "the fixture holds {} dialog messages", expected.len());

  let answer = events_page_body(&features, &meta.id, "before=1000000&limit=200&from=user").await;
  assert_eq!(answer["messages"], json!(expected));
  assert_eq!(answer["has_more"], json!(false));
}

/// A worker session answers `from=user` from its transcript: the walk of its pages at the same page size gives the
/// answer's messages in order.
#[tokio::test]
async fn a_worker_user_answer_keeps_the_dialog_messages_of_its_transcript_pages() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let worker = create_node(&features.store, "from-user-worker", None, TaskProfile::Worker).await;
  append_all(&features, &worker.id, (0..300).map(user_answer_fixture_event).collect());

  let pages = walk_pages(&features, &worker.id, 7).await;
  let expected: Vec<Value> = pages
    .iter()
    .rev()
    .flatten()
    .filter(|message| is_user_or_summon_message(message))
    .cloned()
    .collect();
  assert!(!expected.is_empty(), "the worker's transcript holds dialog messages");

  let answer = events_page_body(&features, &worker.id, "before=1000000&limit=7&from=user").await;
  assert_eq!(answer["messages"], json!(expected));
  assert_eq!(answer["has_more"], json!(false));
}

/// A log of `archived` old events followed by live lines: a user message, an assistant reply, a blank line, a
/// malformed line, and the newest user message. The blank and malformed lines each take a physical line index and no
/// event, so a count of parsed events falls two short of the physical lines.
fn blank_and_malformed_user_log(archived: usize) -> String {
  const OLD_STAMP: &str = "2025-02-01T00:00:00+00:00";
  const LIVE_STAMP: &str = "2100-01-01T00:00:00+00:00";
  let event = |id: &str, kind: &str, content: &str, stamp: &str| {
    json!({"id": id, "type": kind, "content": content, "timestamp": stamp}).to_string()
  };
  let mut lines: Vec<String> = (0..archived)
    .map(|index| {
      event(&format!("old-{index}"), "user", &format!("archived question {index}"), OLD_STAMP)
    })
    .collect();
  lines.push(event("live-question", "user", "live question", LIVE_STAMP));
  lines.push(event("live-answer", "assistant", "live answer", LIVE_STAMP));
  lines.push(String::new());
  lines.push(r#"{"id": "torn", "type": "user", "content": "half a line"#.to_string());
  lines.push(event("newest", "user", "newest question", LIVE_STAMP));
  lines.iter().map(|line| format!("{line}\n")).collect()
}

/// The `from=user` answer of a log with a blank and a malformed line keeps the walk's user messages, the newest
/// included, whether the log is archived and whatever its event cache holds. The answer is taken before the walk, so
/// a cold cache stays cold for it.
async fn user_answer_of_a_blank_and_malformed_log_matches_the_walk(archived: bool, warm: bool) {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta =
    create_node(&features.store, "from-user-blank-and-malformed", None, TaskProfile::Manager).await;
  let archived_events = if archived { 12 } else { 0 };
  std::fs::write(
    features.store.chat_events_path(&meta.id),
    blank_and_malformed_user_log(archived_events),
  )
  .unwrap();
  if archived {
    let moved = features
      .store
      .archive_events_before(&meta.id, UtcDateTime::parse("2099-01-01T00:00:00Z").unwrap())
      .await
      .unwrap();
    assert!(moved.is_some(), "the old lines move to the archive");
  }
  if warm {
    features.store.load_chat_events_shared_sync(&meta.id).unwrap();
  }

  // Page sizes on both sides of the log's blank and malformed count, so a page boundary falls on each side of them.
  for limit in [1, 2, 3] {
    let answer =
      events_page_body(&features, &meta.id, &format!("before=1000000&limit={limit}&from=user"))
        .await;
    let pages = walk_pages(&features, &meta.id, limit).await;
    let expected: Vec<Value> = pages
      .iter()
      .rev()
      .flatten()
      .filter(|message| is_user_or_summon_message(message))
      .cloned()
      .collect();
    assert!(
      expected.iter().any(|message| message.to_string().contains("newest question")),
      "the walk reaches the newest"
    );
    assert_eq!(answer["messages"], json!(expected), "limit {limit}");
    assert_eq!(answer["has_more"], json!(false), "limit {limit}");
  }
}

/// An archived log with a warm cache: the cache counts parsed events, but the archived page reads physical lines, so
/// the answer must count the physical lines to reach the newest message.
#[tokio::test]
async fn a_user_answer_of_an_archived_log_with_a_warm_cache_keeps_the_newest_message() {
  user_answer_of_a_blank_and_malformed_log_matches_the_walk(true, true).await;
}

#[tokio::test]
async fn a_user_answer_of_an_archived_log_with_a_cold_cache_keeps_the_walks_messages() {
  user_answer_of_a_blank_and_malformed_log_matches_the_walk(true, false).await;
}

#[tokio::test]
async fn a_user_answer_of_an_unarchived_log_with_a_cold_cache_keeps_the_walks_messages() {
  user_answer_of_a_blank_and_malformed_log_matches_the_walk(false, false).await;
}

#[tokio::test]
async fn a_user_answer_of_an_unarchived_log_with_a_warm_cache_keeps_the_walks_messages() {
  user_answer_of_a_blank_and_malformed_log_matches_the_walk(false, true).await;
}

/// The events route refuses a `from` value other than `user`, so a misspelt filter never answers with every message.
#[tokio::test]
async fn the_events_route_refuses_a_from_value_it_does_not_name() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta = create_node(&features.store, "from-user-refused", None, TaskProfile::Manager).await;
  let response = session_events(
    State(Arc::clone(&features)),
    AxumPath(meta.id.clone()),
    Request::builder()
      .uri(format!("/api/sessions/{}/events?before=10&limit=1&from=assistant", meta.id))
      .body(Body::empty())
      .expect("the events request builds"),
  )
  .await;
  let (status, _) = answer(response).await;
  assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[test]
fn an_events_window_walks_back_through_the_lines_of_the_file() {
  let directory = tempfile::tempdir().unwrap();
  let path = directory.path().join("chat_events.jsonl");
  fs::write(&path, "{\"n\":1}\n{\"n\":2}\n{\"n\":3}\n{\"n\":4}\n{\"n\":5}\n").unwrap();
  let size = fs::metadata(&path).unwrap().size();

  let (body, start) = events_window(&path, size, 2, None).unwrap();
  assert_eq!(body.as_ref(), b"{\"n\":4}\n{\"n\":5}\n");
  assert_eq!(start, 24);

  let (body, start) = events_window(&path, size, 2, Some(start)).unwrap();
  assert_eq!(body.as_ref(), b"{\"n\":2}\n{\"n\":3}\n");
  assert_eq!(start, 8);

  let (body, start) = events_window(&path, size, 2, Some(start)).unwrap();
  assert_eq!(
    body.as_ref(),
    b"{\"n\":1}\n",
    "a window short of its count starts at the file's first byte"
  );
  assert_eq!(start, 0);

  let (body, start) = events_window(&path, size, 2, Some(0)).unwrap();
  assert!(body.is_empty(), "a window before the first byte holds no line");
  assert_eq!(start, 0);
}

#[test]
fn an_events_window_counts_a_final_line_without_a_terminator() {
  let directory = tempfile::tempdir().unwrap();
  let path = directory.path().join("chat_events.jsonl");
  fs::write(&path, "a\nb\nc").unwrap();
  let size = fs::metadata(&path).unwrap().size();

  let (body, start) = events_window(&path, size, 1, None).unwrap();
  assert_eq!(body.as_ref(), b"c");
  assert_eq!(start, 4);

  let (body, start) = events_window(&path, size, 2, None).unwrap();
  assert_eq!(body.as_ref(), b"b\nc");
  assert_eq!(start, 2);
}

#[test]
fn an_events_window_snaps_into_line_before_a_mid_line_offset() {
  let directory = tempfile::tempdir().unwrap();
  let path = directory.path().join("chat_events.jsonl");
  fs::write(&path, "a\nb\nc\n").unwrap();
  let size = fs::metadata(&path).unwrap().size();

  let (body, start) = events_window(&path, size, 1, Some(5)).unwrap();
  assert_eq!(body.as_ref(), b"b\n");
  assert_eq!(start, 2);
}

#[tokio::test]
async fn events_jsonl_serves_gzip_level_four_for_tail_windows_and_zstd_for_full_files() {
  let (_home, handles) = feature_context();
  let features = Arc::clone(&handles.features);
  let meta =
    crate::test_support::create_node(&features.store, "events-zstd", None, TaskProfile::Manager)
      .await;
  let path = features.store.chat_events_path(&meta.id);
  fs::create_dir_all(path.parent().unwrap()).unwrap();
  let raw =
    "{\"type\":\"user\",\"content\":\"hello\"}\n{\"type\":\"assistant\",\"content\":\"world\"}\n";
  fs::write(&path, raw).unwrap();

  let window_req = Request::builder()
    .uri("/events.jsonl?tail=1")
    .header(header::ACCEPT_ENCODING, "gzip, zstd")
    .body(Body::empty())
    .unwrap();
  let window_resp =
    events_jsonl(State(Arc::clone(&features)), AxumPath(meta.id.clone()), window_req).await;
  assert_eq!(window_resp.headers()[header::CONTENT_ENCODING], "gzip");
  assert_eq!(window_resp.headers()[header::VARY], "Accept-Encoding");
  let window_bytes = axum::body::to_bytes(window_resp.into_body(), usize::MAX).await.unwrap();
  let window = b"{\"type\":\"assistant\",\"content\":\"world\"}\n";
  let mut decoded = Vec::new();
  GzDecoder::new(&window_bytes[..]).read_to_end(&mut decoded).unwrap();
  assert_eq!(decoded, window);
  assert_eq!(
    window_bytes.as_ref(),
    gzip_level_four(window),
    "the events tail is served at gzip level four"
  );

  // A client that does not accept gzip gets the window uncompressed, as the parent serves it.
  for accept in [Some("zstd"), None] {
    let mut builder = Request::builder().uri("/events.jsonl?tail=1");
    if let Some(accept) = accept {
      builder = builder.header(header::ACCEPT_ENCODING, accept);
    }
    let req = builder.body(Body::empty()).unwrap();
    let resp = events_jsonl(State(Arc::clone(&features)), AxumPath(meta.id.clone()), req).await;
    assert!(
      resp.headers().get(header::CONTENT_ENCODING).is_none(),
      "the parent serves identity without gzip"
    );
    assert_eq!(resp.headers()[header::VARY], "Accept-Encoding");
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    assert_eq!(bytes.as_ref(), window);
  }

  let full_req = Request::builder()
    .uri("/events.jsonl")
    .header(header::ACCEPT_ENCODING, "zstd, gzip")
    .body(Body::empty())
    .unwrap();
  let full_resp =
    events_jsonl(State(Arc::clone(&features)), AxumPath(meta.id.clone()), full_req).await;
  assert_eq!(full_resp.headers()[header::CONTENT_ENCODING], "zstd");
  assert_eq!(full_resp.headers()[header::VARY], "Accept-Encoding");
  let full_bytes = axum::body::to_bytes(full_resp.into_body(), usize::MAX).await.unwrap();
  assert_eq!(zstd::decode_all(&full_bytes[..]).unwrap(), raw.as_bytes());
}

// The test occupies the only blocking thread, so a usage read sent to the pool waits while this thread goes on.
#[test]
fn a_held_usage_read_leaves_the_async_thread_free() {
  let runtime = Builder::new_current_thread()
    .enable_all()
    .max_blocking_threads(1)
    .build()
    .expect("the runtime builds");
  runtime.block_on(async {
    let (_home, handles) = feature_context();
    let meta = create_node(&handles.features.store, "held-usage", None, TaskProfile::Manager).await;
    let (release, held) = std::sync::mpsc::channel::<()>();
    let holder = tokio::task::spawn_blocking(move || held.recv());
    let mut read = std::pin::pin!(session_usage(
      State(Arc::clone(&handles.features)),
      State(SessionRouteState(Arc::clone(&handles))),
      AxumPath(meta.id.clone()),
    ));
    tokio::select! {
      biased;
      _ = &mut read => panic!("the usage answer was read on the async thread"),
      () = tokio::task::yield_now() => {}
    }
    release.send(()).expect("the holder waits");
    let (status, body) = answer(read.await).await;
    assert!(status.is_success(), "{body}");
    holder.await.expect("the holder ends").expect("the holder was released");
  });
}
