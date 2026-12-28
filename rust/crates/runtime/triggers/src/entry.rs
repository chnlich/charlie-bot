//! The triggers package's contributions: the trigger routes over the manager, and the post-recovery
//! step that starts the durable pending triggers.

use std::sync::Arc;

use charliebot_services::{HookError, Late, RuntimeHooks};
use futures_util::future::BoxFuture;

use crate::ended_move;
use crate::triggers::{self, TriggerManager, login_watch};

/// Register the trigger routes and the trigger step over the manager the server built.
pub fn register(hooks: &mut RuntimeHooks, manager: &Late<TriggerManager>) -> Result<(), HookError> {
  let idle_manager = manager.clone();
  hooks.register_arm_idle(Arc::new(move |session| {
    let manager = idle_manager.get();
    Box::pin(async move { manager.arm_idle(&session).await })
  }))?;
  let router_manager = manager.clone();
  hooks
    .router_patterns(move |_| triggers::routes(&router_manager.get()), triggers::ROUTE_PATTERNS)?;
  hooks.derived_waiting_items(triggers::LOGIN_WATCH_SOURCE, login_watch::derived_waiting_rows)?;
  hooks.login_waits(login_watch::login_waits)?;
  let step_manager = manager.clone();
  hooks.trigger_step(
    "triggers",
    Arc::new(move |features| -> BoxFuture<'static, anyhow::Result<()>> {
      let manager = step_manager.get();
      Box::pin(async move {
        let (recovered, moved) = tokio::join!(
          triggers::walk_retry::recover_pending_until_walked(manager),
          ended_move::move_after_first_list(features),
        );
        recovered.and(moved)
      })
    }),
  )
}
