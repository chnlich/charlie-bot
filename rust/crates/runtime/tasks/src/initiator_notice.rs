//! Durable notices that a child session admits to its initiator.

use charliebot_core::event_types;
use charliebot_services::hooks::FeatureContext;
use charliebot_store::control_events::{self, ACTOR_AGENT};
use charliebot_store::{StoreError, StoreResult};
use serde_json::json;

use crate::dispatch::{Admission, Dispatcher};

/// Admit one notice under `notice_id`, then wake the initiator. `content` builds the text from the child's name.
/// `on_admitted` runs only after a new notice is persisted, before its announcement and the initiator's wake.
pub(crate) async fn notify<F>(
  features: &FeatureContext,
  dispatcher: &Dispatcher,
  session_id: &str,
  notice_id: &str,
  content: impl FnOnce(&str) -> String,
  on_admitted: F,
) -> StoreResult<()>
where
  F: FnOnce(&str) + Send,
{
  let meta = features.store.load_task_meta(session_id).await?;
  let Some(initiator) = meta.task_parent_id.as_deref() else {
    return Ok(());
  };
  let content = content(&meta.name);
  let fields = json!({
    (event_types::INPUT_ID): notice_id,
    (event_types::FROM_SESSION): session_id,
    (event_types::FROM_SESSION_NAME): meta.name,
  });
  let admitted = dispatcher
    .admit_input_with_admission(
      initiator,
      event_types::AGENT_MESSAGE,
      &content,
      ACTOR_AGENT,
      fields,
      Admission {
        relay_from: None,
        on_admitted: || {
          on_admitted(initiator);
        },
      },
    )
    .await;
  match admitted {
    Ok(_) => dispatcher.dispatch_pending(initiator).await.map(|_| ()),
    Err(StoreError::Archived(message)) => {
      tracing::info!(
        target: "charliebot_tasks",
        session_id,
        initiator,
        notice_id,
        error = %message,
        "initiator_notice_skipped_archived"
      );
      Ok(())
    }
    Err(error) => Err(error),
  }
}

/// Admit a manager run-error notice under its stable run id.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn notify_run_error<F>(
  features: &FeatureContext,
  dispatcher: &Dispatcher,
  session_id: &str,
  run_id: &str,
  error: &str,
  consumed: &[String],
  closing: &str,
  on_admitted: F,
) -> StoreResult<()>
where
  F: FnOnce(&str) + Send,
{
  let notice_id = control_events::stable_run_error_notice_id(session_id, run_id);
  let consumed_block = if consumed.is_empty() {
    String::new()
  } else {
    format!("Consumed input:\n{}\n", consumed.join("\n"))
  };
  notify(
    features,
    dispatcher,
    session_id,
    &notice_id,
    |name| {
      format!("Manager {name} ({session_id}) ended run {run_id} with an error:\n{error}\n{consumed_block}{closing}")
    },
    on_admitted,
  )
  .await
}
