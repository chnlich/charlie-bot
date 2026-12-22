//! The `closed-task-roots` verb: prints each local root whose task sessions are all closed, one per line, sorted.
//! The remote runner's sweep (`dev/remote-run/sweep.sh`) reads it to find the build trees whose task has ended. The
//! task state is the store's own `task_state` fold, read through a store that the verb opens from the registry and the
//! config, so no copy of the closure exists elsewhere.
//!
//! A root counts as closed only when every session that ran in it is closed. A root that an open session still works
//! in stays open, so the sweep never removes a tree that a live task uses.
//!
//! The verb reads what the answer needs and no more. It does not call the store's session listing, which reads the
//! metadata of every session and folds the whole task tree for its derived archive; neither changes which roots are
//! closed. Each session is read in three steps: its metadata makes it a session the store lists, and an unlisted
//! session is skipped whole, as the listing skips it; its run records name its roots; its task state is folded only
//! while one of its roots is not yet known to be open, because an open root stays open whatever its other sessions are.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::Arc;

use charliebot_cli_common::args as cli_args;
use charliebot_cli_common::exit::{CliExit, charliebot_home_or_exit};
use charliebot_core::config;
use charliebot_store::Store;
use clap::Parser;

/// The task state of a session that has not closed. The store's fold reports it for every session without a close.
const OPEN_STATE: &str = "open";

#[derive(Parser)]
#[command(
  name = "closed-task-roots",
  about = "List the local roots whose task sessions are all closed"
)]
struct ClosedTaskRootsCli {}

/// Parse the arguments and print the closed roots. Parser errors print and exit on their own: help exits 0, a usage
/// error exits 2. The store opens from the registry and the config alone, so the verb needs no backend host.
pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  let _: ClosedTaskRootsCli = cli_args::parse("charliebot closed-task-roots", args);
  let home = charliebot_home_or_exit()?;
  let sessions = config::sessions_dir_in(&home);
  if !sessions_dir_exists(&sessions)? {
    return Ok(());
  }
  let registry =
    charliebot_wiring::hooks().map_err(|error| CliExit::error(format!("{error:#}")))?;
  let config = registry.load_config(&home).map_err(|error| CliExit::error(format!("{error:#}")))?;
  let registry = Arc::new(registry);
  let store = Store::new(config, registry.metadata_slots(), registry.store_hooks())
    .map_err(|error| CliExit::error(format!("{error:#}")))?;
  for root in
    closed_roots(&store, &sessions).map_err(|error| CliExit::error(format!("{error:#}")))?
  {
    println!("{root}");
  }
  Ok(())
}

/// Whether the sessions directory exists. A home without one has no session, so no root is closed; any other failure
/// to look at the directory stops the verb.
fn sessions_dir_exists(sessions: &Path) -> Result<bool, CliExit> {
  match fs::metadata(sessions) {
    Ok(_) => Ok(true),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
    Err(error) => Err(CliExit::error(format!("cannot look at {}: {error}", sessions.display()))),
  }
}

/// The roots whose every session is closed, sorted. A session without runs in a root contributes nothing, so a session
/// that never worked in a root cannot close it.
fn closed_roots(store: &Store, sessions: &Path) -> anyhow::Result<Vec<String>> {
  let mut fold = RootFold::default();
  for entry in fs::read_dir(sessions)? {
    let entry = entry?;
    if !entry.file_type()?.is_dir() {
      continue;
    }
    let session_id = entry.file_name().to_string_lossy().into_owned();
    if !session_is_listed(store, &session_id) {
      continue;
    }
    let roots: Vec<String> = store
      .list_run_records_sync(&session_id)?
      .into_iter()
      .filter_map(|run| run.worktree_path)
      .collect();
    if roots.is_empty() {
      continue;
    }
    let keys: Vec<String> = roots.iter().map(|root| root_key(root)).collect();
    if keys.iter().all(|key| fold.is_open(key)) {
      continue;
    }
    refuse_newlines(&roots)?;
    let open = store.task_state(&session_id)? == OPEN_STATE;
    fold.add(keys, open);
  }
  Ok(fold.closed())
}

/// Whether the store lists the session. The listing drops a session whose metadata is missing or does not load, so the
/// verb drops it too. A load failure is reported on stderr, where the listing logs it.
fn session_is_listed(store: &Store, session_id: &str) -> bool {
  match store.get_session_cached_or_read_sync(session_id) {
    Ok(metadata) => metadata.is_some(),
    Err(error) => {
      eprintln!(
        "charliebot closed-task-roots: session {session_id} drops out of the listing: {error}"
      );
      false
    }
  }
}

/// The root as the runner records it: its canonical spelling, or the recorded spelling when it no longer exists. The
/// runner's gone rule covers a tree whose root no longer exists.
fn root_key(root: &str) -> String {
  fs::canonicalize(root)
    .map(|path| path.to_string_lossy().into_owned())
    .unwrap_or_else(|_| root.to_string())
}

/// A newline in a root stops the verb, because the runner reads one root per line.
fn refuse_newlines(roots: &[String]) -> anyhow::Result<()> {
  match roots.iter().find(|root| root.contains('\n')) {
    Some(root) => {
      anyhow::bail!("a run's worktree path has a newline and cannot be listed: {root:?}")
    }
    None => Ok(()),
  }
}

/// The roots of the sessions folded so far: every root, and the roots that an open session ran in.
#[derive(Default)]
struct RootFold {
  roots: BTreeSet<String>,
  open: BTreeSet<String>,
}

impl RootFold {
  fn is_open(&self, root: &str) -> bool {
    self.open.contains(root)
  }

  /// Fold one session that ran in `roots`, open or closed.
  fn add(&mut self, roots: Vec<String>, open: bool) {
    if open {
      self.open.extend(roots.iter().cloned());
    }
    self.roots.extend(roots);
  }

  /// The roots that no open session ran in, sorted.
  fn closed(&self) -> Vec<String> {
    self.roots.difference(&self.open).cloned().collect()
  }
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
    let mut fold = RootFold::default();
    for (root, state) in pairs {
      fold.add(vec![root.to_string()], state == OPEN_STATE);
    }

    assert_eq!(fold.closed(), ["/roots/archived", "/roots/finished"]);
  }

  #[test]
  fn a_newline_in_a_root_stops_the_listing() {
    let error =
      refuse_newlines(&["/roots/one\n/roots/two".to_string()]).expect_err("a newline is refused");

    assert!(error.to_string().contains("newline"), "{error}");
  }

  /// Writes one session under `home` whose only run worked in `root`, closed with `outcome` when it has one.
  fn write_session(home: &Path, id: &str, root: &str, outcome: Option<&str>) {
    let session_dir = config::sessions_dir_in(home).join(id);
    let run_dir = layout::runs_dir(&session_dir).join(format!("run-{id}"));
    fs::create_dir_all(&run_dir).expect("the run directory");
    let metadata = json!({"id": id, "name": id, "profile": "worker", "schema_version": 2});
    fs::write(layout::metadata_path(&session_dir), metadata.to_string())
      .expect("the session metadata");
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

  /// Opens the store over the sessions under `home`, the way the verb opens it.
  fn open_store(home: &Path) -> Store {
    let registry = charliebot_wiring::hooks().expect("the registry");
    let config = registry.load_config(home).expect("the config loads");
    let registry = Arc::new(registry);
    Store::new(config, registry.metadata_slots(), registry.store_hooks()).expect("the store opens")
  }

  /// The verb lists a root only when every session that ran in it is closed, whatever order the sessions are read in.
  /// The sessions are real store records, so the task state is the store's own fold.
  #[test]
  fn the_store_lists_a_root_only_when_every_session_that_ran_in_it_closed() {
    let home = tempfile::tempdir().expect("a temp home");
    fs::write(home.path().join("config.yaml"), "server:\n  enable_local_work_guard: false\n")
      .expect("the config");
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
    // A session whose metadata does not load is outside the listing, so its open run keeps no root open.
    let broken = "00000000-0000-4000-8000-000000000006";
    write_session(home.path(), broken, "/roots/broken-metadata", None);
    let broken_dir = config::sessions_dir_in(home.path()).join(broken);
    fs::write(layout::metadata_path(&broken_dir), "{").expect("the broken metadata");
    let store = open_store(home.path());

    let roots =
      closed_roots(&store, &config::sessions_dir_in(home.path())).expect("the closed roots");

    assert_eq!(roots, ["/roots/archived", "/roots/finished"]);
  }

  /// A session outside the listing is skipped before its run records are read, as the listing skips it, so unreadable
  /// run metadata in it does not stop the verb.
  #[test]
  fn an_unlisted_session_with_unreadable_run_metadata_does_not_stop_the_listing() {
    let home = tempfile::tempdir().expect("a temp home");
    fs::write(home.path().join("config.yaml"), "server:\n  enable_local_work_guard: false\n")
      .expect("the config");
    write_session(
      home.path(),
      "00000000-0000-4000-8000-000000000001",
      "/roots/finished",
      Some("completed"),
    );
    let unlisted = "00000000-0000-4000-8000-000000000002";
    write_session(home.path(), unlisted, "/roots/unlisted", None);
    let unlisted_dir = config::sessions_dir_in(home.path()).join(unlisted);
    fs::write(layout::metadata_path(&unlisted_dir), "{").expect("the broken metadata");
    let run_path =
      layout::runs_dir(&unlisted_dir).join(format!("run-{unlisted}")).join(RUN_METADATA_NAME);
    fs::write(run_path, "{").expect("the broken run metadata");
    let store = open_store(home.path());

    let roots =
      closed_roots(&store, &config::sessions_dir_in(home.path())).expect("the closed roots");

    assert_eq!(roots, ["/roots/finished"]);
  }
}
