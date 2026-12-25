//! The live input of a worker run. The run's backend takes the user messages that arrive while the run works. Its
//! launch carries the live-input state, a restart re-attaches that state from the session chat's delivery facts, and
//! each delivery is persisted to the chat, where the run's finish claim reads it.

use std::sync::Arc;

use anyhow::Context;
use charliebot_agents::backend_types::BuiltBackend;
use charliebot_core::config::BackendOption;
use charliebot_core::event_types as ET;
use charliebot_services::backend::Launch;
use charliebot_services::midturn_delivery::DeliveryState;
use serde_json::Value;

use super::{RunSink, Worker};
use crate::midturn_delivery;

impl Worker {
  /// The backend of a resumed process. A run with a backend option launches it with the run's live-input state, so the
  /// state restores the input ledger that the run's input log holds.
  pub(super) fn build_resumed_backend(&self) -> anyhow::Result<BuiltBackend> {
    let launch =
      self.backend_option.as_ref().map(|option| self.live_input_launch(option)).transpose()?;
    self.build_backend(launch.as_ref(), false)
  }

  /// The launch that gives this run's backend its live-input state (`midturn_delivery::live_input_kwargs`).
  fn live_input_launch(&self, option: &BackendOption) -> anyhow::Result<Launch> {
    let session_meta = self
      .session_meta
      .as_ref()
      .context("a task run with a backend option needs its session metadata")?;
    let meta = session_meta.lock().expect("the session metadata mutex is not poisoned");
    let backend_kwargs = midturn_delivery::live_input_kwargs(
      &self.features,
      &option.backend_type,
      &meta,
      self.run_kind,
      &self.thread_id,
    )?;
    Ok(Launch {
      backend_kwargs,
      resume_id: None,
      prompt: None,
      account_label: None,
      login_record: None,
      private: None,
    })
  }

  /// Re-attaches the live input of a resumed run. The inputs that the session chat records as delivered to the run
  /// are restored first, so the writes the chat does not record still await their delivery.
  pub(super) async fn reattach_live_input(
    &self,
    state: &Arc<DeliveryState>,
    input_fifo: bool,
    midturn_run_id: Option<&str>,
    is_alive: &Arc<dyn Fn() -> bool + Send + Sync>,
  ) -> anyhow::Result<()> {
    let delivered = crate::resumed_inputs::recorded_input_ids(
      &self.features.store,
      &self.session_id,
      &self.thread_id,
    )
    .await?;
    midturn_delivery::reattach_resumed(
      state,
      input_fifo,
      midturn_run_id,
      &delivered,
      &self.data_dir,
      is_alive,
    )
    .await
  }
}

impl RunSink {
  /// Persists an input delivery to the session chat, as a manager turn's delivery is. The run's finish claim reads the
  /// delivered inputs from the chat (`midturn_delivery::claim_finish_inputs`), so a delivery kept only in the run's log
  /// is not claimed. Any other event is not persisted here.
  pub(super) async fn persist_input_delivery(
    &self,
    event_type: &str,
    event: &Value,
  ) -> anyhow::Result<()> {
    if event_type == ET::INPUT_DELIVERED {
      self.store.persist_and_broadcast(&self.session_id, event.clone()).await?;
    }
    Ok(())
  }
}
