//! The ended-run gate of the `charliebot land` verb: a run token whose run has ended is refused before the landing
//! writes anything.
//!
//! The gate is the server's own check, `Store::run_identity_refusal`, so the verb and the server apply one rule: a run
//! that holds a terminal fact has ended. The run record's `ended_at` is not the test, because the fact can exist before
//! that field is set. A process that outlives its run (a `--cmd` watch or a detached `charliebot land`) would otherwise
//! push the task branch and open the PR, and only then have its trigger registration refused. The refusal carries the
//! ended-run hint, which names the fix: exit, and let the trigger wake start a live run that makes the call.
//!
//! The queued command of a landing (`charliebot land queue run`) is not gated here. Its trigger runs after the
//! registering run has ended, so a gate there would refuse every CI-gated landing; that path keeps the caller check of
//! `landing_caller`.

use std::fmt::Display;
use std::path::Path;
use std::sync::Arc;

use charliebot_cli_common::exit::{CliExit, ended_run_hint};
use charliebot_core::run_token::RUN_IDENTITY_UNKNOWN_DETAIL;
use charliebot_services::RuntimeHooks;
use charliebot_store::Store;
use charliebot_tasks::caller_identity;
use serde_json::json;

/// Refuses `token` when its run has ended: the server's detail and the ended-run hint, exit 1. The caller calls this
/// before the landing writes anything. A live run passes. A token that does not verify, or names a run or session
/// record that cannot be read, is an error, as the landing's caller check reports it.
pub(super) fn refuse_ended_run(
  registry: &Arc<RuntimeHooks>,
  home: &Path,
  token: &str,
) -> Result<(), CliExit> {
  let caller = caller_identity::verify(home, token).map_err(landing_failed)?;
  let config = registry.load_config(home).map_err(landing_failed)?;
  let store = Store::new(config, registry.metadata_slots(), registry.store_hooks())
    .map_err(landing_failed)?;
  let refusal = store
    .run_identity_refusal(&caller.claims.session_id, &caller.claims.run_id)
    .map_err(landing_failed)?;
  match refusal.and_then(ended_run_hint) {
    None => Ok(()),
    Some(hint) => {
      Err(CliExit::contract(json!({ "error": RUN_IDENTITY_UNKNOWN_DETAIL, "hint": hint }), 1))
    }
  }
}

fn landing_failed(error: impl Display) -> CliExit {
  CliExit::error(format!("landing failed: {error:#}"))
}
