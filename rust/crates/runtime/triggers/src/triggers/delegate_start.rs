//! The delegation a trigger stores for `delegate --when`: who may register one, and what happens once its command
//! exited 0. The claim on the trigger file comes first, so a cancel that answers ok means nothing starts.

use std::fmt::{self, Display};
use std::sync::Arc;

use anyhow::{Context, anyhow};
use axum::http::StatusCode;
use axum::response::Response;
use charliebot_compat::responses;
use charliebot_compat::session_links::session_page_path;
use charliebot_core::event_types;
use charliebot_core::logging::TRIGGERS_LOG_TARGET;
use charliebot_core::turn_labels;
use charliebot_services::caller_identity::CallerIdentity;
use charliebot_store::RunKind;
use charliebot_store::StoreError;
use charliebot_store::control_events::ACTOR_SYSTEM;
use charliebot_store::trigger_files::{PendingTrigger, TriggerStatus, WatchTarget};
use charliebot_tasks::dispatch::deferred_delivery;
use charliebot_tasks::routes::{
  StoredDelegateStart, TriggerStartError, check_stored_delegate, start_stored_delegate,
  stored_delegate_child_id,
};
use charliebot_tasks::task_runtime::TaskRuntime;
use serde_json::{Value, json};

use super::model::{ScheduleTriggerRequest, TriggerManager, WaitReason};

/// The refusal of a cancel that lands after the delegate start was claimed.
#[derive(Debug)]
pub struct ClaimedStart(pub String);

impl Display for ClaimedStart {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(
      f,
      "trigger {}: the start of its task has begun, so it can no longer be cancelled",
      self.0
    )
  }
}

impl std::error::Error for ClaimedStart {}

fn refuse(status: StatusCode, detail: impl Into<String>) -> Response {
  responses::json(status, &json!({ "detail": detail.into() }))
}

impl TriggerManager {
  /// Binds the task objects that start a stored delegation.
  pub fn bind_delegate_runtime(&self, runtime: &Arc<TaskRuntime>) {
    // A second bind keeps the first: the server builds one set of task objects.
    let _ = self.delegate_runtime.set(Arc::downgrade(runtime));
  }

  fn delegate_runtime(&self) -> anyhow::Result<Arc<TaskRuntime>> {
    self
      .delegate_runtime
      .get()
      .and_then(std::sync::Weak::upgrade)
      .ok_or_else(|| anyhow!("this server has no task objects to start a delegation"))
  }

  /// The refusals of a registration that stores a delegation. Only an active manager run of the session that the
  /// trigger and the body name may store one, and the stored body passes the server's delegate checks now.
  pub(super) async fn refuse_delegate(
    &self,
    caller: &CallerIdentity,
    request: &ScheduleTriggerRequest,
    delegate: &Value,
  ) -> Result<(), Box<Response>> {
    const NOT_MANAGER: &str =
      "only an active manager run of the trigger's own session may register a --when delegation";
    let Some(claims) = caller.claims().filter(|claims| claims.session_id == request.session_id)
    else {
      return Err(Box::new(refuse(StatusCode::FORBIDDEN, NOT_MANAGER)));
    };
    let run = self
      .features
      .store
      .read_run_sync(&claims.session_id, &claims.run_id)
      .map_err(|error| Box::new(responses::internal_error("RuntimeError", error.to_string())))?;
    if run.is_none_or(|run| run.kind != RunKind::ManagerTurn) {
      return Err(Box::new(refuse(StatusCode::FORBIDDEN, NOT_MANAGER)));
    }
    // Exit 0 is read from the exit file that `--cmd` writes; a target without one has no exit value to read.
    let exits_are_read = request.watch_targets.as_ref().is_some_and(|targets| {
      targets.iter().all(|target| {
        matches!(
          target,
          WatchTarget::LocalPid { exit_file: Some(_), .. }
            | WatchTarget::RemotePid { exit_file: Some(_), .. }
        )
      })
    });
    if !exits_are_read {
      return Err(Box::new(refuse(
        StatusCode::BAD_REQUEST,
        "a --when delegation watches the command it starts",
      )));
    }
    let runtime = self
      .delegate_runtime()
      .map_err(|error| Box::new(responses::internal_error("RuntimeError", error.to_string())))?;
    check_stored_delegate(&runtime, &request.session_id, delegate)
      .await
      .map_err(|detail| Box::new(refuse(StatusCode::UNPROCESSABLE_ENTITY, detail)))
  }

  /// Starts the claimed delegation and stamps the trigger fired. A started task, or an open or completed child that
  /// already holds the task, is announced to the session without a wake; a refusal, or a child that ended without a
  /// result, wakes it. A temporary error returns `Err`, so the waiter retries. `wake` is the wake line of the
  /// command's end, or `None` after a restart, which no longer knows it.
  pub(super) async fn start_claimed_delegate(
    &self,
    trigger: &mut PendingTrigger,
    wake: Option<String>,
  ) -> anyhow::Result<()> {
    let runtime = self.delegate_runtime()?;
    let body = trigger.delegate.clone().context("a claimed trigger stores its delegation")?;
    let started = match stored_delegate_child_id(&body).await {
      Ok(child_id) => {
        // Waits for one task text take turns, so the second one finds the first one's child.
        let turn = self.creation_lock(&format!("delegate-start:{child_id}")).await;
        // Apart from the waiter task, so stopping the waiter never stops a start halfway.
        let session_id = trigger.session_id.clone();
        tokio::spawn(async move {
          let started = start_stored_delegate(runtime, session_id, body).await;
          drop(turn);
          started
        })
        .await
        .context("delegate start task failed")?
      }
      Err(error) => Err(error),
    };
    let wake =
      wake.unwrap_or_else(|| format!("{}] {}", turn_labels::TRIGGER_FIRED, trigger.message));
    let note = match started {
      Ok(StoredDelegateStart::Started(child)) => format!(
        "{wake}\nThe command exited 0 and the delegated task started: [{child}]({})",
        session_page_path(&child)
      ),
      Ok(StoredDelegateStart::Held(child)) => {
        let link = format!("[{}]({})", child.name, session_page_path(&child.id));
        match child.ended_without_result {
          None => format!(
            "{wake}\nThe command exited 0. Nothing new started: {link} already holds this task."
          ),
          Some(outcome) => {
            let message = format!(
              "{wake}\nThe command exited 0 but nothing started: {link} already holds this task and ended {outcome}. \
               A new run takes its own --request-id."
            );
            return self.wake_and_stamp(trigger, &message).await;
          }
        }
      }
      Err(TriggerStartError::Refused(detail)) => {
        let message = format!("{wake}\nThe delegated task was not started: {detail}");
        return self.wake_and_stamp(trigger, &message).await;
      }
      Err(TriggerStartError::Temporary(detail)) => {
        return Err(anyhow!("the delegated task could not start yet: {detail}"));
      }
    };
    if !self.admit_note(&trigger.session_id, &trigger.id, &note).await? {
      return self.cancel_undeliverable(trigger, "target task is archived".to_string()).await;
    }
    tracing::info!(target: TRIGGERS_LOG_TARGET, trigger_id = %trigger.id, "trigger_delegate_noted");
    self.stamp_fired(trigger, WaitReason::Completed, None).await
  }

  async fn wake_and_stamp(
    &self,
    trigger: &mut PendingTrigger,
    message: &str,
  ) -> anyhow::Result<()> {
    self.fire_task_tree(trigger, message).await?;
    // `cancel_undeliverable` already saved the trigger cancelled.
    if trigger.status == TriggerStatus::Cancelled {
      return Ok(());
    }
    self.stamp_fired(trigger, WaitReason::Completed, None).await
  }

  /// One input admitted without a wake. A second call with the same `input_id` adds nothing. Answers false for an
  /// archived session.
  async fn admit_note(
    &self,
    session_id: &str,
    input_id: &str,
    message: &str,
  ) -> anyhow::Result<bool> {
    let mut fields = json!({});
    deferred_delivery::mark_deferred(&mut fields)?;
    fields[event_types::INPUT_ID] = json!(input_id);
    match self
      .dispatcher
      .admit_input(session_id, event_types::SCHEDULED_TRIGGER, message, ACTOR_SYSTEM, fields)
      .await
    {
      Ok(_) => Ok(true),
      Err(StoreError::Archived(_)) => Ok(false),
      Err(error) => Err(error.into()),
    }
  }
}

#[cfg(test)]
#[path = "tests/delegate_start_tests.rs"]
mod tests;
