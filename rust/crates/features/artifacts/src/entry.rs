//! The crate's public entry: `register` (which the package list calls) and `close_renderer` (which the CLI calls).
//! `lib.rs` re-exports both.

use std::sync::Arc;

use charliebot_core::config::ConfigSection;
use charliebot_services::hooks::PlanAnswer;
use charliebot_services::{HookError, RuntimeHooks};

use crate::{api, artifact_check, artifact_view, cli, headless_render, plans, sidebar, taste_gate};

/// `register`: the file view, the sessions router, the `publish:` section, then
/// the sidebar contribution.
pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.file_view("artifacts", Arc::new(artifact_view::ArtifactView))?;
  registry.router_patterns(api::routes, api::ROUTE_PATTERNS)?;
  registry.config_section(ConfigSection {
    key: "publish",
    legacy_keys: &[("publish_dir", "publish.dir"), ("public_base_url", "publish.public_base_url")],
    parse: cli::publish::raw_section,
    dump: cli::publish::dump_section,
  })?;
  registry.sidebar_contribution("artifacts", Arc::new(sidebar::ArtifactsSidebar))?;
  registry.plan_registry(plans::read_session_plans)?;
  registry.plan_answer(PlanAnswer { read: plans::read_plan_answer, files: &[plans::PLANS_FILE] })?;
  registry.recovery_step(
    "headless_renderer_orphans",
    Arc::new(headless_render::sweep_headless_renderer_orphans_at_startup),
  )?;
  registry.fork_assertions(artifact_check::registered_fork_assertions)?;
  registry.page_genre(artifact_check::page_genre_name)?;
  registry.register_page_forks(Arc::new(taste_gate::PageForks))?;
  registry.service(Arc::new(headless_render::RendererLifecycle))
}

/// The close of the process-wide headless renderer.
pub fn close_renderer() -> anyhow::Result<()> {
  headless_render::close_renderer()
}
