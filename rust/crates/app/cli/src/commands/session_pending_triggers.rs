//! The `session pending-triggers` verb: print the pending triggers of one session, earliest deadline first.
//!
//! A manager reads a child's wait here: a worker that ends a run on its own triggers sends its parent nothing. The
//! verb reads the trigger records in the home, as `conclusion` reads a run, so it needs no server.

use std::path::Path;

use charliebot_cli_common::exit::{CliExit, charliebot_home_or_exit};
use charliebot_cli_common::json_out;
use charliebot_core::config;
use charliebot_store::layout;
use charliebot_store::trigger_files::{self, PendingTrigger, TriggerStatus};
use clap::Args;
use serde_json::Value;

#[derive(Args)]
pub struct PendingTriggersArgs {
  /// Session id, for example a child's
  #[arg(long)]
  session: String,
}

/// Print the session's pending triggers as one JSON array: each trigger's id, label (`message`), `created_at`,
/// `fire_at` and watched targets.
pub fn run(args: &PendingTriggersArgs) -> Result<(), CliExit> {
  let pending = pending_in_home(&charliebot_home_or_exit()?, &args.session)?;
  let values = pending
    .iter()
    .map(serde_json::to_value)
    .collect::<Result<Vec<Value>, _>>()
    .map_err(|error| CliExit::error(format!("a trigger record does not serialize: {error}")))?;
  json_out::print_result(&Value::Array(values));
  Ok(())
}

fn pending_in_home(home: &Path, session_id: &str) -> Result<Vec<PendingTrigger>, CliExit> {
  let session_dir = config::sessions_dir_in(home).join(session_id);
  if !session_dir.is_dir() {
    return Err(CliExit::usage(format!("session {session_id} does not exist")));
  }
  let mut pending = trigger_files::read_top_trigger_files(layout::triggers_dir(&session_dir))
    .map_err(|error| {
      CliExit::error(format!("read the triggers of session {session_id}: {error:#}"))
    })?;
  pending.retain(|trigger| trigger.status == TriggerStatus::Pending);
  // A stable sort keeps the records' file-name order among equal deadlines.
  pending.sort_by_key(|trigger| trigger.fire_at);
  Ok(pending)
}

#[cfg(test)]
mod tests {
  use charliebot_store::metadata::UtcDateTime;

  use super::*;

  fn trigger(
    session_id: &str,
    label: &str,
    fire_at: &str,
    status: TriggerStatus,
  ) -> PendingTrigger {
    PendingTrigger {
      delegate: None,
      delegate_claimed_at: None,
      id: trigger_files::fresh_uuid(),
      session_id: session_id.to_string(),
      fire_at: UtcDateTime::parse(fire_at).unwrap(),
      message: label.to_string(),
      created_at: UtcDateTime::parse("2026-11-19T09:00:00Z").unwrap(),
      status,
      fired_at: None,
      watch_targets: Vec::new(),
      fire_reason: None,
      renewed_at: Vec::new(),
    }
  }

  #[test]
  fn pending_triggers_list_only_pending_records_by_deadline() {
    let home = tempfile::tempdir().unwrap();
    let session_dir = config::sessions_dir_in(home.path()).join("child");
    std::fs::create_dir_all(&session_dir).unwrap();
    assert!(
      pending_in_home(home.path(), "child").unwrap().is_empty(),
      "a session with no trigger directory"
    );

    for (label, fire_at, status) in [
      ("late", "2026-11-19T12:00:00Z", TriggerStatus::Pending),
      ("fired", "2026-11-19T09:30:00Z", TriggerStatus::Fired),
      ("early", "2026-11-19T10:00:00Z", TriggerStatus::Pending),
      ("cancelled", "2026-11-19T09:40:00Z", TriggerStatus::Cancelled),
    ] {
      trigger_files::write_trigger(&session_dir, &trigger("child", label, fire_at, status))
        .unwrap();
    }
    let labels: Vec<String> = pending_in_home(home.path(), "child")
      .unwrap()
      .into_iter()
      .map(|trigger| trigger.message)
      .collect();
    assert_eq!(labels, ["early", "late"]);
  }

  #[test]
  fn pending_triggers_refuse_a_session_that_does_not_exist() {
    let home = tempfile::tempdir().unwrap();
    assert!(pending_in_home(home.path(), "missing").is_err());
  }
}
