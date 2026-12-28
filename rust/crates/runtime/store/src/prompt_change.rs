//! The prompt rule of each scope: the reference a session holds and the `prompt_changed` fact that records each swap.

use serde_json::Value;

use charliebot_core::event_types;

use crate::compact::CompactValue;
use crate::control_events::{self, ACTOR_USER};
use crate::event_types::SharedChatEvent;
use crate::events::LiveHistory;
use crate::metadata::{SessionMetadata, UtcDateTime};
use crate::{ControlGuard, Store, StoreError, StoreResult};

/// The prompt rule scope whose fact is being reconciled.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PromptScope {
  Subtree,
  Node,
}

impl PromptScope {
  pub(crate) fn as_str(self) -> &'static str {
    match self {
      Self::Subtree => "subtree",
      Self::Node => "node",
    }
  }

  fn metadata_ref(self, meta: &SessionMetadata) -> Option<&str> {
    match self {
      Self::Subtree => meta.subtree_prompt_ref.as_deref(),
      Self::Node => meta.node_prompt_ref.as_deref(),
    }
  }

  fn set_metadata_ref(self, meta: &mut SessionMetadata, value: Option<String>) {
    match self {
      Self::Subtree => meta.subtree_prompt_ref = value,
      Self::Node => meta.node_prompt_ref = value,
    }
  }
}

impl Store {
  /// Reconcile the prompt-change fact implied by one metadata snapshot.
  pub async fn ensure_prompt_changed_fact(
    &self,
    session_id: &str,
    meta: &SessionMetadata,
    scope: PromptScope,
  ) -> StoreResult<()> {
    let guard = self.control_lock().await;
    let ensured = self.ensure_prompt_changed_fact_locked(&guard, session_id, meta, scope).await;
    guard.release().await?;
    ensured
  }

  /// Reconcile a prompt-change fact while the caller owns the control lock.
  pub async fn ensure_prompt_changed_fact_locked(
    &self,
    guard: &ControlGuard,
    session_id: &str,
    meta: &SessionMetadata,
    scope: PromptScope,
  ) -> StoreResult<()> {
    self.ensure_prompt_fact_by(guard, session_id, meta, scope, ACTOR_USER).await
  }

  /// [`Self::ensure_prompt_changed_fact_locked`] for a change that `actor` made.
  async fn ensure_prompt_fact_by(
    &self,
    guard: &ControlGuard,
    session_id: &str,
    meta: &SessionMetadata,
    scope: PromptScope,
    actor: &str,
  ) -> StoreResult<()> {
    self.require_control_guard(guard)?;
    let last = self.newest_live_prompt_change(session_id, scope)?;
    let last = last.as_deref();
    let scope_name = scope.as_str();
    let current_ref = scope.metadata_ref(meta);
    if last.is_some_and(|event| event.get("new_ref").and_then(CompactValue::as_str) == current_ref)
    {
      return Ok(());
    }
    if last.is_none() && current_ref.is_none() {
      return Ok(());
    }
    let previous_ref = last
      .and_then(|event| event.get("new_ref"))
      .map(CompactValue::to_value)
      .unwrap_or(Value::Null);
    let event = control_events::build_control_event(
      event_types::PROMPT_CHANGED,
      actor,
      session_id,
      None,
      None,
      [
        ("scope".to_string(), Value::String(scope_name.to_string())),
        ("previous_ref".to_string(), previous_ref),
        (
          "new_ref".to_string(),
          current_ref.map_or(Value::Null, |value| Value::String(value.to_string())),
        ),
      ],
    );
    self.append_control_fact(guard, session_id, event).await?;
    Ok(())
  }

  /// The live log's newest `prompt_changed` fact of `scope`. A cold cache whose log keeps the identity of a sealed boot
  /// scan answers from that scan. Any other read takes the live events of the fact's type, which leaves a cold cache
  /// cold: a whole-log load here would run under the control lock.
  pub(crate) fn newest_live_prompt_change(
    &self,
    session_id: &str,
    scope: PromptScope,
  ) -> StoreResult<Option<SharedChatEvent>> {
    if let LiveHistory::Cold(Some(identity)) = self.live_history(session_id)?
      && let Some(sealed) = self
        .sealed_prompt_changes
        .lock()
        .expect("sealed prompt changes mutex is not poisoned")
        .get(session_id)
        .filter(|sealed| sealed.identity == identity)
    {
      return Ok(sealed.changes.newest(scope));
    }
    let changes = self.load_typed_events_sync(session_id, &[event_types::PROMPT_CHANGED])?;
    Ok(newest_prompt_change(&changes, scope))
  }

  /// Swap one prompt scope's reference and land its fact. An interrupted earlier edit (metadata ahead of its fact) is
  /// landed first, so a retry or a later edit never folds two transitions into one fact. Bodies are content-addressed,
  /// so a retried PATCH stores the same bytes under the same reference.
  pub(crate) async fn apply_prompt_change(
    &self,
    guard: &ControlGuard,
    session_id: &str,
    scope: PromptScope,
    body: Option<&str>,
    actor: &str,
  ) -> StoreResult<()> {
    let current = self.load_task_meta(session_id).await?;
    self.ensure_prompt_changed_fact_locked(guard, session_id, &current, scope).await?;
    let new_ref = body.map(|text| self.store_prompt_body(text)).transpose()?;
    if new_ref.as_deref() == scope.metadata_ref(&current) {
      self.refresh_tree_index_input(session_id)?;
      return Ok(());
    }
    let fresh = self
      .mutate_fresh(session_id, false, true, move |meta| {
        scope.set_metadata_ref(meta, new_ref);
        meta.updated_at = UtcDateTime::now();
        Ok(true)
      })
      .await?
      .ok_or_else(|| StoreError::not_found(format!("task {session_id} not found")))?;
    match scope {
      PromptScope::Node => self.refresh_tree_index_input(session_id)?,
      PromptScope::Subtree => self.invalidate_tree_index_session(session_id),
    }
    self.ensure_prompt_fact_by(guard, session_id, &fresh, scope, actor).await
  }
}

/// The newest `prompt_changed` fact of `scope` in `events`.
pub(crate) fn newest_prompt_change(
  events: &[SharedChatEvent],
  scope: PromptScope,
) -> Option<SharedChatEvent> {
  events
    .iter()
    .rev()
    .find(|event| {
      event.get("type").and_then(CompactValue::as_str) == Some(event_types::PROMPT_CHANGED)
        && event.get("scope").and_then(CompactValue::as_str) == Some(scope.as_str())
    })
    .cloned()
}
