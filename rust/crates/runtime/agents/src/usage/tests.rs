/// The fold input over a test's owned events, matching the shared slices the routes fold.
pub(crate) fn event_refs(events: &[Value]) -> Vec<&Value> {
  events.iter().collect()
}

use std::path::Path;
use std::sync::OnceLock;

use charliebot_core::test_support::LogCapture;

use charliebot_backends::drivers::anthropic_compatible;
use charliebot_backends::drivers::claude_code;
use charliebot_backends::drivers::codex;
use charliebot_backends::drivers::codex::CodexHost;
use charliebot_core::hot_reload::HotReload;
use charliebot_services::backend::{ContextLimits, Env};
use charliebot_store::Store;
use charliebot_store::metadata::TaskProfile;

use super::*;
use charliebot_services::{HookError, RuntimeHooks};

type RegisterFn = fn(&mut RuntimeHooks) -> Result<(), HookError>;

const GOLDEN_FIXTURE: &str = include_str!("../../tests/fixtures/usage_golden.json");

fn registry() -> RuntimeHooks {
  RuntimeHooks::default()
}

fn synthetic_codex_home() -> &'static Path {
  static HOME: OnceLock<tempfile::TempDir> = OnceLock::new();
  HOME.get_or_init(|| tempfile::tempdir().unwrap()).path()
}

fn register_codex(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  codex::register_with_host(
    registry,
    &CodexHost { path: "/synthetic/bin".to_string(), home: synthetic_codex_home().to_path_buf() },
  )
}

pub(crate) fn register_anthropic_compatible(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  anthropic_compatible::register(registry)
}

fn golden_usage_reference(profile: &str, events: &[Value], backend_option: Option<Value>) -> Value {
  let mut request = json!({"profile": profile, "events": events});
  if let Some(backend_option) = backend_option {
    request["backend_option"] = backend_option;
  }
  let fixture: Value = serde_json::from_str(GOLDEN_FIXTURE).unwrap();
  assert_eq!(fixture["base_commit"], "a572e7ca71858d9ba52f0abc2726fa44213210ac");
  for case in fixture["cases"].as_array().unwrap() {
    let mut recorded_request = case["request"].clone();
    replace_fixture_hosts(&mut recorded_request);
    if recorded_request == request {
      return case["expected"].clone();
    }
  }
  panic!("no recorded Python usage result matches request {request}");
}

fn replace_fixture_hosts(value: &mut Value) {
  match value {
    Value::String(text) => {
      *text =
        text.replace("api.$HOST", "api.synthetic.example").replace("$HOST", "synthetic.example");
    }
    Value::Array(values) => values.iter_mut().for_each(replace_fixture_hosts),
    Value::Object(fields) => fields.values_mut().for_each(replace_fixture_hosts),
    Value::Null | Value::Bool(_) | Value::Number(_) => {}
  }
}

pub(crate) fn owner_over(home: &Path, registry: Arc<RuntimeHooks>) -> (SessionUsage, Arc<Store>) {
  let config = registry.load_config(home).unwrap();
  let config_file = config.config_file();
  let reload_value = config.clone();
  let hot_config = Arc::new(HotReload::new(
    config_file,
    "session_usage_test_config_reload_failed",
    Box::new(move || Ok(reload_value.clone())),
  ));
  let store =
    Arc::new(Store::new(config, registry.metadata_slots(), registry.store_hooks()).unwrap());
  (SessionUsage::new(hot_config, Arc::clone(&store), registry), store)
}

pub(crate) fn write_events(store: &Store, session_id: &str, events: &[Value]) {
  let path = store.chat_events_path(session_id);
  std::fs::create_dir_all(path.parent().unwrap()).unwrap();
  let body =
    events.iter().map(serde_json::to_string).collect::<Result<Vec<_>, _>>().unwrap().join("\n");
  std::fs::write(path, format!("{body}\n")).unwrap();
}

/// The generic fold reads compact events in place. Over one corpus, the fold over compact events answers
/// exactly what the fold over owned JSON values answers, with no per-event conversion in between.
#[test]
fn the_fold_over_compact_events_answers_what_the_fold_over_owned_values_answers() {
  let events = vec![
    json!({"type": "assistant", "message": {"model": "model-a", "usage": {"input_tokens": 10, "cache_creation_input_tokens": 2, "cache_read_input_tokens": 3}}}),
    json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "synthetic body"}], "usage": {"input_tokens": 20, "output_tokens": 5}}, "timestamp": "2026-01-01T00:00:00Z"}),
    json!({"type": "result", "modelUsage": {"model-a": {"contextWindow": 100}}, "total_cost_usd": 0.25}),
    json!({"type": "system", "subtype": "compact_boundary", "compact_metadata": {"post_tokens": 12345}}),
  ];
  let compact = events.iter().map(ChatEvent::from_value).collect::<Vec<_>>();
  let value_refs = event_refs(&events);
  let compact_refs = compact.iter().collect::<Vec<_>>();
  let from_values = fold_usage(&value_refs, RunKind::Work, &registry(), None).unwrap();
  let from_compact = fold_usage(&compact_refs, RunKind::Work, &registry(), None).unwrap();
  assert_eq!(from_values, from_compact);
  // The compact boundary's post-tokens replace the chosen prompt tokens, in both forms alike.
  assert_eq!(from_compact["context_tokens"], 12345);
}

#[test]
fn claude_tier_uses_assistant_event_tokens_not_result_cumulative() {
  let events = vec![
    json!({"type": "assistant", "message": {"model": "model-a", "usage": {"input_tokens": 10, "cache_creation_input_tokens": 2, "cache_read_input_tokens": 3}}}),
    json!({"type": "result", "modelUsage": {"model-a": {"contextWindow": 100}}, "total_cost_usd": 0.25}),
  ];
  let usage = fold_usage(&event_refs(&events), RunKind::Work, &registry(), None).unwrap();
  assert_eq!(usage["context_tokens"], 15);
  assert_eq!(usage["model"], "model-a");
  assert_eq!(usage["total_cost_usd"], 0.25);
}

#[test]
fn anthropic_compatible_usage_uses_the_option_context_window() {
  let mut registry = RuntimeHooks::new();
  registry.install_package("backends.anthropic_compatible", register_anthropic_compatible).unwrap();
  let home = tempfile::tempdir().unwrap();
  std::fs::write(
      home.path().join("config.yaml"),
      "backends:\n  options:\n    - id: anthro\n      label: Anthropic compatible\n      type: cc-anthropic-compatible\n      model: synthetic-model\n      api_base: https://api.synthetic.example\n      context_window: 409600\n",
    )
    .unwrap();
  let config = registry.load_config(home.path()).unwrap();
  let option = &config.backends.options[0];
  let events = vec![
    json!({"type": "assistant", "message": {"model": "synthetic-model", "usage": {
      "input_tokens": 1200, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0
    }}}),
    json!({"type": "result", "modelUsage": {"synthetic-model": {"contextWindow": 1_000_000}}}),
  ];

  let python = golden_usage_reference(
    "manager",
    &events,
    Some(json!({
      "id": "anthro",
      "label": "Anthropic compatible",
      "type": "cc-anthropic-compatible",
      "model": "synthetic-model",
      "api_base": "https://api.synthetic.example",
      "context_window": 409_600,
    })),
  );
  let usage =
    fold_usage(&event_refs(&events), RunKind::ManagerTurn, &registry, Some(option)).unwrap();

  assert_eq!(serde_json::to_value(RunKind::ManagerTurn).unwrap(), python["run_kind"]);
  assert_eq!(usage, python["usage"]);
  assert_eq!(usage["context_full"], 409_600);
  assert_eq!(usage["context_compact_at"], 376_600);
}

/// A gateway run's raw stream, as the gateway returns it: every `assistant` event reads zero, and each request's real
/// usage arrives only in its `message_delta` stream event. The second request's prompt is 2439 + 8717 tokens.
const GATEWAY_STREAM: &str = concat!(
  r#"{"type":"stream_event","event":{"type":"message_start","message":{"id":"msg_1","model":"gemini-4-neon","usage":{"input_tokens":0,"output_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}},"api_message_id":"msg_1","parent_tool_use_id":null,"session_id":"session-1","uuid":"uuid-1"}"#,
  "\n",
  r#"{"type":"assistant","message":{"id":"msg_1","model":"gemini-4-neon","role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"echo probe-ok"}}],"usage":{"input_tokens":0,"output_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}},"parent_tool_use_id":null,"session_id":"session-1","uuid":"uuid-2"}"#,
  "\n",
  r#"{"type":"stream_event","event":{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"input_tokens":11065,"output_tokens":70}},"api_message_id":"msg_1","parent_tool_use_id":null,"session_id":"session-1","uuid":"uuid-3"}"#,
  "\n",
  r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"probe-ok"}]},"parent_tool_use_id":null,"session_id":"session-1","uuid":"uuid-4"}"#,
  "\n",
  r#"{"type":"stream_event","event":{"type":"message_start","message":{"id":"msg_sub","model":"gemini-4-neon","usage":{"input_tokens":0,"output_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}},"api_message_id":"msg_sub","parent_tool_use_id":"toolu_agent","session_id":"session-1","uuid":"uuid-5"}"#,
  "\n",
  r#"{"type":"assistant","message":{"id":"msg_sub","model":"gemini-4-neon","role":"assistant","content":[{"type":"text","text":"sub"}],"usage":{"input_tokens":0,"output_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}},"parent_tool_use_id":"toolu_agent","session_id":"session-1","uuid":"uuid-6"}"#,
  "\n",
  r#"{"type":"stream_event","event":{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":500,"output_tokens":3}},"api_message_id":"msg_sub","parent_tool_use_id":"toolu_agent","session_id":"session-1","uuid":"uuid-7"}"#,
  "\n",
  r#"{"type":"stream_event","event":{"type":"message_start","message":{"id":"msg_2","model":"gemini-4-neon","usage":{"input_tokens":0,"output_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}},"api_message_id":"msg_2","parent_tool_use_id":null,"session_id":"session-1","uuid":"uuid-8"}"#,
  "\n",
  r#"{"type":"assistant","message":{"id":"msg_2","model":"gemini-4-neon","role":"assistant","content":[{"type":"text","text":"DONE"}],"usage":{"input_tokens":0,"output_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}},"parent_tool_use_id":null,"session_id":"session-1","uuid":"uuid-9"}"#,
  "\n",
  r#"{"type":"stream_event","event":{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":2439,"output_tokens":10,"cache_read_input_tokens":8717}},"api_message_id":"msg_2","parent_tool_use_id":null,"session_id":"session-1","uuid":"uuid-10"}"#,
  "\n",
  r#"{"type":"result","subtype":"success","is_error":false,"usage":{"input_tokens":13504,"cache_creation_input_tokens":0,"cache_read_input_tokens":8717,"output_tokens":80},"modelUsage":{"gemini-4-neon":{"contextWindow":409600}}}"#,
);

#[test]
fn gateway_request_usage_gives_the_header_a_context_number() {
  use charliebot_services::backend::{AgentBackend, LaunchArgs};

  let mut registry = RuntimeHooks::new();
  registry.install_package("backends.anthropic_compatible", register_anthropic_compatible).unwrap();
  let home = tempfile::tempdir().unwrap();
  std::fs::write(
      home.path().join("config.yaml"),
      "backends:\n  options:\n    - id: gateway\n      label: Gateway\n      type: cc-anthropic-compatible\n      model: gemini-4-neon\n      api_base: https://api.synthetic.example\n      context_window: 409600\n",
    )
    .unwrap();
  let config = registry.load_config(home.path()).unwrap();
  let option = &config.backends.options[0];
  let backend = claude_code::AnthropicEndpointBackend::new(
    "https://api.synthetic.example".to_string(),
    "synthetic-token".to_string(),
    "gemini-4-neon".to_string(),
    Some(409_600),
    None,
    false,
    None,
    8123,
    LaunchArgs {
      cgroup_session_id: Some("worker-session".to_string()),
      backend_kwargs: serde_json::json!({"run_id": "worker-run"}).as_object().unwrap().clone(),
      ..Default::default()
    },
    charliebot_core::cgroup::SessionCgroupConfig::disabled(),
  )
  .unwrap();
  assert!(backend.build_command("").unwrap().contains(&"--include-partial-messages".to_string()));

  let mut translator = backend.translator();
  let mut events = Vec::new();
  for line in GATEWAY_STREAM.lines() {
    events.extend(translator.translate(serde_json::from_str(line).unwrap()).unwrap());
  }
  let shape: Vec<&str> = events.iter().map(|event| event["type"].as_str().unwrap()).collect();
  assert_eq!(shape, ["assistant", "user", "assistant", "assistant", "result"]);

  let usage =
    fold_usage(&event_refs(&events), RunKind::ManagerTurn, &registry, Some(option)).unwrap();

  assert_eq!(usage["context_tokens"], 11_156);
  assert_eq!(usage["context_full"], 409_600);
}

#[test]
fn claude_tier_ignores_subagent_and_synthetic_assistant_events() {
  let events = vec![
    json!({"type": "assistant", "parent_tool_use_id": "tool-1", "message": {"model": "subagent", "usage": {"input_tokens": 100}}}),
    json!({"type": "assistant", "message": {"model": "empty", "usage": {"input_tokens": 0}}}),
    json!({"type": "assistant", "message": {"model": "main", "usage": {"input_tokens": 7}}}),
  ];
  let usage = fold_usage(&event_refs(&events), RunKind::Work, &registry(), None).unwrap();
  assert_eq!(usage["context_tokens"], 7);
  assert_eq!(usage["model"], "main");
}

#[test]
fn total_cost_sums_results_and_rounds_to_four_places() {
  let events = vec![
    json!({"type": "result", "total_cost_usd": 0.12345}),
    json!({"type": "result", "total_cost_usd": 0.00005}),
  ];
  assert_eq!(
    fold_usage(&event_refs(&events), RunKind::Work, &registry(), None).unwrap()["total_cost_usd"],
    0.1235
  );
}

#[test]
fn an_event_type_or_subtype_no_arm_names_is_skipped_and_the_fold_goes_on() {
  let known = vec![json!({"type": "result", "total_cost_usd": 0.25})];
  let with_unnamed = vec![
    json!({"type": "a_type_a_newer_writer_added", "content": "x"}),
    json!({"type": "result", "total_cost_usd": 0.25}),
    json!({"type": "system", "subtype": "a_subtype_a_newer_writer_added"}),
  ];
  assert_eq!(
    fold_usage(&event_refs(&with_unnamed), RunKind::Work, &registry(), None).unwrap(),
    fold_usage(&event_refs(&known), RunKind::Work, &registry(), None).unwrap()
  );
}

#[test]
fn records_with_no_type_log_once_per_pass_with_their_count() {
  let absent: Vec<Value> =
    (0..1000).map(|index| json!({"id": format!("r{index}"), "content": "x"})).collect();
  let log = LogCapture::default();
  let _capture = log.install();
  fold_usage(&event_refs(&absent), RunKind::Work, &registry(), None).unwrap();
  let text = log.text();
  assert_eq!(text.matches("store_fold_unnamed_type").count(), 1, "{text}");
  assert!(text.contains("count=1000") && text.contains("<absent>"), "{text}");
}

#[test]
fn a_session_marker_is_skipped_but_untyped_and_malformed_types_still_log() {
  let events = vec![
    json!({"session_id": "ses_synthetic", "id": "marker", "timestamp": "2026-08-18T23:24:02Z"}),
    json!({"id": "fault", "content": "x"}),
    json!({"type": 7, "session_id": "ses_malformed", "id": "malformed", "content": "x"}),
  ];
  let log = LogCapture::default();
  let _capture = log.install();
  fold_usage(&event_refs(&events), RunKind::Work, &registry(), None).unwrap();
  let text = log.text();
  assert_eq!(text.matches("store_fold_unnamed_type").count(), 1, "{text}");
  assert!(text.contains("count=2") && text.contains("<absent>"), "{text}");
}

#[test]
fn the_stored_names_the_writers_emit_log_nothing_in_the_usage_fold() {
  let types = [
    event_types::AI_TITLE,
    event_types::ATIS_LATCH,
    event_types::ATTACHMENT,
    event_types::COMMAND,
    event_types::CONTEXT,
    event_types::COST_STATE,
    event_types::FILE_HISTORY_SNAPSHOT,
    event_types::FILE_WRITE,
    event_types::IMPROVE_COMPLETED,
    event_types::IMPROVE_STOPPED,
    event_types::LAST_PROMPT,
    event_types::LISTENER_MOVED,
    event_types::MODE,
    event_types::OBSERVATION,
    event_types::PERMISSION_MODE,
    event_types::PR_LINK,
    event_types::QUEUE_OPERATION,
    event_types::SESSION,
    event_types::THOUGHT,
    event_types::TOOL_PROGRESS,
  ];
  let subtypes = [
    event_types::API_RETRY,
    event_types::CODE_CHANGE_PUBLISHED,
    event_types::COMMANDS_CHANGED,
    event_types::HOOK_PROGRESS,
    event_types::HOOK_RESPONSE,
    event_types::HOOK_STARTED,
    event_types::INFORMATIONAL,
    event_types::LISTENER_SUBTYPE,
    event_types::MODEL_CONSENT_FALLBACK,
    event_types::MODEL_REFUSAL_FALLBACK,
    event_types::PERMISSION_DENIED,
    event_types::TUI_MENU_DISMISSED,
    event_types::TURN_DURATION,
    event_types::VCS_STATE_CHANGED,
  ];
  let mut records: Vec<Value> =
    types.iter().map(|name| json!({"type": name, "id": name})).collect();
  records
    .extend(subtypes.iter().map(|name| json!({"type": "system", "subtype": name, "id": name})));
  let log = LogCapture::default();
  let _capture = log.install();
  fold_usage(&event_refs(&records), RunKind::Work, &registry(), None).unwrap();
  let text = log.text();
  assert_eq!(text.matches("store_fold_unnamed_type").count(), 0, "{text}");
}

#[test]
fn usage_run_kind_and_claude_resolution_match_for_session_profiles() {
  let events = vec![
    json!({
      "type": "assistant",
      "message": {
        "model": "claude-synthetic-5",
        "usage": {"input_tokens": 120_000, "cache_creation_input_tokens": 10_000, "cache_read_input_tokens": 20_000}
      }
    }),
    json!({
      "type": "result",
      "modelUsage": {"claude-synthetic-5": {"contextWindow": 500_000}},
      "total_cost_usd": 0.125
    }),
  ];
  let mut registry = RuntimeHooks::new();
  registry
    .install_package("backends.claude_code", |registry| {
      registry.reading_limits(CLAUDE_READING_KIND, |run_kind| {
        claude_code::claude_reading_limits_from(run_kind, None, &Env::new())
      })
    })
    .unwrap();

  for (profile_name, profile) in
    [("manager", TaskProfile::Manager), ("worker", TaskProfile::Worker)]
  {
    let meta = SessionMetadata::new("synthetic-usage", "Synthetic usage", profile);
    let run_kind = usage_run_kind(&meta);
    let python = golden_usage_reference(profile_name, &events, None);
    assert_eq!(serde_json::to_value(run_kind).unwrap(), python["run_kind"]);
    assert_eq!(
      fold_usage(&event_refs(&events), run_kind, &registry, None).unwrap(),
      python["usage"]
    );
  }
}

#[test]
fn total_cost_is_unknown_when_all_result_reports_are_zero() {
  let events = vec![
    json!({"type": "result", "total_cost_usd": 0.0}),
    json!({"type": "result", "total_cost_usd": 0.0}),
  ];
  assert!(
    fold_usage(&event_refs(&events), RunKind::Work, &registry(), None).unwrap()["total_cost_usd"]
      .is_null()
  );
}

#[test]
fn an_unknown_cost_stays_unknown_through_a_later_report() {
  let events = vec![
    json!({"type": "result", "total_cost_usd": null}),
    json!({"type": "result", "total_cost_usd": 0.2}),
  ];
  assert!(
    fold_usage(&event_refs(&events), RunKind::Work, &registry(), None).unwrap()["total_cost_usd"]
      .is_null()
  );
}

#[test]
fn total_cost_sums_positive_result_reports() {
  let events = vec![
    json!({"type": "result", "total_cost_usd": 0.1}),
    json!({"type": "result", "total_cost_usd": 0.2}),
  ];
  assert_eq!(
    fold_usage(&event_refs(&events), RunKind::Work, &registry(), None).unwrap()["total_cost_usd"],
    0.3
  );
}

#[test]
fn total_cost_rounds_the_exact_binary_value() {
  // Rounding to four places gives 0.1235 for 0.12345 and 2.6789 for 2.67895.
  // Scaling by 10_000 gets the first wrong.
  for (cost, expected) in [(0.12345, 0.1235), (2.67895, 2.6789)] {
    let events = vec![json!({"type": "result", "total_cost_usd": cost})];
    assert_eq!(
      fold_usage(&event_refs(&events), RunKind::Work, &registry(), None).unwrap()["total_cost_usd"],
      expected
    );
  }
}

/// A result event of one native session, whose total cost is that session's running total.
fn native_result(native: &str, total_cost_usd: f64) -> Value {
  json!({"type": "result", "session_id": native, "total_cost_usd": total_cost_usd})
}

fn total_cost_of(events: &[Value]) -> Value {
  fold_usage(&event_refs(events), RunKind::Work, &registry(), None).unwrap()["total_cost_usd"]
    .clone()
}

#[test]
fn cumulative_readings_of_one_native_session_add_up_to_its_last_reading() {
  let events = [
    native_result("native-a", 0.25),
    native_result("native-a", 0.5),
    native_result("native-a", 1.0),
  ];
  assert_eq!(total_cost_of(&events), 1.0);
}

#[test]
fn interleaved_native_sessions_each_add_their_own_increases() {
  let events = [
    native_result("native-a", 1.0),
    native_result("native-b", 2.0),
    native_result("native-a", 1.5),
    native_result("native-b", 2.5),
  ];
  // native-a adds 1.0 and 0.5. native-b adds 2.0 and 0.5.
  assert_eq!(total_cost_of(&events), 4.0);
}

#[test]
fn a_native_reading_adds_its_increase_over_the_previous_reading_of_its_session() {
  // The six manager turns of one native session, after its reading from the turn before them.
  let turns = [14.765944, 14.912121, 15.113857, 15.208510, 15.299786, 15.597326];
  let before = [native_result("native-root", 14.382913)];
  let after: Vec<Value> = before
    .iter()
    .cloned()
    .chain(turns.iter().map(|cost| native_result("native-root", *cost)))
    .collect();
  let added = total_cost_of(&after).as_f64().unwrap() - total_cost_of(&before).as_f64().unwrap();
  assert!((added - 1.2144).abs() < 0.0001, "the six turns add {added}");
}

#[test]
fn an_unknown_cost_basis_makes_the_cost_unknown_and_other_bases_count() {
  let result = |basis: Option<&str>, total_cost_usd: f64| {
    let mut entry = json!({"contextWindow": 100});
    if let Some(basis) = basis {
      entry["costBasis"] = json!(basis);
    }
    json!({"type": "result", "modelUsage": {"model-a": entry}, "total_cost_usd": total_cost_usd})
  };
  assert_eq!(total_cost_of(&[result(None, 0.5)]), 0.5);
  assert_eq!(total_cost_of(&[result(Some("list"), 0.5)]), 0.5);
  assert!(total_cost_of(&[result(Some("unknown"), 0.5)]).is_null());
  assert!(total_cost_of(&[result(None, 0.5), result(Some("unknown"), 0.25)]).is_null());
}

#[test]
fn a_native_reading_that_falls_is_named_and_leaves_the_context_reading() {
  let home = tempfile::tempdir().unwrap();
  let (usage_owner, store) = owner_over(home.path(), Arc::new(registry()));
  let session_id = "synthetic-usage-fall";
  let mut meta = SessionMetadata::new(session_id, "Usage fall", TaskProfile::Manager);
  meta.backend = "unregistered-backend".to_string();
  write_events(
    &store,
    session_id,
    &[
      json!({"type": "assistant", "message": {"model": "model-a", "usage": {"input_tokens": 20}}}),
      native_result("native-fall", 2.0),
      native_result("native-fall", 1.5),
    ],
  );

  let usage = usage_owner.resolve_session_usage(session_id, &meta).unwrap();

  assert_eq!(usage["context_tokens"], 20);
  assert!(usage["total_cost_usd"].is_null());
  let error = usage["total_cost_error"].as_str().unwrap();
  assert!(error.contains("native-fall") && error.contains("2") && error.contains("1.5"), "{error}");
}

#[tokio::test]
async fn native_readings_continue_their_difference_across_memoized_requests() {
  let home = tempfile::tempdir().unwrap();
  let (usage_owner, store) = owner_over(home.path(), Arc::new(registry()));
  let session_id = "synthetic-usage-native-memo";
  let mut meta = SessionMetadata::new(session_id, "Usage native memo", TaskProfile::Manager);
  meta.backend = "unregistered-backend".to_string();
  write_events(&store, session_id, &[native_result("native-memo", 1.0)]);
  let first = usage_owner.resolve_session_usage(session_id, &meta).unwrap();
  assert_eq!(first["total_cost_usd"], 1.0);

  store.append_chat_event(session_id, native_result("native-memo", 1.25)).await.unwrap();
  let appended = usage_owner.resolve_session_usage(session_id, &meta).unwrap();
  assert_eq!(appended["total_cost_usd"], 1.25);
}

#[test]
fn claude_reading_takes_the_smaller_of_model_and_declared_windows() {
  let mut registry = RuntimeHooks::new();
  registry
    .install_package("backends.claude_code", |registry| {
      registry.reading_limits(CLAUDE_READING_KIND, |_run_kind| ContextLimits {
        declared_window: Some(500_000),
        compact_reserve: Some(20_000),
      })
    })
    .unwrap();
  let events = vec![
    json!({"type": "assistant", "message": {"model": "model-a", "usage": {"input_tokens": 150_000}}}),
    json!({"type": "result", "modelUsage": {"model-a": {"contextWindow": 200_000}}, "total_cost_usd": 0.5}),
  ];
  let usage = fold_usage(&event_refs(&events), RunKind::Work, &registry, None).unwrap();
  assert_eq!(usage["context_tokens"], 150_000);
  assert_eq!(usage["context_full"], 200_000);
  assert_eq!(usage["context_compact_at"], 180_000);
  assert_eq!(usage["total_cost_usd"], 0.5);

  // A model absent from modelUsage falls back to the declared window alone.
  let unlisted = vec![
    json!({"type": "assistant", "message": {"model": "model-b", "usage": {"input_tokens": 1}}}),
  ];
  let usage = fold_usage(&event_refs(&unlisted), RunKind::Work, &registry, None).unwrap();
  assert_eq!(usage["context_full"], 500_000);
  assert_eq!(usage["context_compact_at"], 480_000);
}

#[test]
fn context_reading_tier_beats_cumulative_result_usage() {
  let events = vec![
    json!({"type": "assistant", "message": {"model": "model-a", "usage": {"input_tokens": 100}}}),
    json!({"type": "system", "subtype": "context_reading", "context_reading": {"context_tokens": 31, "context_full": 80, "context_compact_at": 70, "model": "resolved"}}),
    json!({"type": "result", "modelUsage": {"model-a": {"contextWindow": 1000}}}),
  ];
  let usage = fold_usage(&event_refs(&events), RunKind::Work, &registry(), None).unwrap();
  assert_eq!(usage["context_tokens"], 31);
  assert_eq!(usage["model"], "resolved");
}

#[test]
fn snapshot_tier_beats_older_assistant_reading() {
  let events = vec![
    json!({"type": "assistant", "message": {"model": "model-a", "usage": {"input_tokens": 100}}}),
    json!({
      "type": "result",
      "context_snapshot": {
        "model": "snapshot-model",
        "tokens": {"input": 21, "output": 3, "reasoning": 2, "cache_read": 4, "cache_write": 5},
        "limit": {"input": 100, "output": 20}
      }
    }),
  ];
  let usage = fold_usage(&event_refs(&events), RunKind::Work, &registry(), None).unwrap();
  assert_eq!(usage["context_tokens"], 35);
  assert_eq!(usage["context_full"], 100);
  assert_eq!(usage["model"], "snapshot-model");
}

fn opencode_snapshot_limits(_run_kind: RunKind) -> ContextLimits {
  ContextLimits { declared_window: None, compact_reserve: Some(20_000) }
}

fn custom_snapshot_limits(_run_kind: RunKind) -> ContextLimits {
  ContextLimits { declared_window: None, compact_reserve: Some(17_000) }
}

fn unknown_reserve_snapshot_limits(_run_kind: RunKind) -> ContextLimits {
  ContextLimits { declared_window: None, compact_reserve: None }
}

fn register_opencode_snapshot_limits(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.reading_limits(SNAPSHOT_READING_KIND, opencode_snapshot_limits)
}

fn register_custom_snapshot_limits(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.reading_limits(SNAPSHOT_READING_KIND, custom_snapshot_limits)
}

fn register_unknown_reserve_snapshot_limits(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.reading_limits(SNAPSHOT_READING_KIND, unknown_reserve_snapshot_limits)
}

fn registry_with_snapshot_limits(register: RegisterFn) -> RuntimeHooks {
  let mut registry = RuntimeHooks::new();
  registry.install_package("backends.opencode", register).unwrap();
  registry
}

fn snapshot_event(limit: Value) -> Value {
  json!({
    "type": "result",
    "context_snapshot": {
      "model": "snapshot-model",
      "tokens": {"input": 95_000, "output": 2_000, "reasoning": 1_000, "cache_read": 4_000, "cache_write": 131},
      "limit": limit,
    }
  })
}

#[test]
fn snapshot_tier_uses_the_context_window_and_the_reserve_bounded_by_output() {
  let registry = registry_with_snapshot_limits(register_opencode_snapshot_limits);
  let cases = [
    (
      "large-output-cap",
      json!({"context": 420_000, "output": 384_000}),
      Some(420_000),
      Some(400_000),
    ),
    (
      "output-above-reserve",
      json!({"context": 200_000, "output": 32_000}),
      Some(200_000),
      Some(180_000),
    ),
    (
      "output-below-reserve",
      json!({"context": 200_000, "output": 8_000}),
      Some(200_000),
      Some(192_000),
    ),
    ("missing-output", json!({"context": 200_000}), None, None),
    ("null-output", json!({"context": 200_000, "output": null}), None, None),
    ("string-output", json!({"context": 200_000, "output": "32000"}), None, None),
    ("float-output", json!({"context": 200_000, "output": 32_000.0}), None, None),
    (
      "input-takes-precedence",
      json!({"context": 420_000, "input": 300_000, "output": 384_000}),
      Some(300_000),
      Some(280_000),
    ),
    (
      "input-without-output",
      json!({"context": 420_000, "input": 300_000}),
      Some(300_000),
      Some(300_000),
    ),
  ];
  for (case, limit, expected_full, expected_compact_at) in cases {
    let events = [snapshot_event(limit)];
    let usage = fold_usage(&event_refs(&events), RunKind::ManagerTurn, &registry, None).unwrap();
    assert_eq!(usage["context_tokens"], 102_131, "case {case}");
    assert_eq!(usage["context_full"], json!(expected_full), "case {case}");
    assert_eq!(usage["context_compact_at"], json!(expected_compact_at), "case {case}");
  }
}

#[test]
fn snapshot_tier_reads_the_registered_compaction_reserve() {
  let limit = json!({"context": 420_000, "output": 384_000});
  let cases: [(&str, Option<RegisterFn>, Option<i64>); 3] = [
    ("missing-registration", None, None),
    ("unknown-reserve", Some(register_unknown_reserve_snapshot_limits), None),
    ("registered-reserve", Some(register_custom_snapshot_limits), Some(403_000)),
  ];
  for (case, register, expected_compact_at) in cases {
    let registry = match register {
      Some(register) => registry_with_snapshot_limits(register),
      None => registry(),
    };
    let events = [snapshot_event(limit.clone())];
    let usage = fold_usage(&event_refs(&events), RunKind::Work, &registry, None).unwrap();
    assert_eq!(usage["context_full"], 420_000, "case {case}");
    assert_eq!(usage["context_compact_at"], json!(expected_compact_at), "case {case}");
  }
}

#[test]
fn empty_slot_keeps_context_unknown() {
  let events = vec![json!({"type": "user", "content": "hello"})];
  let usage = fold_usage(&event_refs(&events), RunKind::Work, &registry(), None).unwrap();
  assert!(usage["context_tokens"].is_null());
  assert!(usage["context_full"].is_null());
  assert!(usage["context_compact_at"].is_null());
  assert_eq!(usage["model"], "");
}

#[test]
fn empty_event_list_resolves_an_unread_usage_object() {
  // A session with no events yet has no tokens and, with no configured option, no window: both say unknown.
  let usage = fold_usage::<Value>(&[], RunKind::Work, &registry(), None).unwrap();
  assert!(usage["context_tokens"].is_null());
  assert!(usage["context_full"].is_null());
  assert!(usage["context_compact_at"].is_null());
  assert_eq!(usage["model"], "");
}

#[test]
fn registered_codex_resolver_precedes_the_fold_and_is_cached_once() {
  let mut registry = RuntimeHooks::new();
  registry.install_package("backends.codex", register_codex).unwrap();
  let registry = Arc::new(registry);
  let home = tempfile::tempdir().unwrap();
  let (usage_owner, store) = owner_over(home.path(), Arc::clone(&registry));

  let thread_id = "12345678-1234-4234-9234-123456789abc";
  let rollout = synthetic_codex_home()
    .join(".codex/sessions/2026/10/18")
    .join(format!("rollout-2026-10-18T10-00-00-{thread_id}.jsonl"));
  std::fs::create_dir_all(rollout.parent().unwrap()).unwrap();
  let records = [
    json!({"type": "turn_context", "payload": {"model": "gpt-5.5"}}),
    json!({
      "type": "event_msg",
      "payload": {
        "type": "token_count",
        "info": {
          "last_token_usage": {"input_tokens": 321},
          "model_context_window": 12345
        }
      }
    }),
  ];
  let body =
    records.iter().map(serde_json::to_string).collect::<Result<Vec<_>, _>>().unwrap().join("\n");
  std::fs::write(rollout, format!("{body}\n")).unwrap();

  let mut meta =
    SessionMetadata::new("synthetic-codex-session", "Synthetic Codex", TaskProfile::Manager);
  meta.backend = "codex-retired-option".to_string();
  meta.cc_session_id = Some(thread_id.to_string());
  // The thread's running total is the session cost. The resolver supplies the context only.
  write_events(&store, &meta.id, &[native_result(thread_id, 0.42)]);

  let first = usage_owner.resolve_session_usage(&meta.id, &meta).unwrap();
  assert_eq!(first["context_tokens"], 321);
  assert_eq!(first["context_full"], 12345);
  assert_eq!(first["model"], "gpt-5.5");
  assert_eq!(first["total_cost_usd"], 0.42);
  let first_resolver =
    usage_owner.usage_resolvers.lock().unwrap()["codex"].as_ref().unwrap().clone();

  let second = usage_owner.resolve_session_usage(&meta.id, &meta).unwrap();
  assert_eq!(second, first);
  let second_resolver =
    usage_owner.usage_resolvers.lock().unwrap()["codex"].as_ref().unwrap().clone();
  assert!(Arc::ptr_eq(&first_resolver, &second_resolver));

  let (context_tokens, last_request_at) = usage_owner.context_state(&meta.id, &meta).unwrap();
  assert_eq!(context_tokens, Some(321));
  assert_eq!(last_request_at, None);
}

#[tokio::test]
async fn facts_memo_folds_only_appended_events_and_rebuilds_after_cache_replacement() {
  let home = tempfile::tempdir().unwrap();
  let registry = Arc::new(registry());
  let (usage_owner, store) = owner_over(home.path(), registry);
  let session_id = "synthetic-usage-memo";
  let mut meta = SessionMetadata::new(session_id, "Usage memo", TaskProfile::Manager);
  meta.backend = "unregistered-backend".to_string();
  write_events(
    &store,
    session_id,
    &[
      json!({"type": "assistant", "timestamp": "2026-10-18T10:00:00Z", "message": {"model": "model-a", "usage": {"input_tokens": 20}}}),
      json!({"type": "result", "total_cost_usd": 0.1}),
    ],
  );

  let first = usage_owner.resolve_session_usage(session_id, &meta).unwrap();
  assert_eq!(first["context_tokens"], 20);
  assert_eq!(first["total_cost_usd"], 0.1);

  store
    .append_chat_event(session_id, json!({"type": "result", "total_cost_usd": 0.2}))
    .await
    .unwrap();
  let appended = usage_owner.resolve_session_usage(session_id, &meta).unwrap();
  assert_eq!(appended["context_tokens"], 20);
  assert_eq!(appended["total_cost_usd"], 0.3);

  write_events(
    &store,
    session_id,
    &[
      json!({"type": "assistant", "message": {"model": "model-b", "usage": {"input_tokens": 5}}}),
      json!({"type": "result", "total_cost_usd": 0.4}),
    ],
  );
  store.clear_chat_events_cache(session_id);
  let replaced = usage_owner.resolve_session_usage(session_id, &meta).unwrap();
  assert_eq!(replaced["context_tokens"], 5);
  assert_eq!(replaced["total_cost_usd"], 0.4);
}

#[test]
fn context_compacted_post_tokens_becomes_the_claude_reading() {
  let now = UtcDateTime::parse("2026-09-06T20:00:00Z").unwrap();
  let last_request = UtcDateTime::parse("2026-09-06T18:59:00Z").unwrap();
  let events = [
    json!({"type": "assistant", "message": {"model": "claude-fable-5-1", "usage": {"input_tokens": 281000}}}),
    json!({
      "type": "context_compacted",
      "trigger": "idle",
      "compact_metadata": {"post_tokens": 9111},
      "model": "claude-fable-5-1"
    }),
  ];
  let usage = fold_usage(&event_refs(&events), RunKind::ManagerTurn, &registry(), None).unwrap();

  assert_eq!(usage["context_tokens"], 9111);

  let home = tempfile::tempdir().unwrap();
  let mut registry = RuntimeHooks::new();
  registry
    .install_package("backends.claude_code", |hooks| claude_code::register(hooks).map(|_| ()))
    .unwrap();
  let cfg = registry.load_config(home.path()).unwrap();
  assert!(
    !claude_code::claude_compaction::expired_cache_compaction_wanted(
      &cfg,
      Some("claude-fable-5-1"),
      usage["context_tokens"].as_i64(),
      Some(last_request),
      Some(now),
    )
    .unwrap()
  );
}
