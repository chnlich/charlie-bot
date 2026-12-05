//! The startup services the chat page's bootstrap reads for its live state: the session usage owner, the trigger manager
//! and the external-usage snapshot. The server registers them in its pre-recovery steps. A fixture that builds its
//! features without the server's startup calls `install_page_live_state` to register the same three.

use std::sync::Arc;

use charliebot_registry::FeatureContext;
use charliebot_triggers::triggers::TriggerManager;
use charliebot_usage::SessionUsage;

/// Registers the session usage owner, the trigger manager and the external-usage snapshot on `features`, once each.
pub fn install_page_live_state(features: &Arc<FeatureContext>) {
  let usage =
    SessionUsage::new(Arc::clone(&features.config), Arc::clone(&features.store), Arc::clone(&features.registry));
  features.startup.insert(usage).expect("one session usage owner per startup");
  features
    .startup
    .insert(Arc::new(TriggerManager::new(Arc::clone(features))))
    .expect("one trigger manager per startup");
  features.startup.insert(charliebot_usage_page::panel_snapshot()).expect("one external-usage snapshot per startup");
}
