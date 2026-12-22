//! The server-start report of the agent-kill kernel rule: an installed unit whose rule is not active means a kill
//! from an agent session can reach any of the user's processes, so the start posts the report once to the bound
//! session of each enabled task, the path the other start reports use. An absent or active unit posts nothing.

use charliebot_core::agent_kill::{self, AgentKillRule};

use crate::scheduler::CronScheduler;

/// The server-start check: reads the rule's state on this host and posts its report. A host where systemd cannot be
/// asked says nothing, as for an absent unit.
pub(crate) async fn report_at_start(scheduler: &CronScheduler) {
  if let Some(rule) = agent_kill::agent_kill_rule() {
    report_rule(scheduler, rule).await;
  }
}

/// Posts the report of `rule` to the bound session of each enabled task, once per call. `None` states post nothing.
pub(crate) async fn report_rule(scheduler: &CronScheduler, rule: AgentKillRule) {
  if let Some(message) = agent_kill::startup_message(rule) {
    scheduler.post_to_bound_sessions(message).await;
  }
}
