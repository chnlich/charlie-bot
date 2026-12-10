//! The `closed-task-roots` verb: prints each local root whose task sessions are all closed, one per line, sorted.
//! The remote runner's sweep (`dev/remote-run/sweep.sh`) reads it to find the build trees whose task has ended. The
//! task state is the store's own `task_state` fold, read through a store that the verb opens from the registry and the
//! config, so no copy of the closure exists elsewhere.
//!
//! A root counts as closed only when every session that ran in it is closed. A root that an open session still works
//! in stays open, so the sweep never removes a tree that a live task uses.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::Arc;

use charliebot_cli_common::args as cli_args;
use charliebot_cli_common::exit::{CliExit, charliebot_home_or_exit};
use charliebot_core::config;
use charliebot_registry::store_hooks::store_hooks;
use charliebot_store::Store;
use clap::Parser;

/// The task state of a session that has not closed. The store's fold reports it for every session without a close.
const OPEN_STATE: &str = "open";

#[derive(Parser)]
#[command(name = "closed-task-roots", about = "List the local roots whose task sessions are all closed")]
struct ClosedTaskRootsCli {}

/// Parse the arguments and print the closed roots. Parser errors print and exit on their own: help exits 0, a usage
/// error exits 2. The store opens from the registry and the config alone, so the verb needs no backend host.
pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  let _: ClosedTaskRootsCli = cli_args::parse("charliebot closed-task-roots", args);
  let home = charliebot_home_or_exit()?;
  if !sessions_dir_exists(&home)? {
    return Ok(());
  }
  let registry = charliebot_packages::registry().map_err(|error| CliExit::error(format!("{error:#}")))?;
  let config = registry.load_config(&home).map_err(|error| CliExit::error(format!("{error:#}")))?;
  let registry = Arc::new(registry);
  let store = Store::new(config, registry.metadata_slots(), store_hooks(Arc::clone(&registry)))
    .map_err(|error| CliExit::error(format!("{error:#}")))?;
  let pairs = root_states(&store).map_err(|error| CliExit::error(format!("{error:#}")))?;
  let pair_refs = pairs.iter().map(|(root, state)| (root.as_str(), state.as_str()));
  for root in closed_roots(pair_refs)? {
    println!("{root}");
  }
  Ok(())
}

/// Whether the home has a sessions directory. A home without one has no session, so no root is closed; any other
/// failure to look at the directory stops the verb.
fn sessions_dir_exists(home: &Path) -> Result<bool, CliExit> {
  let sessions = config::sessions_dir_in(home);
  match fs::metadata(&sessions) {
    Ok(_) => Ok(true),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
    Err(error) => Err(CliExit::error(format!("cannot look at {}: {error}", sessions.display()))),
  }
}

/// The worktree root of each run, paired with the task state of the session that ran it. A session without runs in a
/// root contributes nothing, so a session that never worked in a root cannot close it.
fn root_states(store: &Store) -> anyhow::Result<Vec<(String, String)>> {
  let mut pairs = Vec::new();
  for session in store.list_session_rows(None, None, None)? {
    let roots: Vec<String> =
      store.list_run_records_sync(&session.id)?.into_iter().filter_map(|run| run.worktree_path).collect();
    if roots.is_empty() {
      continue;
    }
    let state = store.task_state(&session.id)?;
    pairs.extend(roots.into_iter().map(|root| (root, state.clone())));
  }
  Ok(pairs)
}

/// The roots whose every session is closed, sorted. A root is printed in its canonical spelling, the one the runner
/// records as its owner. A root that no longer exists keeps its recorded spelling: the runner's gone rule already
/// covers its tree. A newline in a root stops the verb, because the runner reads one root per line.
fn closed_roots<'a>(pairs: impl Iterator<Item = (&'a str, &'a str)>) -> Result<Vec<String>, CliExit> {
  let mut open_by_root: BTreeMap<String, bool> = BTreeMap::new();
  for (root, state) in pairs {
    if root.contains('\n') {
      return Err(CliExit::error(format!("a run's worktree path has a newline and cannot be listed: {root:?}")));
    }
    let canonical = std::fs::canonicalize(root).map(|path| path.to_string_lossy().into_owned());
    let open = open_by_root.entry(canonical.unwrap_or_else(|_| root.to_string())).or_insert(false);
    *open |= state == OPEN_STATE;
  }
  Ok(open_by_root.into_iter().filter(|(_, open)| !open).map(|(root, _)| root).collect())
}

#[cfg(test)]
mod tests {
  use charliebot_core::event_types;
  use charliebot_store::layout;
  use charliebot_store::run_records::RUN_METADATA_NAME;
  use serde_json::json;

  use super::*;

  #[test]
  fn a_root_is_closed_only_when_every_session_in_it_is_closed() {
    let pairs = [
      ("/roots/finished", "completed"),
      ("/roots/still-open", "open"),
      ("/roots/shared", "cancelled"),
      ("/roots/shared", "open"),
      ("/roots/archived", "archived"),
    ];

    let roots = closed_roots(pairs.into_iter()).expect("closed roots");

    assert_eq!(roots, ["/roots/archived", "/roots/finished"]);
  }

  #[test]
  fn a_newline_in_a_root_stops_the_listing() {
    let error = closed_roots([("/roots/one\n/roots/two", "completed")].into_iter()).expect_err("a newline is refused");

    assert!(error.body.to_string().contains("newline"), "{:?}", error.body);
  }

  /// Writes one session under `home` whose only run worked in `root`, closed with `outcome` when it has one.
  fn write_session(home: &Path, id: &str, root: &str, outcome: Option<&str>) {
    let session_dir = config::sessions_dir_in(home).join(id);
    let run_dir = layout::runs_dir(&session_dir).join(format!("run-{id}"));
    fs::create_dir_all(&run_dir).expect("the run directory");
    let metadata = json!({"id": id, "name": id, "profile": "worker", "schema_version": 2});
    fs::write(layout::metadata_path(&session_dir), metadata.to_string()).expect("the session metadata");
    let run = json!({"id": format!("run-{id}"), "session_id": id, "worktree_path": root});
    fs::write(run_dir.join(RUN_METADATA_NAME), run.to_string()).expect("the run metadata");
    let events = match outcome {
      Some(outcome) => {
        let closed = json!({"id": format!("close-{id}"), "type": event_types::TASK_CLOSED, "outcome": outcome});
        format!("{closed}\n")
      }
      None => String::new(),
    };
    fs::write(layout::chat_events_path(&session_dir), events).expect("the chat events");
  }

  /// The store behind the verb lists a root only when every session that ran in it is closed. The sessions are real
  /// store records, so the task state is the store's own fold.
  #[test]
  fn the_store_lists_a_root_only_when_every_session_that_ran_in_it_closed() {
    let home = tempfile::tempdir().expect("a temp home");
    fs::write(home.path().join("config.yaml"), "server:\n  enable_local_work_guard: false\n").expect("the config");
    let sessions = [
      ("00000000-0000-4000-8000-000000000001", "/roots/finished", Some("completed")),
      ("00000000-0000-4000-8000-000000000002", "/roots/archived", Some("archived")),
      ("00000000-0000-4000-8000-000000000003", "/roots/open", None),
      ("00000000-0000-4000-8000-000000000004", "/roots/shared", Some("cancelled")),
      ("00000000-0000-4000-8000-000000000005", "/roots/shared", None),
    ];
    for (id, root, outcome) in sessions {
      write_session(home.path(), id, root, outcome);
    }
    let registry = charliebot_packages::registry().expect("the registry");
    let config = registry.load_config(home.path()).expect("the config loads");
    let registry = Arc::new(registry);
    let store =
      Store::new(config, registry.metadata_slots(), store_hooks(Arc::clone(&registry))).expect("the store opens");

    let pairs = root_states(&store).expect("the root states");
    let roots = closed_roots(pairs.iter().map(|(root, state)| (root.as_str(), state.as_str())));

    assert_eq!(roots.expect("the closed roots"), ["/roots/archived", "/roots/finished"]);
  }
}
