//! The host-auth package's registrations: the readback supervisor entry, the config section, the router, the poller
//! service, the host readers and the home card.

use std::ffi::OsString;
use std::sync::Arc;

use charliebot_compat::host_auth_page::PAGE_PATH;
use charliebot_services::hooks::SudoRequestReaders;
use charliebot_services::pages::HomeCard;
use charliebot_services::{HookError, Late, RuntimeHooks};
use charliebot_tasks::task_runtime::TaskRuntime;

use crate::poller::HostAuthPoller;
use crate::{api, config, process_tree, readback_rule, readback_sandbox, readers, sudo_api};

pub const READBACK_SUPERVISOR_ARG: &str = process_tree::SUPERVISOR_ARG;

/// The helper entry that runs one readback as a supervised process.
pub fn readback_supervisor_entry(args: &[OsString]) -> Option<u8> {
  readback_sandbox::helper_entry(args)
}

/// `register`: the config section, the router, the `host_auth` service in phase Ready, the host readers the cron gate
/// and the Waiting on you read use, then the home card.
pub fn register(registry: &mut RuntimeHooks, tasks: &Late<TaskRuntime>) -> Result<(), HookError> {
  registry.config_section(config::section())?;
  registry.config_check("check_readback_commands", readback_rule::check_config)?;
  let router_tasks = tasks.clone();
  registry
    .router(move |features| api::routes(features, &router_tasks.get().dispatch), api::matches)?;
  registry.service(Arc::new(HostAuthPoller::new(tasks.clone())))?;
  registry.host_logins(readers::host_logins)?;
  registry.host_probe(readers::probe_alias_now)?;
  registry.host_rows(readers::host_row_readers())?;
  registry.sudo_requests(SudoRequestReaders {
    is_pending: sudo_api::is_pending,
    home_pending_count: sudo_api::home_pending_count,
  })?;
  registry.home_card(HomeCard {
    name: "Host login authorization",
    url: PAGE_PATH,
    description: "Per-host ssh login state and the browser logins that renew it.",
  })
}
