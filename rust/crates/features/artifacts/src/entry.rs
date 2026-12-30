//! The crate's public entry: `register` (which the package list calls) and `close_renderer` (which the CLI calls).
//! `lib.rs` re-exports both.

use std::sync::Arc;

use charliebot_core::config::ConfigSection;
use charliebot_services::hooks::PlanAnswer;
use charliebot_services::{HookError, Late, RuntimeHooks};
use charliebot_tasks::task_runtime::TaskRuntime;

use crate::artifact_view::ArtifactView;
use crate::headless_render::RendererLifecycle;
use crate::page_answers::PageAnswers;
use crate::page_ask;
use crate::page_layout;
use crate::page_search::{PageSearch, ReadAhead};
use crate::sidebar::ArtifactsSidebar;
use crate::taste_gate::PageForks;
use crate::{api, artifact_check, cli, headless_render, plans};

/// `register`: the file view, the sessions router, whose model calls run through the task runtime's backend pool, the
/// `publish:` section, then the sidebar contribution.
pub fn register(registry: &mut RuntimeHooks, tasks: &Late<TaskRuntime>) -> Result<(), HookError> {
  registry.file_view("artifacts", Arc::new(ArtifactView))?;
  let search = Arc::<PageSearch>::default();
  let routed = Arc::clone(&search);
  let answers = Arc::<PageAnswers>::default();
  let tasks = tasks.clone();
  registry.router_patterns(
    move |features| {
      api::routes(features, &routed, &answers).merge(page_ask::routes(features, &tasks.get().pool))
    },
    api::ROUTE_PATTERNS,
  )?;
  registry.config_section(ConfigSection {
    key: "publish",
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
