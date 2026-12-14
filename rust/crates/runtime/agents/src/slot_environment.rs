//! Resolve and merge the environment a selected account slot needs.

use anyhow::anyhow;
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::slot::Slot;
use charliebot_services::RuntimeHooks;
use charliebot_services::backend::Env;

/// The environment an account provider assigns to the slot, or empty for an option without a login.
pub fn account_env(
  registry: &RuntimeHooks,
  cfg: &CharlieBotConfig,
  slot: &Slot,
) -> anyhow::Result<Env> {
  let Some(label) = slot.account_label.as_deref() else { return Ok(Env::new()) };
  let option = cfg
    .get_backend_option(&slot.option_id)
    .ok_or_else(|| anyhow!("slot {} names no configured backend option", slot.option_id))?;
  let provider = registry.account_provider_for(&option.backend_type).ok_or_else(|| {
    anyhow!("backend type {:?} has no account provider for login {label:?}", option.backend_type)
  })?;
  provider.account_env(cfg, label)
}

/// The caller's environment with the selected slot's account values applied.
pub fn with_slot_env(
  base_env: &Env,
  registry: &RuntimeHooks,
  cfg: &CharlieBotConfig,
  slot: &Slot,
) -> anyhow::Result<Env> {
  let mut env = base_env.clone();
  env.extend(account_env(registry, cfg, slot)?);
  Ok(env)
}
