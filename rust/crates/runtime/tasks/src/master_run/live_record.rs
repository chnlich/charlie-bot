//! What a running turn publishes about the conversation it works in, for a side question to fork.

use std::sync::{Arc, Mutex};

use charliebot_core::config::BackendOption;
use charliebot_core::event_types;
use serde_json::Value;

use crate::master_state::{LiveConversation, RequestIdentity, RunTracking, WorkItem};

/// Whether the event is the main conversation's own model output: a request ran to produce it. A subagent's output and
/// an error message the CLI writes itself are none.
fn is_model_request(event: &Value) -> bool {
  let text = |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
  text(event, "type").as_deref() == Some(event_types::ASSISTANT)
    && event.get(event_types::PARENT_TOOL_USE_ID).is_none_or(Value::is_null)
    && event.pointer(event_types::MESSAGE_USAGE_POINTER).is_some_and(|usage| {
      [
        event_types::USAGE_INPUT_TOKENS,
        event_types::USAGE_CACHE_CREATION_INPUT_TOKENS,
        event_types::USAGE_CACHE_READ_INPUT_TOKENS,
      ]
      .iter()
      .any(|key| usage.get(key).and_then(Value::as_i64).is_some_and(|tokens| tokens > 0))
    })
}

/// One turn's record of its conversation. Each write replaces the session's record.
pub(super) struct LiveRecord {
  tracking: Arc<dyn RunTracking>,
  session_id: String,
  option: BackendOption,
  cc_session_id: Arc<Mutex<Option<String>>>,
  /// The login the running process was launched on.
  pub account_label: Option<String>,
}

impl LiveRecord {
  pub fn new(
    tracking: &Arc<dyn RunTracking>,
    item: &WorkItem,
    option: &BackendOption,
    cc_session_id: &Arc<Mutex<Option<String>>>,
  ) -> anyhow::Result<Self> {
    let metadata = item.session_metadata();
    let lifecycle = item.callbacks.features.hooks.lifecycle_for(&option.backend_type)?;
    let account_label = lifecycle.account_label(&metadata);
    Ok(Self {
      tracking: Arc::clone(tracking),
      session_id: metadata.id,
      option: option.clone(),
      cc_session_id: Arc::clone(cc_session_id),
      account_label,
    })
  }

  /// Records the request behind `event` when it is the main conversation's own model output.
  pub fn observe(&self, event: &Value) {
    if is_model_request(event) {
      self.requested();
    }
  }

  /// Records that the turn's process made a model request.
  fn requested(&self) {
    self.tracking.record_request(
      &self.session_id,
      RequestIdentity {
        account_label: self.account_label.clone(),
        model: self.option.model.clone(),
      },
    );
  }

  pub fn record(&self) {
    let native_id =
      self.cc_session_id.lock().expect("native session id mutex is not poisoned").clone();
    self.tracking.record_live_conversation(
      &self.session_id,
      LiveConversation {
        native_id,
        option: self.option.clone(),
        account_label: self.account_label.clone(),
      },
    );
  }
}
