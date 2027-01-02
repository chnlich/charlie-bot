//! The session store, opened with the registry's metadata slots and the hooks the registry answers.

use std::sync::Arc;

use charliebot_core::config::CharlieBotConfig;
use charliebot_services::RuntimeHooks;
use charliebot_store::Store;

/// Open the store with the slots the registered packages declare, in registration order.
pub fn create(cfg: CharlieBotConfig, registry: Arc<RuntimeHooks>) -> Result<Store, String> {
  let slots = registry.metadata_slots();
  let store = Store::new(cfg, slots, registry.store_hooks()).map_err(|error| error.to_string())?;
  store.apply_test_switches().map_err(|error| error.to_string())?;
  Ok(store)
}
