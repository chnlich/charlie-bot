//! The registration entry: the one call that mounts the cron feature on the hooks the server builds.

use std::sync::Arc;

use charliebot_core::metadata_slot::{MetadataFile, MetadataSlot, SlotField};
use charliebot_services::templating::TemplateValue;
use charliebot_services::{FeatureContext, HookError, Late, RuntimeHooks};
use charliebot_store::metadata::CRON_SLOT_FIELDS;
use charliebot_tasks::task_runtime::TaskRuntime;
use serde_json::Value;

use crate::late_scheduler::LateScheduler;
use crate::scheduler_service::SchedulerService;
use crate::sequence_controller::CronSequenceController;
use crate::slot_validation::validate_cron_fields;
use crate::turn::CronTurnContribution;
use crate::{api, host_gate, loader, rounds, scheduler, trigger_retry};

/// The feature registration: scheduled-task routes, metadata, the scheduler service over the task objects, the sequence
/// owner, the backup and session-file handlers, the run-log compaction handler and the remote-tree sweep handler.
pub fn register(hooks: &mut RuntimeHooks, tasks: &Late<TaskRuntime>) -> Result<(), HookError> {
  crate::backup::register(hooks)?;
  crate::session_files::register(hooks)?;
  let scheduler = LateScheduler::new(tasks.clone());
  let router_scheduler = scheduler.clone();
  hooks.router_patterns(move |_| api::routes(&router_scheduler.get()), api::ROUTE_PATTERNS)?;
  hooks.turn_contribution("cron", Arc::new(CronTurnContribution))?;
  hooks.template_global_stable("instance_timezone", instance_timezone)?;
  hooks.metadata_slot_with_validator(
    MetadataSlot {
      owner: "cron",
      on: MetadataFile::Session,
      after: Some("backend"),
      fields: CRON_SLOT_FIELDS
        .into_iter()
        .map(|name| SlotField { name, default: Value::Null })
        .collect(),
    },
    validate_cron_fields,
  )?;
  hooks.startup_check("cron_backend_refs", loader::backend_refs_check)?;
  hooks.login_waiting_items("cron_host_gate", host_gate::derived_waiting_rows)?;
  hooks.bound_round(rounds::bound_round_readers(tasks.clone()))?;
  hooks.lost_trigger(trigger_retry::on_lost_turn)?;
  hooks.bound_next_fire(scheduler::sessions_with_next_fire)?;
  hooks.handler_sessions(crate::handler_bindings::bound_sessions)?;
  hooks.bound_tasks(crate::handler_bindings::bound_tasks)?;
  hooks.service(Arc::new(SchedulerService::new(scheduler)))?;
  hooks.sequence_controller("cron", Arc::new(CronSequenceController::new(tasks.clone())))?;
  crate::run_log_compaction::register(hooks)?;
  crate::remote_tree_sweep::register(hooks)
}

/// The instance time zone the cron page names as its default for a new task: `timezone:` in config.yaml, as the config
/// load resolved it.
fn instance_timezone(_features: &FeatureContext) -> Result<TemplateValue, String> {
  Ok(TemplateValue::from(charliebot_core::instance_zone::current()))
}
