//! The release entry point (scripts/release.sh), for real, against a stub gh and a sandboxed user manager.
//!
//! Every parametrized case is its own test. Each
//! test builds a throwaway git repository, release root and log root in a sandbox, so nothing touches
//! ~/tools/charliebot-releases or the live home.

mod boundary_refused;
#[path = "../common/release_lock.rs"]
mod release_lock;
#[path = "../common/world.rs"]
mod shared_world;
mod shipped_prompts;
#[path = "../common/star.rs"]
mod star;
mod world;
use shared_world::git;

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, File, FileTimes, OpenOptions, Permissions};
use std::io::{ErrorKind, Read, Write};
use std::net::TcpListener;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use charliebot_core::inherited_listener::USE_INHERITED_LISTENER_ENV;
use charliebot_core::proc_identity::parse_stat_fields;
use charliebot_shell_harness::{self as harness, Env, Run, Sandbox, TempRoot};
use release_lock::LockHolder;
use serde_json::{Deserializer, Map, Value, json};
use tempfile::Builder;
use world::{
  SLUG, World, check_runs_json, required_check_names, synthetic_check, synthetic_check_in_suite,
  workflow_runs_json,
};

// ---- preflight refusals: exit 2 and nothing written ----------------------------------------------------------------

#[test]
#[ignore = "integration"]
fn test_preflight_refuses_an_argument_that_is_not_a_full_sha() {
  let world = World::new();

  let run = world.release("main");

  world.assert_refused_and_wrote_nothing(&run);
  assert!(run.stderr.contains("40-character"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_preflight_refuses_when_the_user_manager_does_not_answer_and_names_the_bus_address() {
  let world = World::new();
  world.sandbox.stub(
    "systemctl",
    "printf '%s\\t%s\\n' \"$DBUS_SESSION_BUS_ADDRESS\" \"$*\" >> \"$UNIT_CALLS\"; exit 1\n",
  );

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run
      .stderr
      .contains(&format!("DBUS_SESSION_BUS_ADDRESS=unix:path={}/bus", world.runtime.display())),
    "{}",
    run.describe()
  );
  assert_eq!(
    recorded_calls(&world.sandbox.root().join("unit-calls.log")),
    format!("unix:path={}/bus\t--user show-environment\n", world.runtime.display()),
    "{}",
    run.describe()
  );
  assert!(!world.releases.join(&world.on_main).exists(), "{}", run.describe());
  assert!(!world.logs.exists(), "the refusal wrote {}", world.logs.display());
  assert!(
    !world.sandbox.root().join("user-units/charliebot-agents.slice").exists(),
    "the preflight installed a unit"
  );
}

#[test]
#[ignore = "integration"]
fn test_preflight_refuses_a_commit_that_is_not_on_origin_main() {
  let world = World::new();

  let run = world.release(&world.off_main);

  world.assert_refused_and_wrote_nothing(&run);
  assert!(run.stderr.contains("is not on origin/main"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_preflight_names_both_shas_when_the_checkout_is_diverged_from_origin_main() {
  let world = World::new();
  git(&world.env, &world.repo, &["reset", "--hard", "-q", &world.off_main]);

  let run = world.release(&world.off_main);

  world.assert_refused_and_wrote_nothing(&run);
  assert!(run.stderr.contains("is not origin/main"), "{}", run.describe());
  assert!(run.stderr.contains(&world.off_main), "{}", run.describe());
  assert!(run.stderr.contains(&world.on_main), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_preflight_refuses_when_the_checkout_is_behind_origin_main() {
  let world = World::new();
  // A newer commit that origin/main names while the checkout stays on the older one.
  git(&world.env, &world.repo, &["commit", "-q", "--allow-empty", "-m", "a newer main"]);
  let newer = git(&world.env, &world.repo, &["rev-parse", "HEAD"]);
  git(&world.env, &world.repo, &["reset", "--hard", "-q", &world.on_main]);
  world.push_origin_main(&newer);
  git(&world.env, &world.repo, &["update-ref", "refs/remotes/origin/main", &world.on_main]);
  assert_eq!(
    git(&world.env, &world.repo, &["rev-parse", "refs/remotes/origin/main"]),
    world.on_main,
    "the fixture's tracking ref stays stale before the release fetch"
  );

  let run = world.release(&world.on_main);

  world.assert_refused_and_wrote_nothing(&run);
  assert_eq!(
    git(&world.env, &world.repo, &["rev-parse", "refs/remotes/origin/main"]),
    newer,
    "the release fetched the advanced bare origin"
  );
  assert!(run.stderr.contains("is not origin/main"), "{}", run.describe());
  assert!(run.stderr.contains(&world.on_main), "{}", run.describe());
  assert!(run.stderr.contains(&newer), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_preflight_passes_when_origin_matches_the_checkout() {
  let world = World::new();

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(world.releases.join(&world.on_main).is_dir(), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_preflight_refuses_when_the_origin_fetch_fails() {
  let world = World::new();
  let missing = world.sandbox.root().join("missing-origin.git");
  git(&world.env, &world.repo, &["remote", "set-url", "origin", &missing.display().to_string()]);

  let run = world.release(&world.on_main);

  world.assert_refused_and_wrote_nothing(&run);
  assert!(run.stderr.contains("git fetch origin failed"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_preflight_refuses_when_origin_remote_is_absent() {
  let world = World::new();
  git(&world.env, &world.repo, &["remote", "remove", "origin"]);
  git(&world.env, &world.repo, &["update-ref", "refs/remotes/origin/main", &world.on_main]);
  assert_eq!(
    git(&world.env, &world.repo, &["rev-parse", "refs/remotes/origin/main"]),
    world.on_main,
    "the stale tracking ref still matches HEAD"
  );

  let run = world.release(&world.on_main);

  world.assert_refused_and_wrote_nothing(&run);
  assert!(run.stderr.contains("origin remote is not configured"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_preflight_refuses_a_commit_whose_release_exists() {
  let world = World::new();
  world.version_dir(&world.on_main, 1_700_000_000);

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("already exists"), "{}", run.describe());
  assert!(world.releases.join(&world.on_main).join("charliebot-server").is_file());
  assert!(!world.logs.exists(), "the refusal wrote {}", world.logs.display());
}

#[test]
#[ignore = "integration"]
fn test_a_failed_repository_read_refuses_with_the_error_of_gh() {
  let world = World::new();
  fs::write(world.bin().join("gh_behavior/repo_error"), "HTTP 401: Bad credentials\n")
    .expect("the repository read error");

  let run = world.release(&world.on_main);

  world.assert_refused_and_wrote_nothing(&run);
  // scripts/release-follow.sh retries on this prefix.
  assert!(run.stderr.contains("preflight refused: gh failed while reading"), "{}", run.describe());
  assert!(run.stderr.contains("HTTP 401"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_preflight_refuses_a_commit_without_a_green_release_build_run_job_failed() {
  preflight_refuses_a_commit_without_a_green_release_build_run("release-build-failed");
}

#[test]
#[ignore = "integration"]
fn test_preflight_refuses_a_commit_without_a_green_release_build_run_run_failed() {
  preflight_refuses_a_commit_without_a_green_release_build_run("run-failed");
}

/// The preflight refuses a commit whose completed ci.yml push run cannot provide the artifact: a run whose
/// release-build job failed keeps the gate's original refusal, and a run that concluded failure refuses naming the
/// conclusion. A commit with no run yet is not refused — the gate waits for it.
fn preflight_refuses_a_commit_without_a_green_release_build_run(case: &str) {
  let world = World::new();
  let mut behavior = world.gh_defaults();
  let expected = match case {
    "release-build-failed" => {
      behavior.jobs.insert(
        "7".to_string(),
        json!([{"name": "release-build", "conclusion": "failure"}]).to_string(),
      );
      "CI has no successful push or manual run of release-build"
    }
    "run-failed" => {
      behavior.runs = json!([{
        "databaseId": 7,
        "event": "push",
        "headSha": world.on_main,
        "status": "completed",
        "conclusion": "failure",
      }])
      .to_string();
      "concluded failure"
    }
    other => panic!("no case named {other}"),
  };
  world.write_gh(&behavior);

  let run = world.release(&world.on_main);

  world.assert_refused_and_wrote_nothing(&run);
  assert!(run.stderr.contains(expected), "{}", run.describe());
}

/// The stub gh refuses a display name, as it would for a name that two workflows share, so this release passes only
/// when the lookup names the workflow by its file, ci.yml.
#[test]
#[ignore = "integration"]
fn test_a_release_finds_the_ci_run_by_its_workflow_file_when_the_display_name_is_shared() {
  let world = World::new();

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(world.releases.join(&world.on_main).is_dir(), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_preflight_stops_with_gh_error_when_gh_fails_reading_the_ci_runs() {
  let world = World::new();
  let gh_error =
    "HTTP 502: Bad Gateway (https://api.github.com/repos/example/charlie-bot/actions/runs)";
  let mut behavior = world.gh_defaults();
  behavior.runs_error = Some(gh_error.to_string());
  world.write_gh(&behavior);

  let run = world.release(&world.on_main);

  world.assert_refused_and_wrote_nothing(&run);
  assert!(run.stderr.contains(gh_error), "{}", run.describe());
  assert!(
    !run.stderr.contains("CI has no successful push or manual run of release-build"),
    "{}",
    run.describe()
  );
}

// ---- the CI run: an absent or incomplete push run is waited for, a completed non-success one refuses naming its
// conclusion, a cancelled run is superseded, and an already-green run does not wait -------------------------------

/// The run-list call count the stub gh recorded.
fn run_list_calls(world: &World) -> u32 {
  fs::read_to_string(world.bin().join("gh_behavior/run_list_calls"))
    .expect("the run-list call count reads")
    .trim()
    .parse()
    .expect("a count")
}

/// No ci.yml push run of the commit exists yet — the push event lands before its runs do — so the gate waits, and
/// the release proceeds once the run appears and completes green.
#[test]
#[ignore = "integration"]
fn test_a_missing_ci_run_is_waited_for_and_the_release_passes_when_it_completes() {
  let world = World::new();
  let mut behavior = world.gh_defaults();
  let green = behavior.runs.clone();
  behavior.run_lists = vec![json!([]).to_string(), green];
  world.write_gh(&behavior);

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(world.releases.join(&world.on_main).is_dir(), "{}", run.describe());
  assert!(run_list_calls(&world) >= 2, "the gate read the run list again");
}

/// A ci.yml push run still in progress is waited for; the release proceeds once it completes green.
#[test]
#[ignore = "integration"]
fn test_an_incomplete_ci_run_is_waited_for_and_the_release_passes_when_it_completes() {
  let world = World::new();
  let mut behavior = world.gh_defaults();
  let running = json!([{
    "databaseId": 7,
    "event": "push",
    "headSha": world.on_main,
    "status": "in_progress",
    "conclusion": null,
  }])
  .to_string();
  let green = behavior.runs.clone();
  behavior.run_lists = vec![running, green];
  world.write_gh(&behavior);

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(world.releases.join(&world.on_main).is_dir(), "{}", run.describe());
  assert!(run_list_calls(&world) >= 2, "the gate read the run list again");
}

/// The gate does not wait when the commit's ci.yml push run already completed green: one run-list read settles it.
#[test]
#[ignore = "integration"]
fn test_a_completed_green_ci_run_does_not_wait() {
  let world = World::new();

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(world.releases.join(&world.on_main).is_dir(), "{}", run.describe());
  assert_eq!(run_list_calls(&world), 1, "the gate read the run list once");
}

/// A ci.yml push run that concludes cancelled is superseded, the same rule the rows gate applies to a cancelled
/// workflow run: the gate judges the newest run that is not cancelled, and the release resolves the older completed
/// run's artifact.
#[test]
#[ignore = "integration"]
fn test_a_cancelled_newest_ci_run_is_superseded_and_the_older_run_resolves() {
  let world = World::new();
  let mut behavior = world.gh_defaults();
  behavior.runs = json!([
    {
      "databaseId": 9,
      "event": "push",
      "headSha": world.on_main,
      "status": "completed",
      "conclusion": "cancelled",
    },
    {
      "databaseId": 7,
      "event": "push",
      "headSha": world.on_main,
      "status": "completed",
      "conclusion": "success",
    },
  ])
  .to_string();
  world.write_gh(&behavior);

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(world.releases.join(&world.on_main).is_dir(), "{}", run.describe());
}

/// Every ci.yml push run of the commit cancelled: no artifact is coming, and the refusal names the conclusion.
#[test]
#[ignore = "integration"]
fn test_all_cancelled_ci_runs_refuse_naming_the_conclusion() {
  let world = World::new();
  let mut behavior = world.gh_defaults();
  behavior.runs = json!([
    {
      "databaseId": 9,
      "event": "push",
      "headSha": world.on_main,
      "status": "completed",
      "conclusion": "cancelled",
    },
    {
      "databaseId": 8,
      "event": "push",
      "headSha": world.on_main,
      "status": "completed",
      "conclusion": "cancelled",
    },
  ])
  .to_string();
  world.write_gh(&behavior);

  let run = world.release(&world.on_main);

  world.assert_refused_and_wrote_nothing(&run);
  assert!(run.stderr.contains("concluded cancelled"), "{}", run.describe());
}

/// One ci.yml run of `sha` as `run list` reports it; a run with no conclusion is in progress.
fn ci_run(sha: &str, id: i64, event: &str, conclusion: Option<&str>) -> Value {
  let status = if conclusion.is_some() { "completed" } else { "in_progress" };
  json!({
    "databaseId": id,
    "event": event,
    "headSha": sha,
    "status": status,
    "conclusion": conclusion,
  })
}

/// A later push cancels the commit's push run, and the manual run of the same commit holds the artifact. Only run 7
/// has a green release-build job, so a passing release resolved it.
#[test]
#[ignore = "integration"]
fn test_a_successful_manual_run_releases_a_commit_whose_push_run_was_cancelled() {
  let world = World::new();
  let mut behavior = world.gh_defaults();
  behavior.runs = json!([
    ci_run(&world.on_main, 9, "push", Some("cancelled")),
    ci_run(&world.on_main, 7, "workflow_dispatch", Some("success")),
  ])
  .to_string();
  world.write_gh(&behavior);

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 0, "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_a_running_manual_run_is_waited_for_when_the_push_run_was_cancelled() {
  let world = World::new();
  let mut behavior = world.gh_defaults();
  let cancelled = ci_run(&world.on_main, 9, "push", Some("cancelled"));
  behavior.run_lists = vec![
    json!([ci_run(&world.on_main, 7, "workflow_dispatch", None), cancelled.clone()]).to_string(),
    json!([ci_run(&world.on_main, 7, "workflow_dispatch", Some("success")), cancelled]).to_string(),
  ];
  world.write_gh(&behavior);

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run_list_calls(&world) >= 2, "the gate read the run list again");
}

/// A failed manual run that is the newest run not cancelled refuses, although an older push run succeeded.
#[test]
#[ignore = "integration"]
fn test_a_failed_newest_manual_run_refuses_naming_it() {
  let world = World::new();
  let mut behavior = world.gh_defaults();
  behavior.runs = json!([
    ci_run(&world.on_main, 11, "workflow_dispatch", Some("failure")),
    ci_run(&world.on_main, 7, "push", Some("success")),
  ])
  .to_string();
  world.write_gh(&behavior);

  let run = world.release(&world.on_main);

  world.assert_refused_and_wrote_nothing(&run);
  assert!(run.stderr.contains("ci.yml run 11 "), "{}", run.describe());
}

/// A pull_request run stays outside the gate: run 7 has a green release-build job, and the release still refuses on
/// the cancelled push run.
#[test]
#[ignore = "integration"]
fn test_a_successful_pull_request_run_does_not_release() {
  let world = World::new();
  let mut behavior = world.gh_defaults();
  behavior.runs = json!([
    ci_run(&world.on_main, 9, "push", Some("cancelled")),
    ci_run(&world.on_main, 7, "pull_request", Some("success")),
  ])
  .to_string();
  world.write_gh(&behavior);

  let run = world.release(&world.on_main);

  world.assert_refused_and_wrote_nothing(&run);
  assert!(run.stderr.contains("ci.yml run 9 "), "{}", run.describe());
}

// ---- the required checks: every check green passes, a running one is waited for, a red, cancelled or missing one
// refuses and names its URL or the checks page, and a gh error stops the release -------------------------------------

/// The URL of a required check's run, as the check-run answer names it.
fn check_url(name: &str) -> String {
  format!("https://github.com/{SLUG}/actions/runs/{name}")
}

#[test]
#[ignore = "integration"]
fn test_required_checks_all_green_pass_the_gate() {
  let world = World::new();

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(world.releases.join(&world.on_main).is_dir(), "{}", run.describe());
}

/// A required check still running at the first read is read again until it concludes, and the release passes once every
/// required check succeeded.
#[test]
#[ignore = "integration"]
fn test_a_running_required_check_is_waited_for_and_passes_when_it_succeeds() {
  let world = World::new();
  let mut behavior = world.gh_defaults();
  let names = required_check_names();
  let running = names.iter().map(|name| {
    if name == "rust-test" {
      synthetic_check(name, "in_progress", None)
    } else {
      synthetic_check(name, "completed", Some("success"))
    }
  });
  behavior.check_runs = vec![
    check_runs_json(running.collect()),
    check_runs_json(
      names.iter().map(|name| synthetic_check(name, "completed", Some("success"))).collect(),
    ),
  ];
  world.write_gh(&behavior);

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(world.releases.join(&world.on_main).is_dir(), "{}", run.describe());
  let calls =
    fs::read_to_string(world.bin().join("gh_behavior/api_calls")).expect("the call count reads");
  assert!(
    calls.trim().parse::<u32>().expect("a count") >= 2,
    "the gate read the checks again: {calls}"
  );
}

/// A required check that was skipped passes the gate, as the landing verdict counts it: a job whose `if` leaves it out
/// on a push run reports skipped there, and its pull_request run carries the verdict.
#[test]
#[ignore = "integration"]
fn test_a_skipped_required_check_passes_the_gate() {
  let world = World::new();
  let mut behavior = world.gh_defaults();
  let checks = required_check_names()
    .iter()
    .map(|name| {
      let conclusion = if name == "frontend-test" { "skipped" } else { "success" };
      synthetic_check(name, "completed", Some(conclusion))
    })
    .collect();
  behavior.check_runs = vec![check_runs_json(checks)];
  world.write_gh(&behavior);

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(world.releases.join(&world.on_main).is_dir(), "{}", run.describe());
}

/// A required check that concluded red, or was cancelled, refuses the release before anything is written, and the
/// message names the check, its conclusion, and its run's URL.
#[test]
#[ignore = "integration"]
fn test_a_red_required_check_refuses_the_release_and_names_its_url() {
  preflight_refuses_a_required_check_that_did_not_succeed("failure");
}

#[test]
#[ignore = "integration"]
fn test_a_cancelled_required_check_refuses_the_release_and_names_its_url() {
  preflight_refuses_a_required_check_that_did_not_succeed("cancelled");
}

fn preflight_refuses_a_required_check_that_did_not_succeed(conclusion: &str) {
  let world = World::new();
  let mut behavior = world.gh_defaults();
  let names = required_check_names();
  let checks = names.iter().map(|name| {
    if name == "rust-lint" {
      synthetic_check(name, "completed", Some(conclusion))
    } else {
      synthetic_check(name, "completed", Some("success"))
    }
  });
  behavior.check_runs = vec![check_runs_json(checks.collect())];
  world.write_gh(&behavior);

  let run = world.release(&world.on_main);

  world.assert_refused_and_wrote_nothing(&run);
  let expected = format!(
    "required check rust-lint concluded {conclusion} on {}: {}",
    world.on_main,
    check_url("rust-lint")
  );
  assert!(run.stderr.contains(&expected), "{}", run.describe());
}

/// A pull request run that a merge cancelled is superseded: the release passes on the push run that concluded green, and
/// the closed event's skipped run beside it does not refuse the release either.
#[test]
#[ignore = "integration"]
fn test_a_superseded_pull_request_run_does_not_refuse_the_release() {
  let world = World::new();
  let mut behavior = world.gh_defaults();
  // Suite 1 is the pull request run that the merge cancelled, suite 2 the push run, suite 3 the closed event's run.
  let mut checks: Vec<Value> = required_check_names()
    .iter()
    .map(|name| synthetic_check_in_suite(name, "success", 2))
    .collect();
  checks.push(synthetic_check_in_suite("rust-lint", "cancelled", 1));
  checks.push(synthetic_check_in_suite("rust-lint", "skipped", 3));
  behavior.check_runs = vec![check_runs_json(checks)];
  behavior.workflow_runs = workflow_runs_json(&[
    (1, "pull_request", "completed", Some("cancelled")),
    (2, "push", "completed", Some("success")),
    (3, "pull_request", "completed", Some("success")),
  ]);
  world.write_gh(&behavior);

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(world.releases.join(&world.on_main).is_dir(), "{}", run.describe());
}

/// A cancelled check row of a pull request run that completed is still superseded: the release passes on the push
/// run's green rows, and the cancelled row neither goes red nor counts as a pass.
#[test]
#[ignore = "integration"]
fn test_a_cancelled_row_of_a_completed_pull_request_run_does_not_refuse_the_release() {
  let world = World::new();
  let mut behavior = world.gh_defaults();
  // Suite 1 is a pull request run that concluded failure while its rust-lint job was cancelled; suite 2 is the push
  // run whose green rows carry the release.
  let mut checks: Vec<Value> = required_check_names()
    .iter()
    .map(|name| synthetic_check_in_suite(name, "success", 2))
    .collect();
  checks.push(synthetic_check_in_suite("rust-lint", "cancelled", 1));
  behavior.check_runs = vec![check_runs_json(checks)];
  behavior.workflow_runs = workflow_runs_json(&[
    (1, "pull_request", "completed", Some("failure")),
    (2, "push", "completed", Some("success")),
  ]);
  world.write_gh(&behavior);

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(world.releases.join(&world.on_main).is_dir(), "{}", run.describe());
}

/// A cancelled check row of a push run that completed is not superseded: the release refuses it, and a skipped run of
/// the closed event beside it does not change that.
#[test]
#[ignore = "integration"]
fn test_a_cancelled_row_of_a_completed_push_run_refuses_the_release_beside_a_skipped_closed_run() {
  let world = World::new();
  let mut behavior = world.gh_defaults();
  let mut checks: Vec<Value> = required_check_names()
    .iter()
    .map(|name| synthetic_check_in_suite(name, "success", 2))
    .collect();
  checks.push(synthetic_check_in_suite("rust-lint", "cancelled", 2));
  checks.push(synthetic_check_in_suite("rust-lint", "skipped", 3));
  behavior.check_runs = vec![check_runs_json(checks)];
  behavior.workflow_runs = workflow_runs_json(&[
    (2, "push", "completed", Some("failure")),
    (3, "pull_request", "completed", Some("success")),
  ]);
  world.write_gh(&behavior);

  let run = world.release(&world.on_main);

  world.assert_refused_and_wrote_nothing(&run);
  let expected = format!(
    "required check rust-lint concluded cancelled on {}: {}",
    world.on_main,
    check_url("rust-lint")
  );
  assert!(run.stderr.contains(&expected), "{}", run.describe());
}

/// The rows of a workflow run that concluded cancelled are superseded noise whatever each row concluded and whatever
/// the run's event: a failure row of rust-integration inside the cancelled pull_request run is neither red nor a pass,
/// so with no other evidence of the check the release refuses on the missing verdict, not the red one.
#[test]
#[ignore = "integration"]
fn test_a_failure_row_of_a_cancelled_pull_request_run_leaves_the_check_missing() {
  let world = World::new();
  let mut behavior = world.gh_defaults();
  // Suite 1 is the pull request run the merge cancelled; suite 2 is the push run that carries every other check.
  let mut checks: Vec<Value> = required_check_names()
    .iter()
    .filter(|name| name.as_str() != "rust-integration")
    .map(|name| synthetic_check_in_suite(name, "success", 2))
    .collect();
  checks.push(synthetic_check_in_suite("rust-integration", "failure", 1));
  behavior.check_runs = vec![check_runs_json(checks)];
  behavior.workflow_runs = workflow_runs_json(&[
    (1, "pull_request", "completed", Some("cancelled")),
    (2, "push", "completed", Some("success")),
  ]);
  world.write_gh(&behavior);

  let run = world.release(&world.on_main);

  world.assert_refused_and_wrote_nothing(&run);
  let expected = format!("required check rust-integration has no passing run on {}", world.on_main);
  let page = format!("https://github.com/{SLUG}/commit/{}/checks", world.on_main);
  assert!(run.stderr.contains(&expected), "{}", run.describe());
  assert!(run.stderr.contains(&page), "{}", run.describe());
  assert!(!run.stderr.contains("concluded failure"), "{}", run.describe());
}

/// The same noise rule holds on a push event: a failure row of rust-integration inside a cancelled push run is neither
/// red nor a pass, so the release refuses on the missing verdict.
#[test]
#[ignore = "integration"]
fn test_a_failure_row_of_a_cancelled_push_run_leaves_the_check_missing() {
  let world = World::new();
  let mut behavior = world.gh_defaults();
  let mut checks: Vec<Value> = required_check_names()
    .iter()
    .filter(|name| name.as_str() != "rust-integration")
    .map(|name| synthetic_check_in_suite(name, "success", 2))
    .collect();
  checks.push(synthetic_check_in_suite("rust-integration", "failure", 1));
  checks.push(synthetic_check_in_suite("rust-integration", "skipped", 3));
  behavior.check_runs = vec![check_runs_json(checks)];
  behavior.workflow_runs = workflow_runs_json(&[
    (1, "push", "completed", Some("cancelled")),
    (2, "push", "completed", Some("success")),
    (3, "workflow_dispatch", "completed", Some("success")),
  ]);
  world.write_gh(&behavior);

  let run = world.release(&world.on_main);

  world.assert_refused_and_wrote_nothing(&run);
  let expected = format!("required check rust-integration has no passing run on {}", world.on_main);
  assert!(run.stderr.contains(&expected), "{}", run.describe());
  assert!(!run.stderr.contains("concluded failure"), "{}", run.describe());
}

/// The cancelled-run rows beside a passing run of the same check in a completed run verdict green: the release
/// passes.
#[test]
#[ignore = "integration"]
fn test_a_passing_run_beside_a_cancelled_runs_failure_passes_the_gate() {
  let world = World::new();
  let mut behavior = world.gh_defaults();
  let mut checks: Vec<Value> = required_check_names()
    .iter()
    .map(|name| synthetic_check_in_suite(name, "success", 2))
    .collect();
  checks.push(synthetic_check_in_suite("rust-integration", "failure", 1));
  behavior.check_runs = vec![check_runs_json(checks)];
  behavior.workflow_runs = workflow_runs_json(&[
    (1, "pull_request", "completed", Some("cancelled")),
    (2, "push", "completed", Some("success")),
  ]);
  world.write_gh(&behavior);

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(world.releases.join(&world.on_main).is_dir(), "{}", run.describe());
}

/// A failure row inside a workflow run that completed keeps today's treatment: the release refuses it and names the
/// run's URL.
#[test]
#[ignore = "integration"]
fn test_a_failure_row_of_a_completed_run_refuses_the_release_and_names_its_url() {
  let world = World::new();
  let mut behavior = world.gh_defaults();
  let mut checks: Vec<Value> = required_check_names()
    .iter()
    .map(|name| {
      if name == "rust-integration" {
        synthetic_check_in_suite(name, "failure", 1)
      } else {
        synthetic_check_in_suite(name, "success", 2)
      }
    })
    .collect();
  checks.push(synthetic_check_in_suite("rust-integration", "success", 2));
  behavior.check_runs = vec![check_runs_json(checks)];
  behavior.workflow_runs = workflow_runs_json(&[
    (1, "push", "completed", Some("failure")),
    (2, "push", "completed", Some("success")),
  ]);
  world.write_gh(&behavior);

  let run = world.release(&world.on_main);

  world.assert_refused_and_wrote_nothing(&run);
  let expected = format!(
    "required check rust-integration concluded failure on {}: {}",
    world.on_main,
    check_url("rust-integration")
  );
  assert!(run.stderr.contains(&expected), "{}", run.describe());
}

/// A required check with no run on the commit refuses the release once every workflow run of the commit completed,
/// and the message names the check and the commit's checks page.
#[test]
#[ignore = "integration"]
fn test_a_required_check_with_no_run_refuses_and_names_the_checks_page() {
  let world = World::new();
  let mut behavior = world.gh_defaults();
  let checks = required_check_names()
    .iter()
    .filter(|name| name.as_str() != "rust-test")
    .map(|name| synthetic_check(name, "completed", Some("success")))
    .collect();
  behavior.check_runs = vec![check_runs_json(checks)];
  behavior.workflow_runs = workflow_runs_json(&[(1, "push", "completed", Some("success"))]);
  world.write_gh(&behavior);

  let run = world.release(&world.on_main);

  world.assert_refused_and_wrote_nothing(&run);
  let page = format!("https://github.com/{SLUG}/commit/{}/checks", world.on_main);
  assert!(
    run
      .stderr
      .contains(&format!("required check rust-test has no passing run on {}", world.on_main)),
    "{}",
    run.describe()
  );
  assert!(run.stderr.contains(&page), "{}", run.describe());
}

/// A required check whose rows have not appeared yet is pending, not missing, while a workflow run of the commit is
/// still open: the gate waits for the rows, and the release passes once they arrive green.
#[test]
#[ignore = "integration"]
fn test_absent_rows_are_pending_while_a_workflow_run_is_open() {
  let world = World::new();
  let mut behavior = world.gh_defaults();
  let names = required_check_names();
  let waiting: Vec<Value> = names
    .iter()
    .filter(|name| name.as_str() != "rust-test")
    .map(|name| synthetic_check(name, "completed", Some("success")))
    .collect();
  let arrived: Vec<Value> =
    names.iter().map(|name| synthetic_check(name, "completed", Some("success"))).collect();
  behavior.check_runs = vec![check_runs_json(waiting), check_runs_json(arrived)];
  behavior.workflow_runs =
    workflow_runs_json(&[(1, "push", "in_progress", None), (2, "push", "queued", None)]);
  world.write_gh(&behavior);

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(world.releases.join(&world.on_main).is_dir(), "{}", run.describe());
  let calls =
    fs::read_to_string(world.bin().join("gh_behavior/api_calls")).expect("the call count reads");
  assert!(
    calls.trim().parse::<u32>().expect("a count") >= 2,
    "the gate read the checks again: {calls}"
  );
}

/// Before the commit's first workflow run exists — the push event lands before its runs do — absent rows are pending
/// the same way, and the release passes once they arrive green.
#[test]
#[ignore = "integration"]
fn test_absent_rows_are_pending_before_the_first_workflow_run() {
  let world = World::new();
  let mut behavior = world.gh_defaults();
  let names = required_check_names();
  let waiting: Vec<Value> = names
    .iter()
    .filter(|name| name.as_str() != "rust-test")
    .map(|name| synthetic_check(name, "completed", Some("success")))
    .collect();
  let arrived: Vec<Value> =
    names.iter().map(|name| synthetic_check(name, "completed", Some("success"))).collect();
  behavior.check_runs = vec![check_runs_json(waiting), check_runs_json(arrived)];
  behavior.workflow_runs = workflow_runs_json(&[]);
  world.write_gh(&behavior);

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(world.releases.join(&world.on_main).is_dir(), "{}", run.describe());
  let calls =
    fs::read_to_string(world.bin().join("gh_behavior/api_calls")).expect("the call count reads");
  assert!(
    calls.trim().parse::<u32>().expect("a count") >= 2,
    "the gate read the checks again: {calls}"
  );
}

/// A red row refuses at once even while another check's rows have not appeared and a workflow run is still open: the
/// gate reads the checks once, and the all-green answer of a second poll never gets read.
#[test]
#[ignore = "integration"]
fn test_a_red_row_refuses_at_once_while_rows_are_pending() {
  let world = World::new();
  let mut behavior = world.gh_defaults();
  let names = required_check_names();
  let red: Vec<Value> = names
    .iter()
    .filter(|name| name.as_str() != "rust-test")
    .map(|name| {
      if name.as_str() == "rust-lint" {
        synthetic_check(name, "completed", Some("failure"))
      } else {
        synthetic_check(name, "completed", Some("success"))
      }
    })
    .collect();
  let arrived: Vec<Value> =
    names.iter().map(|name| synthetic_check(name, "completed", Some("success"))).collect();
  behavior.check_runs = vec![check_runs_json(red), check_runs_json(arrived)];
  behavior.workflow_runs = workflow_runs_json(&[(1, "push", "in_progress", None)]);
  world.write_gh(&behavior);

  let run = world.release(&world.on_main);

  world.assert_refused_and_wrote_nothing(&run);
  let expected = format!(
    "required check rust-lint concluded failure on {}: {}",
    world.on_main,
    check_url("rust-lint")
  );
  assert!(run.stderr.contains(&expected), "{}", run.describe());
  let calls =
    fs::read_to_string(world.bin().join("gh_behavior/api_calls")).expect("the call count reads");
  assert_eq!(calls.trim(), "1", "the gate refused on the first read: {calls}");
}

/// Every required check green passes the gate even while a workflow run of the commit is still open: the wait covers
/// only a check with no passing and no red row.
#[test]
#[ignore = "integration"]
fn test_passing_rows_pass_the_gate_while_a_workflow_run_is_open() {
  let world = World::new();
  let mut behavior = world.gh_defaults();
  behavior.workflow_runs = workflow_runs_json(&[(1, "push", "in_progress", None)]);
  world.write_gh(&behavior);

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(world.releases.join(&world.on_main).is_dir(), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_preflight_stops_with_gh_error_when_gh_fails_reading_the_check_runs() {
  let world = World::new();
  let gh_error =
    "HTTP 502: Bad Gateway (https://api.github.com/repos/example/charlie-bot/commits/check-runs)";
  let mut behavior = world.gh_defaults();
  behavior.check_runs_error = Some(gh_error.to_string());
  world.write_gh(&behavior);

  let run = world.release(&world.on_main);

  world.assert_refused_and_wrote_nothing(&run);
  assert!(run.stderr.contains(gh_error), "{}", run.describe());
  assert!(!run.stderr.contains("has no successful run"), "{}", run.describe());
}

/// A commit on main whose dev/required-checks.txt holds `content`, pushed to origin/main. Returns the commit sha; the
/// caller rewrites the stub gh's answers for it.
fn push_required_checks(world: &World, content: &str) -> String {
  fs::write(world.repo.join("dev/required-checks.txt"), content).expect("the required list writes");
  git(&world.env, &world.repo, &["add", "dev/required-checks.txt"]);
  git(&world.env, &world.repo, &["commit", "-q", "-m", "the required list changes"]);
  let sha = git(&world.env, &world.repo, &["rev-parse", "HEAD"]);
  world.push_origin_main(&sha);
  sha
}

/// The stub gh's ci.yml answer for `sha`: one completed green push run.
fn green_ci_run(sha: &str) -> String {
  json!([{
    "databaseId": 7,
    "event": "push",
    "headSha": sha,
    "status": "completed",
    "conclusion": "success",
  }])
  .to_string()
}

/// A `release-only` line still names a check the release requires: the gate emits its name, and a commit whose run of
/// it is missing is refused.
#[test]
#[ignore = "integration"]
fn test_a_release_only_line_names_a_check_the_release_requires() {
  let world = World::new();
  let sha = push_required_checks(&world, "frontend-test\nrust-test release-only\n");
  let mut behavior = world.gh_defaults();
  behavior.runs = green_ci_run(&sha);
  behavior.check_runs =
    vec![check_runs_json(vec![synthetic_check("frontend-test", "completed", Some("success"))])];
  world.write_gh(&behavior);

  let run = world.release(&sha);

  world.assert_refused_and_wrote_nothing(&run);
  assert!(!world.releases.join(&sha).exists(), "{}", run.describe());
  let expected = format!("required check rust-test has no passing run on {sha}");
  assert!(run.stderr.contains(&expected), "{}", run.describe());
  let page = format!("https://github.com/{SLUG}/commit/{sha}/checks");
  assert!(run.stderr.contains(&page), "{}", run.describe());
}

/// A bare `release-only` line names no check: the release refuses before anything is written, and the error names
/// the line.
#[test]
#[ignore = "integration"]
fn test_a_bare_release_only_line_refuses_the_release() {
  let world = World::new();
  let sha = push_required_checks(&world, "release-only\nfrontend-test\n");
  let mut behavior = world.gh_defaults();
  behavior.runs = green_ci_run(&sha);
  world.write_gh(&behavior);

  let run = world.release(&sha);

  world.assert_refused_and_wrote_nothing(&run);
  assert!(!world.releases.join(&sha).exists(), "{}", run.describe());
  assert!(run.stderr.contains("invalid line: release-only"), "{}", run.describe());
}

/// `release-only` as the first field marks nothing: the line is refused the same way.
#[test]
#[ignore = "integration"]
fn test_release_only_as_the_first_field_refuses_the_release() {
  let world = World::new();
  let sha = push_required_checks(&world, "release-only release-only\n");
  let mut behavior = world.gh_defaults();
  behavior.runs = green_ci_run(&sha);
  world.write_gh(&behavior);

  let run = world.release(&sha);

  world.assert_refused_and_wrote_nothing(&run);
  assert!(!world.releases.join(&sha).exists(), "{}", run.describe());
  assert!(run.stderr.contains("invalid line: release-only release-only"), "{}", run.describe());
}

/// A second field other than `release-only` is refused the same way.
#[test]
#[ignore = "integration"]
fn test_an_unknown_marker_field_refuses_the_release() {
  let world = World::new();
  let sha = push_required_checks(&world, "rust-test nightly\n");
  let mut behavior = world.gh_defaults();
  behavior.runs = green_ci_run(&sha);
  world.write_gh(&behavior);

  let run = world.release(&sha);

  world.assert_refused_and_wrote_nothing(&run);
  assert!(!world.releases.join(&sha).exists(), "{}", run.describe());
  assert!(run.stderr.contains("invalid line: rust-test nightly"), "{}", run.describe());
}

/// A third field is refused the same way.
#[test]
#[ignore = "integration"]
fn test_a_third_field_refuses_the_release() {
  let world = World::new();
  let sha = push_required_checks(&world, "rust-test release-only extra\n");
  let mut behavior = world.gh_defaults();
  behavior.runs = green_ci_run(&sha);
  world.write_gh(&behavior);

  let run = world.release(&sha);

  world.assert_refused_and_wrote_nothing(&run);
  assert!(!world.releases.join(&sha).exists(), "{}", run.describe());
  assert!(run.stderr.contains("invalid line: rust-test release-only extra"), "{}", run.describe());
}

// ---- the host release lock -----------------------------------------------------------------------------------------

#[test]
#[ignore = "integration"]
fn test_a_release_that_finds_the_host_lock_held_refuses_at_once_and_names_the_holder() {
  let world = World::new();
  let holder = LockHolder::start(
    &world.repo.join("scripts/release/lock.sh"),
    &world.env,
    "release.sh",
    &world.on_main,
  );
  let started = Instant::now();

  let run = world.release(&world.on_main);

  let elapsed = started.elapsed();
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(elapsed < Duration::from_secs(2), "the refusal took {elapsed:?}: {}", run.describe());
  assert!(run.stderr.contains("script=release.sh"), "{}", run.describe());
  assert!(run.stderr.contains(&format!("commit={}", world.on_main)), "{}", run.describe());
  assert!(run.stderr.contains(&format!("pid={}", holder.pid())), "{}", run.describe());
  assert!(run.stderr.contains("started="), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_a_holder_that_is_killed_leaves_the_lock_free_for_the_next_release() {
  let world = World::new();
  let mut holder = LockHolder::start(
    &world.repo.join("scripts/release/lock.sh"),
    &world.env,
    "release.sh",
    &world.on_main,
  );
  holder.kill();
  assert!(holder.record().exists(), "the killed holder left no stale record");

  let run = world.release(&world.on_main);

  // The stale record does not block: the release runs every stage and installs.
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(world.releases.join(&world.on_main).join("release.log").exists(), "{}", run.describe());
}
// ---- a failed stage: exit 1, the stage named, nothing installed -----------------------------------------------------

#[test]
#[ignore = "integration"]
fn test_a_failed_stage_exits_1_names_the_stage_and_installs_nothing() {
  let world = World::new();
  // The units stage reloads the user manager. A refused reload fails it.
  world
    .sandbox
    .stub("systemctl", r#"case "$*" in *show-environment*) exit 0 ;; *) exit 1 ;; esac"#);

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains("stage units failed"), "{}", run.describe());
  let log = world.stage_log("units.log");
  assert!(
    run.stderr.contains(&format!("stage units failed: {}", log.display())),
    "{}",
    run.describe()
  );
  assert!(!world.releases.join(&world.on_main).exists(), "{}", run.describe());
  assert!(!world.has_temporary_release(), "{}", run.describe());
  assert_eq!(world.current_link(), PathBuf::from("prior"));
}

#[test]
#[ignore = "integration"]
fn test_a_failed_download_stage_exits_1_and_installs_nothing() {
  let world = World::new();
  let mut behavior = world.gh_defaults();
  behavior.download_ok = false;
  world.write_gh(&behavior);

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains("stage download failed"), "{}", run.describe());
  assert!(!world.releases.join(&world.on_main).exists(), "{}", run.describe());
}

// ---- the downloaded artifact: a temporary directory the log directory never holds ------------------------------------

#[test]
#[ignore = "integration"]
fn test_a_passing_run_keeps_no_binary_in_the_log_directory_and_removes_the_artifact_directory() {
  let world = World::new();

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 0, "{}", run.describe());
  // The log directory keeps the stage logs and the artifact's checksums, and no binary.
  let names = world.log_names();
  for name in ["download.log", "units.log", "install.log", "prune.log", "sha256sums.txt"] {
    assert!(names.contains(&name.to_string()), "the log directory lacks {name}: {names:?}");
  }
  for name in ["charliebot", "charliebot-server", "artifact"] {
    assert!(!names.contains(&name.to_string()), "the log directory holds {name}: {names:?}");
  }
  let copied = fs::read_to_string(world.stage_log("sha256sums.txt")).expect("the copied checksums");
  assert_eq!(
    copied,
    fs::read_to_string(world.artifact.join("sha256sums.txt")).expect("the artifact checksums")
  );
  // The artifact temporary directory is gone.
  assert!(
    world.artifact_temp_entries().is_empty(),
    "the temporary directory stayed: {:?}",
    world.artifact_temp_entries()
  );
  // The release directory still holds both installed binaries.
  assert!(
    world.releases.join(&world.on_main).join("charliebot-server").is_file(),
    "{}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn test_a_stage_that_fails_after_the_download_leaves_no_binary_and_no_artifact_directory() {
  let world = World::new();
  world
    .sandbox
    .stub("systemctl", r#"case "$*" in *show-environment*) exit 0 ;; *) exit 1 ;; esac"#);

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains("stage units failed"), "{}", run.describe());
  let names = world.log_names();
  assert!(
    names.contains(&"sha256sums.txt".to_string()),
    "the download's checksums did not stay: {names:?}"
  );
  assert!(
    names.contains(&"units.log".to_string()),
    "the failed stage's log did not stay: {names:?}"
  );
  for name in ["charliebot", "charliebot-server", "artifact"] {
    assert!(!names.contains(&name.to_string()), "the log directory holds {name}: {names:?}");
  }
  assert!(!world.releases.join(&world.on_main).exists(), "{}", run.describe());
  assert!(
    world.artifact_temp_entries().is_empty(),
    "the temporary directory stayed: {:?}",
    world.artifact_temp_entries()
  );
}

#[test]
#[ignore = "integration"]
fn test_an_interrupt_during_a_stage_removes_the_artifact_directory() {
  let world = World::new();
  // The units stage's reload SIGTERMs the release script itself, as an interrupt does: the script must still remove the
  // artifact temporary directory. The stub's parent is the slice-unit install script, whose parent is the release.
  world.sandbox.stub(
    "systemctl",
    r#"case "$*" in *show-environment*) exit 0 ;; esac
ppid() { awk '/^PPid:/ { print $2 }' "/proc/$1/status"; }
kill -TERM "$(ppid "$PPID")"
exit 1
"#,
  );

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 143, "{}", run.describe());
  assert!(!world.releases.join(&world.on_main).exists(), "{}", run.describe());
  assert!(
    world.artifact_temp_entries().is_empty(),
    "the temporary directory stayed: {:?}",
    world.artifact_temp_entries()
  );
  let names = world.log_names();
  assert!(
    names.contains(&"units.log".to_string()),
    "the interrupted stage's log did not stay: {names:?}"
  );
  for name in ["install.log", "charliebot", "charliebot-server", "artifact"] {
    assert!(!names.contains(&name.to_string()), "the log directory holds {name}: {names:?}");
  }
}

// ---- a passing run: both binaries installed, current left alone -----------------------------------------------------

#[test]
#[ignore = "integration"]
fn test_a_passing_run_installs_both_binaries_and_leaves_current() {
  let world = World::new();

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 0, "{}", run.describe());
  let release = world.releases.join(&world.on_main);
  let mut names: Vec<String> = fs::read_dir(&release)
    .expect("the release directory")
    .map(|entry| entry.expect("a release entry").file_name().into_string().expect("a name"))
    .collect();
  names.sort();
  assert_eq!(
    names,
    [
      "charliebot",
      "charliebot-prod",
      "charliebot-server",
      "dev",
      "prompts",
      "release.log",
      "sha256sums.txt",
      "skills",
      "web"
    ]
  );
  assert_eq!(
    fs::read_link(release.join("charliebot-prod")).expect("the production name link"),
    Path::new("charliebot-server"),
    "the launcher runs the production server through charliebot-prod"
  );
  assert_eq!(
    fs::read_to_string(release.join("dev/improve/direction.md")).expect("the installed direction"),
    "release direction\n",
    "the dev/improve markdown is the commit's"
  );
  assert!(!release.join("dev/improve/run-program.sh").exists(), "a program stays in the checkout");
  let cli_mode =
    fs::metadata(release.join("charliebot")).expect("the installed CLI").permissions().mode()
      & 0o777;
  assert_eq!(cli_mode, 0o755);
  assert_eq!(
    fs::read_to_string(release.join("web/templates/index.html")).expect("the installed template"),
    "<html>release index</html>\n",
    "the web tree is the commit's"
  );
  let checksums =
    fs::read_to_string(release.join("sha256sums.txt")).expect("the installed checksums");
  assert!(checksums.contains("  charliebot\n"), "{checksums}");
  assert!(checksums.contains("  charliebot-server\n"), "{checksums}");
  assert!(checksums.contains("  web/templates/index.html\n"), "{checksums}");
  assert!(checksums.contains("  web/static/app.js\n"), "{checksums}");
  assert!(checksums.contains("  prompts/task_base.md\n"), "{checksums}");
  assert!(checksums.contains("  skills/plan-approval/SKILL.md\n"), "{checksums}");
  assert!(checksums.contains("  dev/improve/direction.md\n"), "{checksums}");
  assert!(!checksums.contains("run-program.sh"), "{checksums}");
  let mut command = harness::command("sha256sum", &world.env);
  command.arg("-c").arg("sha256sums.txt").current_dir(&release);
  let check = harness::run(&mut command);
  assert_eq!(check.code, 0, "{}", check.describe());
  let release_log = fs::read_to_string(release.join("release.log")).expect("the release log");
  for stage in ["download", "units", "install"] {
    assert!(release_log.contains(&format!("stage={stage} verdict=pass")), "{release_log}");
  }
  assert!(!release_log.contains("stage=trial"), "the release ran a trial: {release_log}");
  assert!(!release_log.contains("stage=rehearsal"), "the release ran a rehearsal: {release_log}");
  assert_eq!(world.current_link(), PathBuf::from("prior"));
  assert!(
    run.stdout.contains(&format!("scripts/switch-server.sh rust {}", world.on_main)),
    "{}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn test_a_release_installs_the_commits_slice_units_before_it_installs_the_release() {
  let world = World::new();

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 0, "{}", run.describe());
  let calls = recorded_calls(&world.sandbox.root().join("unit-calls.log"));
  assert_eq!(
    calls,
    format!(
      "unix:path={}/bus\t--user show-environment\nunix:path={}/bus\t--user daemon-reload\n",
      world.runtime.display(),
      world.runtime.display()
    ),
    "{}",
    run.describe()
  );
  let installed =
    fs::read_to_string(world.sandbox.root().join("user-units/charliebot-agents.slice"))
      .expect("the installed unit");
  let committed = committed_text(
    &world.env,
    &world.repo,
    &world.on_main,
    "scripts/systemd/charliebot-agents.slice",
  );
  assert_eq!(installed, committed);
  // With no runtime clone named, the boot unit names the script's own checkout.
  assert_boot_unit_names(&world, &world.repo);
  let release_log =
    fs::read_to_string(world.releases.join(&world.on_main).join("release.log")).expect("the log");
  let units_at = release_log.find("stage=units verdict=pass").expect("the units stage");
  let install_at = release_log.find("stage=install verdict=pass").expect("the install stage");
  assert!(units_at < install_at, "the install ran before the units: {release_log}");
}

#[test]
#[ignore = "integration"]
fn test_a_release_writes_the_named_runtime_clone_into_the_boot_unit() {
  let mut world = World::new();
  let clone = world.sandbox.root().join("runtime-clone");
  let repo = world.repo.display().to_string();
  git(&world.env, &world.repo, &["clone", "-q", &repo, &clone.display().to_string()]);
  world.env.insert("CHARLIEBOT_REPO_ROOT".to_string(), clone.display().to_string());

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_boot_unit_names(&world, &clone);
}

fn assert_boot_unit_names(world: &World, checkout: &Path) {
  let unit = fs::read_to_string(world.sandbox.root().join("user-units/charliebot-boot.service"))
    .expect("the installed boot unit");
  assert!(unit.contains(&format!("clone={};", checkout.display())), "{unit}");
}

// ---- the prune: the newest installs and the live version stay, every other version goes -----------------------

/// The install time of fixture version `index`, in Unix seconds. Index 1 is the newest install and index 10 the oldest,
/// so name order runs against install order.
fn installed_at(index: u64) -> u64 {
  1_700_000_000 + (11 - index) * 86_400
}

/// The commit name of fixture version `index`: a full sha, distinct for each index.
fn fixture_commit(index: u64) -> String {
  format!("{index:040x}")
}

/// The ten fixture versions, each installed before the release under test.
fn ten_fixture_versions(world: &World) {
  for index in 1..=10 {
    world.version_dir(&fixture_commit(index), installed_at(index));
  }
}

/// The names under `releases` that are full commit shas: the version directories.
fn version_names(releases: &Path) -> Vec<String> {
  fs::read_dir(releases)
    .expect("the release root")
    .map(|entry| entry.expect("a release entry").file_name().into_string().expect("a name"))
    .filter(|name| name.len() == 40 && name.bytes().all(|byte| byte.is_ascii_hexdigit()))
    .collect()
}

#[test]
#[ignore = "integration"]
fn test_a_release_keeps_the_ten_newest_installs_deletes_the_oldest_and_logs_the_deletion() {
  let world = World::new();
  ten_fixture_versions(&world);
  // Entries that are not version directories: a file, and a leftover of an earlier install's temporary directory.
  fs::write(world.releases.join("notes.txt"), "not a version\n").expect("a non-version file");
  let leftover = world.releases.join(format!(".{}.4242", world.on_main));
  fs::create_dir(&leftover).expect("a leftover temporary directory");

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 0, "{}", run.describe());
  for index in 1..=9 {
    assert!(
      world.releases.join(fixture_commit(index)).is_dir(),
      "version {index} was deleted: {}",
      run.describe()
    );
  }
  let oldest = world.releases.join(fixture_commit(10));
  assert!(!oldest.exists(), "the oldest install stayed: {}", run.describe());
  assert!(world.releases.join(&world.on_main).is_dir(), "{}", run.describe());
  assert!(world.releases.join("notes.txt").is_file(), "{}", run.describe());
  assert!(leftover.is_dir(), "{}", run.describe());
  assert_eq!(world.current_link(), PathBuf::from("prior"));
  let prune_log = fs::read_to_string(world.stage_log("prune.log")).expect("the prune log");
  assert!(prune_log.contains(&format!("deleted {}", oldest.display())), "{prune_log}");
  assert_eq!(prune_log.matches("deleted").count(), 1, "{prune_log}");
}

#[test]
#[ignore = "integration"]
fn test_a_failed_release_deletes_no_version_directory() {
  let world = World::new();
  ten_fixture_versions(&world);
  // The units stage fails before the install, so the prune never runs.
  world
    .sandbox
    .stub("systemctl", r#"case "$*" in *show-environment*) exit 0 ;; *) exit 1 ;; esac"#);

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains("stage units failed"), "{}", run.describe());
  for index in 1..=10 {
    assert!(
      world.releases.join(fixture_commit(index)).is_dir(),
      "version {index} was deleted: {}",
      run.describe()
    );
  }
  assert!(
    !world.log_names().contains(&"prune.log".to_string()),
    "the prune ran after a failed release"
  );
}

#[test]
#[ignore = "integration"]
fn test_a_release_that_leaves_exactly_ten_versions_deletes_none() {
  let world = World::new();
  for index in 1..=9 {
    world.version_dir(&fixture_commit(index), installed_at(index));
  }

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(version_names(&world.releases).len(), 10, "{}", run.describe());
  let prune_log = fs::read_to_string(world.stage_log("prune.log")).expect("the prune log");
  assert!(prune_log.is_empty(), "{prune_log}");
}

#[test]
#[ignore = "integration"]
fn test_a_current_target_outside_the_ten_newest_installs_stays_and_eleven_remain() {
  let world = World::new();
  ten_fixture_versions(&world);
  // The oldest install is the live version, so it is outside the newest ten and the prune keeps it.
  world.point_current_at(&fixture_commit(10));

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(version_names(&world.releases).len(), 11, "{}", run.describe());
  assert!(
    world.releases.join(fixture_commit(10)).is_dir(),
    "the live version was deleted: {}",
    run.describe()
  );
  assert_eq!(world.current_link(), PathBuf::from(fixture_commit(10)));
  let prune_log = fs::read_to_string(world.stage_log("prune.log")).expect("the prune log");
  assert!(prune_log.is_empty(), "{prune_log}");
}

/// An install time `age_secs` before now, in Unix seconds.
fn installed_ago(age_secs: u64) -> u64 {
  SystemTime::now().duration_since(UNIX_EPOCH).expect("the clock").as_secs() - age_secs
}

/// Fails unless `dir` holds only the text files of a version.
fn assert_reduced(dir: &Path, run: &Run) {
  for gone in ["charliebot-server", "charliebot", "charliebot-prod", "web"] {
    assert!(dir.join(gone).symlink_metadata().is_err(), "{gone} stayed: {}", run.describe());
  }
  for kept in [
    "prompts/task_base.md",
    "skills/plan-approval/SKILL.md",
    "dev/improve/direction.md",
    "release.log",
  ] {
    assert!(dir.join(kept).is_file(), "{kept} went: {}", run.describe());
  }
}

#[test]
#[ignore = "integration"]
fn test_old_versions_keep_their_text_files_for_seven_days_and_the_live_one_stays_whole() {
  let world = World::new();
  // Twelve recent versions, index 1 the newest, and one past seven days.
  for index in 1..=12 {
    world.version_dir(&fixture_commit(index), installed_ago(index * 60));
  }
  let expired = world.version_dir(&fixture_commit(13), installed_ago(8 * 86_400));
  world.point_current_at(&fixture_commit(12));
  // A link inside a version directory goes, and what it names stays.
  let outside = world.sandbox.dir("outside");
  fs::write(outside.join("file"), "not a release\n").expect("an outside file");
  let web = world.releases.join(fixture_commit(10)).join("web");
  fs::remove_dir_all(&web).expect("the web tree");
  symlink(&outside, &web).expect("a web link");

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 0, "{}", run.describe());
  for index in (1..=9).chain([12]) {
    let dir = world.releases.join(fixture_commit(index));
    assert!(
      dir.join("charliebot-server").is_file() && dir.join("web").is_dir(),
      "{index}: {}",
      run.describe()
    );
  }
  for index in [10, 11] {
    assert_reduced(&world.releases.join(fixture_commit(index)), &run);
  }
  assert!(!expired.exists(), "{}", run.describe());
  assert!(outside.join("file").is_file(), "{}", run.describe());
  let prune_log = fs::read_to_string(world.stage_log("prune.log")).expect("the prune log");
  let reduced = world.releases.join(fixture_commit(10));
  assert!(
    prune_log.contains(&format!(
      "reduced {} (removed charliebot-server charliebot charliebot-prod web)",
      reduced.display()
    )),
    "{prune_log}"
  );
  assert!(prune_log.contains(&format!("deleted {}", expired.display())), "{prune_log}");
}

#[test]
#[ignore = "integration"]
fn test_a_release_installs_again_over_its_reduced_version() {
  let world = World::new();
  let dir = world.version_dir(&world.on_main, installed_ago(3600));
  for binary in ["charliebot-server", "charliebot"] {
    fs::remove_file(dir.join(binary)).expect("the reduced version");
  }

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(dir.join("charliebot-server").is_file(), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_an_interrupted_reduction_leaves_no_release_and_a_later_release_finishes_it() {
  let world = World::new();
  for index in 1..=10 {
    world.version_dir(&fixture_commit(index), installed_ago(index * 60));
  }
  // The binaries go, and the removal of web/ fails on a directory the prune cannot write.
  let dir = world.releases.join(fixture_commit(10));
  let locked = dir.join("web/static");
  fs::set_permissions(&locked, Permissions::from_mode(0o500)).expect("a locked directory");

  let run = world.release(&world.on_main);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(!dir.join("charliebot-server").exists(), "{}", run.describe());
  assert!(dir.join("web").is_dir() && dir.join("prompts").is_dir(), "{}", run.describe());

  fs::set_permissions(&locked, Permissions::from_mode(0o700)).expect("the directory unlocked");
  let next =
    git(&world.env, &world.repo, &["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", "next"]);
  git(&world.env, &world.repo, &["reset", "--hard", "-q", &next]);
  world.push_origin_main(&next);
  let mut behavior = world.gh_defaults();
  behavior.runs = json!([{
    "databaseId": 7,
    "event": "push",
    "headSha": next,
    "status": "completed",
    "conclusion": "success",
  }])
  .to_string();
  world.write_gh(&behavior);

  let run = world.release(&next);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_reduced(&dir, &run);
}

#[test]
#[ignore = "integration"]
fn test_a_version_that_a_running_process_executes_from_stays_whole() {
  let world = World::new();
  ten_fixture_versions(&world);
  // A shell under the oldest version's server name, waiting on its input.
  let server = world.releases.join(fixture_commit(10)).join("charliebot-server");
  harness::copy_file(Path::new("/bin/bash"), &server);
  fs::set_permissions(&server, Permissions::from_mode(0o755)).expect("an executable server");
  let mut process = Command::new(&server)
    .args(["-c", "read -r line"])
    .stdin(Stdio::piped())
    .spawn()
    .expect("the running process");

  let run = world.release(&world.on_main);

  drop(process.stdin.take());
  process.wait().expect("the running process ends");
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(server.is_file(), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_a_re_released_old_commit_counts_as_the_newest_install() {
  let world = World::new();
  ten_fixture_versions(&world);
  // The commit is dated 2001 and has no release directory, as after a prune deleted it. A prune that sorted by commit
  // date would delete it first. Its install time is now, so it stays.
  let mut env = world.env.clone();
  env.insert("GIT_AUTHOR_DATE".to_string(), "2001-02-03T04:05:06Z".to_string());
  env.insert("GIT_COMMITTER_DATE".to_string(), "2001-02-03T04:05:06Z".to_string());
  git(&env, &world.repo, &["commit", "-q", "--allow-empty", "-m", "an old commit"]);
  let old = git(&env, &world.repo, &["rev-parse", "HEAD"]);
  world.push_origin_main(&old);
  let mut behavior = world.gh_defaults();
  behavior.runs = json!([{
    "databaseId": 7,
    "event": "push",
    "headSha": old,
    "status": "completed",
    "conclusion": "success",
  }])
  .to_string();
  world.write_gh(&behavior);

  let run = world.release(&old);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    world.releases.join(&old).is_dir(),
    "the re-released commit was deleted: {}",
    run.describe()
  );
  assert!(!world.releases.join(fixture_commit(10)).exists(), "{}", run.describe());
  for index in 1..=9 {
    assert!(
      world.releases.join(fixture_commit(index)).is_dir(),
      "version {index} was deleted: {}",
      run.describe()
    );
  }
}

/// The calls a stub recorded, one line per invocation. A stub that never ran left no file.
fn recorded_calls(calls: &Path) -> String {
  fs::read_to_string(calls).unwrap_or_default()
}

/// The text of one file as `commit` stores it.
fn committed_text(env: &Env, cwd: &Path, commit: &str, path: &str) -> String {
  let mut command = harness::command("git", env);
  command.arg("-C").arg(cwd).arg("show").arg(format!("{commit}:{path}"));
  let run = harness::run(&mut command);
  assert_eq!(run.code, 0, "{}", run.describe());
  run.stdout
}

// ---- the moved helpers' own checks ----------------------------------------------------------------------------------

/// A text log whose sweep removed two session cgroup names.
const TEXT_LOG: &str = concat!(
  "2026-10-21 10:00:00.000Z [info     ] agents/transport/cgroup.rs:350 session_cgroup_enabled         ",
  "memory_max_mb=1024 swap_max_mb=0 tasks_max=256\n",
  "2026-10-21 10:00:01.000Z [info     ] agents/transport/cgroup.rs:361 session_cgroup_sweep_removed   count=2 ",
  "names='[\"charliebot-sess-aaaaaaaa\", \"charliebot-sess-bbbbbbbb\"]'\n",
);

/// A JSON log whose sweep removed one session cgroup name and one name outside the session prefix.
const JSON_LOG: &str = concat!(
  "{\"event\": \"session_cgroup_sweep_removed\", \"count\": 2, \"names\": [\"charliebot-sess-aaaaaaaa\", ",
  "\"app-other.scope\"]}\n",
);

#[test]
#[ignore = "integration"]
fn test_sweep_check_passes_removed_session_names_of_any_home() {
  sweep_check_reports_each_removed_name(TEXT_LOG, 0);
}

#[test]
#[ignore = "integration"]
fn test_sweep_check_fails_a_removed_name_outside_the_session_prefix() {
  sweep_check_reports_each_removed_name(JSON_LOG, 1);
}

/// The sweep check prints the removed names and the foreign ones. A removed name with the session prefix is a session
/// cgroup of some home, and any other name is foreign, which exits 1.
fn sweep_check_reports_each_removed_name(log_text: &str, expected_rc: i32) {
  let sandbox = Sandbox::new();
  let log = sandbox.root().join("server.log");
  fs::write(&log, log_text).expect("the server log");

  let mut command = harness::command(harness::built_binary("charliebot"), &sandbox.env());
  command.arg("release-helper").arg("sweep-check").arg(&log);
  let run = harness::run(&mut command);

  assert_eq!(run.code, expected_rc, "{}", run.describe());
  if expected_rc == 0 {
    assert!(run.stdout.contains("foreign=none"), "{}", run.describe());
  } else {
    assert!(run.stdout.contains("foreign=app-other.scope"), "{}", run.describe());
  }
}

/// The text of the function `name` as trial.sh holds it, from its definition to its closing brace. trial.sh runs its
/// serve trial when it is sourced, so the test runs the function alone.
fn trial_function(name: &str) -> String {
  let script = fs::read_to_string(harness::repo_root().join("scripts/release/trial.sh"))
    .expect("the trial script");
  let start =
    script.find(&format!("{name}() {{\n")).unwrap_or_else(|| panic!("trial.sh defines {name}"));
  let end =
    start + script[start..].find("\n}\n").expect("the function closes at column 0") + "\n}\n".len();
  script[start..end].to_string()
}

/// Runs trial.sh's `check_sweep_names` with `cli` as the trial's CLI. A `log_text` of None leaves the server log absent.
fn run_check_sweep_names(sandbox: &Sandbox, cli: &Path, log_text: Option<&str>) -> Run {
  let log = sandbox.root().join("server.log");
  if let Some(text) = log_text {
    fs::write(&log, text).expect("the server log");
  }
  let driver = sandbox.root().join("check-sweep-names.sh");
  fs::write(&driver, format!("{}check_sweep_names serve\n", trial_function("check_sweep_names")))
    .expect("the driver script");

  let mut env = sandbox.env();
  env.insert("TRIAL_CLI".to_string(), cli.display().to_string());
  env.insert("SERVER_LOG".to_string(), log.display().to_string());
  let mut command = harness::command("bash", &env);
  command.arg(&driver);
  harness::run(&mut command)
}

#[test]
#[ignore = "integration"]
fn test_check_sweep_names_passes_a_sweep_that_removed_only_its_own_sessions() {
  let sandbox = Sandbox::new();

  let run = run_check_sweep_names(&sandbox, &harness::built_binary("charliebot"), Some(TEXT_LOG));

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.starts_with("SWEEP_NAMES PASS serve: "), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_check_sweep_names_fails_a_foreign_removal_with_a_fail_line() {
  let sandbox = Sandbox::new();

  let run = run_check_sweep_names(&sandbox, &harness::built_binary("charliebot"), Some(JSON_LOG));

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stdout.starts_with("SWEEP_NAMES FAIL serve: "), "{}", run.describe());
  assert!(run.stdout.contains("foreign=app-other.scope"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_check_sweep_names_names_an_own_error_of_the_check_as_an_error_and_fails() {
  // sweep-check exits 1 for its own errors as well as for a foreign removal; an absent server log is one of them.
  let sandbox = Sandbox::new();

  let run = run_check_sweep_names(&sandbox, &harness::built_binary("charliebot"), None);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stdout.starts_with("SWEEP_NAMES ERROR serve: "), "{}", run.describe());
  assert!(run.stdout.contains("(exit 1)"), "{}", run.describe());
  assert!(!run.stdout.contains("SWEEP_NAMES FAIL"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_check_sweep_names_names_a_check_that_cannot_run_as_an_error_and_fails() {
  let sandbox = Sandbox::new();
  let missing_cli = sandbox.root().join("charliebot");

  let run = run_check_sweep_names(&sandbox, &missing_cli, Some(TEXT_LOG));

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stdout.starts_with("SWEEP_NAMES ERROR serve: "), "{}", run.describe());
  assert!(run.stdout.contains("(exit 127)"), "{}", run.describe());
  assert!(!run.stdout.contains("SWEEP_NAMES FAIL"), "{}", run.describe());
}

// ---- the run wait's candidate search -------------------------------------------------------------------------------

const LIVE_SESSION: &str = "aaaaaaaa-1111-4111-8111-111111111111";
const SETTLED_SESSION: &str = "bbbbbbbb-2222-4222-8222-222222222222";

/// Writes the run record `run_dir/metadata.json` with `ended_at` as its value: `null` for an unsettled run.
fn write_run_record(run_dir: &Path, ended_at: &str) {
  fs::create_dir_all(run_dir).expect("the run directory");
  fs::write(run_dir.join("metadata.json"), format!("{{\n  \"ended_at\": {ended_at}\n}}\n"))
    .expect("the run record");
}

/// Runs trial.sh's `serve_home_live_run_sessions` over `sessions`, a trial home's sessions directory. Its stdout is the
/// id of each session the run wait reads.
fn run_serve_home_live_run_sessions(sandbox: &Sandbox, sessions: &Path) -> Run {
  let http = sandbox.dir("http");
  let driver = sandbox.root().join("live-run-sessions.sh");
  fs::write(
    &driver,
    format!("{}serve_home_live_run_sessions\n", trial_function("serve_home_live_run_sessions")),
  )
  .expect("the driver script");

  let mut env = sandbox.env();
  env.insert("SESSIONS_DIR".to_string(), sessions.display().to_string());
  env.insert("HTTP_ROOT".to_string(), http.display().to_string());
  let mut command = harness::command("bash", &env);
  command.arg(&driver);
  harness::run(&mut command)
}

#[test]
#[ignore = "integration"]
fn test_serve_home_live_run_sessions_reads_no_nested_home_inside_a_run_scratch_tree() {
  let sandbox = Sandbox::new();
  let sessions = sandbox.dir("sessions");
  let session = sessions.join(LIVE_SESSION);
  write_run_record(&session.join("data/runs/run-1"), "null");
  // A nested home inside a run's scratch tree: its unsettled record belongs to that home, not to this store.
  write_run_record(
    &session.join("data/runs/run-2/scratch/fixtures/a/nested/data/runs/run-3"),
    "null",
  );

  let run = run_serve_home_live_run_sessions(&sandbox, &sessions);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(run.stdout, format!("{LIVE_SESSION}\n"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_serve_home_live_run_sessions_names_a_session_with_a_top_level_unsettled_record() {
  let sandbox = Sandbox::new();
  let sessions = sandbox.dir("sessions");
  write_run_record(&sessions.join(LIVE_SESSION).join("data/runs/run-1"), "null");
  write_run_record(
    &sessions.join(SETTLED_SESSION).join("data/runs/run-1"),
    "\"2026-11-30T10:00:00Z\"",
  );

  let run = run_serve_home_live_run_sessions(&sandbox, &sessions);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(run.stdout, format!("{LIVE_SESSION}\n"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_serve_home_live_run_sessions_fails_when_the_sessions_directory_cannot_be_searched() {
  let sandbox = Sandbox::new();
  let missing = sandbox.root().join("missing-sessions");

  let run = run_serve_home_live_run_sessions(&sandbox, &missing);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stdout.is_empty(), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_release_helper_self_test_passes() {
  let sandbox = Sandbox::new();
  let mut command = harness::command(harness::built_binary("charliebot"), &sandbox.env());
  command.arg("release-helper").arg("self-test");

  let run = harness::run(&mut command);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stdout.contains("PASS self-test delegation error reports the server's git timeout text"),
    "{}",
    run.describe()
  );
}
// ---- trial --serve: the seeded home, the tmux server and the socket path limit ----------------------------------------

/// Serve trials run one at a time. A trial's helper holds the port it picks until its server serves it, but the
/// held-port tests free that port and bind it again, and a trial running beside them could take it in between. Under
/// nextest each test is its own process, and the `release-trials` group in `rust/.config/nextest.toml` serializes the
/// tests whose names start `test_trial_serve` or `test_trial_config`.
static TRIAL_RUNS: Mutex<()> = Mutex::new(());

/// The name prefix of a serve trial's tree root: six random characters follow it.
const TREE_ROOT_PREFIX: &str = "tr";

/// The access key the serve world's live home and its live server share, so the trial's `backend resolve` is admitted.
const LIVE_ACCESS_KEY: &str = "serve-test-live-access-key";

/// The live server of a serve world: `charliebot-server` on the live home, which the trial's probe read asks through
/// `charliebot backend resolve`. It is stopped when the world drops.
struct LiveServer {
  child: Child,
}

impl LiveServer {
  /// Starts the server on `home`, serving `listener` on the port it holds, and returns once its log holds
  /// `server_ready`.
  fn start(sandbox: &Sandbox, env: &Env, home: &Path, repo: &Path, listener: TcpListener) -> Self {
    let log = sandbox.dir("live-logs").join("server.log");
    let log_file = File::create(&log).expect("the live server log");
    let mut command = harness::command(harness::built_binary("charliebot-server"), env);
    command
      .current_dir(repo)
      .env("CHARLIEBOT_HOME", home)
      .env("CHARLIEBOT_REPO_ROOT", repo)
      .env(USE_INHERITED_LISTENER_ENV, "1")
      .stdin(Stdio::from(OwnedFd::from(listener)))
      .stdout(Stdio::from(log_file.try_clone().expect("the live server log handle")))
      .stderr(Stdio::from(log_file));
    let child = command.spawn().expect("the live server starts");
    let mut server = Self { child };
    server.wait_until_ready(&log);
    server
  }

  fn wait_until_ready(&mut self, log: &Path) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
      let text = fs::read_to_string(log).unwrap_or_default();
      if text.split_whitespace().any(|word| word == "server_ready") {
        return;
      }
      if let Some(status) = self.child.try_wait().expect("the live server's status") {
        panic!("the live server exited before it was ready: {status}\n{text}");
      }
      assert!(Instant::now() < deadline, "the live server logged no server_ready: {text}");
      thread::sleep(Duration::from_millis(100));
    }
  }
}

impl Drop for LiveServer {
  fn drop(&mut self) {
    if let Err(error) = self.child.kill() {
      eprintln!("stopping the live server: {error}");
    }
    if let Err(error) = self.child.wait() {
      eprintln!("waiting for the live server: {error}");
    }
  }
}

/// The marker root that a locked trial-side run makes at /tmp/improve-<direction>. The guard removes it when the test's
/// run has ended, so no marker root outlives the test.
struct MarkerRoot {
  path: PathBuf,
}

impl MarkerRoot {
  fn new(direction: &str) -> Self {
    Self { path: PathBuf::from("/tmp").join(format!("improve-{direction}")) }
  }
}

impl Drop for MarkerRoot {
  fn drop(&mut self) {
    match fs::remove_dir_all(&self.path) {
      Ok(()) => {}
      Err(error) if error.kind() == ErrorKind::NotFound => {}
      Err(error) => eprintln!("removing {}: {error}", self.path.display()),
    }
  }
}

/// The lower bound for this world's trial range. The server's actual port comes from the helper's held listener.
fn trial_port_range_start() -> u16 {
  TcpListener::bind("127.0.0.1:0")
    .expect("a starting point for the trial range")
    .local_addr()
    .expect("the starting point's address")
    .port()
}

/// The number of ports in a serve world's trial range, the size of the trial's default range.
const TRIAL_PORT_SPAN: u16 = 20;

/// Copies the release scripts a trial runs into a sandbox repository: trial.sh and the modules it sources from its own
/// directory.
fn copy_trial_scripts(repo: &Path) {
  harness::copy_file(
    &harness::repo_root().join("scripts/home-paths.sh"),
    &repo.join("scripts/home-paths.sh"),
  );
  for name in [
    "trial.sh",
    "trial-holders.sh",
    "trial-side-cli.sh",
    "trial-seed-ledger.sh",
    "trial-synthetic-rewrap.sh",
    "trial-serve-memory.sh",
    "trial-oomd.sh",
    "trial-command-path.sh",
    "trial-talk.sh",
    "free-floor.sh",
    "credential-ref.sh",
  ] {
    harness::copy_file(
      &harness::repo_root().join("scripts/release").join(name),
      &repo.join("scripts/release").join(name),
    );
  }
}

/// One serve trial's inputs: a throwaway repository whose origin/main names its commit, the server and the CLI beside
/// each other, and a live home with its live server. The live home's backends name a probe member and the two Claude
/// options the trial copies models from. A stub charlie-code completes the inputs. The trial's evidence stays under the
/// sandbox; its tree root is `tree_root`, a short directory beside the sandbox.
struct ServeWorld {
  sandbox: Sandbox,
  repo: PathBuf,
  release: PathBuf,
  commit: String,
  env: Env,
  trees: TempRoot,
  live_home: PathBuf,
  _live: LiveServer,
}

impl ServeWorld {
  fn new() -> Self {
    Self::with_live_config(false)
  }

  /// The world whose live home holds `config.star` when `use_star` is set, else `config.yaml`.
  fn with_live_config(use_star: bool) -> Self {
    let sandbox = Sandbox::new();
    // The trial's free-space floor reads the free space through this df stub; a test sets df.free-kib beside it.
    let df = sandbox.bin().join("df");
    harness::copy_file(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/release/stubs/df"), &df);
    fs::set_permissions(&df, Permissions::from_mode(0o755)).expect("make the df stub executable");
    // The tree root sits directly under the temporary directory, not under the sandbox. A --tree-root trial's Chrome
    // socket path is the root plus 68 bytes, and the sandbox's own name would exceed the limit under the runner's
    // TMPDIR. The socket budget is checked by the test_trial_preflight_* tests.
    let trees = TempRoot::new(Builder::new().prefix(TREE_ROOT_PREFIX));
    let repo = sandbox.dir("repo");
    fs::create_dir_all(repo.join("scripts/release")).expect("the script directory");
    copy_trial_scripts(&repo);
    fs::write(repo.join("README.md"), "serve trial\n").expect("the README");

    let mut env = sandbox.env();
    // The server requires the checkout's web assets, cron defaults and prompts, the agent gh wrapper and the agent
    // ssh guard. The trial's archive is this repository's commit.
    let source_repo = harness::repo_root();
    let mut copy = harness::command("cp", &env);
    copy.arg("-r").arg(source_repo.join("web")).arg(source_repo.join("configs")).arg(&repo);
    let copied = harness::run(&mut copy);
    assert_eq!(copied.code, 0, "{}", copied.describe());
    fs::create_dir_all(repo.join("prompts")).expect("the prompt directory");
    let mut copy = harness::command("cp", &env);
    copy.arg("-r").arg(source_repo.join("prompts/cron")).arg(repo.join("prompts"));
    let copied = harness::run(&mut copy);
    assert_eq!(copied.code, 0, "{}", copied.describe());
    // POST /api/voice/talk/trial reads the front's rules from this prompt doc of the served checkout.
    harness::copy_file(
      &source_repo.join("prompts/talk_front.md"),
      &repo.join("prompts/talk_front.md"),
    );
    // The mock home's cron tasks name a prompt under dev/cron/.
    fs::create_dir_all(repo.join("dev")).expect("the dev directory");
    let mut copy = harness::command("cp", &env);
    copy.arg("-r").arg(source_repo.join("dev/cron")).arg(repo.join("dev"));
    let copied = harness::run(&mut copy);
    assert_eq!(copied.code, 0, "{}", copied.describe());
    fs::create_dir_all(repo.join("rust/crates/runtime/agents/gh_wrapper"))
      .expect("the gh wrapper directory");
    harness::copy_file(
      &source_repo.join("rust/crates/runtime/agents/gh_wrapper/gh"),
      &repo.join("rust/crates/runtime/agents/gh_wrapper/gh"),
    );
    fs::create_dir_all(repo.join("rust/crates/runtime/agents/ssh_guard"))
      .expect("the ssh guard directory");
    harness::copy_file(
      &source_repo.join("rust/crates/runtime/agents/ssh_guard/ssh"),
      &repo.join("rust/crates/runtime/agents/ssh_guard/ssh"),
    );
    for (name, value) in [
      ("GIT_AUTHOR_NAME", "serve-test"),
      ("GIT_AUTHOR_EMAIL", "serve-test@example.invalid"),
      ("GIT_COMMITTER_NAME", "serve-test"),
      ("GIT_COMMITTER_EMAIL", "serve-test@example.invalid"),
      ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ] {
      env.insert(name.to_string(), value.to_string());
    }
    git(&env, &repo, &["init", "-q", "-b", "main"]);
    git(&env, &repo, &["add", "."]);
    git(&env, &repo, &["commit", "-q", "-m", "the serve commit"]);
    let commit = git(&env, &repo, &["rev-parse", "HEAD"]);
    git(&env, &repo, &["update-ref", "refs/remotes/origin/main", &commit]);

    let release = sandbox.dir("release");
    symlink(harness::built_binary("charliebot-server"), release.join("charliebot-server"))
      .expect("the server link");
    symlink(harness::built_binary("charliebot"), release.join("charliebot")).expect("the CLI link");
    symlink(mock_home(), release.join("mock-home")).expect("the mock-home link");
    let live_home = sandbox.dir("live-home");
    // The live server serves this listener, so its port is held from the pick until the server takes it.
    let live_listener = TcpListener::bind("127.0.0.1:0").expect("a port for the live server");
    let live_port = live_listener.local_addr().expect("the live server's address").port();
    let config = format!(
      concat!(
        "server:\n  host: 127.0.0.1\n  port: {port}\n  session_memory_max_mb: 0\n  min_free_disk_gib: 0\n",
        "  enable_local_work_guard: false\n",
        "backends:\n  options:\n",
        "    - id: charlie-code-serve-test\n      label: Serve test\n      type: charlie-code\n",
        "      model: openai/test-model\n      api_base: http://127.0.0.1:9/v1\n      credential: serve-test\n",
        // The default memory-curator seed names claude-opus and claude-fable; without them the seed skips that entry,
        // and this test reads its file.
        "    - id: claude-opus\n      label: Opus\n      type: cc-claude\n      model: claude-opus-5-5\n",
        "      effort: xhigh\n",
        "    - id: claude-fable\n      label: Fable\n      type: cc-claude\n      model: claude-fable-5-1\n",
        "      effort: xhigh\n",
        "  calls:\n    new_session: charlie-code-serve-test\n    probe: charlie-code-serve-test\n",
      ),
      port = live_port,
    );
    let (name, config) =
      if use_star { ("config.star", star::star_config(&config)) } else { ("config.yaml", config) };
    fs::write(live_home.join(name), config).expect("the live config");
    fs::write(
      live_home.join("credentials.yaml"),
      format!(
        "serve-test:\n  api_key: not-a-real-key\ncharliebot:\n  access_key: {LIVE_ACCESS_KEY}\n"
      ),
    )
    .expect("the credentials");
    sandbox.stub("charlie-code", "exit 0\n");

    let mut disable_tasks = harness::command(harness::built_binary("charliebot"), &env);
    disable_tasks
      .current_dir(&repo)
      .env("CHARLIEBOT_HOME", &live_home)
      .arg("release-helper")
      .arg("disable-cron-tasks")
      .arg(&live_home)
      .arg(&repo);
    let disabled = harness::run(&mut disable_tasks);
    assert_eq!(disabled.code, 0, "{}", disabled.describe());

    let live = LiveServer::start(&sandbox, &env, &live_home, &repo, live_listener);
    // The trial's port range starts at a port the kernel frees for this world, not at the default range, which other
    // trials on the host share. A foreign listener on the port a trial picked fails that side.
    let trial_ports = trial_port_range_start();
    env.insert("TRIAL_PORT_MIN".to_string(), trial_ports.to_string());
    env.insert("TRIAL_PORT_MAX".to_string(), (trial_ports + TRIAL_PORT_SPAN - 1).to_string());
    env.insert("CHARLIEBOT_HOME".to_string(), live_home.display().to_string());
    env.insert(
      "CHARLIEBOT_RELEASE_RUN_DIR".to_string(),
      sandbox.dir("evidence").display().to_string(),
    );
    Self { sandbox, repo, release, commit, env, trees, live_home, _live: live }
  }

  /// The `--tree-root` of this world's serve trials: an existing directory, removed with the world.
  fn tree_root(&self) -> &Path {
    self.trees.path()
  }

  /// A synthetic home of `sessions` sessions, generated with `mock-home generate` under the sandbox, and its path.
  fn seed_home(&self, name: &str, sessions: &str) -> PathBuf {
    self.seed_home_of_shape(name, sessions, "default")
  }

  /// A synthetic home of `sessions` sessions of `shape`, generated with `mock-home generate` under the sandbox, and its
  /// path. Only the default shape carries a cron fixture.
  fn seed_home_of_shape(&self, name: &str, sessions: &str, shape: &str) -> PathBuf {
    let seed = self.sandbox.dir(name);
    let mut command = harness::command(mock_home(), &self.env);
    command.arg("generate").arg(&seed).args([
      "--sessions",
      sessions,
      "--seed",
      "3",
      "--shape",
      shape,
    ]);
    let run = harness::run(&mut command);
    assert_eq!(run.code, 0, "{}", run.describe());
    seed
  }

  /// A default-shape synthetic home of `sessions` sessions at data version `version`, generated with
  /// `mock-home generate` under the sandbox, and its path.
  fn seed_home_of_version(&self, name: &str, sessions: &str, version: &str) -> PathBuf {
    let seed = self.sandbox.dir(name);
    let mut command = harness::command(mock_home(), &self.env);
    command.arg("generate").arg(&seed).args([
      "--sessions",
      sessions,
      "--seed",
      "3",
      "--data-version",
      version,
    ]);
    let run = harness::run(&mut command);
    assert_eq!(run.code, 0, "{}", run.describe());
    seed
  }

  /// A task-tree synthetic home of `sessions` sessions: the shape that plants run records, live runs included, so the
  /// trial's run wait has a session to read. The generated home holds one unsettled run record at 30 sessions. That run
  /// carries the pid of a process that is gone, so the server's boot pass drains it and closes it, and the run wait
  /// then reads no run. The seed drops that process identity: a run with no pid was never launched, and the boot pass
  /// leaves it open for the run wait to read.
  fn seed_task_tree_home(&self, name: &str, sessions: &str) -> PathBuf {
    let seed = self.sandbox.dir(name);
    let mut command = harness::command(mock_home(), &self.env);
    command.arg("generate").arg(&seed).args([
      "--sessions",
      sessions,
      "--seed",
      "3",
      "--shape",
      "task-tree",
    ]);
    let run = harness::run(&mut command);
    assert_eq!(run.code, 0, "{}", run.describe());
    edit_unsettled_run(&seed, |object| {
      assert!(object.remove("pid").is_some(), "the unsettled run record names a pid");
      object.remove("pid_start");
    });
    seed
  }

  /// One serve trial: the tree root and `seed` as --tree-root and --seed-home, then `command` once the server
  /// answers. The command reads the seed path from MOCK_HOME_SEED.
  fn serve(&self, tree_root: &Path, seed: &Path, command: &[&str]) -> Run {
    self.serve_env(tree_root, seed, command, &[])
  }

  /// One serve trial with `extra` set in the trial's environment beside the world's variables.
  fn serve_env(
    &self,
    tree_root: &Path,
    seed: &Path,
    command: &[&str],
    extra: &[(&str, &str)],
  ) -> Run {
    let _serial = TRIAL_RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let arguments =
      self.serve_arguments(tree_root, seed, &self.release.join("charliebot-server"), command);
    let mut trial = harness::command("bash", &self.env);
    trial.env("MOCK_HOME_SEED", seed).env("MOCK_HOME_TOOL", mock_home());
    for (name, value) in extra {
      trial.env(name, value);
    }
    trial.args(arguments);
    harness::run(&mut trial)
  }

  /// One serve trial started through dev/improve/trial-side.sh, as a round starts its sides: `command` runs once the
  /// server answers. `seed` is the --seed-home when it is given. The side's trial.sh is the repository's own, which
  /// serves the world's checkout (CHARLIEBOT_REPO_ROOT) with the release's CLI as its kit CLI. The side takes the
  /// world's scratch bench lock and names a marker root of its own, which the guard removes when this call returns.
  fn trial_side(&self, seed: Option<&Path>, command: &[&str]) -> Run {
    let _serial = TRIAL_RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let direction = format!("seedhome_{}", std::process::id());
    let _marker_root = MarkerRoot::new(&direction);
    // The side's binary check reads this record: the binary is built from the side's own commit.
    fs::write(self.release.join("charliebot-server.source-commit"), format!("{}\n", self.commit))
      .expect("the server's source record");
    let mut arguments: Vec<OsString> =
      vec!["--serve".into(), "--tree-root".into(), self.tree_root().into()];
    if let Some(seed) = seed {
      arguments.push("--seed-home".into());
      arguments.push(seed.into());
    }
    arguments.extend([
      "--in-caller-scope".into(),
      self.commit.clone().into(),
      self.release.join("charliebot-server").into_os_string(),
      "--".into(),
    ]);
    arguments.extend(command.iter().map(OsString::from));
    let mut env = self.env.clone();
    env.insert("IMPROVE_DIRECTION".to_string(), direction);
    env.insert(
      "BENCH_LOCK_FILE".to_string(),
      self.sandbox.dir("bench").join("bench.lock").display().to_string(),
    );
    // The served checkout is this world's repository. The kit CLI is the release's charliebot: the kit directory's
    // parent, which must exist for the `..` of the path to resolve.
    let kit = self.release.join("kit");
    fs::create_dir_all(&kit).expect("the kit directory");
    env.insert("CHARLIEBOT_REPO_ROOT".to_string(), self.repo.display().to_string());
    env.insert("IMPROVE_KIT_DIR".to_string(), kit.display().to_string());
    let mut side = harness::command(harness::repo_root().join("dev/improve/trial-side.sh"), &env);
    side.args(arguments);
    harness::run(&mut side)
  }

  /// The arguments of one serve trial in the caller's scope: the script's path, then the tree root, the seed, the
  /// commit, the server and the command after `--`. The program that runs them is bash.
  fn serve_arguments(
    &self,
    tree_root: &Path,
    seed: &Path,
    server: &Path,
    command: &[&str],
  ) -> Vec<OsString> {
    let mut arguments: Vec<OsString> = vec![
      self.repo.join("scripts/release/trial.sh").into_os_string(),
      "--serve".into(),
      "--tree-root".into(),
      tree_root.into(),
      "--seed-home".into(),
      seed.into(),
      "--in-caller-scope".into(),
      self.commit.clone().into(),
      server.into(),
      "--".into(),
    ];
    arguments.extend(command.iter().map(OsString::from));
    arguments
  }

  /// One serve trial started without waiting for it: its port range is `port` alone, and `server` is its server binary,
  /// with the CLI beside it. The caller reads the output once the trial ends.
  fn spawn_serve_on_port(
    &self,
    tree_root: &Path,
    port: u16,
    server: &Path,
    command: &[&str],
  ) -> Child {
    self.spawn_serve_on_ports(tree_root, port, port, server, command)
  }

  /// One serve trial over this world's whole range, so the helper chooses and holds the actual port.
  fn spawn_serve_in_world_range(&self, tree_root: &Path, server: &Path, command: &[&str]) -> Child {
    let min = self.env["TRIAL_PORT_MIN"].parse().expect("the world's trial range minimum");
    let max = self.env["TRIAL_PORT_MAX"].parse().expect("the world's trial range maximum");
    self.spawn_serve_on_ports(tree_root, min, max, server, command)
  }

  fn spawn_serve_on_ports(
    &self,
    tree_root: &Path,
    min: u16,
    max: u16,
    server: &Path,
    command: &[&str],
  ) -> Child {
    let mut trial = harness::command("bash", &self.env);
    trial
      .env("TRIAL_PORT_MIN", min.to_string())
      .env("TRIAL_PORT_MAX", max.to_string())
      .arg(self.repo.join("scripts/release/trial.sh"))
      .args(["--serve", "--in-caller-scope", "--tree-root"])
      .arg(tree_root)
      .arg(&self.commit)
      .arg(server)
      .arg("--")
      .args(command)
      .stdout(Stdio::piped())
      .stderr(Stdio::piped());
    harness::spawn(&mut trial)
  }

  /// One serve trial without --tree-root: its tree goes under this world's TMPDIR.
  fn serve_default_tree(&self, command: &[&str]) -> Run {
    let _serial = TRIAL_RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut trial = harness::command("bash", &self.env);
    trial
      .arg(self.repo.join("scripts/release/trial.sh"))
      .args(["--serve", "--in-caller-scope"])
      .arg(&self.commit)
      .arg(self.release.join("charliebot-server"))
      .arg("--")
      .args(command);
    harness::run(&mut trial)
  }
}

/// Applies `edit` to the object of the one run record of the seed that has no `ended_at`, then writes the record back.
fn edit_unsettled_run(seed: &Path, edit: impl FnOnce(&mut Map<String, Value>)) {
  let mut unsettled = Vec::new();
  for session in fs::read_dir(seed).expect("the seed's session directories") {
    let runs = session.expect("a session directory entry").path().join("data").join("runs");
    if !runs.is_dir() {
      continue;
    }
    for run in fs::read_dir(&runs).expect("a session's run directory") {
      let metadata = run.expect("a run directory entry").path().join("metadata.json");
      let record: Value = serde_json::from_slice(&fs::read(&metadata).expect("a run record"))
        .expect("a run record JSON");
      if record["ended_at"].is_null() {
        unsettled.push((metadata, record));
      }
    }
  }
  assert_eq!(unsettled.len(), 1, "the seed's unsettled run records");
  let (metadata, mut record) = unsettled.remove(0);
  edit(record.as_object_mut().expect("a run record object"));
  fs::write(&metadata, serde_json::to_vec_pretty(&record).expect("the run record JSON"))
    .expect("the run record");
}

/// The default tree of a trial of `commit` by this user under `tmp`: the user's id and the commit's first 12 hex.
fn default_tree(tmp: &Path, commit: &str) -> PathBuf {
  let uid = fs::metadata(tmp).expect("the TMPDIR").uid();
  tmp.join(format!("charliebot-release-trial-{uid}-{}", &commit[..12]))
}

/// The socket-path limit that trial.sh enforces; the script owns the budget.
fn trial_socket_path_limit() -> usize {
  let script = fs::read_to_string(harness::repo_root().join("scripts/release/trial.sh"))
    .expect("the trial script");
  let limits: Vec<_> = script
    .lines()
    .filter_map(|line| line.trim().strip_prefix("readonly SUN_PATH_LIMIT="))
    .collect();
  assert_eq!(limits.len(), 1, "trial.sh owns one socket-path limit");
  limits[0].parse().expect("a numeric trial socket-path limit")
}

/// The uid that the preflight's id stub answers: six digits, the length of the round host's uid. The uid enters the
/// socket paths only through tmux's `tmux-<uid>` directory, so the budget is checked at this length.
const PREFLIGHT_UID: &str = "999999";

/// The CLI beside the server: the verbs that the trial calls before its server starts. Any other verb fails the trial.
/// Its `--help` lists serve-on-free-port, the verb a side built from a current commit has, so the side passes the
/// preflight's side CLI check. `release-helper endpoint-option` reads the live home and resolves its target through the
/// live server, so with PREFLIGHT_SERVER=down it fails as the CLI fails when no server runs.
const CLI_STUB: &str = r#"#!/usr/bin/env bash
case "$*" in
  'release-helper --help')
    printf '%s\n' '  serve-on-free-port MIN MAX CONFIG_PATH SERVER [SERVER_ARGS...]' '  xattr PATH NAME' \
      '  endpoint-option HOME CALL_CLASS' '  session-weights CONFIG_PATH' '  credential-key CREDENTIALS_PATH SECTION' \
      '  free-port MIN MAX' '  redact-stdin'
    ;;
  'config get --help') exit 0 ;;
  'config get server.enable_local_work_guard') echo false ;;
  'release-helper endpoint-option '*)
    if [[ ${PREFLIGHT_SERVER:-up} == down ]]; then
      echo 'release-helper endpoint-option: cannot resolve backends.calls.probe member claude-code-deepseek-flash: [Errno 111] Connection refused on http://localhost:18498' >&2
      exit 1
    fi
    echo '{"option":{"id":"stub","model":"m","api_base":"http://127.0.0.1:9/v1"}}' ;;
  'release-helper credential-key '*) echo stub-key ;;
  'release-helper session-weights '*) printf 'true\ntrue\n' ;;
  'release-helper stand-in-options '*) printf -- '- id: stub-stand-in\n  type: cc-claude\n  model: stub-model\n' ;;
  'release-helper disable-cron-tasks '*) printf 'memory-curator\nstub-stand-in\n' ;;
  'release-helper free-port '*) echo 18650 ;;
  'release-helper serve-on-free-port '*)
    printf 'trial_listener_port=%s\n' "$3"
    exec "${@:6}"
    ;;
  'release-helper redact-stdin') cat ;;
  *) echo "charliebot stub: unexpected arguments: $*" >&2; exit 1 ;;
esac
"#;

/// The inputs of the socket preflight: a throwaway repository whose origin/main names its commit, the trial script, a
/// CLI beside a server stand-in, and stubs for charlie-code and id. The stand-in is a copy of /bin/true, so a trial
/// that passes the preflight stops at its server start with exit 1.
struct PreflightWorld {
  sandbox: Sandbox,
  repo: PathBuf,
  env: Env,
  commit: String,
  server: PathBuf,
}

impl PreflightWorld {
  fn new() -> Self {
    let sandbox = Sandbox::new();
    let repo = sandbox.dir("repo");
    fs::create_dir_all(repo.join("scripts/release")).expect("the script directory");
    copy_trial_scripts(&repo);
    fs::write(repo.join("README.md"), "preflight\n").expect("the README");
    let mut env = sandbox.env();
    for (name, value) in [
      ("GIT_AUTHOR_NAME", "preflight-test"),
      ("GIT_AUTHOR_EMAIL", "preflight-test@example.invalid"),
      ("GIT_COMMITTER_NAME", "preflight-test"),
      ("GIT_COMMITTER_EMAIL", "preflight-test@example.invalid"),
      ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ] {
      env.insert(name.to_string(), value.to_string());
    }
    git(&env, &repo, &["init", "-q", "-b", "main"]);
    git(&env, &repo, &["add", "."]);
    git(&env, &repo, &["commit", "-q", "-m", "the preflight commit"]);
    let commit = git(&env, &repo, &["rev-parse", "HEAD"]);
    git(&env, &repo, &["update-ref", "refs/remotes/origin/main", &commit]);

    let release = sandbox.dir("release");
    harness::copy_file(Path::new("/bin/true"), &release.join("charliebot-server"));
    harness::write_executable(&release.join("charliebot"), CLI_STUB);
    sandbox.stub("charlie-code", "exit 0\n");
    // The id stub answers the uid that each trial sets in PREFLIGHT_UID, so one world can play two users.
    sandbox.stub(
      "id",
      "[[ $* == -u ]] || { echo \"id stub: unexpected arguments: $*\" >&2; exit 1; }\necho \"$PREFLIGHT_UID\"\n",
    );
    env.insert("CHARLIEBOT_HOME".to_string(), sandbox.dir("live-home").display().to_string());
    env.insert(
      "CHARLIEBOT_RELEASE_RUN_DIR".to_string(),
      sandbox.dir("evidence").display().to_string(),
    );
    let server = release.join("charliebot-server");
    Self { sandbox, repo, env, commit, server }
  }

  /// Commits an empty change on the world's HEAD and returns its sha: a second commit that origin/main does not name.
  fn commit_again(&self) -> String {
    git(
      &self.env,
      &self.repo,
      &["commit", "-q", "--allow-empty", "-m", "the second preflight commit"],
    );
    git(&self.env, &self.repo, &["rev-parse", "HEAD"])
  }

  /// One trial of the world's commit by the preflight's uid, with `tmpdir` as its TMPDIR and `options` between --serve
  /// and the commit.
  fn trial(&self, tmpdir: &Path, options: &[&str]) -> Run {
    self.trial_of(&self.commit, PREFLIGHT_UID, tmpdir, options)
  }

  /// One trial of `commit` by the user `uid`, with `tmpdir` as its TMPDIR and `options` between --serve and the commit.
  fn trial_of(&self, commit: &str, uid: &str, tmpdir: &Path, options: &[&str]) -> Run {
    self.trial_in(commit, uid, tmpdir, options, &[])
  }

  /// One trial of the world's commit by the preflight's uid, with `extra` set in its environment beside the world's
  /// variables, as a round's runner sets them for its agent.
  fn trial_with(&self, tmpdir: &Path, options: &[&str], extra: &[(&str, &str)]) -> Run {
    self.trial_in(&self.commit, PREFLIGHT_UID, tmpdir, options, extra)
  }

  fn trial_in(
    &self,
    commit: &str,
    uid: &str,
    tmpdir: &Path,
    options: &[&str],
    extra: &[(&str, &str)],
  ) -> Run {
    let mut env = self.env.clone();
    env.insert("TMPDIR".to_string(), tmpdir.display().to_string());
    env.insert("PREFLIGHT_UID".to_string(), uid.to_string());
    for (name, value) in extra {
      env.insert(name.to_string(), value.to_string());
    }
    let mut command = harness::command("bash", &env);
    command
      .arg(self.repo.join("scripts/release/trial.sh"))
      .arg("--serve")
      .args(options)
      .arg(commit)
      .arg(&self.server)
      .args(["--", "true"]);
    harness::run(&mut command)
  }
}

/// Asserts that the preflight passed `socket` and printed its byte count, which is under the socket-path limit.
fn assert_socket_passes(run: &Run, socket: &str) {
  let line = format!("PREFLIGHT PASS socket: {socket} ({} bytes)", socket.len());
  assert!(run.stdout.contains(&line), "the preflight did not pass {socket}: {}", run.describe());
}

/// The suffix of a Chrome singleton socket under a temp root: the mkdtemp directory that the preflight measures.
const CHROME_SOCKET_SUFFIX: &str = "/org.chromium.Chromium.XXXXXX/SingletonSocket";

/// The temp root that a Chrome socket path names under `parent`: `<parent>/t-` and 12 hex digits, the name that
/// trial.sh gives the default temp root.
fn temp_root_of(socket: &str, parent: &Path) -> String {
  let root = socket
    .strip_suffix(CHROME_SOCKET_SUFFIX)
    .unwrap_or_else(|| panic!("not a Chrome socket path: {socket}"));
  let key = root
    .strip_prefix(&format!("{}/t-", parent.display()))
    .unwrap_or_else(|| panic!("the temp root is not t-<key> under {}: {socket}", parent.display()));
  assert!(
    key.len() == 12 && key.bytes().all(|byte| byte.is_ascii_hexdigit()),
    "the temp root key is not 12 hex digits: {socket}"
  );
  root.to_string()
}

/// The Chrome socket path that a trial's preflight passed.
fn passed_chrome_socket(run: &Run) -> String {
  run
    .stdout
    .lines()
    .find_map(|line| {
      let (path, _) = line.strip_prefix("PREFLIGHT PASS socket: ")?.rsplit_once(" (")?;
      path.ends_with(CHROME_SOCKET_SUFFIX).then(|| path.to_string())
    })
    .unwrap_or_else(|| panic!("the preflight passed no Chrome socket: {}", run.describe()))
}

/// One round's scope TMPDIR shape: `scope.<8 characters>` under `/tmp/improve-<direction>-tmp`. A random direction
/// component of the same byte length keeps this test's parent private while preserving the round's path length.
struct RoundScope {
  scope: TempRoot,
  _round_dir: TempRoot,
}

impl RoundScope {
  fn new(direction: &str) -> Self {
    let round_dir = TempRoot::in_dir(
      Builder::new().prefix("improve-").rand_bytes(direction.len()).suffix("-tmp"),
      Path::new("/tmp"),
    );
    let scope = TempRoot::in_dir(Builder::new().prefix("scope.").rand_bytes(8), round_dir.path());
    let expected_path =
      format!("/tmp/improve-{}-tmp/scope.{}", "x".repeat(direction.len()), "x".repeat(8));
    assert_eq!(
      scope.path().to_str().expect("the round TMPDIR is UTF-8").len(),
      expected_path.len()
    );
    Self { scope, _round_dir: round_dir }
  }

  fn path(&self) -> &Path {
    self.scope.path()
  }
}

/// A temp root whose Chrome socket path is past the limit refuses the run with exit 2, names the socket and its byte
/// count, and writes nothing under the TMPDIR. The run starts the preflight script, which takes about 0.1 s alone
/// on a rust-test runner, so the test is an integration test: the rust-integration job runs it on main pushes.
#[test]
#[ignore = "integration"]
fn test_trial_preflight_refuses_a_long_tmpdir_and_names_the_chrome_socket() {
  let world = PreflightWorld::new();
  let base = world.sandbox.dir(&format!("long-{}", "directory-".repeat(8)));

  let run = world.trial(&base, &["--in-caller-scope"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("socket path must stay under 108 bytes"), "{}", run.describe());
  let refused = run
    .stderr
    .lines()
    .find(|line| line.contains(CHROME_SOCKET_SUFFIX))
    .unwrap_or_else(|| panic!("the refusal names no Chrome socket: {}", run.describe()));
  let (socket, count) = refused
    .rsplit_once(": ")
    .and_then(|(_, rest)| rest.rsplit_once(" ("))
    .unwrap_or_else(|| panic!("the refusal gives no socket and byte count: {refused}"));
  // The socket is the default temp root's Chrome socket under the base: `<base>/t-<12 hex>` and the suffix.
  temp_root_of(socket, &base);
  assert_eq!(count, format!("{} bytes)", socket.len()), "{}", run.describe());
  assert_eq!(
    fs::read_dir(&base).expect("the base").count(),
    0,
    "the refused run wrote into {}",
    base.display()
  );
}

/// The probe answer that a round's launcher ships with its launch: the option of `backends.calls.probe`, with the
/// endpoint and the credential name the trial's charlie-code option takes. The answer holds no key.
const SHIPPED_PROBE_ANSWER: &str = r#"{"option":{"id":"shipped-probe","label":"Shipped probe","type":"charlie-code","model":"shipped-probe-model","api_base":"http://127.0.0.1:9/v1","credential":"shipped-probe-credential"}}"#;

fn mock_home() -> PathBuf {
  harness::built_binary("mock-home")
}

/// The command that reads a seeded home back: `mock-home check` against the server that the trial started.
const CHECK_SERVED_HOME: &[&str] =
  &["sh", "-c", "\"$MOCK_HOME_TOOL\" check \"$MOCK_HOME_SEED\" \"$CHARLIEBOT_SERVE_URL\""];

#[test]
#[ignore = "integration"]
fn test_trial_starts_from_a_live_home_with_only_config_star() {
  let world = ServeWorld::with_live_config(true);
  // The live config switches the guard off and leaves both session-weight switches at their default.
  let run = world.serve_default_tree(&["sh", "-c", r#"cat "$CHARLIEBOT_HOME/config.yaml""#]);
  assert_eq!(run.code, 0, "{}", run.describe());
  for line in ["enable_session_cpu_weight: true", "enable_local_work_guard: false"] {
    assert!(run.stdout.contains(line), "{}", run.describe());
  }
}

#[test]
#[ignore = "integration"]
fn test_trial_refuses_a_live_probe_key_written_as_a_reference() {
  let world = ServeWorld::new();
  fs::write(
    world.live_home.join("credentials.yaml"),
    "serve-test:\n  api_key: op://Vault/Item/key\n",
  )
  .expect("the live credentials");
  let seed = world.seed_home("seed", "1");

  let run = world.serve(world.tree_root(), &seed, &["true"]);

  assert_ne!(run.code, 0, "{}", run.describe());
  let refusal = "credentials.serve-test.api_key is a 1Password reference";
  assert!(run.stderr.contains(refusal) || run.stdout.contains(refusal), "{}", run.describe());
}

/// The serve command's PATH pairing probe: it prints how each bare name resolves inside the command, and where the
/// mock-home link lands. Decoys stand first on the caller's PATH, so the command's own resolution shows which rule won.
const RESOLVE_SERVE_NAMES: &str = "m=$(command -v mock-home); t=$(readlink -f \"$m\"); \
  c=$(command -v charliebot); \
  printf 'mock-home=%s\\nmock-home-target=%s\\ncharliebot=%s\\n' \"$m\" \"$t\" \"$c\"";

/// The command of a trial side's driver stand-in: it prints the IMPROVE_MOCK_HOME that the trial exported to it.
const PRINT_IMPROVE_MOCK_HOME: &str = r#"printf 'IMPROVE_MOCK_HOME=%s\n' "$IMPROVE_MOCK_HOME""#;

/// A serve trial whose --helper-cli lacks the xattr verb refuses in its preflight with exit 2, and names xattr, before
/// any server starts. The stub is the release CLI with that one usage line removed; every other call reaches the real
/// CLI, so the refusal is the helper check's alone.
#[test]
#[ignore = "integration"]
fn test_trial_helper_cli_without_xattr_refuses_by_name() {
  let world = PreflightWorld::new();
  let real = harness::built_binary("charliebot");
  let helper = world.sandbox.dir("helper").join("charliebot");
  harness::write_executable(
    &helper,
    format!(
      "#!/usr/bin/env bash\nif [[ $1 == release-helper && $2 == --help ]]; then\n  '{}' release-helper --help | grep -v '^  xattr '\n  exit 0\nfi\nexec '{}' \"$@\"\n",
      real.display(),
      real.display(),
    ),
  );
  let tmpdir = world.sandbox.dir("tmp");
  let run = world.trial_with(
    &tmpdir,
    &["--helper-cli", helper.to_str().expect("the helper path is UTF-8")],
    &[],
  );

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("lacks the kit-role verb xattr"), "{}", run.describe());
  assert!(
    !run.stdout.contains("FAIL serve Startup"),
    "the trial reached its server start: {}",
    run.describe()
  );
}

/// The command that reads the chat page's status. `/?session=` is the chat shell: it renders without redirecting to a
/// session row, so the page reaches the new-session target that the chat route reads.
const CHAT_PAGE_STATUS: &[&str] = &[
  "sh",
  "-c",
  r#"printf 'CHAT_PAGE %s\n' "$(curl -s -o /dev/null -w '%{http_code}' -H "$CHARLIEBOT_SERVE_AUTH_HEADER" "$CHARLIEBOT_SERVE_URL/?session=")""#,
];

/// The command that saves the usage page of the trial's server to the file its argument names. `-f` fails on a status
/// the page does not answer with, so the command fails with the page.
const FETCH_USAGE_PAGE: &str =
  r#"curl -s -f -H "$CHARLIEBOT_SERVE_AUTH_HEADER" "$CHARLIEBOT_SERVE_URL/token-usage" -o "$1""#;

/// The first line of trial.sh that starts with `prefix`.
fn trial_line(prefix: &str) -> String {
  let script = fs::read_to_string(harness::repo_root().join("scripts/release/trial.sh"))
    .expect("the trial script");
  script
    .lines()
    .find(|line| line.starts_with(prefix))
    .unwrap_or_else(|| panic!("trial.sh has a line starting with {prefix}"))
    .to_string()
}

/// The names of the entries of `dir`, sorted.
fn sorted_names(dir: &Path) -> Vec<String> {
  let mut names: Vec<String> = fs::read_dir(dir)
    .expect("the directory")
    .map(|entry| {
      entry.expect("a directory entry").file_name().into_string().expect("a UTF-8 entry name")
    })
    .collect();
  names.sort();
  names
}

/// Runs trial.sh's `copy_seed_sessions` over the seed `seed`, into the trial home `home`. The driver takes the request
/// directory's name from trial.sh and sets the sessions directory the script builds under the trial home.
fn run_copy_seed_sessions(sandbox: &Sandbox, seed: &Path, home: &Path) -> Run {
  let driver = sandbox.root().join("copy-seed-sessions.sh");
  fs::write(
    &driver,
    format!(
      "source {}\n{}\n{}copy_seed_sessions\n",
      harness::repo_root().join("scripts/release/free-floor.sh").display(),
      trial_line("readonly HOST_AUTH_REQUESTS_DIR_NAME="),
      trial_function("copy_seed_sessions")
    ),
  )
  .expect("the driver script");

  let mut env = sandbox.env();
  env.insert("SEED_HOME".to_string(), seed.display().to_string());
  env.insert("TRIAL_CB_HOME".to_string(), home.display().to_string());
  env.insert("SESSIONS_DIR".to_string(), home.join("sessions").display().to_string());
  env.insert("FREE_FLOOR_MIB".to_string(), "0".to_string());
  env.insert("CP_ARG_LOG".to_string(), sandbox.root().join("cp-args.log").display().to_string());
  let mut command = harness::command("bash", &env);
  command.arg(&driver);
  harness::run(&mut command)
}

/// The real `cp` on this test process's PATH — the test's PATH holds no stub directory, so the first `cp` found is
/// the system one. The cp-counting stub execs it, so the copy under test still runs the real cp.
fn real_cp() -> PathBuf {
  let path = std::env::var_os("PATH").expect("PATH is set");
  std::env::split_paths(&path)
    .map(|directory| directory.join("cp"))
    .find(|candidate| candidate.is_file())
    .expect("a cp is on PATH")
}

/// Installs a `cp` stub that appends each call's argument list to the log `$CP_ARG_LOG` names — one `@@CALL@@`
/// marker, then one argument per line — and execs the real cp, so the copy runs unchanged while the test counts the
/// cp processes and reads their argument lists.
fn install_cp_arg_log(sandbox: &Sandbox) {
  sandbox.stub(
    "cp",
    &format!(
      "{{ printf '@@CALL@@\\n'; printf '%s\\n' \"$@\"; }} >>\"$CP_ARG_LOG\"\nexec \"{}\" \"$@\"\n",
      real_cp().display()
    ),
  );
}

/// The argument lists the cp-counting stub logged, one `Vec` of arguments per `@@CALL@@` marker.
fn cp_arg_calls(log: &Path) -> Vec<Vec<String>> {
  fs::read_to_string(log)
    .expect("the cp argument log")
    .split("@@CALL@@\n")
    .filter(|call| !call.is_empty())
    .map(|call| call.lines().map(str::to_string).collect())
    .collect()
}

/// The cp calls that copy session directories: their last argument is the sessions directory with the trailing
/// slash `copy_seed_sessions` passes. The seed's dot-prefixed items copy through other destinations.
fn session_copy_calls<'a>(calls: &'a [Vec<String>], sessions_dir: &Path) -> Vec<&'a Vec<String>> {
  let destination = format!("{}/", sessions_dir.display());
  calls.iter().filter(|call| call.last() == Some(&destination)).collect()
}

/// The argument byte budget one `cp -a` call of `copy_seed_sessions` may carry, read from the function's own text
/// so the batching assertions follow the constant the script sets.
fn seed_copy_arg_budget() -> usize {
  let function = trial_function("copy_seed_sessions");
  let at = function.find("cp_arg_budget=").expect("copy_seed_sessions sets cp_arg_budget");
  function[at + "cp_arg_budget=".len()..]
    .chars()
    .take_while(|c| c.is_ascii_digit())
    .collect::<String>()
    .parse()
    .expect("cp_arg_budget is a whole number of bytes")
}

/// Assert `copy` is `seed`'s exact tree: the same names, file types, permission bits, mtimes, link targets and
/// file contents at every level.
fn assert_same_tree(seed: &Path, copy: &Path) {
  let seed_md =
    fs::symlink_metadata(seed).unwrap_or_else(|e| panic!("stat {}: {e}", seed.display()));
  let copy_md =
    fs::symlink_metadata(copy).unwrap_or_else(|e| panic!("stat {}: {e}", copy.display()));
  assert_eq!(seed_md.is_dir(), copy_md.is_dir(), "directory-ness of {}", seed.display());
  assert_eq!(
    seed_md.file_type().is_symlink(),
    copy_md.file_type().is_symlink(),
    "symlink-ness of {}",
    seed.display()
  );
  assert_eq!(seed_md.is_file(), copy_md.is_file(), "file-ness of {}", seed.display());
  assert_eq!(
    seed_md.permissions().mode() & 0o7777,
    copy_md.permissions().mode() & 0o7777,
    "permission bits of {}",
    seed.display()
  );
  assert_eq!(
    seed_md.modified().expect("the seed mtime"),
    copy_md.modified().expect("the copy mtime"),
    "mtime of {}",
    seed.display()
  );
  assert_ne!(
    (seed_md.dev(), seed_md.ino()),
    (copy_md.dev(), copy_md.ino()),
    "{} shares an inode with its seed",
    seed.display()
  );
  if seed_md.is_dir() {
    let seed_names: BTreeSet<OsString> = fs::read_dir(seed)
      .expect("the seed directory")
      .map(|entry| entry.expect("a seed entry").file_name())
      .collect();
    let copy_names: BTreeSet<OsString> = fs::read_dir(copy)
      .expect("the copy directory")
      .map(|entry| entry.expect("a copy entry").file_name())
      .collect();
    assert_eq!(seed_names, copy_names, "entries of {}", seed.display());
    for name in &seed_names {
      assert_same_tree(&seed.join(name), &copy.join(name));
    }
  } else if seed_md.file_type().is_symlink() {
    assert_eq!(
      fs::read_link(seed).expect("the seed link"),
      fs::read_link(copy).expect("the copy link"),
      "link target of {}",
      seed.display()
    );
  } else {
    assert_eq!(
      fs::read(seed).expect("the seed file"),
      fs::read(copy).expect("the copy file"),
      "content of {}",
      seed.display()
    );
  }
}

/// The hard-link classes of `root`'s regular files: each class is the set of relative paths that share one
/// (device, inode). Two trees match when their class sets match — the same files stay linked together, whatever
/// inode numbers the copy received. Symlinks and directories take no part: a link is a separate inode and a
/// directory cannot be hard-linked.
fn hard_link_classes(root: &Path) -> BTreeSet<BTreeSet<PathBuf>> {
  fn walk(dir: &Path, root: &Path, classes: &mut BTreeMap<(u64, u64), BTreeSet<PathBuf>>) {
    for entry in fs::read_dir(dir).expect("a tree directory") {
      let path = entry.expect("a tree entry").path();
      let meta = fs::symlink_metadata(&path).expect("tree entry metadata");
      let rel = path.strip_prefix(root).expect("the entry is under the root").to_path_buf();
      if meta.is_dir() {
        walk(&path, root, classes);
      } else if meta.file_type().is_file() {
        classes.entry((meta.dev(), meta.ino())).or_default().insert(rel);
      }
    }
  }
  let mut classes = BTreeMap::new();
  walk(root, root, &mut classes);
  classes.into_values().collect()
}

/// A minimal session directory under `seed`: a log hard-linked into its run record's directory, the run record
/// itself, a fixed old mtime and a restrictive mode on the log, and a symlink, so the copy check covers content,
/// type, permission bits, mtime preservation and the session's internal hard-link relation.
fn write_seed_session(seed: &Path, name: &str) {
  let dir = seed.join(name);
  let data = dir.join("data");
  fs::create_dir_all(data.join("runs/run-1")).expect("the session's run directory");
  let log = data.join("chat_events.jsonl");
  fs::write(&log, format!("{name}\n")).expect("the session log");
  let time = UNIX_EPOCH + Duration::from_secs(1_500_000_000);
  File::open(&log)
    .and_then(|handle| handle.set_times(FileTimes::new().set_modified(time)))
    .expect("the session log's mtime");
  fs::set_permissions(&log, Permissions::from_mode(0o600)).expect("the session log's mode");
  fs::hard_link(&log, data.join("runs/run-1/events.jsonl")).expect("the session's hard link");
  fs::write(data.join("runs/run-1/metadata.json"), "{\"ended_at\":null}\n")
    .expect("the run record");
  symlink("chat_events.jsonl", data.join("latest")).expect("the session symlink");
  fs::write(dir.join("metadata.json"), format!("{{\"id\":\"{name}\"}}\n"))
    .expect("the session metadata");
}

/// trial.sh names the seed's request directory as the server's DIR_NAME in sudo_store.rs names it, without the dot the
/// seed root adds. The seed copy finds the request directory under that name only, so a rename on either side fails
/// this test. It runs in every pull request's test pass: a change to DIR_NAME alone selects no integration suite.
#[test]
fn test_trial_request_dir_name_matches_the_server_constant() {
  let store = fs::read_to_string(
    harness::repo_root().join("rust/crates/features/host_auth/src/sudo_store.rs"),
  )
  .expect("the sudo store source");
  let server_line = store
    .lines()
    .find(|line| line.starts_with("pub const DIR_NAME: &str = "))
    .expect("sudo_store.rs defines DIR_NAME");
  let server_name = server_line.split('"').nth(1).expect("DIR_NAME is a string literal");
  let script_line = trial_line("readonly HOST_AUTH_REQUESTS_DIR_NAME=");
  let script_name = script_line.split('=').nth(1).expect("the script's request directory name");

  assert_eq!(
    script_name, server_name,
    "trial.sh and sudo_store.rs name the request directory differently"
  );
}

/// A seed with two session directories and its dot-prefixed request directory `.host_auth_requests`. The sessions
/// directory takes the two sessions alone, and the trial home takes the request directory's files, byte for byte.
#[test]
#[ignore = "integration"]
fn test_trial_seed_copy_places_the_request_dir_at_the_profile_home_root() {
  let sandbox = Sandbox::new();
  let seed = sandbox.dir("seed");
  let home = sandbox.dir("home/.charliebot");
  for session in [LIVE_SESSION, SETTLED_SESSION] {
    let log = seed.join(session).join("data/chat_events.jsonl");
    fs::create_dir_all(log.parent().expect("the session's data directory")).expect("the session");
    fs::write(&log, format!("{session}\n")).expect("the session log");
  }
  let requests = seed.join(".host_auth_requests");
  fs::create_dir_all(&requests).expect("the request directory");
  let request_id = "cccccccc-3333-4333-8333-333333333333";
  fs::write(
    requests.join(format!("{request_id}.json")),
    format!("{{\"id\":\"{request_id}\",\"status\":\"pending\"}}\n"),
  )
  .expect("the request file");

  let run = run_copy_seed_sessions(&sandbox, &seed, &home);

  assert_eq!(run.code, 0, "{}", run.describe());
  let sessions = home.join("sessions");
  assert_eq!(sorted_names(&sessions), [LIVE_SESSION, SETTLED_SESSION], "{}", run.describe());
  let copied = home.join("host_auth_requests");
  let request_names = sorted_names(&requests);
  assert_eq!(sorted_names(&copied), request_names, "{}", run.describe());
  for name in &request_names {
    assert_eq!(
      fs::read(copied.join(name)).expect("the copied request"),
      fs::read(requests.join(name)).expect("the seed's request"),
      "{}",
      run.describe()
    );
  }
  for session in [LIVE_SESSION, SETTLED_SESSION] {
    let log = Path::new(session).join("data/chat_events.jsonl");
    assert_eq!(
      fs::read(sessions.join(&log)).expect("the copied session log"),
      fs::read(seed.join(&log)).expect("the seed's session log"),
      "{}",
      run.describe()
    );
  }
}

/// A seed with session directories — names with spaces and shell metacharacters included — and every dot-prefixed
/// item the copy places: the request directory, one cron task, the three boot files, plus a dot entry the copy must
/// not take. One `cp -a` call carries every session directory, the result tree matches the seed entry for entry,
/// and each dot-prefixed item lands where the trial home reads it.
#[test]
#[ignore = "integration"]
fn test_trial_seed_copy_batches_sessions_and_places_every_seed_item() {
  let sandbox = Sandbox::new();
  install_cp_arg_log(&sandbox);
  let seed = sandbox.dir("seed");
  let home = sandbox.dir("home/.charliebot");
  let session_names = [
    LIVE_SESSION.to_string(),
    SETTLED_SESSION.to_string(),
    "sess with space".to_string(),
    "sess;$(touch PWNED)".to_string(),
    "sess`tick`".to_string(),
    "sess\"quo'te".to_string(),
    "sess*star?".to_string(),
  ];
  for name in &session_names {
    write_seed_session(&seed, name);
  }
  let requests = seed.join(".host_auth_requests");
  fs::create_dir_all(&requests).expect("the request directory");
  fs::write(requests.join("req.json"), "{\"id\":\"req\",\"status\":\"pending\"}\n")
    .expect("the request file");
  let cron = seed.join(".cron.d");
  fs::create_dir_all(&cron).expect("the cron directory");
  fs::write(cron.join("task-a.yaml"), "name: task-a\n").expect("the cron task");
  fs::write(cron.join("notes.txt"), "not a task\n").expect("a non-task file");
  for boot in ["boot_recovery.json", "boot_skip_proof.json", "boot_trigger_index.json"] {
    fs::write(seed.join(boot), format!("{{\"file\":\"{boot}\"}}\n")).expect("the boot file");
  }
  fs::create_dir_all(seed.join(".unrelated/inner")).expect("the unrelated dot directory");
  fs::write(seed.join(".unrelated/inner/f"), "x\n").expect("the unrelated file");
  fs::write(seed.join(".unrelated_file"), "x\n").expect("the unrelated dot file");

  let run = run_copy_seed_sessions(&sandbox, &seed, &home);

  assert_eq!(run.code, 0, "{}", run.describe());
  let sessions_dir = home.join("sessions");
  let mut expected_names = session_names.to_vec();
  expected_names.sort();
  assert_eq!(sorted_names(&sessions_dir), expected_names, "{}", run.describe());
  for name in &session_names {
    assert_same_tree(&seed.join(name), &sessions_dir.join(name));
    let seed_classes = hard_link_classes(&seed.join(name));
    assert!(
      seed_classes.iter().any(|class| class.len() > 1),
      "the seed session {name} holds a hard link"
    );
    assert_eq!(
      seed_classes,
      hard_link_classes(&sessions_dir.join(name)),
      "hard-link classes of {name}"
    );
  }
  // The dot-prefixed items land where the trial home reads them.
  assert_same_tree(&requests, &home.join("host_auth_requests"));
  assert_eq!(
    fs::read_to_string(home.join("config.d/cron.d/task-a.yaml")).expect("the copied cron task"),
    "name: task-a\n"
  );
  assert!(!home.join("config.d/cron.d/notes.txt").exists(), "a non-yaml cron file is not copied");
  for boot in ["boot_recovery.json", "boot_skip_proof.json", "boot_trigger_index.json"] {
    assert_eq!(
      fs::read(seed.join(boot)).expect("the seed boot file"),
      fs::read(home.join("state").join(boot)).expect("the copied boot file"),
      "{boot}"
    );
  }
  // A dot entry the copy does not name goes nowhere.
  assert!(!home.join(".unrelated").exists(), "{}", run.describe());
  assert!(!home.join("sessions/.unrelated").exists(), "{}", run.describe());
  assert!(!home.join(".unrelated_file").exists(), "{}", run.describe());
  assert!(!sandbox.root().join("PWNED").exists(), "a session name never runs: {}", run.describe());

  // One cp call carried every session directory; the dot-prefixed items keep their per-file copies — the request
  // directory, the one cron task and the three boot files make five more calls.
  let calls = cp_arg_calls(&sandbox.root().join("cp-args.log"));
  let session_calls = session_copy_calls(&calls, &sessions_dir);
  assert_eq!(session_calls.len(), 1, "one cp call carries the sessions: {calls:?}");
  let call = session_calls[0];
  assert_eq!(call[0], "-a", "the session copy keeps cp -a: {call:?}");
  assert_eq!(call[1], "--", "the session copy keeps cp -a --: {call:?}");
  let mut sources: Vec<String> = call[2..call.len() - 1].to_vec();
  sources.sort();
  let mut expected_sources: Vec<String> =
    session_names.iter().map(|name| seed.join(name).display().to_string()).collect();
  expected_sources.sort();
  assert_eq!(sources, expected_sources, "the one call's sources are the session directories");
  assert_eq!(calls.len(), 6, "five dot-item copies beside the session batch: {calls:?}");
}

/// Enough session directories — with names near the component-length limit — that their paths overflow one `cp -a`
/// argument budget, so the copy splits them across several calls. Every call stays within the budget the script
/// sets, the calls' sources partition the session set exactly, and every copied tree matches its seed.
#[test]
#[ignore = "integration"]
fn test_trial_seed_copy_splits_session_directories_into_bounded_batches() {
  let sandbox = Sandbox::new();
  install_cp_arg_log(&sandbox);
  let seed = sandbox.dir("seed");
  let home = sandbox.dir("home/.charliebot");
  let budget = seed_copy_arg_budget();
  // Names near the 255-byte component limit keep the session count low while the path bytes overflow the budget.
  let stem = format!("sess-{}", "x".repeat(240));
  let entry_bytes = seed.join(format!("{stem}-0000")).display().to_string().len() + 1;
  let count = budget / entry_bytes + 3;
  let mut session_names = Vec::with_capacity(count);
  for index in 0..count {
    let name = format!("{stem}-{index:04}");
    write_seed_session(&seed, &name);
    session_names.push(name);
  }

  let run = run_copy_seed_sessions(&sandbox, &seed, &home);

  assert_eq!(run.code, 0, "{}", run.describe());
  let sessions_dir = home.join("sessions");
  let mut expected_names = session_names.clone();
  expected_names.sort();
  assert_eq!(sorted_names(&sessions_dir), expected_names, "{}", run.describe());
  for name in &session_names {
    assert_same_tree(&seed.join(name), &sessions_dir.join(name));
    let seed_classes = hard_link_classes(&seed.join(name));
    assert!(
      seed_classes.iter().any(|class| class.len() > 1),
      "the seed session {name} holds a hard link"
    );
    assert_eq!(
      seed_classes,
      hard_link_classes(&sessions_dir.join(name)),
      "hard-link classes of {name}"
    );
  }

  let calls = cp_arg_calls(&sandbox.root().join("cp-args.log"));
  let session_calls = session_copy_calls(&calls, &sessions_dir);
  assert!(session_calls.len() >= 2, "the paths overflow one budget: {calls:?}");
  let mut sources = Vec::new();
  for call in &session_calls {
    let bytes: usize = call[2..call.len() - 1].iter().map(|arg| arg.len() + 1).sum();
    assert!(bytes <= budget, "one cp call stays within the {budget}-byte budget: {call:?}");
    sources.extend(call[2..call.len() - 1].iter().cloned());
  }
  sources.sort();
  let mut expected_sources: Vec<String> =
    session_names.iter().map(|name| seed.join(name).display().to_string()).collect();
  expected_sources.sort();
  assert_eq!(
    sources, expected_sources,
    "the calls' sources are the session directories, once each"
  );
}

/// The label the trial configures for the mock home's backend id: the live pool label's length and shape, a group, a
/// tool, a model and the id in parentheses. It names no real model, option, pool or gateway.
const MOCK_BACKEND_LABEL: &str = "Synthetic test group · Mock CLI · Mock model 10.5 (mock-backend)";

/// The JSON value that a chat page assigns to `name`, as in `const BACKEND_POOLS = [...];` or its minified
/// `name=[...]`. The first `name =` whose text parses as a JSON value is the assignment: the page's functions also
/// write `name =` with a variable on the right, and a `==` comparison is not an assignment.
fn page_value(page: &str, name: &str) -> Value {
  page
    .match_indices(name)
    .find_map(|(at, _)| {
      let after_name = page[at + name.len()..].trim_start();
      let rest = after_name.strip_prefix('=')?;
      if rest.starts_with('=') {
        return None;
      }
      let value = Deserializer::from_str(rest).into_iter::<Value>().next()?;
      value.ok()
    })
    .unwrap_or_else(|| panic!("the chat page assigns {name} a JSON value"))
}

/// The text of one `backends` entry of a trial config, from its `- id:` line through the six-space field lines under it.
fn config_entry<'a>(config: &'a str, id: &str) -> &'a str {
  let head = format!("\n    - id: {id}\n");
  let start =
    config.find(&head).unwrap_or_else(|| panic!("the trial config holds {id}: {config}")) + 1;
  let rest = &config[start..];
  let end = rest
    .match_indices('\n')
    .find(|(at, _)| !rest[at + 1..].starts_with("      "))
    .map_or(rest.len(), |(at, _)| at + 1);
  &rest[..end]
}

/// The synthetic voice.talk block that ENABLE_TRIAL_TALK=1 appends to the trial's config.yaml: every value is a
/// stand-in, the endpoint sits under the reserved .invalid domain, and the session is the seed manifest's first one
/// whose directory the seed holds.
fn expected_talk_block(session: &str) -> String {
  format!(
    concat!(
      "voice:\n  talk:\n    trial:\n      session: {session}\n",
      "      model: synthetic-trial-live\n      endpoint: wss://trial-talk.invalid/live\n",
      "      credential: trial_talk.api_key\n"
    ),
    session = session
  )
}

/// Runs `trial` in its own process group and waits at most `limit` for it. A trial still running at the limit has its
/// group killed, so the server it started dies too, and the run's code is -1: the caller's assertions name the hang.
fn run_within(trial: &mut Command, limit: Duration) -> Run {
  trial.process_group(0).stdout(Stdio::piped()).stderr(Stdio::piped());
  let mut child = harness::spawn(trial);
  let deadline = Instant::now() + limit;
  while child.try_wait().expect("the trial's status").is_none() {
    if Instant::now() >= deadline {
      // SAFETY: kill sends SIGKILL to the process group the trial leads, which this test created for it.
      unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
      break;
    }
    thread::sleep(Duration::from_millis(50));
  }
  let output = child.wait_with_output().expect("the trial's output");
  Run {
    code: output.status.code().unwrap_or(-1),
    stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
    stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
  }
}

/// The pid that a serve trial logged for its started server, from its `SERVE PASS Startup ... pid=<pid>` line.
fn started_server_pid(run: &Run) -> String {
  let Some(line) = run.stdout.lines().find(|line| line.starts_with("SERVE PASS Startup")) else {
    panic!("the startup line is missing: {}", run.describe());
  };
  let Some(pid) = line.split_whitespace().find_map(|field| field.strip_prefix("pid=")) else {
    panic!("the server pid is missing: {}", run.describe());
  };
  pid.to_string()
}

/// The port the trial reports after its helper has bound and handed over the listener.
fn started_server_port(run: &Run) -> u16 {
  let line = run
    .stdout
    .lines()
    .find(|line| line.starts_with("SERVE PASS Startup"))
    .expect("the startup line");
  let url =
    line.split_whitespace().find_map(|field| field.strip_prefix("url=")).expect("the startup URL");
  url
    .strip_prefix("http://127.0.0.1:")
    .expect("the startup URL uses the trial's loopback address")
    .parse()
    .expect("the startup port")
}

/// The file that the scope stub counts its ActiveState reads in.
fn scope_state_reads(world: &ServeWorld) -> PathBuf {
  world.sandbox.dir("scope").join("state-reads")
}

/// The ControlGroup of the test scope, under the sandbox's cgroup root.
const SCOPE_CONTROL_GROUP: &str = "/charliebot-test-scope";
/// The memory counters of the test scope, in bytes, apart from its peak.
const SCOPE_CURRENT_BYTES: u64 = 9_663_676_416;
const SCOPE_FILE_BYTES: u64 = 6_442_450_944;
const SCOPE_ANON_BYTES: u64 = 3_221_225_472;
/// The MemoryMax of every serve scope, in bytes.
const SCOPE_MEMORY_MAX_BYTES: u64 = 17_179_869_184;
/// A peak below 95 % of the cap: 15 GiB is 93.75 %.
const SCOPE_BELOW_CAP_PEAK_BYTES: u64 = 16_106_127_360;
/// The journal lines of the killers. `@UNIT@` stands for the trial's unit name, which the journal stub fills in.
const OOMD_KILL_LINE: &str = "Killed /user.slice/user-1000.slice/user@1000.service/app.slice/@UNIT@.scope due to memory \
  pressure for /user.slice/user-1000.slice/user@1000.service being 65.21% > 50.00% for > 20s with reclaim activity";
const OOMD_OTHER_UNIT_LINE: &str = "Killed /user.slice/user-1000.slice/user@1000.service/app.slice/charliebot-release-\
  trial-serve-20261208T060000Z-1.scope due to memory pressure for /user.slice/user-1000.slice/user@1000.service being \
  62.10% > 50.00% for > 20s with reclaim activity";
const KERNEL_KILL_LINE: &str = "oom-kill:constraint=CONSTRAINT_MEMCG,nodemask=(null),cpuset=/,mems_allowed=0,\
  oom_memcg=/user.slice/user-1000.slice/user@1000.service/app.slice/@UNIT@.scope,task_memcg=/user.slice/\
  user-1000.slice/user@1000.service/app.slice/@UNIT@.scope,task=charliebot,pid=4242,uid=1000";

/// The killer that a serve scope test's journals name.
#[derive(Clone, Copy)]
enum Killer {
  /// systemd-oomd killed the scope, and the user manager's journal holds its line beside a line for another scope.
  Oomd,
  /// systemd-oomd killed the scope, and the system journal holds its line beside a line for another scope; the user
  /// manager's journal is empty.
  OomdSystem,
  /// The kernel's memory cgroup OOM killer ended a process of the scope.
  Kernel,
  /// The journals are readable and name no killer for the scope.
  Unrecorded,
  /// The system journal is not readable by the trial user, so the search cannot see its kernel or systemd-oomd lines. The
  /// journal stub still exits 0 with no line for it, which the search must not read as a record.
  Unread,
}

impl Killer {
  /// The journal texts the journal stub prints: the user manager's systemd-oomd lines, the system journal's systemd-oomd
  /// lines and its kernel lines.
  fn journals(self) -> (String, String, String) {
    match self {
      Killer::Oomd => {
        (format!("{OOMD_OTHER_UNIT_LINE}\n{OOMD_KILL_LINE}\n"), String::new(), String::new())
      }
      Killer::OomdSystem => {
        (String::new(), format!("{OOMD_OTHER_UNIT_LINE}\n{OOMD_KILL_LINE}\n"), String::new())
      }
      Killer::Kernel => (String::new(), String::new(), format!("{KERNEL_KILL_LINE}\n")),
      Killer::Unrecorded | Killer::Unread => (String::new(), String::new(), String::new()),
    }
  }

  /// Whether the trial user can read the system journal in this case: the fixture writes a journal file it can read.
  fn system_journal_readable(self) -> bool {
    !matches!(self, Killer::Unread)
  }

  /// The CAUSE text that names this killer for the scope `unit` (the unit name without its suffix).
  fn cause_text(self, unit: &str) -> String {
    match self {
      Killer::Oomd | Killer::OomdSystem => {
        format!("killer: {}", OOMD_KILL_LINE.replace("@UNIT@", unit))
      }
      Killer::Kernel => format!("killer: {}", KERNEL_KILL_LINE.replace("@UNIT@", unit)),
      Killer::Unrecorded => "killer not recorded".to_string(),
      Killer::Unread => format!("killer unread: system journal not readable by {}", current_user()),
    }
  }
}

/// The name of the user this test runs as, as `id -un` prints it: the trial names this user in its unread CAUSE.
fn current_user() -> String {
  let output = Command::new("id").arg("-un").output().expect("the user name");
  String::from_utf8(output.stdout).expect("a UTF-8 user name").trim().to_string()
}

/// Stubs for a serve trial whose server starts in a scope. `systemd-run` logs its arguments to the returned file, records
/// the unit name it is given and starts the command with no scope of its own. `systemctl` answers the scope's
/// ActiveState and Result: its first `active_reads` reads report the scope active, and later reads report it terminal
/// with `result`, the way systemd reports a unit whose processes the OOM killer ended (`oom-kill`) or another signal
/// ended (`signal`). A count of `u32::MAX` keeps the scope active past the trial's bound. Its ControlGroup is
/// `control_group`, and `journalctl` prints the three journal texts of `journals` for the scope's killer: the user
/// manager's systemd-oomd lines, the system journal's systemd-oomd lines and its kernel lines.
fn stub_serve_scope_with(
  world: &ServeWorld,
  result: &str,
  active_reads: u32,
  control_group: &str,
  journals: (&str, &str, &str),
) -> PathBuf {
  let scope_dir = world.sandbox.dir("scope");
  let log = scope_dir.join("systemd-run.log");
  let unit_path = scope_dir.join("unit");
  let user_oomd_path = scope_dir.join("user-oomd-journal");
  let system_oomd_path = scope_dir.join("system-oomd-journal");
  let kernel_path = scope_dir.join("kernel-journal");
  fs::write(&user_oomd_path, journals.0).expect("the user journal fixture");
  fs::write(&system_oomd_path, journals.1).expect("the system journal's systemd-oomd fixture");
  fs::write(&kernel_path, journals.2).expect("the kernel journal fixture");
  let reads_path = scope_state_reads(world).display().to_string();
  let terminal = if result == "success" { "inactive" } else { "failed" };
  world.sandbox.stub(
    "systemd-run",
    &format!(
      "printf '%s\\n' \"$*\" >> '{}'\nwhile (( $# > 0 )); do\n  if [[ $1 == --unit=* ]]; then\n    printf '%s' \"${{1#--unit=}}\" > '{}'\n    shift; break\n  fi\n  shift\ndone\n\
       exec \"$@\"\n",
      log.display(),
      unit_path.display()
    ),
  );
  world.sandbox.stub(
    "journalctl",
    &format!(
      r#"unit=$(cat '{unit}')
case "$*" in
  *--user*) sed "s/@UNIT@/$unit/g" '{user_oomd}' ;;
  *systemd-oomd*) sed "s/@UNIT@/$unit/g" '{system_oomd}' ;;
  *) sed "s/@UNIT@/$unit/g" '{kernel}' ;;
esac
"#,
      unit = unit_path.display(),
      user_oomd = user_oomd_path.display(),
      system_oomd = system_oomd_path.display(),
      kernel = kernel_path.display(),
    ),
  );
  world.sandbox.stub(
    "systemctl",
    &format!(
      r#"case "$*" in
  *"show -p ActiveState -p Result"*)
    n=$(cat '{reads_path}' 2>/dev/null || echo 0)
    echo $((n + 1)) > '{reads_path}'
    if [ "$n" -lt {active_reads} ]; then
      printf 'ActiveState=active\nResult=success\n'
    else
      printf 'ActiveState={terminal}\nResult={result}\n'
    fi ;;
  *"show -p ControlGroup"*) echo '{control_group}' ;;
  *"is-active"*) echo inactive ;;
  *) exit 0 ;;
esac
"#
    ),
  );
  log
}

/// Stubs for a serve trial whose scope the test ends by the OOM killer: its ControlGroup holds the memory counters the
/// sampler reads, with `peak` as memory.peak, and its journals name `killer`. The system journal file exists and is
/// readable only when the killer's case says the trial user can read it: the probe reads the file, not journalctl.
fn stub_oom_serve_scope(world: &ServeWorld, peak: u64, killer: Killer) -> PathBuf {
  write_scope_counters(world, peak);
  let (user_oomd, system_oomd, kernel) = killer.journals();
  if killer.system_journal_readable() {
    let machine = world.sandbox.dir("journal").join("machine");
    fs::create_dir_all(&machine).expect("the journal machine directory");
    fs::write(machine.join("system.journal"), "journal fixture\n")
      .expect("the system journal file");
  }
  stub_serve_scope_with(
    world,
    "oom-kill",
    2,
    SCOPE_CONTROL_GROUP,
    (user_oomd.as_str(), system_oomd.as_str(), kernel.as_str()),
  )
}

/// Stubs for a serve trial whose scope ends with `result`, its first `active_reads` state reads active. Its ControlGroup
/// names no cgroup, so the sampler records nothing.
fn stub_serve_scope(world: &ServeWorld, result: &str, active_reads: u32) -> PathBuf {
  stub_serve_scope_with(world, result, active_reads, "", ("", "", ""))
}

/// The cgroup directory of the test scope, under the sandbox's cgroup root.
fn scope_counters_dir(world: &ServeWorld) -> PathBuf {
  let dir = world.sandbox.root().join("cgroup").join(SCOPE_CONTROL_GROUP.trim_start_matches('/'));
  fs::create_dir_all(&dir).expect("the scope's cgroup directory");
  dir
}

/// Writes the memory counters of the test scope: the given peak, and fixed current, file, anon and pressure readings.
fn write_scope_counters(world: &ServeWorld, peak: u64) {
  let dir = scope_counters_dir(world);
  fs::write(dir.join("memory.current"), format!("{SCOPE_CURRENT_BYTES}\n"))
    .expect("the current counter");
  fs::write(dir.join("memory.peak"), format!("{peak}\n")).expect("the peak counter");
  fs::write(
    dir.join("memory.stat"),
    format!("anon {SCOPE_ANON_BYTES}\nfile {SCOPE_FILE_BYTES}\nfile_mapped 1\n"),
  )
  .expect("the stat counter");
  fs::write(
    dir.join("memory.pressure"),
    "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
  )
  .expect("the pressure counter");
}

/// The environment of a serve trial whose server starts in a scope: the world's, with a runtime directory for the
/// scope preflight, the sandbox cgroup root the scope's counters sit under (which carries user.oomd_avoid=1), and the
/// sandbox's journal root, which holds the system journal file of a killer the trial user can read.
fn serve_scope_env(world: &ServeWorld) -> Env {
  scope_env(world, true)
}

/// The environment of a serve trial whose scope cgroup carries no user.oomd_avoid attribute.
fn serve_scope_env_without_oomd_avoid(world: &ServeWorld) -> Env {
  scope_env(world, false)
}

/// The environment of a serve trial's scope: the world's, with a runtime directory for the scope preflight and the
/// cgroup root of `scope_cgroup_root`, which carries user.oomd_avoid=1 when `oomd_avoid` is set.
fn scope_env(world: &ServeWorld, oomd_avoid: bool) -> Env {
  let mut env = world.env.clone();
  env.insert("XDG_RUNTIME_DIR".to_string(), world.sandbox.dir("run").display().to_string());
  env.insert(
    "CHARLIEBOT_TRIAL_CGROUP_ROOT".to_string(),
    scope_cgroup_root(world, oomd_avoid).display().to_string(),
  );
  env.insert(
    "CHARLIEBOT_TRIAL_JOURNAL_ROOT".to_string(),
    world.sandbox.dir("journal").display().to_string(),
  );
  env
}

/// The sandbox cgroup root that a serve trial's scope reads. It holds the test process's own cgroup directory, which
/// the trial's server inherits: the memory peak and cap that the trial reads, and user.oomd_avoid=1 when `oomd_avoid`
/// is set.
fn scope_cgroup_root(world: &ServeWorld, oomd_avoid: bool) -> PathBuf {
  let cgroup = world.sandbox.dir(&format!("cgroup{}", own_cgroup_path()));
  fs::write(cgroup.join("memory.peak"), "1048576\n").expect("the peak counter");
  fs::write(cgroup.join("memory.max"), "17179869184\n").expect("the cap counter");
  if oomd_avoid {
    set_user_xattr(&cgroup, "user.oomd_avoid", b"1");
  }
  world.sandbox.root().join("cgroup")
}

/// Sets the extended attribute `name` on `path` to `value`. The sandbox directory is on a filesystem with user xattrs.
fn set_user_xattr(path: &Path, name: &str, value: &[u8]) {
  let path = CString::new(path.as_os_str().as_bytes()).expect("a path without NUL");
  let name = CString::new(name).expect("an attribute name without NUL");
  // SAFETY: both strings are NUL-terminated and outlive the call, and `value` is valid for its length.
  let set =
    unsafe { libc::setxattr(path.as_ptr(), name.as_ptr(), value.as_ptr().cast(), value.len(), 0) };
  assert_eq!(set, 0, "set {name:?}: {}", std::io::Error::last_os_error());
}

/// The arguments of a serve trial that starts its server in a scope: the world's serve arguments without
/// `--in-caller-scope`.
fn serve_scope_arguments(world: &ServeWorld, seed: &Path, command: &[&str]) -> Vec<OsString> {
  let server = world.release.join("charliebot-server");
  let mut arguments = world.serve_arguments(world.tree_root(), seed, &server, command);
  arguments.retain(|argument| argument.as_os_str() != OsStr::new("--in-caller-scope"));
  arguments
}

/// This test process's unified cgroup path. A server that a test starts without a scope inherits it.
fn own_cgroup_path() -> String {
  let text = fs::read_to_string("/proc/self/cgroup").expect("the process cgroup");
  text.lines().find_map(|line| line.strip_prefix("0::")).expect("a unified cgroup line").to_string()
}

/// Asserts that a serve trial ended by its scope's OOM killer: exit 1, a MemoryCap failure that names the scope, no
/// RunWait failure, and a scope started with the 16G cap. It returns the scope's unit name without its suffix.
fn assert_memory_cap_failure(run: &Run, log: &Path) -> String {
  assert_eq!(run.code, 1, "{}", run.describe());
  let failure = run
    .stdout
    .lines()
    .find(|line| {
      line.starts_with("FAIL serve MemoryCap: the scope charliebot-release-trial-serve-")
    })
    .unwrap_or_else(|| panic!("no MemoryCap failure: {}", run.describe()));
  assert!(!run.stdout.contains("FAIL serve RunWait"), "{}", run.describe());
  assert!(
    fs::read_to_string(log).expect("the scope log").contains("-p MemoryMax=16G"),
    "{}",
    run.describe()
  );
  // The line is `FAIL serve MemoryCap: the scope <unit>.scope ended the trial server ...`.
  failure.split_whitespace().nth(5).expect("the scope name").trim_end_matches(".scope").to_string()
}

/// Asserts the CAUSE line of a serve scope that its OOM killer ended, for the scope `unit`: the last sample the sampler
/// recorded for the scope's counters (`peak` as memory.peak), the `(at the cap)` words only when that peak reaches 95 %
/// of MemoryMax, then the killer the journal records.
fn assert_oom_cause(run: &Run, world: &ServeWorld, unit: &str, peak: u64, killer: Killer) {
  let prefix = format!("CAUSE serve: scope {unit}.scope last sample ");
  let at_cap = if peak * 100 >= SCOPE_MEMORY_MAX_BYTES * 95 { " (at the cap)" } else { "" };
  let counters = format!(
    ": memory.current={SCOPE_CURRENT_BYTES} bytes, memory.peak={peak} bytes{at_cap}, file={SCOPE_FILE_BYTES} bytes, \
     anon={SCOPE_ANON_BYTES} bytes, MemoryMax={SCOPE_MEMORY_MAX_BYTES} bytes; "
  );
  let cause = run
    .stdout
    .lines()
    .find(|line| line.starts_with(&prefix))
    .unwrap_or_else(|| panic!("no CAUSE line for the scope's sample: {}", run.describe()));
  assert!(cause[prefix.len()..].contains(&counters), "{}", run.describe());
  assert!(cause.ends_with(&killer.cause_text(unit)), "{}", run.describe());
  let samples = recorded_scope_samples(world);
  let sample = format!("\t{SCOPE_CURRENT_BYTES}\t{peak}\t{SCOPE_FILE_BYTES}\t{SCOPE_ANON_BYTES}\t");
  assert!(
    samples.lines().any(|line| line.contains(&sample)),
    "the sample file lacks the scope's counters: {samples}"
  );
}

/// The text of the serve trial's sample file: `serve-memory-samples.tsv` of the one trial in the sandbox's evidence.
fn recorded_scope_samples(world: &ServeWorld) -> String {
  let samples: Vec<PathBuf> = fs::read_dir(world.sandbox.dir("evidence"))
    .expect("the evidence directory")
    .map(|entry| entry.expect("an evidence entry").path().join("serve-memory-samples.tsv"))
    .filter(|path| path.exists())
    .collect();
  assert_eq!(samples.len(), 1, "the trial's sample files: {samples:?}");
  fs::read_to_string(&samples[0]).expect("the scope sample file")
}

/// Stubs a runs request that fails only after the test releases it, so the tests can order the read failure and server
/// exit without relying on a delay.
fn stub_serve_runs_read_failure(world: &ServeWorld, failure_kind: &str) -> Env {
  let mut env = serve_scope_env(world);
  env.insert(
    "CHARLIEBOT_TRIAL_RUN_REQUEST".to_string(),
    world.sandbox.dir("scope").join("runs-request").display().to_string(),
  );
  env.insert(
    "CHARLIEBOT_TRIAL_RUN_RELEASE".to_string(),
    world.sandbox.dir("scope").join("runs-release").display().to_string(),
  );
  env.insert(
    "CHARLIEBOT_TRIAL_RUN_FAILURE".to_string(),
    world.sandbox.dir("scope").join("runs-failure").display().to_string(),
  );
  env.insert(
    "CHARLIEBOT_TRIAL_SERVER_PID_FILE".to_string(),
    world.sandbox.dir("scope").join("server-pid").display().to_string(),
  );
  env.insert("CHARLIEBOT_TRIAL_RUN_FAILURE_KIND".to_string(), failure_kind.to_string());
  env.insert("CHARLIEBOT_TRIAL_REAL_CURL".to_string(), system_tool_path("curl"));
  world.sandbox.stub(
    "curl",
    r#"url=
for argument in "$@"; do url=$argument; done
case "$url" in
  */api/sessions/*/runs\?*)
    : > "$CHARLIEBOT_TRIAL_RUN_REQUEST" || exit $?
    while [[ ! -e $CHARLIEBOT_TRIAL_RUN_RELEASE ]]; do sleep 0.01; done
    : > "$CHARLIEBOT_TRIAL_RUN_FAILURE" || exit $?
    case "$CHARLIEBOT_TRIAL_RUN_FAILURE_KIND" in
      connection) exit 7 ;;
      http) printf '500' ;;
      *) exit 2 ;;
    esac ;;
  *) exec "$CHARLIEBOT_TRIAL_REAL_CURL" "$@" ;;
esac
"#,
  );
  env
}

/// Makes the process-state probe kill the server after curl has returned its failed runs read.
fn stub_serve_ps_killing_server_after_runs_read_failure(world: &ServeWorld, env: &mut Env) {
  env.insert("CHARLIEBOT_TRIAL_REAL_PS".to_string(), system_tool_path("ps"));
  env.insert(
    "CHARLIEBOT_TRIAL_SERVER_KILLED".to_string(),
    world.sandbox.dir("scope").join("server-killed").display().to_string(),
  );
  world.sandbox.stub(
    "ps",
    r#"if [[ -e "$CHARLIEBOT_TRIAL_RUN_FAILURE" && ! -e "$CHARLIEBOT_TRIAL_SERVER_KILLED" ]]; then
  pid=$(cat -- "$CHARLIEBOT_TRIAL_SERVER_PID_FILE") || exit $?
  [[ $pid =~ ^[0-9]+$ ]] || exit 1
  kill -KILL "$pid" || exit $?
  : > "$CHARLIEBOT_TRIAL_SERVER_KILLED" || exit $?
fi
exec "$CHARLIEBOT_TRIAL_REAL_PS" "$@"
"#,
  );
}

/// The canonical path of a host command used by a test stub that delegates unrelated calls.
fn system_tool_path(name: &str) -> String {
  std::env::split_paths(&std::env::var_os("PATH").expect("PATH is set"))
    .map(|directory| directory.join(name))
    .find(|path| path.is_file())
    .expect("the host command is on PATH")
    .canonicalize()
    .expect("the host command path is canonical")
    .display()
    .to_string()
}

/// Kills the server once the trial's runs request is in flight, then releases the curl stub.
fn kill_serve_server_after_runs_request(
  world: &ServeWorld,
  env: &Env,
) -> (PathBuf, Sender<()>, JoinHandle<bool>) {
  let request_path =
    PathBuf::from(env.get("CHARLIEBOT_TRIAL_RUN_REQUEST").expect("the runs request path"));
  let release_path =
    PathBuf::from(env.get("CHARLIEBOT_TRIAL_RUN_RELEASE").expect("the runs release path"));
  let pid_path =
    PathBuf::from(env.get("CHARLIEBOT_TRIAL_SERVER_PID_FILE").expect("the server pid path"));
  let error_path = world.sandbox.dir("scope").join("controller-error");
  let controller_error_path = error_path.clone();
  let (cancel_sender, cancel_receiver) = mpsc::channel();
  let controller = thread::spawn(move || {
    while !request_path.exists() {
      match cancel_receiver.recv_timeout(Duration::from_millis(10)) {
        Ok(()) | Err(RecvTimeoutError::Disconnected) => return false,
        Err(RecvTimeoutError::Timeout) => {}
      }
    }

    let pid_text = fs::read_to_string(pid_path).expect("the controller's server pid");
    let pid: libc::pid_t = pid_text.trim().parse().expect("a numeric server pid");
    // SAFETY: `kill` takes the pid and the signal by value and reads no memory.
    if unsafe { libc::kill(pid, libc::SIGKILL) } != 0 {
      fs::write(&controller_error_path, std::io::Error::last_os_error().to_string())
        .expect("the controller error");
    } else {
      let deadline = Instant::now() + Duration::from_secs(10);
      while process_is_running(pid) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
      }
      if process_is_running(pid) {
        fs::write(&controller_error_path, "the server stayed alive after SIGKILL")
          .expect("the controller error");
      }
    }
    fs::write(release_path, "").expect("release the curl stub");
    true
  });
  (error_path, cancel_sender, controller)
}

/// The command of a serve trial that SIGKILLs its server. It returns once the kill has taken effect: the server is a
/// zombie or gone, so the trial reads a dead server rather than one still exiting.
const KILL_SERVER_AND_WAIT: &str = r#"kill -KILL "$CHARLIEBOT_SERVE_PID"
status="/proc/$CHARLIEBOT_SERVE_PID/status"
while [ -r "$status" ] && ! grep -q '^State:.*Z' "$status"; do
  sleep 0.01
done"#;

/// A serve trial whose probe scope reads no user.oomd_avoid on its cgroup. systemd-oomd would not avoid the serve
/// scope, so the preflight refuses with exit 2 and names the attribute, and it starts no serve scope.
#[test]
#[ignore = "integration"]
fn test_trial_serve_refuses_a_scope_cgroup_without_the_oomd_avoid_attribute() {
  let _serial = TRIAL_RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
  let world = ServeWorld::new();
  let seed = world.seed_home("seed", "1");
  let log = stub_serve_scope(&world, "success", 0);
  let env = serve_scope_env_without_oomd_avoid(&world);
  let mut trial = harness::command("bash", &env);
  trial.args(serve_scope_arguments(&world, &seed, &["true"]));

  let run = run_within(&mut trial, Duration::from_secs(120));

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("missing attribute: user.oomd_avoid on "), "{}", run.describe());
  assert!(
    run
      .stderr
      .contains("preflight failed: the serve scope probe reads user.oomd_avoid on its own cgroup"),
    "{}",
    run.describe()
  );
  assert!(!run.stdout.contains("SERVE PASS"), "{}", run.describe());
  let calls = fs::read_to_string(&log).expect("the scope log");
  assert_eq!(
    calls.matches("--unit=charliebot-release-trial-serve-").count(),
    1,
    "only the probe scope starts: {calls}"
  );
  assert!(calls.contains("--unit=charliebot-release-trial-serve-probe-"), "{calls}");
}

/// Sources trial-oomd.sh alone and runs its preflight with a 16G cap, the cgroup root in its second argument and the
/// charliebot under test in its third. The driver defines preflight_fail as trial.sh does: it prints the refusal line
/// and exits 2.
const OOMD_PREFLIGHT_DRIVER: &str = r#"set -uo pipefail
source "$1"
SERVE_MEMORY_MAX=16G
CGROUP_ROOT=$2
HELPER_CLI=$3
preflight_fail() {
  printf 'preflight failed: %s\n' "$1" >&2
  exit 2
}
oomd_preflight
printf 'oomd preflight passed\n'
"#;

/// Runs trial-oomd.sh's preflight in a sandbox whose probe scope reads `value` as user.oomd_avoid on the probe's own
/// cgroup. It returns the run and the scope log of the systemd-run stub, which starts the probe scope.
fn run_oomd_preflight(value: &[u8]) -> (Run, String) {
  let sandbox = Sandbox::new();
  let cgroup = sandbox.dir(&format!("cgroup{}", own_cgroup_path()));
  set_user_xattr(&cgroup, "user.oomd_avoid", value);
  let log = sandbox.dir("scope").join("systemd-run.log");
  sandbox.stub(
    "systemd-run",
    &format!(
      "printf '%s\\n' \"$*\" >> '{}'\nwhile (( $# > 0 )); do\n  if [[ $1 == --unit=* ]]; then shift; break; fi\n  shift\ndone\n\
       exec \"$@\"\n",
      log.display()
    ),
  );
  let env = sandbox.env();
  let mut command = harness::command("bash", &env);
  command
    .arg("-c")
    .arg(OOMD_PREFLIGHT_DRIVER)
    .arg("driver")
    .arg(harness::repo_root().join("scripts/release/trial-oomd.sh"))
    .arg(sandbox.root().join("cgroup"))
    .arg(harness::built_binary("charliebot"));
  let run = harness::run(&mut command);
  let calls = fs::read_to_string(&log).expect("the scope log");
  (run, calls)
}

/// trial-oomd.sh on its own: its preflight passes when the probe's cgroup reads user.oomd_avoid=1, and it refuses any
/// other value by naming it, so a serve scope whose cgroup does not carry the preference never starts.
#[test]
#[ignore = "integration"]
fn test_trial_oomd_preflight_passes_on_one_and_refuses_any_other_value() {
  let (passed, calls) = run_oomd_preflight(b"1");
  assert_eq!(passed.code, 0, "{}", passed.describe());
  assert!(passed.stdout.contains("oomd preflight passed"), "{}", passed.describe());
  assert!(
    calls.contains("-p ManagedOOMPreference=avoid"),
    "the probe carries the module's preference: {calls}"
  );

  let (refused, _) = run_oomd_preflight(b"0");
  assert_eq!(refused.code, 2, "{}", refused.describe());
  assert!(
    refused.stderr.contains("user.oomd_avoid on the serve scope's cgroup"),
    "{}",
    refused.describe()
  );
  assert!(refused.stderr.contains("reads '0', not 1"), "{}", refused.describe());
  assert!(!refused.stdout.contains("oomd preflight passed"), "{}", refused.describe());
}

/// One serve trial whose chosen port a server takes after the trial picks it. The holder is the stand-in server that
/// ignores SIGTERM, started with the trial that `holder_trial_of` names as its CHARLIEBOT_RELEASE_TRIAL_PID (it is given
/// the pid of the trial that the helper starts), the way a trial starts its own
/// server. The trial's stand-in server logs `server_ready` and never binds, so the holder takes the port once that line
/// is in the trial's log. Returns the trial's run, the holder's pid, the port and the marker a command would leave.
fn serve_trial_against_trial_holder(
  world: &ServeWorld,
  holder_trial_of: impl FnOnce(u32) -> u32,
) -> (Run, u32, u16, PathBuf) {
  let tree_root = world.tree_root();
  let stub_release = world.sandbox.dir("stub-release");
  symlink(harness::built_binary("serve-stub"), stub_release.join("charliebot-server"))
    .expect("the stub link");
  symlink(world.release.join("charliebot"), stub_release.join("charliebot")).expect("the CLI link");
  let marker = world.sandbox.root().join("command-ran");
  let touch = format!("touch '{}'", marker.display());
  let trial = world.spawn_serve_in_world_range(
    tree_root,
    &stub_release.join("charliebot-server"),
    &["sh", "-c", touch.as_str()],
  );

  let server_log = tree_root.join(format!("trial-{}", &world.commit[..12])).join("server-1.log");
  let port = wait_for_server_ready(&server_log);
  let holder_trial = holder_trial_of(trial.id());
  let mut holder = harness::spawn(
    harness::command(harness::built_binary("term-ignoring-server"), &world.env)
      .env("TRIAL_PORT_MIN", port.to_string())
      .env("CHARLIEBOT_RELEASE_TRIAL_PID", holder_trial.to_string()),
  );

  let output = trial.wait_with_output().expect("the trial ends");
  let holder_pid = holder.id();
  holder.kill().expect("the holder stops");
  holder.wait().expect("the holder ends");
  let run = Run {
    code: output.status.code().unwrap_or(-1),
    stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
    stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
  };
  (run, holder_pid, port, marker)
}

/// A serve trial whose side was built before serve-on-free-port existed: its paired charliebot lists no such verb in its
/// release-helper usage. The preflight refuses the side before any server starts. The FAIL and CAUSE lines name the verb
/// and the side's commit from its source-commit record, and neither a startup failure nor a port holder is named.
#[test]
#[ignore = "integration"]
fn test_trial_serve_refuses_a_side_whose_charliebot_predates_serve_on_free_port() {
  let _serial = TRIAL_RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
  let world = ServeWorld::new();
  let tree_root = world.tree_root();
  let side = world.sandbox.dir("old-side");
  symlink(harness::built_binary("serve-stub"), side.join("charliebot-server"))
    .expect("the stub link");
  let calls_log = world.sandbox.root().join("old-cli-calls");
  let script = format!(
    r#"#!/bin/sh
printf '%s\n' "$*" >> '{}'
if [ "$1 $2" = "release-helper --help" ]; then
  printf 'usage: charliebot release-helper <name> [args...]\n\n  free-port MIN MAX\n'
  exit 0
fi
exit 1
"#,
    calls_log.display()
  );
  let cli = side.join("charliebot");
  charliebot_shell_harness::write_executable(&cli, script);
  fs::write(side.join("charliebot-server.source-commit"), format!("{}\n", world.commit))
    .expect("the side's commit record");
  let marker = world.sandbox.root().join("command-ran");
  let touch = format!("touch '{}'", marker.display());
  let trial = world.spawn_serve_in_world_range(
    tree_root,
    &side.join("charliebot-server"),
    &["sh", "-c", touch.as_str()],
  );

  let output = trial.wait_with_output().expect("the trial ends");
  let run = Run {
    code: output.status.code().unwrap_or(-1),
    stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
    stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
  };
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stdout.contains("FAIL serve SideCli: the side predates serve-on-free-port"),
    "{}",
    run.describe()
  );
  assert!(
    run.stdout.contains(&format!("CAUSE serve: the side was built from commit {}; ", world.commit)),
    "{}",
    run.describe()
  );
  assert!(!run.stdout.contains("FAIL serve Startup"), "{}", run.describe());
  assert!(!marker.exists(), "a command ran on a side that predates the verb: {}", run.describe());
  let calls = fs::read_to_string(&calls_log).expect("the old CLI's calls");
  assert!(
    !calls.contains("serve-on-free-port"),
    "the trial called the verb the side lacks: {calls}"
  );
  assert_eq!(fs::read_dir(tree_root).expect("the tree root").count(), 0, "{}", run.describe());
}

/// The program `name` on the test process's PATH, by its absolute path.
fn real_program(name: &str) -> PathBuf {
  std::env::var_os("PATH")
    .and_then(|path| {
      std::env::split_paths(&path).map(|dir| dir.join(name)).find(|candidate| candidate.is_file())
    })
    .unwrap_or_else(|| panic!("{name} resolves on PATH"))
}

/// The number of calls that the stub `ss` has answered, one line each in its log.
fn ss_calls(log: &Path) -> usize {
  if !log.exists() {
    return 0;
  }
  fs::read_to_string(log).expect("the stub ss log").lines().count()
}

/// Waits until the trial's server log holds the stand-in's readiness line, which the trial reads before it checks the
/// port.
fn wait_for_server_ready(log: &Path) -> u16 {
  let deadline = Instant::now() + Duration::from_secs(60);
  loop {
    let text = fs::read_to_string(log).unwrap_or_default();
    if text.contains(" server_ready ") {
      return text
        .lines()
        .find_map(|line| line.strip_prefix("trial_listener_port="))
        .expect("the helper logged its held listener port")
        .parse()
        .expect("the helper logged a numeric listener port");
    }
    assert!(
      Instant::now() < deadline,
      "the trial's server log never logged server_ready: {}",
      log.display()
    );
    thread::sleep(Duration::from_millis(10));
  }
}

/// Answers every connection with 200, as a foreign server answers the trial's readiness probe.
fn answer_probes(listener: TcpListener) {
  for stream in listener.incoming() {
    let mut stream = stream.expect("a probe connection");
    let mut request = [0u8; 1024];
    let read = stream.read(&mut request).expect("the probe request");
    assert!(read > 0, "the probe closed before it sent a request");
    stream
      .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
      .expect("the probe answer");
  }
}

/// Whether process `pid` runs, as /proc reports it: an ended process, a zombie included, does not.
fn process_is_running(pid: i32) -> bool {
  let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
    return false;
  };
  !parse_stat_fields(&stat).is_ok_and(|fields| fields.has_ended())
}

#[test]
#[ignore = "integration"]
fn test_trial_serve_refuses_a_tmux_socket_path_at_the_trial_limit() {
  let world = ServeWorld::new();
  let seed = world.seed_home("seed", "1");
  let tree_root = world.sandbox.dir(&format!("tree-root-{}", "long-directory-name-".repeat(3)));
  let uid = fs::metadata(&tree_root).expect("the tree root").uid();
  let socket =
    format!("{}/trial-{}/tmp/tmux/tmux-{uid}/charliebot", tree_root.display(), &world.commit[..12]);
  assert!(
    socket.len() >= trial_socket_path_limit(),
    "the fixture socket path is too short: {socket}"
  );

  let run = world.serve(&tree_root, &seed, &["true"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains(&socket), "{}", run.describe());
  assert!(run.stderr.contains(&format!("{socket} ({} bytes)", socket.len())), "{}", run.describe());
  assert_eq!(
    fs::read_dir(&tree_root).expect("the tree root").count(),
    0,
    "the refusal made a tree: {}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn test_trial_default_tree_refuses_an_existing_unwritable_tree_and_names_its_path_and_owner() {
  let mut world = ServeWorld::new();
  let tmp = world.sandbox.dir("default-tmp");
  world.env.insert("TMPDIR".to_string(), tmp.display().to_string());
  let tree = default_tree(&tmp, &world.commit);
  fs::create_dir(&tree).expect("the existing tree path");
  fs::set_permissions(&tree, Permissions::from_mode(0o500)).expect("the tree path made unwritable");
  let mut id = harness::command("id", &world.env);
  id.arg("-un");
  let owner = harness::run(&mut id);
  assert_eq!(owner.code, 0, "{}", owner.describe());

  let run = world.serve_default_tree(&["true"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  let refusal = format!("already exists: {} (owned by {})", tree.display(), owner.stdout.trim());
  assert!(run.stderr.contains(&refusal), "{}", run.describe());
}
