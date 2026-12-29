//! Test helpers for the store: the test hooks every test store is built with, the event fixtures, and
//! [`TestStoreBuilder`], the one place that loads a test home and opens a store on it.

use super::*;
use crate::aggregator::MessageAggregator;
use crate::metadata::TaskProfile;
use crate::test_doubles::InertHooks;
use charliebot_core::config::BackendsConfig;
use charliebot_core::metadata_slot::{MetadataFile, MetadataSlot, SlotField};
use serde_json::json;

use crate::hooks::EmptyRuntimeEventHooks;

/// Convert built JSON events to the compact parsed form the event readers take.
pub(crate) fn compact_events(values: &[Value]) -> Vec<crate::events::ChatEvent> {
  values.iter().map(crate::events::ChatEvent::from_value).collect()
}

/// An assistant text event with an explicit id (`conftest.assistant_event`).
pub(crate) fn assistant_event(text: &str, event_id: &str) -> Value {
  json!({"id": event_id, "type": "assistant", "message": {"content": [{"type": "text", "text": text}]}})
}

/// An assistant text event without id or timestamp (`conftest.assistant_text_event`).
pub(crate) fn assistant_text_event(text: &str) -> Value {
  json!({"type": "assistant", "message": {"content": [{"type": "text", "text": text}]}})
}

/// A text block then a tool_use block, stamped (`conftest.assistant_text_tool_use_event`).
pub(crate) fn assistant_text_tool_use_event(
  text: &str,
  tool_name: &str,
  tool_input: Value,
  timestamp: &str,
) -> Value {
  json!({
    "type": "assistant",
    "message": {"content": [
      {"type": "text", "text": text},
      {"type": "tool_use", "name": tool_name, "input": tool_input},
    ]},
    "timestamp": timestamp,
  })
}

/// Two runs on one session with a queued user inside the first (`conftest.queued_user_reorder_events`).
pub(crate) fn queued_user_reorder_events() -> Vec<Value> {
  vec![
    json!({"session_id": "opencode-session"}),
    json!({"id": "thinking-1", "type": "thinking", "content": "final thought"}),
    json!({"id": "tool-1", "type": "tool_use", "name": "Read", "input": {"file_path": "report.txt"}}),
    json!({"id": "queued-user", "type": "user", "content": "second question"}),
    json!({"id": "tool-result-1", "type": "tool_result", "content": "report contents"}),
    assistant_event("first conclusion", "assistant-1"),
    json!({"id": "done-1", "type": "master_done", "thinking_seconds": 4}),
    json!({"session_id": "opencode-session"}),
    assistant_event("second answer", "assistant-2"),
    json!({"id": "done-2", "type": "master_done", "thinking_seconds": 2}),
  ]
}

struct AccountLabels;

impl AccountLabelKeeper for AccountLabels {
  fn record_account_label(
    &self,
    meta: &mut SessionMetadata,
    label: Option<&str>,
  ) -> StoreResult<bool> {
    let value = label.map_or(Value::Null, |label| Value::String(label.to_string()));
    if meta.extra("label") == Some(&value) {
      return Ok(false);
    }
    meta.set_extra("label", value);
    Ok(true)
  }

  fn account_label(&self, meta: &SessionMetadata) -> Option<String> {
    meta.extra("label").and_then(Value::as_str).map(str::to_string)
  }
}

pub(crate) struct AnchorReconciler;

impl AnchorFieldReconciler for AnchorReconciler {
  fn reconcile(&self, disk: &SessionMetadata, attempted: &mut SessionMetadata) -> StoreResult<()> {
    attempted.cc_session_id.clone_from(&disk.cc_session_id);
    attempted.native_backend.clone_from(&disk.native_backend);
    Ok(())
  }
}

/// The backends of the quota-failover render tests: a pool whose members run different models, a second login of one
/// of them, and a member that names no model.
pub(crate) fn pool_failover_backends() -> charliebot_core::config::BackendsConfig {
  use charliebot_core::config::{BackendOption, CallsConfig, PoolConfig, PoolMember};
  let option = |id: &str, label: &str, model: &str| BackendOption {
    id: id.to_string(),
    label: label.to_string(),
    model: model.to_string(),
    prompt_overlay: None,
    billing: None,
    backend_type: "synthetic".to_string(),
    type_fields: Default::default(),
    visible: true,
  };
  charliebot_core::config::BackendsConfig {
    entries: Default::default(),
    routing: None,
    options: vec![
      option("opus", "CC · Opus · product", "claude-opus-5-6"),
      option("swe", "Devin · SWE-2.1 (xhigh)", "swe-pro"),
      option("swe-high", "Devin · SWE-2.1 (high)", "swe-pro"),
      option("nomodel", "No model", ""),
    ],
    pools: vec![PoolConfig {
      id: "mixed".to_string(),
      label: "Mixed".to_string(),
      members: vec![
        PoolMember { backend: "opus".to_string() },
        PoolMember { backend: "swe".to_string() },
        PoolMember { backend: "swe-high".to_string() },
        PoolMember { backend: "nomodel".to_string() },
      ],
      visible: true,
    }],
    calls: CallsConfig::default(),
  }
}

/// Builds a store on a test home. `new` starts from the hook set every test store uses, and each setter replaces one
/// part of it. A test that brings its own hook implementations passes the whole set to `hooks`.
pub(crate) struct TestStoreBuilder<'a> {
  home: &'a std::path::Path,
  slots: Vec<MetadataSlot>,
  hooks: StoreHooks,
  backends: Option<charliebot_core::config::BackendsConfig>,
}

impl<'a> TestStoreBuilder<'a> {
  pub(crate) fn new(home: &'a std::path::Path) -> Self {
    Self {
      home,
      slots: Vec::new(),
      hooks: default_hooks(Arc::new(EmptyRuntimeEventHooks)),
      backends: None,
    }
  }

  pub(crate) fn slots(mut self, slots: Vec<MetadataSlot>) -> Self {
    self.slots = slots;
    self
  }

  pub(crate) fn runtime_events(mut self, runtime_events: Arc<dyn RuntimeEventHooks>) -> Self {
    self.hooks.runtime_events = Some(runtime_events);
    self
  }

  /// The backends config the loaded config's `backends` block is replaced with, for tests that need configured
  /// options and pools.
  pub(crate) fn backends(mut self, backends: charliebot_core::config::BackendsConfig) -> Self {
    self.backends = Some(backends);
    self
  }

  pub(crate) fn hooks(mut self, hooks: StoreHooks) -> Self {
    self.hooks = hooks;
    self
  }

  /// Load the home's config and open the store on it, the way a restarted process does.
  pub(crate) fn build(self) -> StoreResult<Store> {
    let mut cfg = charliebot_core::config::load_config(
      self.home,
      &charliebot_core::config::ConfigSchema::default(),
    )
    .unwrap();
    if let Some(backends) = self.backends {
      cfg.backends = backends;
    }
    Store::new(cfg, self.slots, self.hooks)
  }
}

fn default_hooks(runtime_events: Arc<dyn RuntimeEventHooks>) -> StoreHooks {
  StoreHooks {
    account_labels: Some(Arc::new(AccountLabels)),
    anchor_reconciler: Some(Arc::new(AnchorReconciler)),
    sequence_listing: Some(Arc::new(InertHooks)),
    runtime_events: Some(runtime_events),
    sequence_archive: Some(Arc::new(InertHooks)),
    sequence_binding_mover: Some(Arc::new(InertHooks)),
  }
}

pub(crate) fn make_test_store() -> (tempfile::TempDir, Store) {
  make_test_store_with_runtime(Arc::new(EmptyRuntimeEventHooks))
}

pub(crate) fn make_test_store_with_runtime(
  runtime_events: Arc<dyn RuntimeEventHooks>,
) -> (tempfile::TempDir, Store) {
  let home = tempfile::tempdir().unwrap();
  let store = open_test_store(home.path(), runtime_events).unwrap();
  (home, store)
}

/// Open a store on an existing test home, the way a restarted process does.
pub(crate) fn open_test_store(
  home: &std::path::Path,
  runtime_events: Arc<dyn RuntimeEventHooks>,
) -> StoreResult<Store> {
  TestStoreBuilder::new(home).runtime_events(runtime_events).build()
}

/// Every frame of the events, through a fresh aggregator and its final flush.
pub(crate) fn frames_of(events: &[Value]) -> Vec<Value> {
  let mut aggregator = MessageAggregator::new(0, false, BackendsConfig::default());
  let mut frames = Vec::new();
  for event in events {
    frames.extend(aggregator.feed(event).unwrap());
  }
  frames.extend(aggregator.flush_pending());
  frames
}

/// Two slots of a `probe` owner on the session file.
pub(crate) fn probe_slots() -> Vec<MetadataSlot> {
  vec![MetadataSlot {
    owner: "probe",
    on: MetadataFile::Session,
    after: Some("group"),
    fields: vec![
      SlotField { name: "probe_note", default: Value::Null },
      SlotField { name: "probe_count", default: json!(0) },
    ],
  }]
}

/// A manager session's metadata file, written as the session store reads it, so its events append.
pub(crate) fn write_manager_session(store: &Store, session_id: &str) {
  let metadata = SessionMetadata::new(session_id, "synthetic", TaskProfile::Manager);
  let path = store.metadata_path(session_id);
  std::fs::create_dir_all(path.parent().unwrap()).unwrap();
  std::fs::write(path, metadata.to_json_string(&[], true)).unwrap();
}

/// Spins until `condition` holds, and panics with `what` after 10 s.
pub(crate) fn wait_until(what: &str, condition: impl Fn() -> bool) {
  let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
  while !condition() {
    assert!(std::time::Instant::now() < deadline, "timed out waiting for {what}");
    std::thread::sleep(std::time::Duration::from_millis(1));
  }
}
