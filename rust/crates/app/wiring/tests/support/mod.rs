//! The composition the wiring tests share: a subset of the server's packages over a synthetic home, and the late cells
//! that the subset's registrations capture, filled as the server fills them.

use std::sync::Arc;

use axum::Router;
use charliebot_agents::backend_pool::build_pool;
use charliebot_services::{FeatureContext, HookError, RuntimeHooks};
use charliebot_session_api::build_handles;
use charliebot_wiring::LateObjects;

/// One package's registration over the late cells the subset captures.
#[allow(dead_code)] // Each test binary that includes this module uses a subset of these items.
pub type SubsetRegister = fn(&mut RuntimeHooks, &LateObjects) -> Result<(), HookError>;

/// Installs each package in the given order, each over the late cells.
#[allow(dead_code)] // Each test binary that includes this module uses a subset of these items.
pub fn install(
  registry: &mut RuntimeHooks,
  late: &LateObjects,
  packages: &[(&'static str, SubsetRegister)],
) {
  for &(package, register) in packages {
    registry
      .install_package(package, |hooks| register(hooks, late))
      .expect("the package registers");
  }
}

/// Builds the handles over `features` and fills the cells the installed packages captured. The claude cell stays empty:
/// no subset registers the claude driver.
pub fn fill_late(features: &Arc<FeatureContext>, late: &LateObjects) {
  let home = features.config.get().expect("the synthetic config loads").charliebot_home.clone();
  let handles =
    build_handles(Arc::clone(features), build_pool(&home, Arc::clone(&features.hooks), false));
  late.tasks.set(Arc::clone(&handles.tasks));
  late.triggers.set(Arc::clone(&handles.triggers));
  late.handles.set(handles);
}

/// The routes the installed packages serve over `features`.
#[allow(dead_code)] // Each test binary that includes this module uses a subset of these items.
pub fn router(features: &Arc<FeatureContext>) -> Router {
  features
    .hooks
    .routers()
    .iter()
    .fold(Router::new(), |router, route| router.merge((route.build)(features)))
}
