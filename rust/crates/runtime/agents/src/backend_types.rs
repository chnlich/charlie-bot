//! Build backend instances through their registered factories.

use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_services::RuntimeHooks;
use charliebot_services::backend::{AgentBackend, LaunchArgs};

/// A backend instance and the launch arguments used to construct it.
pub struct BuiltBackend {
  pub backend: Box<dyn AgentBackend>,
  /// The registered backend type that built `backend`.
  pub backend_type: String,
  pub launch: LaunchArgs,
  pub registry: std::sync::Arc<RuntimeHooks>,
}

/// The built backend for `option`, with the launch arguments the runner reuses.
pub fn build_backend(
  registry: std::sync::Arc<RuntimeHooks>,
  option: &BackendOption,
  cfg: &CharlieBotConfig,
  launch: LaunchArgs,
) -> anyhow::Result<BuiltBackend> {
  let backend = registry.build_backend(option, cfg, launch.clone())?;
  Ok(BuiltBackend { backend, backend_type: option.backend_type.clone(), launch, registry })
}

/// The built translate fallback, which needs no backend option.
pub fn build_translate_fallback(
  registry: std::sync::Arc<RuntimeHooks>,
  cfg: &CharlieBotConfig,
  launch: LaunchArgs,
) -> anyhow::Result<BuiltBackend> {
  let registration = registry.translate_fallback()?;
  let backend = registration.factory.build(None, cfg, launch.clone())?;
  Ok(BuiltBackend { backend, backend_type: registration.type_name.to_string(), launch, registry })
}
