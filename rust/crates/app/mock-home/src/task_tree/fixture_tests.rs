//! The serve fixture's backend, checked against the release trial's config. `trial.sh` writes that config, so the test
//! reads the pools from its heredoc, the same text a trial's server loads.

use super::*;
use crate::manifest::Manifest;

/// The `(id, label)` pairs of the pools in the release trial's config, read from the `backends.pools` section of the
/// heredoc that `trial.sh` writes. A row whose backend id names one of these shows that pool's label, not its id.
fn trial_pool_labels() -> Vec<(&'static str, &'static str)> {
  const TRIAL_SCRIPT: &str = include_str!("../../../../../../scripts/release/trial.sh");
  let mut pools: Vec<(&'static str, &'static str)> = Vec::new();
  let mut in_pools = false;
  for line in TRIAL_SCRIPT.lines() {
    if line == "  pools:" {
      in_pools = true;
    } else if line == "  calls:" {
      break;
    } else if in_pools {
      if let Some(id) = line.strip_prefix("    - id: ") {
        pools.push((id, ""));
      } else if let (Some(label), Some(pool)) =
        (line.strip_prefix("      label: "), pools.last_mut())
      {
        pool.1 = label;
      }
    }
  }
  pools
}

/// The serve fixture's row names a backend that the release trial's config declares as a labelled pool, so its
/// sidebar row paints that label in full. A backend id the trial config lacks would paint its raw id.
#[test]
fn the_serve_fixture_backend_resolves_to_a_trial_pool_label() {
  let (_, _, sizes) = session::planned_home(super::tests::SCALED_SESSIONS, 1, Language::Mixed);
  let plan = HomePlan::new(&sizes, 1, Language::Mixed, Shape::ServeTaskTree).expect("the plan");
  let fixture = plan.serve_fixture.expect("the serve plan holds its fixture row");
  let backend = plan.sessions[fixture.row].backend;
  let label =
    trial_pool_labels().into_iter().find(|(id, _)| *id == backend).map(|(_, label)| label);
  assert!(
    label.is_some_and(|label| !label.is_empty()),
    "the trial config declares no labelled pool `{backend}`"
  );
}

/// Each task-tree shape refuses counts below its minimum and names both the shape and the minimum. The minimum itself
/// is accepted, and a shape without a minimum accepts any count.
#[test]
fn the_task_tree_shapes_refuse_counts_below_their_minimum() {
  for (shape, name, minimum) in
    [(Shape::TaskTree, "task-tree", 12), (Shape::ServeTaskTree, "serve-task-tree", 43)]
  {
    let refusal =
      check_session_count(shape, minimum - 1).expect_err("a count below the minimum is refused");
    let message = format!("{refusal:#}");
    assert!(message.contains(name), "the {shape:?} refusal names {name}: {message}");
    assert!(
      message.contains(&minimum.to_string()),
      "the {shape:?} refusal states {minimum}: {message}"
    );
    check_session_count(shape, minimum).expect("the minimum is supported");
  }
  check_session_count(Shape::Default, 1).expect("the default shape has no minimum");
}

/// A plan whose parent slots no manager fills is refused. At 12 sessions seed 38 has no manager that can be a parent,
/// so its children have no parent to draw, and the plan is refused rather than indexing an empty parent list.
#[test]
fn a_plan_with_no_eligible_parent_is_refused() {
  let (_, _, sizes) = session::planned_home(12, 38, Language::Mixed);
  assert!(
    HomePlan::new(&sizes, 38, Language::Mixed, Shape::TaskTree).is_err(),
    "seed 38 has no parent"
  );
}

/// A version 18 serve home counts its fixture session in `session_count`, so the count equals the session directories
/// the home holds. `reset` then replans the 43 planned sessions from that count, without the fixture. Seed 6 holds the
/// fixture row at 43 sessions. Generating those sessions takes seconds, over the unit-test gate, so the test is
/// ignored and runs with `--run-ignored only`.
///
/// The fixture is the one manifest session past the plan. `reset` restores its file times and refuses its event log
/// when a server has grown it.
#[test]
#[ignore = "integration"]
fn the_version_18_home_counts_its_fixture_session_and_resets() {
  use std::io::Write;
  use std::time::{Duration, SystemTime};

  let dir = tempfile::tempdir().expect("a temporary directory");
  let home = dir.path().join("home");
  crate::generate::generate(&home, 43, 6, Shape::ServeTaskTree, Language::Mixed, DataVersion::V18)
    .expect("the version 18 home");
  let manifest = Manifest::read(&home).expect("the manifest");
  assert_eq!(manifest.session_count, 44, "the 43 planned sessions and the fixture");
  assert_eq!(manifest.sessions.len(), 44, "the manifest lists the fixture");
  assert_eq!(
    crate::check::session_dir_paths(&home).expect("the home count").len(),
    manifest.session_count
  );
  reset(&home, false).expect("the version 18 home resets");

  let fixture = manifest.sessions.last().expect("the manifest lists the fixture last");
  let fixture_dir = home.join(&fixture.id);
  let files = [layout::chat_events_path(&fixture_dir), layout::metadata_path(&fixture_dir)];
  let moved = SystemTime::UNIX_EPOCH + Duration::from_secs(86_400);
  for path in &files {
    File::options()
      .write(true)
      .open(path)
      .and_then(|file| file.set_modified(moved))
      .expect("the fixture's file time");
  }
  reset(&home, false).expect("the reset restores the fixture's file times");
  let moment = crate::session::system_time(crate::bubble_and_pending::fixture_moment());
  for path in &files {
    let modified =
      fs::metadata(path).expect("the fixture file").modified().expect("its modified time");
    assert_eq!(modified, moment, "{} carries the fixture's moment after reset", path.display());
  }

  let mut log = File::options().append(true).open(&files[0]).expect("the fixture's log");
  log.write_all(b"\n").expect("a server's write to the fixture's log");
  assert!(
    reset(&home, false).is_err(),
    "a fixture log longer than its generated size fails the reset"
  );
  reset(&home, true).expect("growth is accepted when the reset allows it");
}
