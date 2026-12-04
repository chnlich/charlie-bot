//! The chat-threads package's registrations: the router and the sidebar view.

use std::sync::Arc;

use charliebot_registry::{Registry, RegistryError};

use crate::{api, archive_policy, listener, sidebar};

/// `register`: the router, then the sidebar contribution.
pub fn register(registry: &mut Registry) -> Result<(), RegistryError> {
  registry.router(api::routes, api::matches)?;
  registry.router(listener::api::routes, listener::api::matches)?;
  archive_policy::register(registry)?;
  registry.pre_recovery_step("thread_listener_conversion", listener::convert::convert_step)?;
  registry.pre_recovery_step("listener_turn_gate", listener::turn::gate_step)?;
  registry.sidebar_contribution("chat_threads", Arc::new(sidebar::ChatThreadsSidebar))
}
