//! The chat-threads package's registrations: the router and the sidebar view.

use std::sync::Arc;

use charliebot_services::Late;
use charliebot_services::{HookError, RuntimeHooks};
use charliebot_session_api::Handles;

use crate::listener::turn::ListenerTurnGate;
use crate::sidebar::ChatThreadsSidebar;
use crate::{api, archive_policy, link_platforms, listener};

/// `register`: the routers over the handle bundle, the archive policy, the listener's colleague gate and the sidebar.
pub fn register(registry: &mut RuntimeHooks, handles: &Late<Handles>) -> Result<(), HookError> {
  registry.router(api::routes, api::matches)?;
  let listener_handles = handles.clone();
  registry
    .router(move |_| listener::api::routes(&listener_handles.get()), listener::api::matches)?;
  archive_policy::register(registry)?;
  registry.set_colleague_gate(Arc::new(ListenerTurnGate))?;
  registry.template_global_stable("chat_link_platforms", link_platforms::chat_link_platforms)?;
  registry.sidebar_contribution("chat_threads", Arc::new(ChatThreadsSidebar))
}
