//! The context window a session's usage reads from its backend option: the window a configured gateway option declares,
//! and the member a pool session's latest run launched on.

use std::sync::Arc;

use charliebot_services::RuntimeHooks;
use charliebot_store::metadata::{SessionMetadata, TaskProfile};
use charliebot_store::run_records::RunKind;
use serde_json::{Value, json};

use crate::usage::fold_usage;
use crate::usage::tests::{event_refs, owner_over, register_anthropic_compatible, write_events};

#[test]
fn zero_usage_gateway_run_keeps_the_option_window_and_leaves_tokens_unknown() {
  // A gateway that reports zero usage on every assistant message leaves the fold no reading. The window still comes
  // from the option's configured `context_window`, and the tokens stay unknown.
  let mut registry = RuntimeHooks::new();
  registry.install_package("backends.anthropic_compatible", register_anthropic_compatible).unwrap();
  let home = tempfile::tempdir().unwrap();
  std::fs::write(
    home.path().join("config.yaml"),
    "backends:\n  options:\n    - id: gateway\n      label: Gateway\n      type: cc-anthropic-compatible\n      model: synthetic-gateway-model\n      api_base: https://gateway.synthetic.example\n      context_window: 409600\n",
  )
  .unwrap();
  let config = registry.load_config(home.path()).unwrap();
  let option = &config.backends.options[0];
  let zero = json!({"input_tokens": 0, "output_tokens": 0, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0});
  let events = vec![
    json!({"type": "assistant", "message": {"model": "synthetic-gateway-model", "usage": zero}}),
    json!({"type": "result", "modelUsage": {"synthetic-gateway-model": {"contextWindow": 409_600}}}),
  ];
  let usage =
    fold_usage(&event_refs(&events), RunKind::ManagerTurn, &registry, Some(option)).unwrap();

  assert_eq!(usage["context_tokens"], Value::Null);
  assert_eq!(usage["context_full"], 409_600);
  assert_eq!(usage["context_compact_at"], 376_600);
}

#[test]
fn pool_session_reads_the_window_of_the_member_its_latest_run_launched_on() {
  let mut registry = RuntimeHooks::new();
  registry.install_package("backends.anthropic_compatible", register_anthropic_compatible).unwrap();
  let registry = Arc::new(registry);
  let home = tempfile::tempdir().unwrap();
  std::fs::write(
    home.path().join("config.yaml"),
    "backends:\n  options:\n    - id: gateway\n      label: Gateway\n      billing: payg\n      type: cc-anthropic-compatible\n      model: synthetic-gateway-model\n      api_base: https://gateway.synthetic.example\n      context_window: 409600\n  pools:\n    - id: synthetic-pool\n      label: Synthetic pool\n      rule: priority\n      members: [gateway]\n",
  )
  .unwrap();
  let (usage_owner, store) = owner_over(home.path(), Arc::clone(&registry));

  let mut meta =
    SessionMetadata::new("synthetic-pool-session", "Synthetic pool", TaskProfile::Manager);
  meta.backend = "synthetic-pool".to_string();
  let run_metadata = store.run_metadata_path(&meta.id, "synthetic-run");
  std::fs::create_dir_all(run_metadata.parent().unwrap()).unwrap();
  std::fs::write(
    &run_metadata,
    json!({"id": "synthetic-run", "session_id": meta.id, "backend": "gateway"}).to_string(),
  )
  .unwrap();
  let zero = json!({"input_tokens": 0, "output_tokens": 0, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0});
  write_events(
    &store,
    &meta.id,
    &[
      json!({"type": "assistant", "message": {"model": "synthetic-gateway-model", "usage": zero}}),
      json!({"type": "result", "modelUsage": {"synthetic-gateway-model": {"contextWindow": 409_600}}}),
    ],
  );

  let usage = usage_owner.resolve_session_usage(&meta.id, &meta).unwrap();
  assert!(usage["context_tokens"].is_null());
  assert_eq!(usage["context_full"], 409_600);

  // A pool session whose runs have not launched names no member, so its window is unknown rather than the pool's.
  let mut idle =
    SessionMetadata::new("synthetic-idle-pool-session", "Idle pool", TaskProfile::Manager);
  idle.backend = "synthetic-pool".to_string();
  write_events(&store, &idle.id, &[]);
  let usage = usage_owner.resolve_session_usage(&idle.id, &idle).unwrap();
  assert!(usage["context_full"].is_null());
}
