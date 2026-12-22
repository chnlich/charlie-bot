//! Test helpers for the store: the test hooks every test store is built with, the event fixtures, and
//! [`TestStoreBuilder`], the one place that loads a test home and opens a store on it.

use super::*;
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

struct AnchorReconciler;

impl AnchorFieldReconciler for AnchorReconciler {
  fn reconcile(&self, disk: &SessionMetadata, attempted: &mut SessionMetadata) -> StoreResult<()> {
    attempted.cc_session_id.clone_from(&disk.cc_session_id);
    attempted.native_backend.clone_from(&disk.native_backend);
    Ok(())
  }
}

struct SequenceListing;

impl SequenceListingFields for SequenceListing {
  fn owns_session(&self, _meta: &SessionMetadata) -> bool {
    false
  }

  fn listing_fields(
    &self,
    _session_ids: &[String],
    _now: UtcDateTime,
  ) -> StoreResult<HashMap<String, Map<String, Value>>> {
    Ok(HashMap::new())
  }

  fn sequence_subtree_roots(
    &self,
    _metas: &[Arc<SessionMetadata>],
  ) -> StoreResult<HashMap<String, String>> {
    Ok(HashMap::new())
  }

  fn view_subtree_roots(
    &self,
    _metas: &[Arc<SessionMetadata>],
  ) -> StoreResult<HashMap<String, HashMap<String, String>>> {
    Ok(HashMap::new())
  }
}

pub(crate) struct SequenceArchive;

impl SequenceArchiveHook for SequenceArchive {
  fn on_archive<'a>(&'a self, _session_id: &'a str) -> StoreHookFuture<'a, ()> {
    Box::pin(async { Ok(()) })
  }
}

pub(crate) struct BindingMover;

impl SequenceBindingMover for BindingMover {
  fn move_bindings<'a>(
    &'a self,
    _source_session_id: &'a str,
    _new_session_id: &'a str,
  ) -> StoreHookFuture<'a, bool> {
    Box::pin(async { Ok(false) })
  }
}

/// Builds a store on a test home. `new` starts from the hook set every test store uses, and each setter replaces one
/// part of it. A test that brings its own hook implementations passes the whole set to `hooks`.
pub(crate) struct TestStoreBuilder<'a> {
  home: &'a std::path::Path,
  slots: Vec<MetadataSlot>,
  hooks: StoreHooks,
}

impl<'a> TestStoreBuilder<'a> {
  pub(crate) fn new(home: &'a std::path::Path) -> Self {
    Self { home, slots: Vec::new(), hooks: default_hooks(Arc::new(EmptyRuntimeEventHooks)) }
  }

  pub(crate) fn slots(mut self, slots: Vec<MetadataSlot>) -> Self {
    self.slots = slots;
    self
  }

  pub(crate) fn runtime_events(mut self, runtime_events: Arc<dyn RuntimeEventHooks>) -> Self {
    self.hooks.runtime_events = Some(runtime_events);
    self
  }

  pub(crate) fn hooks(mut self, hooks: StoreHooks) -> Self {
    self.hooks = hooks;
    self
  }

  /// Load the home's config and open the store on it, the way a restarted process does.
  pub(crate) fn build(self) -> StoreResult<Store> {
    let cfg = charliebot_core::config::load_config(
      self.home,
      &charliebot_core::config::ConfigSchema::default(),
    )
    .unwrap();
    Store::new(cfg, self.slots, self.hooks)
  }
}

fn default_hooks(runtime_events: Arc<dyn RuntimeEventHooks>) -> StoreHooks {
  StoreHooks {
    account_labels: Some(Arc::new(AccountLabels)),
    anchor_reconciler: Some(Arc::new(AnchorReconciler)),
    sequence_listing: Some(Arc::new(SequenceListing)),
    runtime_events: Some(runtime_events),
    sequence_archive: Some(Arc::new(SequenceArchive)),
    sequence_binding_mover: Some(Arc::new(BindingMover)),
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
