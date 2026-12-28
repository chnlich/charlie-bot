//! The session-api package's registrations: the session listing router, the prompt and backend routes and the
//! websocket.

use std::sync::Arc;

use axum::Router;
use charliebot_services::{HookError, Late, RuntimeHooks};

use crate::long_log_warmup::LongLogWarmupService;
use crate::{Handles, backend_routes, concurrency, prompt_routes, websocket};

/// The crate's registration entry point: the session listing router, the prompt-inspection router and their
/// registry contributions.
pub fn register(hooks: &mut RuntimeHooks, handles: &Late<Handles>) -> Result<(), HookError> {
  let listing = handles.clone();
  hooks.router_patterns(
    move |_| crate::routes::routes(&listing.get()),
    crate::routes::ROUTE_PATTERNS,
  )?;
  let concurrency = handles.clone();
  hooks.router_patterns(
    move |_| concurrency::routes(&concurrency.get()),
    concurrency::ROUTE_PATTERNS,
  )?;
  let prompt = handles.clone();
  hooks.router(move |_| prompt_routes::routes(&prompt.get()), prompt_routes::matches)?;
  let backend = handles.clone();
  hooks.router(move |_| backend_routes::routes(&backend.get()), backend_routes::matches)?;
  hooks.service(Arc::new(LongLogWarmupService::new(handles.clone())))?;
  hooks.service(Arc::new(concurrency::CorpusLoadService::new(handles.clone())))?;
  hooks.websocket("/ws/sessions/*", websocket::session_websocket)
}

/// The route table over the shared handles.
pub fn routes(handles: &Arc<Handles>) -> Router {
  crate::routes::routes(handles)
}
