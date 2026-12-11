//! The process objects that the registrations serve: the backend pool, the session usage owner, the task objects, the
//! trigger manager and the session handles. `build_objects` builds them over the feature context once the hooks are
//! frozen, then fills the late cells the registrations captured.

use std::sync::Arc;

use charliebot_agents::backend_pool::build_pool;
use charliebot_agents::slot_reservation::herd_reservation_enabled;
use charliebot_backends::drivers::claude_code::claude_lifecycle::ClaudeCodeLifecycle;
use charliebot_services::{FeatureContext, Late};
use charliebot_session_api::{Handles, build_handles};
use charliebot_tasks::task_runtime::TaskRuntime;
use charliebot_triggers::triggers::TriggerManager;

/// The cells that the registrations capture before the hooks freeze. `build_objects` fills each one once.
#[derive(Clone, Default)]
pub struct LateObjects {
  pub handles: Late<Handles>,
  pub tasks: Late<TaskRuntime>,
  pub triggers: Late<TriggerManager>,
  pub claude: Late<ClaudeCodeLifecycle>,
}

/// Builds the pool, the task objects, the trigger manager and the handles over the feature context, and fills the cells.
/// The pool's owners come from the reservation switch the environment names.
pub fn build_objects(features: Arc<FeatureContext>, late: &LateObjects) -> anyhow::Result<()> {
  let home = features.config.get()?.charliebot_home.clone();
  let pool = build_pool(&home, Arc::clone(&features.hooks), herd_reservation_enabled()?);
  late.claude.get().bind_pool(Arc::clone(&pool))?;
  let handles = build_handles(features, pool);
  late.tasks.set(Arc::clone(&handles.tasks));
  late.triggers.set(Arc::clone(&handles.triggers));
  late.handles.set(handles);
  Ok(())
}
