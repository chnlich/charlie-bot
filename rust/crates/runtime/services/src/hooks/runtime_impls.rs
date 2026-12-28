//! The `RuntimeHooks` trait implementations and the subtree helper that connect the registered hooks to the store and
//! the sequences.

use super::runtime_hooks::{RuntimeHooks, StepFn};
use charliebot_store::hooks::{EventRenderer, RuntimeEventHooks};
use charliebot_store::metadata::{
  CC_SESSION_ID_FIELD, NATIVE_BACKEND, SessionMetadata, UtcDateTime,
};
use charliebot_store::{
  AccountLabelKeeper, AnchorFieldReconciler, SequenceArchiveHook, SequenceBindingMover,
  SequenceListingFields, StoreError, StoreHookFuture, StoreHooks, StoreResult,
};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

impl RuntimeHooks {
  /// The pre-recovery steps in registration order.
  pub(crate) fn pre_recovery_steps(&self) -> Vec<(&'static str, StepFn)> {
    self.pre_recovery_steps.pairs().map(|(name, step)| (name, Arc::clone(step))).collect()
  }

  /// The recovery steps in registration order.
  pub(crate) fn recovery_steps(&self) -> Vec<(&'static str, StepFn)> {
    self.recovery_steps.pairs().map(|(name, step)| (name, Arc::clone(step))).collect()
  }

  /// The trigger step, if one is registered.
  pub(crate) fn trigger_entry(&self) -> Option<(&'static str, StepFn)> {
    self.trigger_step.pairs().next().map(|(name, step)| (name, Arc::clone(step)))
  }

  /// The let-go steps in registration order.
  pub(crate) fn let_go_steps(&self) -> Vec<(&'static str, StepFn)> {
    self.let_go_steps.pairs().map(|(name, step)| (name, Arc::clone(step))).collect()
  }
}

impl RuntimeHooks {
  /// The store's hooks, answered by the installed tables: the store asks each trait below, and this value implements
  /// each of them. The server injects them when it constructs the store.
  pub fn store_hooks(self: &Arc<Self>) -> StoreHooks {
    let account_labels: Arc<dyn AccountLabelKeeper> =
      Arc::clone(self) as Arc<dyn AccountLabelKeeper>;
    let anchor_reconciler: Arc<dyn AnchorFieldReconciler> =
      Arc::clone(self) as Arc<dyn AnchorFieldReconciler>;
    let sequence_listing: Arc<dyn SequenceListingFields> =
      Arc::clone(self) as Arc<dyn SequenceListingFields>;
    let sequence_archive: Arc<dyn SequenceArchiveHook> =
      Arc::clone(self) as Arc<dyn SequenceArchiveHook>;
    let sequence_binding_mover: Arc<dyn SequenceBindingMover> =
      Arc::clone(self) as Arc<dyn SequenceBindingMover>;
    let runtime_events: Arc<dyn RuntimeEventHooks> = Arc::clone(self) as Arc<dyn RuntimeEventHooks>;
    StoreHooks {
      account_labels: Some(account_labels),
      anchor_reconciler: Some(anchor_reconciler),
      sequence_listing: Some(sequence_listing),
      sequence_archive: Some(sequence_archive),
      sequence_binding_mover: Some(sequence_binding_mover),
      runtime_events: Some(runtime_events),
    }
  }
}

// The store adapters: the store calls these traits, and the installed tables answer them.
impl AccountLabelKeeper for RuntimeHooks {
  fn record_account_label(
    &self,
    meta: &mut SessionMetadata,
    label: Option<&str>,
  ) -> StoreResult<bool> {
    let mut changed = false;
    for lifecycle in self.lifecycles() {
      changed |= lifecycle.record_account_label(meta, label);
    }
    Ok(changed)
  }

  fn account_label(&self, meta: &SessionMetadata) -> Option<String> {
    self.lifecycles().iter().find_map(|lifecycle| lifecycle.account_label(meta))
  }
}

/// The resume anchors and each lifecycle's account label, read from disk before an ordinary save.
impl AnchorFieldReconciler for RuntimeHooks {
  fn reconcile(&self, disk: &SessionMetadata, attempted: &mut SessionMetadata) -> StoreResult<()> {
    if attempted.cc_session_id != disk.cc_session_id {
      tracing::warn!(
        session_id = %attempted.id,
        field = CC_SESSION_ID_FIELD,
        on_disk = ?disk.cc_session_id,
        attempted = ?attempted.cc_session_id,
        "session_anchor_write_corrected"
      );
      attempted.cc_session_id.clone_from(&disk.cc_session_id);
    }
    if attempted.native_backend != disk.native_backend {
      tracing::warn!(
        session_id = %attempted.id,
        field = NATIVE_BACKEND,
        on_disk = ?disk.native_backend,
        attempted = ?attempted.native_backend,
        "session_anchor_write_corrected"
      );
      attempted.native_backend.clone_from(&disk.native_backend);
    }
    for lifecycle in self.lifecycles() {
      let label_on_disk = lifecycle.account_label(disk);
      if lifecycle.account_label(attempted) != label_on_disk {
        tracing::warn!(
          session_id = %attempted.id,
          field = lifecycle.account_source(),
          on_disk = ?label_on_disk,
          attempted = ?lifecycle.account_label(attempted),
          "session_anchor_write_corrected"
        );
        lifecycle.record_account_label(attempted, label_on_disk.as_deref());
      }
    }
    Ok(())
  }
}

/// The sequence rows of the session listings, from the registered controllers.
impl SequenceListingFields for RuntimeHooks {
  fn owns_session(&self, meta: &SessionMetadata) -> bool {
    self.sequence_owns_session(meta)
  }

  fn listing_fields(
    &self,
    session_ids: &[String],
    now: UtcDateTime,
  ) -> StoreResult<HashMap<String, Map<String, Value>>> {
    let ids = crate::sequence::listing_session_ids(self.sequence_controllers(), session_ids);
    Ok(self.sequence_listing_fields(&ids, now))
  }

  fn listing_fields_for_rows(
    &self,
    rows: &[Arc<SessionMetadata>],
    now: UtcDateTime,
  ) -> StoreResult<HashMap<String, Map<String, Value>>> {
    let mut fields: HashMap<String, Map<String, Value>> = HashMap::new();
    for controller in self.sequence_controllers() {
      // A controller renders fields for the sessions it binds alone, so its own bound set is the whole batch it
      // needs: one controller's bound ids add nothing to another's answer.
      let (_, controller_fields) = controller.listing_bound_and_fields(rows, now);
      for (session_id, controller_fields) in controller_fields {
        fields.entry(session_id).or_default().extend(controller_fields);
      }
    }
    Ok(fields)
  }

  fn bound_listing_ids(&self) -> Option<Vec<String>> {
    let mut bound = Vec::new();
    for controller in self.sequence_controllers() {
      bound.extend(controller.bound_session_ids()?);
    }
    Some(bound)
  }

  fn sequence_subtree_roots(
    &self,
    metas: &[Arc<SessionMetadata>],
  ) -> StoreResult<HashMap<String, String>> {
    Ok(subtree_roots(metas, |meta| self.sequence_owns_session(meta), false))
  }

  fn view_subtree_roots(
    &self,
    metas: &[Arc<SessionMetadata>],
  ) -> StoreResult<HashMap<String, HashMap<String, String>>> {
    let mut view_roots: HashMap<&'static str, HashSet<&str>> = HashMap::new();
    for contribution in self.sidebar_contributions() {
      let Some(view) = contribution.view() else { continue };
      let roots = view_roots.entry(view).or_default();
      roots.extend(
        metas.iter().filter(|meta| contribution.roots_view(meta)).map(|meta| meta.id.as_str()),
      );
    }
    Ok(
      view_roots
        .into_iter()
        .map(|(view, roots)| {
          // With no root there is no member, so the walk up every row's parent chain is skipped.
          let members = if roots.is_empty() {
            HashMap::new()
          } else {
            subtree_roots(metas, |meta| roots.contains(meta.id.as_str()), true)
          };
          (view.to_string(), members)
        })
        .collect(),
    )
  }
}

pub(crate) fn subtree_roots(
  metas: &[Arc<SessionMetadata>],
  is_root: impl Fn(&SessionMetadata) -> bool,
  include_root: bool,
) -> HashMap<String, String> {
  let by_id: HashMap<&str, &SessionMetadata> =
    metas.iter().map(|meta| (meta.id.as_str(), meta.as_ref())).collect();
  let mut roots: HashMap<String, String> = HashMap::new();
  for start in metas {
    let mut chain = Vec::new();
    let mut seen = HashSet::from([start.id.as_str()]);
    let mut root = if include_root && is_root(start) { Some(start.id.as_str()) } else { None };
    let mut parent_id = start.task_parent_id.as_deref();
    while root.is_none() {
      let Some(parent) = parent_id else { break };
      if let Some(root_id) = roots.get(parent) {
        root = Some(root_id.as_str());
        break;
      }
      let Some(parent_meta) = by_id.get(parent).copied() else { break };
      if !seen.insert(parent_meta.id.as_str()) {
        break;
      }
      if is_root(parent_meta) {
        root = Some(parent_meta.id.as_str());
        break;
      }
      chain.push(parent_meta.id.as_str());
      parent_id = parent_meta.task_parent_id.as_deref();
    }
    if let Some(root_id) = root {
      let root_owned = root_id.to_string();
      let members = chain.into_iter().chain(std::iter::once(start.id.as_str()));
      for member in members {
        roots.insert(member.to_string(), root_owned.clone());
      }
      if include_root {
        roots.insert(root_owned.clone(), root_owned);
      }
    }
  }
  roots
}

/// The sequence archive duty of a node's registered binding.
impl SequenceArchiveHook for RuntimeHooks {
  fn on_archive<'a>(&'a self, session_id: &'a str) -> StoreHookFuture<'a, ()> {
    Box::pin(async move {
      let binding =
        self.binding_for(session_id).map_err(|error| StoreError::new(error.to_string()))?;
      if let Some(binding) = binding {
        binding.on_archive().await.map_err(|error| StoreError::new(error.to_string()))?;
      }
      Ok(())
    })
  }
}

/// The bindings each registered sequence controller moves when an elone replaces a node.
impl SequenceBindingMover for RuntimeHooks {
  fn move_bindings<'a>(
    &'a self,
    source_session_id: &'a str,
    new_session_id: &'a str,
  ) -> StoreHookFuture<'a, bool> {
    Box::pin(async move {
      let mut moved = false;
      for controller in self.sequence_controllers() {
        moved |= controller
          .move_bindings(source_session_id, new_session_id)
          .await
          .map_err(|error| StoreError::new(error.to_string()))?;
      }
      Ok(moved)
    })
  }
}

/// Bridges feature turn contributions and event renderers into the store's runtime event hooks.
impl RuntimeEventHooks for RuntimeHooks {
  fn event_renderers(&self) -> StoreResult<Vec<(String, Arc<dyn EventRenderer>)>> {
    let mut renderers = Vec::new();
    for (_, contribution) in self.turn_contributions.pairs() {
      for (event_type, renderer_fn) in contribution.event_renderers() {
        let boxed: Arc<dyn EventRenderer> = Arc::new(move |event: &Value| {
          let res = renderer_fn(event);
          Ok(if res.is_null() { None } else { Some(res) })
        });
        renderers.push((event_type.to_string(), boxed));
      }
    }
    Ok(renderers)
  }

  fn is_operator_sender(&self, platform: &str, sender: &str) -> StoreResult<bool> {
    let Some((_, hook)) = self.listener_platforms().find(|(name, _)| *name == platform) else {
      return Ok(false);
    };
    hook.is_operator(sender).map_err(|error| StoreError::new(error.to_string()))
  }

  fn mark_sidebar_dirty(&self, session_id: &str) {
    charliebot_store::sidebar_state::mark_sidebar_dirty(session_id);
  }

  fn drop_session_runtime_state(&self, _session_id: &str) {}

  fn copy_on_fork(&self, parent_dir: &Path, child_dir: &Path) -> StoreResult<()> {
    for contribution in self.sidebar_contributions() {
      contribution
        .copy_on_fork(parent_dir, child_dir)
        .map_err(|error| StoreError::new(error.to_string()))?;
    }
    Ok(())
  }
}
