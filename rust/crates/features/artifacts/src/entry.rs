//! The crate's public entry: `register` (which the package list calls) and `close_renderer` (which the CLI calls).
//! `lib.rs` re-exports both.

use std::sync::Arc;

use charliebot_core::config::ConfigSection;
use charliebot_services::hooks::PlanAnswer;
use charliebot_services::{HookError, RuntimeHooks};

use crate::artifact_view::ArtifactView;
use crate::headless_render::RendererLifecycle;
use crate::page_answers::PageAnswers;
use crate::page_layout;
use crate::page_search::{PageSearch, ReadAhead};
use crate::sidebar::ArtifactsSidebar;
use crate::taste_gate::PageForks;
use crate::{api, artifact_check, cli, headless_render, plans};

/// `register`: the file view, the sessions router, the `publish:` section, then
/// the sidebar contribution.
pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.file_view("artifacts", Arc::new(ArtifactView))?;
  let search = Arc::<PageSearch>::default();
  let routed = Arc::clone(&search);
  let answers = Arc::<PageAnswers>::default();
  registry.router_patterns(
    move |features| api::routes(features, &routed, &answers),
    api::ROUTE_PATTERNS,
  )?;
  registry.config_section(ConfigSection {
    key: "publish",
    legacy_keys: &[("publish_dir", "publish.dir"), ("public_base_url", "publish.public_base_url")],
    parse: cli::publish::raw_section,
    dump: cli::publish::dump_section,
  })?;
  registry.sidebar_contribution("artifacts", Arc::new(ArtifactsSidebar))?;
  registry.plan_registry(plans::read_session_plans)?;
  registry
    .plan_answer(PlanAnswer { read: plans::read_plan_answer, files: &[plans::PLANS_FILE] })?;
  registry.recovery_step(
    "headless_renderer_orphans",
    Arc::new(headless_render::sweep_headless_renderer_orphans_at_startup),
  )?;
  registry.fork_assertions(artifact_check::registered_fork_assertions)?;
  registry.page_gate(page_layout::registered_page_gate)?;
  registry.page_genre(artifact_check::page_genre_name)?;
  registry.register_page_forks(Arc::new(PageForks))?;
  registry.service(Arc::new(ReadAhead(search)))?;
  registry.service(Arc::new(RendererLifecycle))
}

/// The close of the process-wide headless renderer.
pub fn close_renderer() -> anyhow::Result<()> {
  headless_render::close_renderer()
}
