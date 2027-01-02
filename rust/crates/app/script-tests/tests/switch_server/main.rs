//! The switch command's tests (scripts/switch-server.sh), run for real against stub commands and the stand-in servers.
//!
//! Every parametrized case is its own test. Each asserts the
//! output lines and the exit code. The main module holds the preflight, readback and pane tests, `probe` the
//! probe-turn tests, and `delegation` the delegation-check tests and the switch back they drive.

mod actions;
#[path = "../common/backup.rs"]
mod backup;
mod binaries;
mod boundary_refused;
mod cleanup;
mod cross_version;
mod delegation;
mod disk;
mod holder;
mod live;
mod prewarm;
mod probe;
#[path = "../common/release_lock.rs"]
mod release_lock;
mod reuse;
mod server_state;
#[path = "../common/world.rs"]
mod shared_world;
mod skills;
#[path = "../common/star.rs"]
mod star;
mod state_copy;
#[path = "../common/sweep.rs"]
mod sweep;
mod world;

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{LazyLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;
use charliebot_core::logline;
use charliebot_core::proc_identity::is_process_gone;
use charliebot_shell_harness::{self as harness, Env, Run, Sandbox};
use charliebot_tasks::UNWATCHED_END;
use chrono::Utc;
use nix::errno::Errno;
use nix::sys::signal::{Signal, kill, killpg};
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::Pid;
use regex::Regex;
use release_lock::LockHolder;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use world::{
  SESSION, World, fake_charliebot, fake_pane_server, install_release, pid_start, quote,
  replace_charliebot, sha1_hex, stop, wait_until, write_behavior, write_release_file,
};

// ---- home helper: the config's port -------------------------------------------------------------------------------

#[test]
#[ignore = "integration"]
fn test_home_helper_config_uses_server_default_host_only() {
  home_helper_config_uses_server_default("server:\n  host: 127.0.0.1\n");
}

#[test]
#[ignore = "integration"]
fn test_home_helper_config_uses_server_default_absent() {
  home_helper_config_uses_server_default("{}\n");
}

/// A config without a port reads the default port.
fn home_helper_config_uses_server_default(config: &str) {
  let world = World::new();
  fs::write(world.home.join("config.yaml"), config).expect("the config");

  let run = world.home_helper("config");

  // Owner: default_port of ServerConfig in rust/crates/infra/core/src/config.rs.
  let rust_config =
    fs::read_to_string(harness::repo_root().join("rust/crates/infra/core/src/config.rs"))
      .expect("the config source");
  let pattern = Regex::new(r"fn default_port\(\) -> u16 \{\n\s*(\d+)").expect("the pattern");
  let default_port: u16 =
    pattern.captures(&rust_config).expect("default_port")[1].parse().expect("a port");
  assert_eq!(first_line_port(&run), default_port, "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_home_helper_config_uses_explicit_port() {
  let world = World::new();

  let run = world.home_helper("config");

  assert_eq!(first_line_port(&run), world.port, "{}", world.report(&run));
}

fn first_line_port(run: &Run) -> u16 {
  run.stdout.lines().next().expect("the port line").parse().expect("a port")
}

// ---- the runtime clone from the input -------------------------------------------------------------------------------

#[test]
#[ignore = "integration"]
fn test_an_outside_copy_without_the_repo_root_refuses_before_any_step() {
  let sandbox = Sandbox::new();
  let outside = sandbox.dir("outside");
  let script = outside.join("switch-server.sh");
  harness::copy_file(&harness::repo_root().join("scripts/switch-server.sh"), &script);
  let releases = sandbox.root().join("releases");
  let logs = sandbox.root().join("logs");
  let mut env = sandbox.env();
  env.remove("CHARLIEBOT_REPO_ROOT");
  env.insert("CHARLIEBOT_RELEASES_DIR".to_string(), releases.display().to_string());
  env.insert("CHARLIEBOT_LOG_DIR".to_string(), logs.display().to_string());

  let mut command = harness::command("bash", &env);
  command.arg(&script).args(["rust", &"a".repeat(40)]);
  let run = harness::run(&mut command);

  assert_ne!(run.code, 0, "{}", run.describe());
  let output = format!("{}{}", run.stdout, run.stderr);
  assert!(output.contains("CHARLIEBOT_REPO_ROOT"), "{}", run.describe());
  assert!(!releases.join("current").exists(), "the release root was touched: {}", run.describe());
  assert!(!logs.exists(), "the log directory was created before the refusal: {}", run.describe());
}

// ---- live backend switch directions ---------------------------------------------------------------------------------

#[test]
#[ignore = "integration"]
fn test_live_backend_switch_directions_both_carry_agy_gemini_flash() {
  live_backend_switch_directions(true, true, "agy-gemini-flash");
}

#[test]
#[ignore = "integration"]
fn test_live_backend_switch_directions_both_carry_oc_deepseek_flash() {
  live_backend_switch_directions(true, true, "oc-deepseek-flash");
}

#[test]
#[ignore = "integration"]
fn test_live_backend_switch_directions_both_carry_claude_opus() {
  live_backend_switch_directions(true, true, "claude-opus");
}

#[test]
#[ignore = "integration"]
fn test_live_backend_switch_directions_both_carry_oc_retired() {
  live_backend_switch_directions(true, true, "oc-retired");
}

#[test]
#[ignore = "integration"]
fn test_live_backend_switch_directions_running_lacks_agy_gemini_flash() {
  live_backend_switch_directions(false, true, "agy-gemini-flash");
}

#[test]
#[ignore = "integration"]
fn test_live_backend_switch_directions_running_lacks_oc_deepseek_flash() {
  live_backend_switch_directions(false, true, "oc-deepseek-flash");
}

#[test]
#[ignore = "integration"]
fn test_live_backend_switch_directions_running_lacks_claude_opus() {
  live_backend_switch_directions(false, true, "claude-opus");
}

#[test]
#[ignore = "integration"]
fn test_live_backend_switch_directions_running_lacks_oc_retired() {
  live_backend_switch_directions(false, true, "oc-retired");
}

#[test]
#[ignore = "integration"]
fn test_live_backend_switch_directions_target_lacks_agy_gemini_flash() {
  live_backend_switch_directions(true, false, "agy-gemini-flash");
}

#[test]
#[ignore = "integration"]
fn test_live_backend_switch_directions_target_lacks_oc_deepseek_flash() {
  live_backend_switch_directions(true, false, "oc-deepseek-flash");
}

#[test]
#[ignore = "integration"]
fn test_live_backend_switch_directions_target_lacks_claude_opus() {
  live_backend_switch_directions(true, false, "claude-opus");
}

#[test]
#[ignore = "integration"]
fn test_live_backend_switch_directions_target_lacks_oc_retired() {
  live_backend_switch_directions(true, false, "oc-retired");
}

/// Rust builds read each backend's re-attachment declaration from their own source tree, in either layout. The running
/// and target builds each carry or lack the declaration. A switch reads with the carrying builds only, except that
/// Claude Code re-attaches in every direction.
fn live_backend_switch_directions(running_carries: bool, target_carries: bool, backend: &str) {
  let mut world = World::new();
  world.seed_live_run("run-direction", Some(backend));
  let running = if running_carries { world.rust_sha.clone() } else { world.old_sha.clone() };
  let target = if target_carries { world.rust_sha.clone() } else { world.old_sha.clone() };

  let run = world.stubbed_preflight(&format!("rust {running}"), "rust", &target);

  let backend_type = match backend {
    "agy-gemini-flash" => Some("antigravity"),
    "oc-deepseek-flash" => Some("opencode"),
    "claude-opus" => Some("cc-claude"),
    _ => None,
  };
  let allowed = backend_type.is_some()
    && (backend_type == Some("cc-claude") || (running_carries && target_carries));
  assert_eq!(run.code, if allowed { 0 } else { 1 }, "{}", world.report(&run));
  if !allowed {
    assert!(run.stdout.contains(backend), "{}", world.report(&run));
    assert!(run.stdout.contains("run-direction"), "{}", world.report(&run));
    if backend != "oc-retired" {
      assert!(
        run.stdout.contains("cannot be re-attached after a restart"),
        "{}",
        world.report(&run)
      );
      let lacking = if running_carries { "target" } else { "running" };
      let marker = format!("{lacking} build {} marks restart_reattach = false", world.old_sha);
      assert!(run.stdout.contains(&marker), "{}", world.report(&run));
    }
  }
  if backend == "oc-retired" {
    assert!(run.stdout.contains("restart re-attachment is unknown"), "{}", world.report(&run));
  }
  world.assert_live_running();
}

// ---- backend registration layouts -----------------------------------------------------------------------------------

#[test]
#[ignore = "integration"]
fn test_backend_registration_reads_the_layout_of_each_build_old_layout_to_new_layout() {
  backend_registration_reads_the_layout_of_each_build(
    "old",
    "rust",
    "running",
    "rust/crates/runtime/agents/src/backends/antigravity/mod.rs",
  );
}

#[test]
#[ignore = "integration"]
fn test_backend_registration_reads_the_layout_of_each_build_new_layout_to_new_layout() {
  backend_registration_reads_the_layout_of_each_build(
    "rust",
    "new",
    "target",
    "rust/crates/backends/all/src/drivers/antigravity/mod.rs",
  );
}

#[test]
#[ignore = "integration"]
fn test_backend_registration_reads_the_layout_of_each_build_new_layout_back_to_old_layout() {
  backend_registration_reads_the_layout_of_each_build(
    "new",
    "old",
    "target",
    "rust/crates/runtime/agents/src/backends/antigravity/mod.rs",
  );
}

#[test]
#[ignore = "integration"]
fn test_backend_registration_reads_the_layout_of_each_build_pre_grouping_to_split() {
  backend_registration_reads_the_layout_of_each_build(
    "pre",
    "rust",
    "running",
    "rust/crates/charliebot-agents/src/backends/antigravity/mod.rs",
  );
}

#[test]
#[ignore = "integration"]
fn test_backend_registration_reads_the_layout_of_each_build_split_back_to_pre_grouping() {
  backend_registration_reads_the_layout_of_each_build(
    "rust",
    "pre",
    "target",
    "rust/crates/charliebot-agents/src/backends/antigravity/mod.rs",
  );
}

/// A switch between builds reads each build's registration where that build's tree keeps it. The order is the
/// backend's own crate after the split, the runtime/agents module before it, and the agents crate before the grouping.
fn backend_registration_reads_the_layout_of_each_build(
  running: &str,
  target: &str,
  reported: &str,
  detail: &str,
) {
  let mut world = World::new();
  world.seed_live_run("run-layout", Some("agy-gemini-flash"));

  let run = world.stubbed_preflight(
    &format!("rust {}", build_sha(&world, running)),
    "rust",
    build_sha(&world, target),
  );

  assert_eq!(run.code, 1, "{}", world.report(&run));
  let sha =
    if reported == "running" { build_sha(&world, running) } else { build_sha(&world, target) };
  let marker = format!("{reported} build {sha} marks restart_reattach = false ({detail})");
  assert!(run.stdout.contains(&marker), "{}", world.report(&run));
  world.assert_live_running();
}

fn build_sha<'a>(world: &'a World, name: &str) -> &'a str {
  match name {
    "pre" => &world.pre_sha,
    "old" => &world.old_sha,
    "rust" => &world.rust_sha,
    "new" => &world.new_sha,
    other => panic!("no build named {other}"),
  }
}

// ---- preflight: the check sessions' backend --------------------------------------------------------------------------

#[test]
#[ignore = "integration"]
fn test_preflight_refuses_a_probe_backend_no_backend_entry_names() {
  let world = World::new();
  fs::write(
    world.home.join("config.yaml"),
    format!(
      "server:\n  host: 127.0.0.1\n  port: {}\nbackends:\n  calls:\n    probe: retired-id\n",
      world.port
    ),
  )
  .expect("the config");

  let run = world.stubbed_preflight(&format!("rust {}", world.old_sha), "rust", &world.rust_sha);

  assert_eq!(run.code, 1, "{}", world.report(&run));
  assert!(
    run.stdout.contains(
      "preflight failed: backends.calls.probe names retired-id, which is no backends.options or backends.pools id"
    ),
    "{}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn test_preflight_refuses_a_config_that_names_no_probe_backend() {
  let world = World::new();
  fs::write(
    world.home.join("config.yaml"),
    format!("server:\n  host: 127.0.0.1\n  port: {}\n", world.port),
  )
  .expect("the config");

  let run = world.stubbed_preflight(&format!("rust {}", world.old_sha), "rust", &world.rust_sha);

  assert_eq!(run.code, 1, "{}", world.report(&run));
  assert!(
    run.stdout.contains("preflight failed: backends.calls.probe is unset in"),
    "{}",
    run.describe()
  );
}

// ---- preflight: a live run from the build before the grouping -------------------------------------------------------

#[test]
#[ignore = "integration"]
fn test_pre_grouping_build_passes_the_preflight_with_a_live_run_grouped_layout() {
  pre_grouping_build_passes_the_preflight_with_a_live_run("old");
}

#[test]
#[ignore = "integration"]
fn test_pre_grouping_build_passes_the_preflight_with_a_live_run_split_layout() {
  pre_grouping_build_passes_the_preflight_with_a_live_run("rust");
}

/// A live switch from the build before the crate grouping passes. The preflight finds the live run's re-attachable
/// backend type in the agents crate registration, then in the target build's own, grouped or split per backend.
fn pre_grouping_build_passes_the_preflight_with_a_live_run(target: &str) {
  let mut world = World::new();
  world.seed_live_run("run-pre-grouping", Some("claude-opus"));

  let run =
    world.stubbed_preflight(&format!("rust {}", world.pre_sha), "rust", build_sha(&world, target));

  assert_eq!(run.code, 0, "{}", world.report(&run));
  let passed = format!("preflight passed: rust {}", world.pre_sha);
  assert!(run.stdout.contains(&passed), "{}", world.report(&run));
  let runs = fs::read_to_string(world.root().join("preflight.runs")).expect("the runs file");
  assert!(runs.contains("run-pre-grouping"), "{}", world.report(&run));
  world.assert_live_running();
}

// ---- preflight: a build missing from the clone ----------------------------------------------------------------------

#[test]
#[ignore = "integration"]
fn test_preflight_fails_when_a_build_is_not_in_the_clone_running() {
  preflight_fails_when_a_build_is_not_in_the_clone("running");
}

#[test]
#[ignore = "integration"]
fn test_preflight_fails_when_a_build_is_not_in_the_clone_target() {
  preflight_fails_when_a_build_is_not_in_the_clone("target");
}

/// The switch refuses a live run when one build has no readable backend registration.
fn preflight_fails_when_a_build_is_not_in_the_clone(missing: &str) {
  let mut world = World::new();
  let absent = sha1_hex(b"a build no clone has");
  world.seed_live_run("run-missing-build", Some("oc-deepseek-flash"));
  let (running_impl, target_sha) = if missing == "target" {
    install_release(&world.releases, &absent);
    (format!("rust {}", world.rust_sha), absent.clone())
  } else {
    (format!("rust {absent}"), world.rust_sha.clone())
  };

  let run = world.stubbed_preflight(&running_impl, "rust", &target_sha);

  assert_eq!(run.code, 1, "{}", world.report(&run));
  if missing == "target" {
    let refused = format!("target commit {absent} is not in the runtime clone");
    assert!(run.stdout.contains(&refused), "{}", world.report(&run));
  } else {
    assert!(run.stdout.contains(&format!("running build {absent}")), "{}", world.report(&run));
    assert!(run.stdout.contains("cannot inspect build"), "{}", world.report(&run));
  }
}

// ---- preflight refusals: exit 1 and no change -----------------------------------------------------------------------

#[test]
#[ignore = "integration"]
fn test_preflight_refusal_exits_1_and_changes_nothing_checksum() {
  preflight_refusal_exits_1_and_changes_nothing("checksum");
}

#[test]
#[ignore = "integration"]
fn test_preflight_refusal_exits_1_and_changes_nothing_reduced_release() {
  preflight_refusal_exits_1_and_changes_nothing("reduced-release");
}

#[test]
#[ignore = "integration"]
fn test_preflight_refusal_exits_1_and_changes_nothing_web_file() {
  preflight_refusal_exits_1_and_changes_nothing("web-file");
}

#[test]
#[ignore = "integration"]
fn test_preflight_refusal_exits_1_and_changes_nothing_prompt_file() {
  preflight_refusal_exits_1_and_changes_nothing("prompt-file");
}

#[test]
#[ignore = "integration"]
fn test_preflight_refusal_exits_1_and_changes_nothing_check_config() {
  preflight_refusal_exits_1_and_changes_nothing("check-config");
}

#[test]
#[ignore = "integration"]
fn test_preflight_refusal_exits_1_and_changes_nothing_check_config_lacking() {
  preflight_refusal_exits_1_and_changes_nothing("check-config-lacking");
}

#[test]
#[ignore = "integration"]
fn test_preflight_refusal_exits_1_and_changes_nothing_opencode_run() {
  preflight_refusal_exits_1_and_changes_nothing("opencode-run");
}

#[test]
#[ignore = "integration"]
fn test_preflight_refusal_exits_1_and_changes_nothing_antigravity_run() {
  preflight_refusal_exits_1_and_changes_nothing("antigravity-run");
}

#[test]
#[ignore = "integration"]
fn test_preflight_refusal_exits_1_and_changes_nothing_unknown_backend_run() {
  preflight_refusal_exits_1_and_changes_nothing("unknown-backend-run");
}

#[test]
#[ignore = "integration"]
fn test_preflight_refusal_exits_1_and_changes_nothing_missing_backend_run() {
  preflight_refusal_exits_1_and_changes_nothing("missing-backend-run");
}

#[test]
#[ignore = "integration"]
fn test_preflight_refusal_exits_1_and_changes_nothing_improve_loop() {
  preflight_refusal_exits_1_and_changes_nothing("improve-loop");
}

#[test]
#[ignore = "integration"]
fn test_preflight_refusal_exits_1_and_changes_nothing_stopped_improve_loop() {
  preflight_refusal_exits_1_and_changes_nothing("improve-loop-stopped");
}

#[test]
#[ignore = "integration"]
fn test_preflight_refusal_exits_1_and_changes_nothing_dirty_clone() {
  preflight_refusal_exits_1_and_changes_nothing("dirty-clone");
}

#[test]
#[ignore = "integration"]
fn test_preflight_refusal_exits_1_and_changes_nothing_feature_branch() {
  preflight_refusal_exits_1_and_changes_nothing("feature-branch");
}

#[test]
#[ignore = "integration"]
fn test_preflight_passes_a_detached_head_and_a_main_checkout() {
  let world = World::new();
  let running = format!("rust {}", world.old_sha);

  let detached = world.stubbed_preflight(&running, "rust", &world.rust_sha);

  assert_eq!(detached.code, 0, "{}", world.report(&detached));
  world.git(&world.clone, &["checkout", "-q", "-B", "main", world.old_sha.as_str()]);
  let on_main = world.stubbed_preflight(&running, "rust", &world.rust_sha);
  assert_eq!(on_main.code, 0, "{}", world.report(&on_main));
}

#[test]
#[ignore = "integration"]
fn test_preflight_refusal_exits_1_and_changes_nothing_launcher_preflight() {
  preflight_refusal_exits_1_and_changes_nothing("launcher-preflight");
}

#[test]
#[ignore = "integration"]
fn test_preflight_refuses_an_unreachable_user_manager_before_stopping_the_server() {
  preflight_refusal_exits_1_and_changes_nothing("user-manager");
}

#[test]
#[ignore = "integration"]
fn test_prior_switch_refuses_a_run_that_ended_with_an_error_before_stopping_the_server() {
  preflight_refusal_exits_1_and_changes_nothing("prior-switch-error");
}

#[test]
#[ignore = "integration"]
fn test_prior_switch_refuses_a_run_that_never_resumed_before_stopping_the_server() {
  preflight_refusal_exits_1_and_changes_nothing("prior-switch-unresumed");
}

// ---- the detached switch: a kill of its caller's process group ---------------------------------------------------

#[test]
#[ignore = "integration"]
fn test_a_switch_reaches_its_end_after_a_kill_of_its_caller_process_group() {
  let mut world = World::new();
  let pane = world.start_pane();
  world.start_server(&pane);
  world.seed_live_run("run-live", Some("claude-opus"));
  let target = world.no_owner_sha.clone();
  // The kill leaves the switch process without a parent. It comes to this test, which reads how it ended.
  adopt_orphans();
  let mut caller = world.spawn_switch(&["rust", &target]);

  // The caller's group dies while the switch waits on the stop of the old server.
  wait_until(
    || world.switch_logs_text().contains("stopping the old server"),
    Duration::from_secs(60),
  );
  killpg(Pid::from_raw(caller.id() as i32), Signal::SIGKILL).expect("the caller's process group");
  let status = caller.wait().expect("the caller's exit status");
  assert_eq!(status.signal(), Some(Signal::SIGKILL as i32));

  wait_until(|| world.switch_logs_text().contains("SWITCH COMPLETE"), Duration::from_secs(120));
  assert!(
    world.serves_release(&target),
    "the target release does not serve: {}",
    world.switch_logs_text()
  );
  // The switch process exits after its last line. Reaping it leaves no process of it behind.
  let unit = Pid::from_raw(world.switch_unit_pid() as i32);
  let mut end = WaitStatus::StillAlive;
  wait_until(
    || {
      end = waitpid(unit, Some(WaitPidFlag::WNOHANG)).expect("wait for the switch process");
      end != WaitStatus::StillAlive
    },
    Duration::from_secs(30),
  );
  assert_eq!(end, WaitStatus::Exited(unit, 0), "{}", world.switch_logs_text());
}

// ---- the foreground launch: the target-tree launcher reaches the detached run unchanged ----------------------------

/// The switch script of the commit that `commit_export_probe` makes. The detached run executes it from the exported
/// tree: it reports whether that tree holds scripts/ and each file of the target-tree list, and exits 0 only when
/// it does.
const EXPORT_PROBE: &str = r#"#!/usr/bin/env bash
tree=$(cd -P "${BASH_SOURCE[0]%/*}/.." && pwd -P)
for path in scripts/switch-server.sh dev/improve/ux-input-profile.mjs dev/window-sizes.json; do
  [ -f "$tree/$path" ] || { echo "probe: $path is missing from the export" >&2; exit 3; }
done
echo "probe: the export holds scripts/ and the target-tree files"
"#;

/// Commits `EXPORT_PROBE` as the switch script of a commit on top of the clone's old commit and returns its sha. The
/// clone goes back to its old commit, as `commit_agent_gh_wrapper` leaves it.
fn commit_export_probe(world: &World) -> String {
  let script = world.clone.join("scripts/switch-server.sh");
  charliebot_shell_harness::write_executable(&script, EXPORT_PROBE);
  world.git(&world.clone, &["commit", "-q", "-a", "-m", "probe the exported tree"]);
  let sha = world.git(&world.clone, &["rev-parse", "HEAD"]);
  world.git(&world.clone, &["checkout", "-q", world.old_sha.as_str()]);
  sha
}

// The foreground switch hands its launcher to a transient unit as shell text. systemd expands the launcher's ${...}
// forms before bash reads them, unless the call passes --expand-environment=no; the export then fails before the probe.
#[test]
#[ignore = "integration"]
fn test_a_foreground_switch_runs_its_target_launcher_unchanged() {
  let world = World::new();
  let target = commit_export_probe(&world);

  let run = world.switch(&["rust", &target]);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert!(
    run.stdout.contains("probe: the export holds scripts/ and the target-tree files"),
    "{}",
    world.report(&run)
  );
}

// ---- preflight: check A, the prior switch accounted for every run ------------------------------------------------

#[test]
#[ignore = "integration"]
fn test_prior_switch_that_accounted_for_every_run_passes_the_preflight() {
  let world = World::new();
  world.seed_prior_switch(
    &["readback: run run-success ended during the switch: outcome success"],
    &["run-resumed", "run-success"],
  );
  world.seed_new_server_log(&[("task_recovery_resume", "run-resumed")]);
  let running = format!("rust {}", world.old_sha);

  let run = world.stubbed_preflight(&running, "rust", &world.rust_sha);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert!(run.stdout.contains("every run of the prior switch"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_prior_switch_accepts_a_run_its_readback_logged_died_whose_record_now_says_success() {
  // The prior readback ran before the new server's drain recorded the run's outcome, so the prior log names the run
  // as died with no outcome. The run's record holds success now, and check A accounts for the run by it.
  let world = World::new();
  world.seed_succeeded_run("run-late");
  world.seed_prior_switch(
    &["readback: run run-late died during the switch: outcome none recorded"],
    &["run-late"],
  );
  world.seed_new_server_log(&[]);
  let running = format!("rust {}", world.old_sha);

  let run = world.stubbed_preflight(&running, "rust", &world.rust_sha);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  let accounted = "check A: run run-late ended with outcome success in its own record";
  assert!(run.stdout.contains(accounted), "{}", world.report(&run));
  assert!(run.stdout.contains("every run of the prior switch"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_prior_switch_accepts_a_run_its_readback_logged_died_that_the_new_server_relaunched() {
  // The new server relaunched the run after the prior readback had logged it died, so its launch log holds the
  // worker_spawned record of the run's thread, and check A accounts for it by that record.
  let world = World::new();
  world.seed_prior_switch(
    &["readback: run run-relaunch died during the switch: outcome none recorded"],
    &["run-relaunch"],
  );
  world.seed_new_server_log_text(&format!("{}\n", spawned_line("run-relaunch")));
  let running = format!("rust {}", world.old_sha);

  let run = world.stubbed_preflight(&running, "rust", &world.rust_sha);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  let accounted = "check A: run run-relaunch was relaunched by the new server";
  assert!(run.stdout.contains(accounted), "{}", world.report(&run));
  assert!(run.stdout.contains("every run of the prior switch"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_prior_switch_refuses_a_run_its_readback_logged_died_whose_record_holds_no_outcome() {
  // The run's record ended with no outcome fact, so neither the record nor the readback accounts for it.
  let world = World::new();
  world.seed_ended_run_without_outcome("run-silent");
  world.seed_prior_switch(
    &["readback: run run-silent died during the switch: outcome none recorded"],
    &["run-silent"],
  );
  world.seed_new_server_log(&[]);
  let running = format!("rust {}", world.old_sha);

  let run = world.stubbed_preflight(&running, "rust", &world.rust_sha);

  assert_eq!(run.code, 1, "{}", world.report(&run));
  assert!(run.stdout.contains("unaccounted: run-silent;"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_prior_switch_stopped_at_the_end_of_a_second_accounts_for_the_run_in_the_server_launched_after_it()
 {
  // The old server stopped at .999 of a second. Another server launched earlier in that second, at .687, is not the
  // server the switch started and holds no resume record. The server launched in the next second, at .081, resumed the
  // run, so check A takes that one.
  let world = World::new();
  world.seed_prior_switch_stopped_at("2025-01-01 00:00:01.999", &[], &["run-resumed"]);
  world.seed_server_log_launched_at("2025-01-01 00:00:01.687", &[]);
  world.seed_server_log_launched_at(
    "2025-01-01 00:00:02.081",
    &[("task_recovery_resume", "run-resumed")],
  );
  let running = format!("rust {}", world.old_sha);

  let run = world.stubbed_preflight(&running, "rust", &world.rust_sha);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert!(run.stdout.contains("every run of the prior switch"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_prior_switch_accounts_for_the_run_in_a_server_launched_later_in_its_stop_second() {
  // A server launched in the stop's own second, after the stop, is the server the switch started.
  let world = World::new();
  world.seed_prior_switch(&[], &["run-resumed"]);
  world.seed_server_log_launched_at(
    "2025-01-01 00:00:01.500",
    &[("task_recovery_resume", "run-resumed")],
  );
  let running = format!("rust {}", world.old_sha);

  let run = world.stubbed_preflight(&running, "rust", &world.rust_sha);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert!(run.stdout.contains("every run of the prior switch"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_prior_switch_accounts_for_the_run_in_a_server_restored_into_the_log_its_stopped_server_began()
 {
  // A switch back stops the server it started at .531 and restores the previous one at .600, in the same second. The
  // launcher names both logs for that second and appends the restored launch to the log the stopped server began at
  // .208, so the log's first launch precedes the stop and the launch after the stop is a later line of that log.
  let world = World::new();
  world.seed_prior_switch_stopped_at("2025-01-01 00:00:01.531", &[], &["run-resumed"]);
  world.seed_server_log_launched_at("2025-01-01 00:00:01.208", &[]);
  world.seed_server_log_launched_at(
    "2025-01-01 00:00:01.600",
    &[("task_recovery_resume", "run-resumed")],
  );
  let running = format!("rust {}", world.old_sha);

  let run = world.stubbed_preflight(&running, "rust", &world.rust_sha);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert!(run.stdout.contains("every run of the prior switch"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_prior_switch_killed_after_its_stop_accounts_for_every_run_in_the_server_its_pane_started() {
  // The prior switch's log ends before the server it started, as switch 7's did. Check A reads the server's resume
  // record for the run that resumed. The run that ended with success is accounted by a readback line, which this
  // record holds. Switch 7 wrote no readback line: the test after this one covers its exit-0 run.
  let world = World::new();
  world.seed_prior_switch_killed_after_stop(
    &["readback: run run-success ended during the switch: outcome success"],
    &["run-resumed", "run-success"],
  );
  world.seed_killed_switch_server_log(&[("task_recovery_resume", "run-resumed")]);
  let running = format!("rust {}", world.old_sha);

  let run = world.stubbed_preflight(&running, "rust", &world.rust_sha);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert!(run.stdout.contains("every run of the prior switch"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_prior_switch_killed_before_its_readback_still_names_the_run_that_ended_with_exit_0() {
  // Switch 7's runs as its record and server log hold them: the resumed run reattached on the server its pane started,
  // and the other run ended with exit 0 with no readback line, since the kill came before the readback. Check A's
  // accounting rules are unchanged, so only the reattached run is accounted and the exit-0 run is named.
  let world = World::new();
  world.seed_prior_switch_killed_after_stop(&[], &["run-resumed", "run-success"]);
  world.seed_killed_switch_server_log(&[("task_recovery_resume", "run-resumed")]);
  let running = format!("rust {}", world.old_sha);

  let run = world.stubbed_preflight(&running, "rust", &world.rust_sha);

  assert_eq!(run.code, 1, "{}", world.report(&run));
  assert!(run.stdout.contains("unaccounted: run-success"), "{}", world.report(&run));
  assert!(!run.stdout.contains("run-resumed"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_prior_switch_names_the_gap_when_only_a_server_from_before_its_stop_is_logged() {
  // A server launched before the prior switch's stop is not the server that switch started, so its resume record does
  // not reattach the run.
  let world = World::new();
  world.seed_prior_switch(&[], &["run-resumed"]);
  world.seed_server_log_launched_at(
    "2024-12-31 23:59:59.000",
    &[("task_recovery_resume", "run-resumed")],
  );
  let running = format!("rust {}", world.old_sha);

  let run = world.stubbed_preflight(&running, "rust", &world.rust_sha);

  assert_eq!(run.code, 1, "{}", world.report(&run));
  assert!(run.stdout.contains("unaccounted: run-resumed;"), "{}", world.report(&run));
  assert!(run.stdout.contains("no server log in"), "{}", world.report(&run));
  assert!(
    run.stdout.contains("last server stop at 2025-01-01 00:00:01.000"),
    "{}",
    world.report(&run)
  );
}

#[test]
#[ignore = "integration"]
fn test_prior_switch_killed_before_its_stop_names_the_gap() {
  // The switch stopped no server, so no server log can hold its runs' reattach records.
  let world = World::new();
  world.seed_prior_switch_killed_before_stop(&["run-resumed"]);
  let running = format!("rust {}", world.old_sha);

  let run = world.stubbed_preflight(&running, "rust", &world.rust_sha);

  assert_eq!(run.code, 1, "{}", world.report(&run));
  assert!(run.stdout.contains("unaccounted: run-resumed;"), "{}", world.report(&run));
  assert!(run.stdout.contains("the prior switch stopped no server"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_prior_switch_accepts_a_run_refused_or_errored_after_its_resume() {
  // Each of these runs has a resume record, and a refusal or an error for the same run after it. A reattached run
  // stays accounted whatever its later end, so all three pass.
  let world = World::new();
  world.seed_prior_switch(&[], &["run-refused", "run-errored", "run-resumed"]);
  world.seed_new_server_log(&[
    ("task_recovery_resume", "run-refused"),
    ("task_run_launch_refused", "run-refused"),
    ("task_recovery_resume", "run-errored"),
    ("task_run_error", "run-errored"),
    ("task_recovery_resume", "run-resumed"),
  ]);
  let running = format!("rust {}", world.old_sha);

  let run = world.stubbed_preflight(&running, "rust", &world.rust_sha);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert!(run.stdout.contains("every run of the prior switch"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_prior_switch_accepts_a_quota_end_that_failed_over_after_its_resume() {
  // The server writes a task_run_quota_exhausted record and then a task_run_error record for one quota end; the
  // failover retries the work in a run with its own id. The run that resumed and ended that way is reattached.
  let world = World::new();
  world.seed_prior_switch(&[], &["run-quota"]);
  world.seed_new_server_log(&[
    ("task_recovery_resume", "run-quota"),
    ("task_run_quota_exhausted", "run-quota"),
    ("task_run_error", "run-quota"),
    ("worker_quota_failover", "run-quota"),
  ]);
  let running = format!("rust {}", world.old_sha);

  let run = world.stubbed_preflight(&running, "rust", &world.rust_sha);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert!(run.stdout.contains("every run of the prior switch"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_prior_switch_accepts_a_run_that_outlived_the_switch_and_ended_on_quota_with_no_successor() {
  // The switch reattached the run on the server it started. The run then ran until its account's quota ended it: the
  // server logged a launch refusal and an error for that end, and the session has no retry run. The resume accounts
  // for the run, so the next switch does not stop on it.
  let world = World::new();
  world.seed_failed_run("run-outlived");
  world.seed_quota_rejection("run-outlived");
  world.seed_prior_switch(&[], &["run-outlived"]);
  world.seed_new_server_log(&[
    ("task_recovery_resume", "run-outlived"),
    ("task_run_launch_refused", "run-outlived"),
    ("task_run_error", "run-outlived"),
  ]);
  let running = format!("rust {}", world.old_sha);

  let run = world.stubbed_preflight(&running, "rust", &world.rust_sha);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert!(run.stdout.contains("every run of the prior switch"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_prior_switch_approval_flag_passes_the_run_it_names() {
  let world = World::new();
  world.seed_prior_switch(&[], &["run-silent"]);
  let running = format!("rust {}", world.old_sha);

  let run = world.stubbed_preflight_approved(&running, "rust", &world.rust_sha);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert!(
    run.stdout.contains("proceeding on --approve-unaccounted-runs"),
    "{}",
    world.report(&run)
  );
  assert!(run.stdout.contains("unaccounted: run-silent"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_prior_switch_accepts_a_run_that_failed_over_on_its_quota_end() {
  // A run that failed on its quota end, with the server's retry started in the same session. The prior switch's log
  // records the run as died, as a switch without this rule does. Check A reads the run's own records instead.
  let world = World::new();
  world.seed_failed_run("run-failover");
  world.seed_quota_rejection("run-failover");
  world.seed_retry("run-failover", "run-retry");
  world.seed_prior_switch(
    &["readback: run run-failover died during the switch: outcome failed"],
    &["run-failover"],
  );
  world.seed_new_server_log(&[]);
  let running = format!("rust {}", world.old_sha);

  let run = world.stubbed_preflight(&running, "rust", &world.rust_sha);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  let accounted = "check A: run run-failover ended on its own failure, failure kind quota, successor run run-retry";
  assert!(run.stdout.contains(accounted), "{}", world.report(&run));
  assert!(run.stdout.contains("every run of the prior switch"), "{}", world.report(&run));
}

const SPENT_QUOTA: &str = "Your workspace is out of credits. Add credits to continue.";
const REFUSED_LOGIN: &str = "Failed to authenticate. API Error: 401 Unauthorized";
const POLICY_REFUSED: &str =
  "Policy refusal: the model route rejected this request under its terms of use and policies.";

/// A failed run's kind, stored error, whether the server started a retry, and the `own-failure` kind and successor that
/// account for it. The record's error is the only refusal: no case has a rate-limit record.
type RefusalCase = (&'static str, Option<&'static str>, bool, Option<(&'static str, &'static str)>);

static REFUSAL_CASES: LazyLock<Vec<RefusalCase>> = LazyLock::new(|| {
  // An end that no server watched, with a stderr hint that names a rate limit.
  let unwatched_429: &'static str = format!(
    "{UNWATCHED_END}, so its exit status is unknown; it left no output to date its end. 429 Too Many Requests"
  )
  .leak();
  vec![
    ("conditions_check", Some(SPENT_QUOTA), false, Some(("quota", "none"))),
    ("work", Some(SPENT_QUOTA), true, Some(("quota", "run-retry"))),
    ("work", Some(REFUSED_LOGIN), true, Some(("access_refused", "run-retry"))),
    ("work", Some(POLICY_REFUSED), true, Some(("policy_refused", "run-retry"))),
    ("conditions_check", Some("APIConnectionError: Connection error."), false, None),
    (
      "conditions_check",
      Some("Failed to authenticate. API Error: 503 Service Unavailable"),
      false,
      None,
    ),
    ("conditions_check", Some(""), false, None),
    ("conditions_check", None, false, None),
    ("work", Some(SPENT_QUOTA), false, None),
    ("review", Some(REFUSED_LOGIN), false, None),
    ("manager_turn", Some(POLICY_REFUSED), false, None),
    ("conditions_check", Some(unwatched_429), false, None),
  ]
});

/// Seeds `run-ended` as the failed run of `case`.
fn seed_refusal_case(world: &World, case: &RefusalCase) {
  let (kind, error, retried, _) = *case;
  world.seed_failed_run("run-ended");
  world.set_run_error("run-ended", kind, error);
  if retried {
    world.seed_retry("run-ended", "run-retry");
  }
}

#[test]
#[ignore = "integration"]
fn test_prior_switch_judges_a_run_by_the_refusal_its_record_states() {
  for case in REFUSAL_CASES.iter() {
    let world = World::new();
    seed_refusal_case(&world, case);
    world.seed_prior_switch(&[], &["run-ended"]);
    world.seed_new_server_log(&[]);
    let running = format!("rust {}", world.old_sha);

    let run = world.stubbed_preflight(&running, "rust", &world.rust_sha);

    let (code, verdict) = match case.3 {
      Some((kind, successor)) => (
        0,
        format!(
          "check A: run run-ended ended on its own failure, failure kind {kind}, successor run {successor}"
        ),
      ),
      None => (1, "unaccounted: run-ended;".to_string()),
    };
    assert_eq!(run.code, code, "{case:?}: {}", world.report(&run));
    assert!(run.stdout.contains(&verdict), "{case:?}: {}", world.report(&run));
  }
}

#[test]
#[ignore = "integration"]
fn test_prior_switch_refuses_a_run_the_switch_interrupted_that_ended_on_quota_with_no_successor() {
  // The switch's readback found the run dead: no server resumed it, and no retry continued it. Its quota end with no
  // successor is the same end that the accepted run above has, so only the missing resume decides the verdict.
  let world = World::new();
  world.seed_failed_run("run-stranded");
  world.seed_quota_rejection("run-stranded");
  world.seed_prior_switch(
    &["readback: run run-stranded died during the switch: outcome failed"],
    &["run-stranded"],
  );
  world.seed_new_server_log(&[]);
  let running = format!("rust {}", world.old_sha);

  let run = world.stubbed_preflight(&running, "rust", &world.rust_sha);

  assert_eq!(run.code, 1, "{}", world.report(&run));
  assert!(run.stdout.contains("unaccounted: run-stranded;"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_prior_switch_refuses_a_failed_run_whose_retry_has_no_quota_end_of_its_own() {
  let world = World::new();
  world.seed_failed_run("run-silent");
  world.seed_retry("run-silent", "run-silent-retry");
  world.seed_prior_switch(&[], &["run-silent"]);
  let running = format!("rust {}", world.old_sha);

  let run = world.stubbed_preflight(&running, "rust", &world.rust_sha);

  assert_eq!(run.code, 1, "{}", world.report(&run));
  assert!(run.stdout.contains("unaccounted: run-silent;"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_prior_switch_accepts_a_run_that_failed_before_the_old_server_stopped() {
  check_a_by_the_recorded_end("2025-01-01T00:00:00.500000Z", 0);
}

#[test]
#[ignore = "integration"]
fn test_prior_switch_refuses_a_run_the_stop_killed_whose_ended_at_lies_before_the_stop() {
  check_a_by_the_recorded_end("2025-01-01T00:00:02.000000Z", 1);
}

/// Check A over a failed run whose `ended_at` lies before the prior switch's stop and whose end was recorded at
/// `recorded_at`. A later server's drain records such an end after the stop, so only the recorded time decides.
fn check_a_by_the_recorded_end(recorded_at: &str, code: i32) {
  let world = World::new();
  world.seed_failed_run_recorded_at("run-failed", "2025-01-01T00:00:00.500000Z", recorded_at);
  world.seed_prior_switch(
    &["readback: run run-failed died during the switch: outcome failed"],
    &["run-failed"],
  );
  world.seed_new_server_log(&[]);
  let running = format!("rust {}", world.old_sha);

  let run = world.stubbed_preflight(&running, "rust", &world.rust_sha);

  assert_eq!(run.code, code, "{}", world.report(&run));
  let verdict = if code == 0 {
    "check A: run run-failed ended before the prior switch's last server stop: outcome failed"
  } else {
    "unaccounted: run-failed;"
  };
  assert!(run.stdout.contains(verdict), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_prior_switch_accepts_runs_interrupted_after_the_rollback_with_successors() {
  // The 2026-12-19 switch went live, failed its delegation check and rolled itself back in one log: the forward stop,
  // the failed readback, then the switch back's own stop of the new server, which check A reads as the last stop.
  // Four live runs the restored server never reattached ended by themselves and were settled interrupted after that
  // stop; each session went on in a retry run. Check A accounts for each by its own record and successor, with no
  // flag. The other runs are accounted by the present classes.
  let mut world = World::new();
  let lost: [(&str, &str, &str, &str); 4] = [
    (
      "run-lost-1",
      "2025-01-01T00:00:07.100000Z",
      "run-lost-1-retry",
      "2025-01-01T00:00:08.100000Z",
    ),
    (
      "run-lost-2",
      "2025-01-01T00:00:07.200000Z",
      "run-lost-2-retry",
      "2025-01-01T00:00:08.200000Z",
    ),
    (
      "run-lost-3",
      "2025-01-01T00:00:07.300000Z",
      "run-lost-3-retry",
      "2025-01-01T00:00:08.300000Z",
    ),
    (
      "run-lost-4",
      "2025-01-01T00:00:07.400000Z",
      "run-lost-4-retry",
      "2025-01-01T00:00:08.400000Z",
    ),
  ];
  for (run, ended, successor, started) in lost {
    world.seed_interrupted_run(run, ended);
    world.seed_retry_started_at(run, successor, started);
  }
  world.seed_succeeded_run("run-success");
  world.seed_failed_run_recorded_at(
    "run-early",
    "2025-01-01T00:00:00.500000Z",
    "2025-01-01T00:00:00.500000Z",
  );
  world.seed_failed_run("run-quota");
  world.seed_quota_rejection("run-quota");
  world.seed_retry("run-quota", "run-quota-retry");
  world.seed_prior_switch_rolled_back(
    "2025-01-01 00:00:06.000",
    &["readback: the delegation check failed; switching back"],
    &[
      "run-resumed",
      "run-success",
      "run-early",
      "run-quota",
      "run-lost-1",
      "run-lost-2",
      "run-lost-3",
      "run-lost-4",
    ],
  );
  world.seed_server_log_launched_at(
    "2025-01-01 00:00:06.500",
    &[("task_recovery_resume", "run-resumed")],
  );
  let running = format!("rust {}", world.old_sha);

  let run = world.stubbed_preflight(&running, "rust", &world.rust_sha);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  for (lost_run, _, successor, _) in lost {
    let accounted = format!(
      "check A: run {lost_run} ended interrupted after the prior switch's last server stop, successor run {successor}"
    );
    assert!(run.stdout.contains(&accounted), "{}", world.report(&run));
  }
  assert!(run.stdout.contains("every run of the prior switch"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_prior_switch_accepts_runs_a_later_server_start_took_back() {
  // A rolled-back switch whose restored server took back only some of the live runs. A plain restart then reattached
  // one that still ran and drained one that had ended, recording it failed. Check A refuses both until that later
  // server's log exists. A run with no end and no reattachment on any server stays refused, and so does a run the
  // first server drained as failed: that is how a run the switch killed ends.
  let mut world = World::new();
  world.seed_live_run("run-silent", None);
  world.seed_failed_run("run-drained");
  world.seed_failed_run("run-killed");
  world.seed_prior_switch_rolled_back(
    "2025-01-01 00:00:06.000",
    &["readback: run run-later was not adopted"],
    &["run-first", "run-later", "run-drained", "run-silent", "run-killed"],
  );
  world.seed_server_log_launched_at(
    "2025-01-01 00:00:06.500",
    &[("task_recovery_resume", "run-first"), ("task_recovery_drain", "run-killed")],
  );
  let running = format!("rust {}", world.old_sha);

  let before = world.stubbed_preflight(&running, "rust", &world.rust_sha);

  assert_eq!(before.code, 1, "{}", world.report(&before));
  assert!(
    before.stdout.contains("unaccounted: run-later run-drained run-silent run-killed;"),
    "{}",
    world.report(&before)
  );

  world.seed_server_log_launched_at(
    "2025-01-01 00:10:00.000",
    &[("task_recovery_resume", "run-later"), ("task_recovery_drain", "run-drained")],
  );

  let after = world.stubbed_preflight(&running, "rust", &world.rust_sha);

  assert_eq!(after.code, 1, "{}", world.report(&after));
  assert!(after.stdout.contains("unaccounted: run-silent run-killed;"), "{}", world.report(&after));
  let drained =
    "check A: run run-drained ended unattended, and a later server recorded its outcome failed";
  assert!(after.stdout.contains(drained), "{}", world.report(&after));
}

#[test]
#[ignore = "integration"]
fn test_prior_switch_refuses_an_interrupted_run_with_no_later_run() {
  // The run's record ends interrupted after the prior switch's last stop, but no run of its session started after
  // that end, so nothing carried the session's work on.
  let mut world = World::new();
  world.seed_interrupted_run("run-lost", "2025-01-01T00:00:02.000000Z");
  world.seed_prior_switch(&[], &["run-lost"]);
  world.seed_new_server_log(&[]);
  let running = format!("rust {}", world.old_sha);

  let run = world.stubbed_preflight(&running, "rust", &world.rust_sha);

  assert_eq!(run.code, 1, "{}", world.report(&run));
  assert!(run.stdout.contains("unaccounted: run-lost;"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_prior_switch_refuses_an_interrupted_run_whose_process_still_runs() {
  // The record says the run ended interrupted after the stop and a later run of its session started, but the process
  // instance it names still runs, so the record's end is not a settled loss.
  let mut world = World::new();
  world.seed_interrupted_run_with_live_process("run-lost", "2025-01-01T00:00:02.000000Z");
  world.seed_retry_started_at("run-lost", "run-lost-retry", "2025-01-01T00:00:03.000000Z");
  world.seed_prior_switch(&[], &["run-lost"]);
  world.seed_new_server_log(&[]);
  let running = format!("rust {}", world.old_sha);

  let run = world.stubbed_preflight(&running, "rust", &world.rust_sha);

  assert_eq!(run.code, 1, "{}", world.report(&run));
  assert!(run.stdout.contains("unaccounted: run-lost;"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_prior_switch_refuses_a_run_with_no_terminal_record() {
  // The run's record ended after the stop and its session went on in a retry, but no run_finished fact names a
  // terminal outcome for it, so no class can account for it.
  let world = World::new();
  world.seed_ended_run_without_outcome("run-silent");
  world.seed_retry_started_at("run-silent", "run-silent-retry", "2026-11-27T00:00:00.000000Z");
  world.seed_prior_switch(&[], &["run-silent"]);
  world.seed_new_server_log(&[]);
  let running = format!("rust {}", world.old_sha);

  let run = world.stubbed_preflight(&running, "rust", &world.rust_sha);

  assert_eq!(run.code, 1, "{}", world.report(&run));
  assert!(run.stdout.contains("unaccounted: run-silent;"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_prior_switch_fails_on_a_run_whose_records_cannot_be_read() {
  // The run's metadata file is not JSON: the outcome read fails hard and names the run, as before this class.
  let world = World::new();
  world.seed_unreadable_run("run-broken");
  world.seed_prior_switch(&[], &["run-broken"]);
  world.seed_new_server_log(&[]);
  let running = format!("rust {}", world.old_sha);

  let run = world.stubbed_preflight(&running, "rust", &world.rust_sha);

  assert_eq!(run.code, 1, "{}", world.report(&run));
  assert!(
    run.stdout.contains("cannot read the outcome of run run-broken"),
    "{}",
    world.report(&run)
  );
}

#[test]
#[ignore = "integration"]
fn test_prior_switch_refuses_a_host_with_no_switch_record_without_the_flag() {
  let world = World::new();
  world.remove_switch_records();
  let running = format!("rust {}", world.old_sha);

  let run = world.stubbed_preflight(&running, "rust", &world.rust_sha);

  assert_eq!(run.code, 1, "{}", world.report(&run));
  assert!(run.stdout.contains("no switch record under"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_a_process_that_only_quotes_the_switch_script_does_not_block_the_preflight() {
  let mut world = World::new();
  let prompt = format!(
    "You are the release worker. Read the brief, then run scripts/switch-server.sh rust {} once the checks in \
     scripts/release/lock.sh pass. Report the verdict and the log path, and restart nothing else.",
    world.rust_sha
  );
  world.spawn_quoting_process(&prompt);
  let running = format!("rust {}", world.old_sha);

  let run = world.stubbed_preflight(&running, "rust", &world.rust_sha);

  assert_eq!(run.code, 0, "{}", world.report(&run));
}

// ---- the host release lock ----------------------------------------------------------------------------------------

#[test]
#[ignore = "integration"]
fn test_a_switch_that_finds_the_release_lock_held_refuses_at_once_and_names_the_holder() {
  let world = World::new();
  let commit = world.rust_sha.clone();
  let mut holder = LockHolder::start(
    &world.clone.join("scripts/release/lock.sh"),
    &world.env,
    "switch-server.sh",
    &commit,
  );
  let started = Instant::now();

  let run = world.switch(&["rust", &commit]);

  let elapsed = started.elapsed();
  assert_eq!(run.code, 1, "{}", world.report(&run));
  assert!(elapsed < Duration::from_secs(2), "the refusal took {elapsed:?}: {}", world.report(&run));
  assert!(run.stdout.contains("script=switch-server.sh"), "{}", world.report(&run));
  assert!(run.stdout.contains(&format!("commit={commit}")), "{}", world.report(&run));
  assert!(run.stdout.contains(&format!("pid={}", holder.pid())), "{}", world.report(&run));
  assert!(run.stdout.contains("started="), "{}", world.report(&run));

  // A holder that dies leaves the lock free: the next switch gets past it and fails later, in its preflight. The
  // second switch starts in a later second, so its log is not the file the refusal's log shares a name with.
  holder.kill();
  assert!(holder.record().exists(), "the killed holder left no stale record");
  drop(world.take_port_listener());
  thread::sleep(Duration::from_secs(1));
  let run = world.switch(&["rust", &commit]);
  assert!(
    !run.stdout.contains("is held"),
    "the stale record blocked the next switch: {}",
    world.report(&run)
  );
  assert!(
    run.stdout.contains("expected one server listening"),
    "the switch did not get past the lock: {}",
    world.report(&run)
  );
}

// ---- preflight: the configuration check reads the target's own commit -------------------------------------------

/// The agent gh wrapper: a file the configuration check requires, which the fixture's old commit lacks.
const AGENT_GH_WRAPPER: &str = "rust/crates/runtime/agents/gh_wrapper/gh";

/// The new commit from the agent gh wrapper committed on top of the clone's old commit. The clone ends at the
/// old commit, as a fresh world starts.
fn commit_agent_gh_wrapper(world: &World) -> String {
  let wrapper = world.clone.join(AGENT_GH_WRAPPER);
  fs::create_dir_all(wrapper.parent().expect("a parent")).expect("the wrapper directory");
  charliebot_shell_harness::write_executable(&wrapper, "#!/usr/bin/env bash\nexit 0\n");
  world.git(&world.clone, &["add", "rust"]);
  world.git(&world.clone, &["commit", "-q", "-m", "add the agent gh wrapper"]);
  let sha = world.git(&world.clone, &["rev-parse", "HEAD"]);
  world.git(&world.clone, &["checkout", "-q", world.old_sha.as_str()]);
  sha
}

/// Points the switch's TMPDIR at a directory of its own and returns it. `mktemp` names what it creates `tmp.*`.
fn switch_tmpdir(world: &mut World) -> PathBuf {
  let tmp = world.sandbox.dir("switch-tmp");
  world.env.insert("TMPDIR".to_string(), tmp.display().to_string());
  tmp
}

/// The switch removes each temporary directory it makes on every exit path, so none is left under `tmp`.
fn assert_no_temporary_directory_left(tmp: &Path) {
  let left: Vec<String> = fs::read_dir(tmp)
    .expect("the switch's temporary directory")
    .map(|entry| entry.expect("a directory entry").file_name().to_string_lossy().into_owned())
    .filter(|name| name.starts_with("tmp."))
    .collect();
  assert!(left.is_empty(), "the switch left temporary directories: {left:?}");
}

#[test]
#[ignore = "integration"]
fn test_switch_passes_a_config_check_that_needs_a_file_only_the_target_commit_adds() {
  let mut world = World::new();
  let target = commit_agent_gh_wrapper(&world);
  install_release(&world.releases, &target);
  write_behavior(
    &world.releases.join(&target),
    &[("check_config_requires", json!(AGENT_GH_WRAPPER))],
  );
  let pane = world.start_pane();
  world.start_server(&pane);
  let tmp = switch_tmpdir(&mut world);

  let run = world.switch(&["rust", &target]);

  // The clone holds the old commit, which lacks the wrapper: the check passes only on the target's own files.
  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert_eq!(world.git(&world.clone, &["rev-parse", "HEAD"]), target);
  assert!(world.serves_release(&target), "{}", world.report(&run));
  assert_no_temporary_directory_left(&tmp);
}

#[test]
#[ignore = "integration"]
fn test_a_refusal_by_the_target_config_check_changes_nothing() {
  let mut world = World::new();
  // The target's own commit lacks the wrapper, so the refusal is real: the check reads that commit, not the clone.
  let target = world.rust_sha.clone();
  write_behavior(
    &world.releases.join(&target),
    &[("check_config_requires", json!(AGENT_GH_WRAPPER))],
  );
  let pane = world.start_pane();
  world.start_server(&pane);
  let tmp = switch_tmpdir(&mut world);
  let index_before = world.git(&world.clone, &["ls-files", "--stage"]);
  let worktrees_before = world.git(&world.clone, &["worktree", "list", "--porcelain"]);

  let run = world.switch(&["rust", &target]);

  assert_eq!(run.code, 1, "{}", world.report(&run));
  assert!(run.stdout.contains("rejects the home"), "{}", world.report(&run));
  world.assert_untouched();
  assert_eq!(world.git(&world.clone, &["status", "--porcelain"]), "", "{}", world.report(&run));
  assert_eq!(
    world.git(&world.clone, &["ls-files", "--stage"]),
    index_before,
    "{}",
    world.report(&run)
  );
  assert_eq!(world.git(&world.clone, &["worktree", "list", "--porcelain"]), worktrees_before);
  assert_no_temporary_directory_left(&tmp);
}

#[test]
#[ignore = "integration"]
fn test_switch_with_config_installs_and_restores_on_failure() {
  let mut world = World::new();
  let config = world.home.join("config.yaml");
  let old = format!("{}legacy:\n  enabled: true\n", fs::read_to_string(&config).expect("config"));
  let target = old.replace("legacy:", "github:");
  fs::write(&config, &old).expect("old config");
  let input = world.root().join("target.yaml");
  fs::write(&input, &target).expect("target config");
  write_behavior(&world.releases.join(&world.old_sha), &[("refuses_config_key", json!("github"))]);
  write_behavior(&world.releases.join(&world.new_sha), &[("refuses_config_key", json!("legacy"))]);
  let pane = world.start_pane();
  world.start_server(&pane);
  world.seed_live_run("run-config", Some("claude-opus"));
  write_behavior(
    &world.releases.join(&world.new_sha),
    &[
      ("refuses_config_key", json!("legacy")),
      ("start_requires_config_key", json!("github")),
      ("adopt", json!(false)),
    ],
  );

  let run =
    world.switch(&["rust", &world.new_sha, "--config", input.to_str().expect("input path")]);

  assert_eq!(run.code, 2, "{}", world.report(&run));
  assert!(world.serves_release(&world.old_sha), "{}", world.report(&run));
  assert_eq!(fs::read_to_string(&config).expect("restored config"), old);
  let report = world.report(&run);
  let backup = report
    .lines()
    .find_map(|line| line.split_once("config backup: ").map(|(_, path)| path))
    .expect("backup path in log");
  assert_eq!(fs::read_to_string(backup).expect("backup"), old);
  assert!(report.contains("restored config backup:"), "{report}");
  assert!(report.contains("readback: run run-config was not adopted"), "{report}");
}

#[test]
#[ignore = "integration"]
fn test_switch_with_config_refuses_target_config_without_changes() {
  let world = World::new();
  let config = world.home.join("config.yaml");
  let old = fs::read(&config).expect("old config");
  let input = world.root().join("target.yaml");
  fs::write(
    &input,
    format!("{}github:\n  enabled: true\n", String::from_utf8(old.clone()).expect("utf8")),
  )
  .expect("target config");
  write_behavior(&world.releases.join(&world.new_sha), &[("refuses_config_key", json!("github"))]);
  let pane = world.start_pane();
  world.start_server(&pane);

  let run =
    world.switch(&["rust", &world.new_sha, "--config", input.to_str().expect("input path")]);

  assert_eq!(run.code, 1, "{}", world.report(&run));
  assert_eq!(fs::read(&config).expect("unchanged config"), old);
  world.assert_untouched();
  assert!(!world.report(&run).contains("config backup:"));
}

/// The world's home rewritten to hold `config.star` alone. Returns that file and its content.
fn use_config_star(world: &World) -> (PathBuf, String) {
  let yaml = world.home.join("config.yaml");
  let text = star::star_config(&fs::read_to_string(&yaml).expect("config"));
  let path = world.home.join("config.star");
  fs::write(&path, &text).expect("config.star");
  fs::remove_file(&yaml).expect("remove config.yaml");
  (path, text)
}

#[test]
#[ignore = "integration"]
fn test_switch_with_config_on_a_star_home_restores_the_config_after_a_failed_start() {
  let world = World::new();
  let (config, old) = use_config_star(&world);
  let input = world.root().join("target.star");
  fs::write(&input, format!("# target\n{old}")).expect("target config");
  let pane = world.start_pane();
  world.start_server(&pane);
  write_behavior(&world.releases.join(&world.new_sha), &[("reaches_ready", json!(false))]);

  let run =
    world.switch(&["rust", &world.new_sha, "--config", input.to_str().expect("input path")]);

  assert_eq!(run.code, 2, "{}", world.report(&run));
  assert!(world.serves_release(&world.old_sha), "{}", world.report(&run));
  assert_eq!(fs::read_to_string(&config).expect("restored config"), old);
  assert!(!world.home.join("config.yaml").exists());
  assert!(world.report(&run).contains("restored config backup:"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_switch_with_config_on_a_star_home_keeps_the_target_config_after_success() {
  let world = World::new();
  let (config, old) = use_config_star(&world);
  let target = format!("# target\n{old}");
  let input = world.root().join("target.star");
  fs::write(&input, &target).expect("target config");
  let pane = world.start_pane();
  world.start_server(&pane);

  let run = switch_from_export(&world, &input);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert_eq!(fs::read_to_string(&config).expect("installed config"), target);
  assert!(!world.home.join("config.yaml").exists());
}

#[test]
#[ignore = "integration"]
fn test_switch_with_config_refuses_the_format_the_home_does_not_use() {
  for (star_home, input_name, used) in
    [(true, "target.yaml", "config.star"), (false, "target.star", "config.yaml")]
  {
    let world = World::new();
    if star_home {
      use_config_star(&world);
    }
    let config = world.home.join(used);
    let old = fs::read(&config).expect("old config");
    let input = world.root().join(input_name);
    fs::write(&input, &old).expect("target config");
    let pane = world.start_pane();
    world.start_server(&pane);

    let run =
      world.switch(&["rust", &world.new_sha, "--config", input.to_str().expect("input path")]);

    let report = world.report(&run);
    assert_eq!(run.code, 1, "{report}");
    assert!(report.contains(&format!("uses {used}")), "{report}");
    assert_eq!(fs::read(&config).expect("unchanged config"), old);
    assert_eq!(world.home.join("config.yaml").exists(), !star_home);
    assert_eq!(world.home.join("config.star").exists(), star_home);
    world.assert_untouched();
  }
}

fn switch_from_export(world: &World, input: &Path) -> Run {
  let scripts = world.root().join("export/scripts");
  for path in [
    "home-paths.sh",
    "switch-server.sh",
    "systemd-user.sh",
    "install-slice-units.sh",
    "live-capture.sh",
    "release/lock.sh",
    "release/executor.sh",
    "switch/live-runs.sh",
    "switch/readback.sh",
    "switch/server-state.sh",
    "switch/prior-check.sh",
    "switch/config.sh",
    "switch/delegation-removal.sh",
    "switch/check-request.sh",
    "switch/cleanup.sh",
    "switch/model-verdict.sh",
    "switch/check-session.sh",
    "switch/back-run.sh",
    "switch/state-copy.sh",
    "switch/pane-lookup.sh",
    "switch/disk.sh",
    "switch/parallel.sh",
    "switch/finish.sh",
    "switch/holder.sh",
    "switch/talk-open.sh",
    "switch/backup-alive.sh",
    "switch/missing-settings.sh",
    "switch/skill-sync.sh",
    "switch/ready-check.sh",
    "switch/target-tree.sh",
  ] {
    let dest = scripts.join(path);
    fs::create_dir_all(dest.parent().expect("script parent")).expect("export directories");
    harness::copy_file(&harness::repo_root().join("scripts").join(path), &dest);
  }
  let mut env = world.env.clone();
  env.insert("CHARLIEBOT_REPO_ROOT".to_string(), world.clone.display().to_string());
  let mut command = harness::command("bash", &env);
  command.arg(scripts.join("switch-server.sh")).args([
    "rust",
    &world.new_sha,
    "--config",
    input.to_str().expect("input path"),
  ]);
  harness::run(&mut command)
}

#[test]
#[ignore = "integration"]
fn test_switch_with_config_keeps_target_config_after_success() {
  let world = World::new();
  let config = world.home.join("config.yaml");
  let old = format!("{}legacy:\n  enabled: true\n", fs::read_to_string(&config).expect("config"));
  let target = old.replace("legacy:", "github:");
  fs::write(&config, &old).expect("old config");
  let input = world.root().join("target.yaml");
  fs::write(&input, &target).expect("target config");
  write_behavior(&world.releases.join(&world.old_sha), &[("refuses_config_key", json!("github"))]);
  write_behavior(&world.releases.join(&world.new_sha), &[("refuses_config_key", json!("legacy"))]);
  let pane = world.start_pane();
  world.start_server(&pane);

  let run = switch_from_export(&world, &input);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert_eq!(fs::read_to_string(&config).expect("installed config"), target);
  let stages = world.root().join("logs/live-screenshots");
  let stage = fs::read_dir(stages).unwrap().next().unwrap().unwrap().path();
  assert_eq!(fs::read_dir(stage).unwrap().count(), 24);
  assert!(world.serves_release(&world.new_sha), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_switch_with_config_restores_the_serving_config_only_when_switch_back_is_refused() {
  for (back_rc, serving, code, expected) in [
    (1, "yes", 5, "new"),
    (1, "no", 3, "old"),
    (6, "no", 2, "old"),
    (7, "no", 2, "old"),
    (8, "no", 2, "old"),
  ] {
    let world = World::new();
    let work = world.sandbox.dir("config-work");
    let backup = world.home.join("config-backup");
    let config = world.home.join("config.yaml");
    fs::write(&backup, "old").expect("backup");
    fs::write(&config, "new").expect("new config");
    // The old switch reads its restored config before refusing it or serving with a check outstanding.
    let stub = world.sandbox.dir("back-run-stub");
    fs::create_dir_all(stub.join("switch")).expect("the back run stub");
    fs::write(
      stub.join("switch/target-tree.sh"),
      format!(
        r#"cmp "$HOME_DIR/config.yaml" "$CONFIG_BACKUP" || exit 90
touch "$WORK/old-config-checked"
if [ {back_rc} = 1 ]; then echo refused; fi
exit {back_rc}
"#
      ),
    )
    .expect("the back run stub");
    let script = r#"
source "$1" rust "$2"
WORK=$3
CONFIG_BACKUP=$4
IS_SERVING=$5
SCRIPT_DIR=$6
export WORK CONFIG_BACKUP HOME_DIR
LOG=$WORK/switch.log
CONFIG_INSTALLED=1
OLD_STOPPED=1
PREV_CURRENT=previous
PREV_IMPL=previous
OLD_SHA=$2
PORT=1
WANT=target
new_serving() { [ "$IS_SERVING" = yes ]; }
back_failed() { exit 3; }
switch_back forced
"#;
    let mut command = harness::command("bash", &world.env);
    command
      .args(["-c", script, "bash"])
      .arg(world.switch_script())
      .arg(&world.old_sha)
      .arg(&work)
      .arg(&backup)
      .arg(serving)
      .arg(&stub);
    let run = harness::run(&mut command);
    assert_eq!(run.code, code, "{}", world.report(&run));
    if serving == "yes" {
      assert!(run.stdout.contains("refused"), "{}", world.report(&run));
    }
    assert!(work.join("old-config-checked").exists(), "{}", world.report(&run));
    assert_eq!(fs::read_to_string(&config).expect("remaining config"), expected);
    assert_eq!(fs::read_to_string(&backup).expect("unchanged backup"), "old");
  }
}

// ---- the old release must accept the home before the new one stops -----------------------------------------------

/// The top-level section the stand-ins append to config.yaml and the old release refuses: a key only the new release
/// knows.
const UNKNOWN_SECTION: &str = "github";

/// The text the stand-in appends for `UNKNOWN_SECTION`.
const UNKNOWN_SECTION_TEXT: &str = "github:\n  enabled: true\n";

fn sha256_of(bytes: &[u8]) -> String {
  format!("{:x}", Sha256::digest(bytes))
}

#[test]
#[ignore = "integration"]
fn test_preflight_refuses_when_the_old_release_rejects_the_config_and_stops_nothing() {
  let world = World::new();
  let pane = world.start_pane();
  world.start_server(&pane);
  // The config gains the section while the old server runs, and the old release refuses it.
  let config = world.home.join("config.yaml");
  let mut text = fs::read_to_string(&config).expect("the config");
  text.push_str(UNKNOWN_SECTION_TEXT);
  fs::write(&config, text).expect("the config");
  write_behavior(
    &world.releases.join(&world.old_sha),
    &[("refuses_config_key", json!(UNKNOWN_SECTION))],
  );

  let run = world.switch(&["rust", &world.rust_sha]);

  assert_eq!(run.code, 1, "{}", world.report(&run));
  assert!(run.stdout.contains("unknown config key(s) 'github'"), "{}", world.report(&run));
  world.assert_untouched();
}

#[test]
#[ignore = "integration"]
fn test_switch_back_keeps_the_serving_new_release_when_the_old_release_rejects_the_config() {
  let mut world = World::new();
  world.env.insert("CHARLIEBOT_SWITCH_DELEGATION_WAIT_S".to_string(), "2".to_string());
  let pane = world.start_pane();
  world.start_server(&pane);
  let new_sha = world.new_sha.clone();
  write_behavior(
    &world.releases.join(&world.old_sha),
    &[("refuses_config_key", json!(UNKNOWN_SECTION))],
  );
  // The new release adds the section as it starts, after the preflight, and its delegation check then fails.
  write_behavior(
    &world.releases.join(&new_sha),
    &[
      ("adds_config_key", json!(UNKNOWN_SECTION)),
      ("task_state", json!("running")),
      ("first_command", json!("none")),
    ],
  );
  let config = world.home.join("config.yaml");
  let before_new_release = fs::read(&config).expect("the config");

  let run = world.switch(&["rust", &new_sha]);

  assert_eq!(run.code, 5, "{}", world.report(&run));
  let report = world.report(&run);
  // The serving release's own CLI rejects the key this fixture adds, so only the attempt is asserted.
  assert!(report.contains("skill sync"), "{report}");
  assert!(
    report.contains(&format!("--check-config of {} rejects the home", world.old_sha))
      && report.contains("unknown config key(s) 'github'"),
    "{report}"
  );
  assert!(
    report.contains(&format!(
      "SWITCH CHECK FAILED, NEW RELEASE KEEPS SERVING: the delegation check failed; rust {new_sha} serves port {}",
      world.port
    )),
    "{report}"
  );
  assert!(world.serves_release(&new_sha), "{}", world.report(&run));
  assert_eq!(
    fs::read_link(world.releases.join("current")).expect("current"),
    PathBuf::from(&new_sha)
  );
  // The switch wrote no config: the file holds what the new release added as it started, and nothing more.
  let mut written = before_new_release;
  written.extend_from_slice(UNKNOWN_SECTION_TEXT.as_bytes());
  assert_eq!(
    sha256_of(&fs::read(&config).expect("the config")),
    sha256_of(&written),
    "{}",
    world.report(&run)
  );
}

#[test]
#[ignore = "integration"]
fn test_switch_back_exits_3_without_starting_the_old_release_when_the_old_release_rejects_the_config()
 {
  let world = World::new();
  let pane = world.start_pane();
  world.start_server(&pane);
  let new_sha = world.new_sha.clone();
  write_behavior(
    &world.releases.join(&world.old_sha),
    &[("refuses_config_key", json!(UNKNOWN_SECTION))],
  );
  // The new release adds the section and exits before server_ready, so no server serves the port when the switch
  // checks the old release.
  write_behavior(
    &world.releases.join(&new_sha),
    &[("adds_config_key", json!(UNKNOWN_SECTION)), ("reaches_ready", json!(false))],
  );

  let run = world.switch(&["rust", &new_sha]);

  // The switch back is the old release's own switch: its preflight refuses the home before it starts anything.
  assert_eq!(run.code, 3, "{}", world.report(&run));
  let report = world.report(&run);
  assert!(
    report
      .contains(&format!("preflight failed: --check-config of {} rejects the home", world.old_sha))
      && report.contains("unknown config key(s) 'github'"),
    "{report}"
  );
  assert!(report.contains("SWITCH BACK FAILED: the switch back of rust "), "{report}");
  // One launch for the server the test started and one for the new release. The switch back started nothing.
  world.assert_server_scope_records(2);
  assert!(world.listener_pids().is_empty(), "a server still listens on port {}", world.port);
}

// A referenced access key: the switch reads it with `op` itself, so a switch back needs no running server, and no file
// of the flow goes to the on-disk temporary directory.
#[test]
#[ignore = "integration"]
fn test_a_switch_with_a_referenced_key_switches_back_and_completes() {
  let mut world = World::new();
  world.reference_the_access_key();
  let pane = world.start_pane();
  world.start_server(&pane);
  let new_sha = world.new_sha.clone();
  write_behavior(&world.releases.join(&new_sha), &[("reaches_ready", json!(false))]);

  let back = world.switch(&["rust", &new_sha]);

  let report = world.report(&back);
  assert_eq!(back.code, 2, "{report}");
  assert!(
    report.contains(&format!("switched back: rust {} serves port {}", world.old_sha, world.port)),
    "{report}"
  );

  write_behavior(&world.releases.join(&new_sha), &[]);
  let forward = world.switch(&["rust", &new_sha]);
  let report = world.report(&forward);
  assert_eq!(forward.code, 0, "{report}");
  assert!(world.serves_release(&new_sha), "{report}");
}

#[test]
#[ignore = "integration"]
fn test_a_switch_stops_before_the_old_server_when_op_cannot_read_the_key() {
  let mut world = World::new();
  let op = world.reference_the_access_key();
  let pane = world.start_pane();
  world.start_server(&pane);
  charliebot_shell_harness::write_executable(&op, "#!/bin/sh\necho 'no such item' >&2\nexit 1\n");
  let new_sha = world.new_sha.clone();

  let run = world.switch(&["rust", &new_sha]);

  let report = world.report(&run);
  assert_ne!(run.code, 0, "{report}");
  assert!(report.contains("cannot read the access key"), "{report}");
  world.assert_untouched();
}

/// A run token for the caller session's run, which the fake server's runs listing answers. The switch's caller check
/// reads the two ids from the payload and does not check the signature.
fn caller_run_token() -> String {
  let payload = json!({"session_id": "caller-session", "run_id": "caller-run"}).to_string();
  format!("{}.unsigned", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload))
}

#[test]
#[ignore = "integration"]
fn test_switch_back_under_a_run_token_restarts_the_old_release_when_the_new_server_never_starts() {
  // A session's trigger runs the switch with its run token. The forward run's caller check asks the old server, which
  // answers the caller's manager turn. The switch back starts from an empty port, and it must not ask that server again.
  let world = World::new();
  let pane = world.start_pane();
  write_behavior(
    &world.releases.join(&world.old_sha),
    &[("caller_run_kind", json!("manager_turn"))],
  );
  world.start_server(&pane);
  let new_sha = world.new_sha.clone();
  write_behavior(&world.releases.join(&new_sha), &[("reaches_ready", json!(false))]);

  let run = world.switch_with_token(&["rust", &new_sha], &caller_run_token());

  let report = world.report(&run);
  assert_eq!(run.code, 2, "{report}");
  assert!(report.contains("switch back: the new server did not reach server_ready"), "{report}");
  assert!(
    report.contains(&format!("switched back: rust {} serves port {}", world.old_sha, world.port)),
    "{report}"
  );
  world.assert_untouched();
}

#[test]
#[ignore = "integration"]
fn test_a_switch_under_a_worker_run_token_stops_before_it_touches_the_old_server() {
  // The caller check refuses a run that is not a manager turn before the switch stops the old server, so the old
  // server keeps its port and serves.
  let world = World::new();
  let pane = world.start_pane();
  write_behavior(&world.releases.join(&world.old_sha), &[("caller_run_kind", json!("worker"))]);
  world.start_server(&pane);
  let listeners = world.listener_pids();
  let new_sha = world.new_sha.clone();

  let run = world.switch_with_token(&["rust", &new_sha], &caller_run_token());

  assert_eq!(run.code, 1, "{}", world.report(&run));
  // The refusal must come from the kind check, which names the kind it expected, not from a failed config read.
  assert!(run.stderr.contains("manager_turn"), "{}", run.describe());
  assert_eq!(
    world.listener_pids(),
    listeners,
    "the refused switch changed the old server's listener"
  );
}

#[test]
#[ignore = "integration"]
fn test_the_switch_port_refuses_another_process_once_the_old_server_stops() {
  // The gap a switch leaves between the old server's stop and the new server's bind. Another test of a concurrent run
  // that binds the freed port would take it there, and the switch would then fail on a listener it does not know.
  let world = World::new();
  let pane = world.start_pane();
  world.start_server(&pane);
  let old_pid = *world.listener_pids().iter().next().expect("the old server listens");
  kill(Pid::from_raw(old_pid as i32), Signal::SIGTERM).expect("SIGTERM the old server");
  wait_until(|| world.listener_pids().is_empty(), Duration::from_secs(10));

  let foreign = TcpListener::bind(("127.0.0.1", world.port));
  assert!(
    foreign.is_err(),
    "another process bound port {} once the old server stopped",
    world.port
  );
}

// ---- preflight: the session-weight controllers ------------------------------------------------------

#[test]
#[ignore = "integration"]
fn test_preflight_stops_when_the_cpu_switch_is_on_and_cpu_is_missing_from_the_agents_slice() {
  let world = World::new();
  world.write_agents_controllers("memory pids");

  let run = world.stubbed_preflight(&format!("rust {}", world.old_sha), "rust", &world.rust_sha);

  assert_eq!(run.code, 1, "{}", world.report(&run));
  assert!(
    run.stdout.contains("preflight failed: the cpu weight cannot reach the sessions"),
    "{}",
    world.report(&run)
  );
  assert!(run.stdout.contains("'cpu' is missing from"), "{}", world.report(&run));
  assert!(
    run.stdout.contains("server.enable_session_cpu_weight = false"),
    "{}",
    world.report(&run)
  );
}

#[test]
#[ignore = "integration"]
fn test_preflight_stops_when_the_io_switch_is_on_and_io_is_missing_from_the_agents_slice() {
  let world = World::new();
  world.set_weight_switches(true, true);
  world.write_agents_controllers("cpu memory pids");

  let run = world.stubbed_preflight(&format!("rust {}", world.old_sha), "rust", &world.rust_sha);

  assert_eq!(run.code, 1, "{}", world.report(&run));
  assert!(
    run.stdout.contains("preflight failed: the io weight cannot reach the sessions"),
    "{}",
    world.report(&run)
  );
  assert!(run.stdout.contains("'io' is missing from"), "{}", world.report(&run));
  assert!(run.stdout.contains("server.enable_session_io_weight = false"), "{}", world.report(&run));
  assert!(run.stdout.contains("setup-io-share.sh"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_preflight_passes_a_missing_controller_when_its_switch_is_off() {
  let world = World::new();
  world.set_weight_switches(false, false);
  world.write_agents_controllers("memory pids");

  let run = world.stubbed_preflight(&format!("rust {}", world.old_sha), "rust", &world.rust_sha);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert!(run.stdout.contains("weight controllers ready"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_preflight_refuses_a_helper_without_the_weight_switches() {
  let world = World::new();
  // The target release's helper serves switch-helper but predates the switches read: every other subcommand still
  // reaches the real helper.
  let real = world.root().join("real-fake-charliebot");
  harness::copy_file(&world.releases.join(&world.rust_sha).join("charliebot"), &real);
  replace_charliebot(
    &world.releases.join(&world.rust_sha),
    &format!(
      r#"if [ "$2" = home-helper ] && [ "$3" = switches ]; then
  echo "unknown switch helper" >&2
  exit 2
fi
exec {} "$@"
"#,
      real.display()
    ),
  );

  let run = world.stubbed_preflight(&format!("rust {}", world.old_sha), "rust", &world.rust_sha);

  assert_eq!(run.code, 1, "{}", world.report(&run));
  assert!(run.stdout.contains("cannot read the session-weight switches"), "{}", world.report(&run));
}

/// The branch a worker checks out in the runtime clone, which the switch must refuse.
const WORKER_BRANCH: &str = "charliebot/worker-branch";

/// Each preflight check refuses before the switch stops anything: exit 1 and no change. The refusals that a live run
/// raises run against a started release, because the scan reads the running build's registrations.
fn preflight_refusal_exits_1_and_changes_nothing(case: &str) {
  let mut world = World::new();
  let helper_selection_marker = world.root().join("helper-selected");
  let release = world.releases.join(&world.rust_sha);
  let backend = match case {
    "opencode-run" => Some("oc-deepseek-flash"),
    "antigravity-run" => Some("agy-gemini-flash"),
    "unknown-backend-run" => Some("oc-retired"),
    _ => None,
  };
  let mut controller = None;
  match case {
    "checksum" => {
      let path = release.join("charliebot-server");
      let mut bytes = fs::read(&path).expect("the release binary");
      bytes.extend_from_slice(b"# tampered\n");
      harness::write_executable(&path, bytes);
    }
    "web-file" => {
      // The release's served trees are listed in its checksums, so a web file changed after the install is refused too.
      write_release_file(&release, "web/templates/index.html", "<html>index</html>\n");
      fs::write(release.join("web/templates/index.html"), "<html>tampered</html>\n")
        .expect("tamper with the release's web file");
    }
    "prompt-file" => {
      // A prompt document is a served file too: a change after the install is refused like a web file's.
      write_release_file(&release, "prompts/task_base.md", "<!-- section: shared_rules -->\n");
      fs::write(release.join("prompts/task_base.md"), "<!-- section: tampered -->\n")
        .expect("tamper with the release's prompt document");
    }
    "check-config" => write_behavior(&release, &[("check_config", json!("fail"))]),
    "check-config-lacking" => write_behavior(&release, &[("check_config", json!("lacking"))]),
    "opencode-run" | "antigravity-run" | "unknown-backend-run" | "missing-backend-run" => {
      world.seed_live_run("run-blocked", backend);
      world.start_release();
    }
    "improve-loop" | "improve-loop-stopped" => {
      let status = if case == "improve-loop-stopped" { "stopped" } else { "running" };
      controller = Some(world.spawn_live());
      seed_improve_loop(&world, controller.expect("a controller process"), status);
      world.start_release();
    }
    "dirty-clone" => {
      fs::write(world.clone.join("scripts/start-server.sh"), "# local edit\n")
        .expect("the local edit");
      fs::write(world.clone.join("untracked-worker-file"), "local content\n")
        .expect("the untracked local file");
    }
    "feature-branch" => {
      world.git(&world.clone, &["checkout", "-q", "-b", WORKER_BRANCH]);
      replace_charliebot(
        &world.releases.join(&world.rust_sha),
        &format!("touch {}\nexit 2\n", quote(&helper_selection_marker)),
      );
    }
    "reduced-release" => {
      let release = world.releases.join(&world.rust_sha);
      fs::remove_file(release.join("charliebot-server")).expect("the reduced release");
    }
    "launcher-preflight" => {
      world.env.insert("SYSTEMD_RUN_REFUSE_ALL".to_string(), "1".to_string());
      world.start_release();
    }
    "user-manager" => world.sandbox.stub("systemctl", "exit 1\n"),
    "prior-switch-error" => {
      let readback = "readback: run run-failed died during the switch: outcome failed";
      world.seed_prior_switch(&[readback], &["run-resumed", "run-failed"]);
      world.seed_new_server_log(&[("task_recovery_resume", "run-resumed")]);
      world.start_release();
    }
    "prior-switch-unresumed" => {
      world.seed_prior_switch(&[], &["run-resumed", "run-silent"]);
      world.seed_new_server_log(&[("task_recovery_resume", "run-resumed")]);
      world.start_release();
    }
    other => panic!("no preflight case named {other}"),
  }

  let home_before = world.home_snapshot();
  let current_before = readlink_opt(&world.releases.join("current"));
  let rust_sha = world.rust_sha.clone();

  let run = world.switch(&["rust", &rust_sha]);

  assert_eq!(run.code, 1, "{}", world.report(&run));
  assert_eq!(
    readlink_opt(&world.releases.join("current")),
    current_before,
    "{}",
    world.report(&run)
  );
  assert_eq!(
    world.git(&world.clone, &["rev-parse", "HEAD"]),
    world.old_sha,
    "{}",
    world.report(&run)
  );
  assert_eq!(world.home_snapshot(), home_before, "{}", world.report(&run));
  world.assert_live_running();
  if matches!(case, "web-file" | "prompt-file") {
    let output = format!("{}{}", run.stdout, run.stderr);
    assert!(output.contains("does not match its sha256sums.txt"), "{}", world.report(&run));
  }
  if case == "reduced-release" {
    let output = format!("{}{}", run.stdout, run.stderr);
    assert!(output.contains("not an installed release"), "{}", world.report(&run));
  }
  if case == "launcher-preflight" {
    let output = format!("{}{}", run.stdout, run.stderr);
    assert!(output.contains("launcher preflight"), "{}", world.report(&run));
  }
  if case == "feature-branch" {
    let output = format!("{}{}", run.stdout, run.stderr);
    assert!(output.contains(WORKER_BRANCH), "{}", world.report(&run));
    assert_eq!(
      world.git(&world.clone, &["symbolic-ref", "HEAD"]),
      format!("refs/heads/{WORKER_BRANCH}")
    );
    assert!(
      !helper_selection_marker.exists(),
      "release helper selected before branch refusal: {}",
      world.report(&run)
    );
  }
  if case == "dirty-clone" {
    let output = format!("{}{}", run.stdout, run.stderr);
    assert!(output.contains("scripts/start-server.sh"), "{}", world.report(&run));
    assert!(output.contains("untracked-worker-file"), "{}", world.report(&run));
  }
  if case == "prior-switch-error" || case == "prior-switch-unresumed" {
    let named = if case == "prior-switch-error" { "run-failed" } else { "run-silent" };
    let output = format!("{}{}", run.stdout, run.stderr);
    assert!(output.contains(&format!("unaccounted: {named};")), "{}", world.report(&run));
    assert!(output.contains("--approve-unaccounted-runs"), "{}", world.report(&run));
  }
  if case == "user-manager" {
    let output = format!("{}{}", run.stdout, run.stderr);
    let runtime = world.sandbox.root().join("runtime");
    let bus_address = format!("DBUS_SESSION_BUS_ADDRESS=unix:path={}/bus", runtime.display());
    assert!(output.contains(&bus_address), "{}", world.report(&run));
    assert!(
      world.systemctl_records().is_empty(),
      "the switch reloaded units: {}",
      world.report(&run)
    );
    let installed = fs::read_to_string(world.user_units().join("charliebot-agents.slice"))
      .expect("the seeded unit");
    let old_text = fs::read_to_string(world.clone.join("scripts/systemd/charliebot-agents.slice"))
      .expect("the old unit");
    assert_eq!(installed, old_text, "the switch installed units: {}", world.report(&run));
  }
  if let Some(pid) = controller {
    let status = if case == "improve-loop-stopped" { "stopped" } else { "running" };
    let output = format!("{}{}", run.stdout, run.stderr);
    assert!(output.contains("a restart would lose live work:"), "{}", world.report(&run));
    assert!(output.contains("improve loop 1"), "{}", world.report(&run));
    assert!(output.contains(&format!("(status {status})")), "{}", world.report(&run));
    assert!(output.contains(&pid.to_string()), "{}", world.report(&run));
  }
  if case.ends_with("-run") {
    assert!(run.stdout.contains("a restart would lose live work:"), "{}", world.report(&run));
    let lines: Vec<String> = world.home_helper("scan").stdout.lines().map(String::from).collect();
    let live_pid = world.live[0].id();
    let backend_name = backend.unwrap_or("None");
    let live: Vec<&String> = lines.iter().filter(|line| line.starts_with("live\t")).collect();
    let expected_live =
      format!("live\t{SESSION}\trun-blocked\t{backend_name}\t{live_pid}\t{}", pid_start(live_pid));
    assert_eq!(live, vec![&expected_live]);
    let blocks: Vec<&String> = lines.iter().filter(|line| line.starts_with("block\t")).collect();
    assert_eq!(blocks.len(), 1, "{blocks:?}");
    assert!(blocks[0].contains("run-blocked"), "{}", blocks[0]);
    assert!(blocks[0].contains(backend_name), "{}", blocks[0]);
    if case == "opencode-run" || case == "antigravity-run" {
      assert!(
        blocks[0].contains(case.strip_suffix("-run").expect("a -run suffix")),
        "{}",
        blocks[0]
      );
      assert!(blocks[0].contains(&live_pid.to_string()), "{}", blocks[0]);
    }
  }
}

/// An improve loop whose active lock names it, with `status` in its state and a live controller process.
fn seed_improve_loop(world: &World, controller_pid: u32, status: &str) {
  let loops_dir = world.home.join("sessions").join(SESSION).join("loops");
  let loop_dir = loops_dir.join("1");
  fs::create_dir_all(&loop_dir).expect("the loop directory");
  let state = json!({"status": status, "server_pid": controller_pid});
  fs::write(loop_dir.join("state.json"), state.to_string()).expect("the loop state");
  fs::write(loops_dir.join("active.lock"), "1\n").expect("the active lock");
}

/// The scan's block lines over the test home.
fn scan_blocks(world: &World) -> Vec<String> {
  world
    .home_helper("scan")
    .stdout
    .lines()
    .filter(|line| line.starts_with("block\t"))
    .map(String::from)
    .collect()
}

/// A loop that `charliebot improve stop` marked stopped keeps its controller and its active lock while the current
/// iteration runs. The scan still blocks the restart, and the block line names the loop, its status and its signal.
#[test]
#[ignore = "integration"]
fn test_scan_blocks_a_stopped_loop_whose_controller_still_runs() {
  let mut world = World::new();
  let controller = world.spawn_live();
  seed_improve_loop(&world, controller, "stopped");

  let blocks = scan_blocks(&world);

  assert_eq!(blocks.len(), 1, "{blocks:?}");
  assert!(blocks[0].contains("improve loop 1"), "{}", blocks[0]);
  assert!(blocks[0].contains("(status stopped)"), "{}", blocks[0]);
  assert!(blocks[0].contains("active lock"), "{}", blocks[0]);
  assert!(blocks[0].contains(&controller.to_string()), "{}", blocks[0]);
}

/// A target release that takes over running loops need not wait for them: the scan passes a running or stopped loop
/// whose controller lives. The release says so in its own tree, so a release from before that still blocks.
#[test]
#[ignore = "integration"]
fn test_scan_passes_a_loop_that_the_target_release_takes_over() {
  let mut world = World::new();
  let controller = world.spawn_live();
  seed_improve_loop(&world, controller, "running");
  assert_eq!(scan_blocks(&world).len(), 1, "the earlier target waits for the loop");

  // The target release carries this checkout's takeover module.
  let takeover = "rust/crates/features/improve/src/resume.rs";
  let path = world.clone.join(takeover);
  fs::create_dir_all(path.parent().expect("the module directory")).expect("the module directory");
  fs::copy(harness::repo_root().join(takeover), &path).expect("the takeover module");
  world.git(&world.clone, &["add", takeover]);
  world.git(&world.clone, &["commit", "-qm", "take over running loops"]);
  world.rust_sha = world.git(&world.clone, &["rev-parse", "HEAD"]);
  install_release(&world.releases, &world.rust_sha);

  for status in ["running", "stopped"] {
    seed_improve_loop(&world, controller, status);
    assert!(scan_blocks(&world).is_empty(), "{status}: {}", world.home_helper("scan").stdout);
  }
  seed_improve_loop(&world, controller, "completed");
  assert_eq!(scan_blocks(&world).len(), 1, "a leaked lock of an ended loop still blocks");
}

/// The loop's end removes the active lock: the same loop then no longer blocks, whatever its state file holds.
#[test]
#[ignore = "integration"]
fn test_scan_passes_a_loop_whose_lock_its_end_removed() {
  let mut world = World::new();
  let controller = world.spawn_live();
  seed_improve_loop(&world, controller, "stopped");
  let lock = world.home.join("sessions").join(SESSION).join("loops").join("active.lock");
  fs::remove_file(&lock).expect("remove the active lock");

  assert!(scan_blocks(&world).is_empty(), "{}", world.home_helper("scan").stdout);
}

/// A lock the end path leaked while the server kept running — the failure and completion leaks — still blocks. The
/// scan cannot tell it from a live controller.
#[test]
#[ignore = "integration"]
fn test_scan_blocks_a_lock_leaked_in_the_same_server_lifetime() {
  let mut world = World::new();
  let controller = world.spawn_live();
  seed_improve_loop(&world, controller, "completed");

  let blocks = scan_blocks(&world);

  assert_eq!(blocks.len(), 1, "{blocks:?}");
  assert!(blocks[0].contains("improve loop 1"), "{}", blocks[0]);
  assert!(blocks[0].contains("(status completed)"), "{}", blocks[0]);
}

/// A lock leaked by a controller that no longer runs — the server is gone — never blocks: the restart cannot end it.
#[test]
#[ignore = "integration"]
fn test_scan_passes_a_lock_whose_controller_no_longer_runs() {
  let mut world = World::new();
  let controller = world.spawn_live();
  seed_improve_loop(&world, controller, "stopped");
  let mut child = world.live.pop().expect("the controller process");
  stop(&mut child);

  assert!(scan_blocks(&world).is_empty(), "{}", world.home_helper("scan").stdout);
}

/// An active lock that names no loop id fails the scan instead of passing it.
#[test]
#[ignore = "integration"]
fn test_scan_fails_on_an_active_lock_that_names_no_loop() {
  let world = World::new();
  let loops_dir = world.home.join("sessions").join(SESSION).join("loops");
  fs::create_dir_all(&loops_dir).expect("the loops directory");
  fs::write(loops_dir.join("active.lock"), "not-a-loop\n").expect("the active lock");

  let run = world.home_helper_unchecked("scan");

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains("does not name a loop id"), "{}", run.describe());
}

/// The target of `path` when it is a symlink.
fn readlink_opt(path: &Path) -> Option<PathBuf> {
  path.is_symlink().then(|| fs::read_link(path).expect("read the link"))
}

// ---- the readback's adoption check ----------------------------------------------------------------------------------

/// The launch output the adoption check reads: the drain line the new server writes for a run whose process had ended.
/// Its resume line is the one the check wants instead for a run whose process still runs.
fn drain_line(run_id: &str) -> String {
  let fields = [("session".to_string(), json!(SESSION)), ("run_id".to_string(), json!(run_id))];
  logline::render(
    "2026-10-26 02:15:04.200Z",
    "warning",
    "tasks/recovery.rs:542",
    "task_recovery_drain",
    &fields,
  )
}

/// A task_recovery_resume record for `run_id`, as the launch's log holds it when the restarted server reattaches a run.
fn resume_line(run_id: &str) -> String {
  let fields = [("session_id".to_string(), json!(SESSION)), ("run_id".to_string(), json!(run_id))];
  logline::render(
    "2026-10-26 02:15:04.300Z",
    "info",
    "tasks/recovery.rs:1020",
    "task_recovery_resume",
    &fields,
  )
}

/// A worker_spawned record for the worker whose thread is `run_id`, as the launch's log holds it when the new server
/// relaunches that run.
fn spawned_line(run_id: &str) -> String {
  let fields = [("thread".to_string(), json!(run_id)), ("pid".to_string(), json!(4242))];
  logline::render(
    "2026-10-26 02:15:04.400Z",
    "info",
    "tasks/worker.rs:721",
    "worker_spawned",
    &fields,
  )
}

#[test]
#[ignore = "integration"]
fn test_a_run_that_starts_after_the_first_scan_is_recorded_before_the_stop_and_the_next_check_a_accounts_for_it()
 {
  // The run that starts in the gap between the first scan and the old server's SIGTERM is not in the runs file the
  // first scan wrote. The switch's second read, right before the SIGTERM, records it, and the next switch's check A
  // reads that file and accounts for the run in the server the stop led to.
  let mut world = World::new();
  world.seed_live_run("run-first", Some("claude-opus"));
  let gap_record = world.stage_live_run("run-gap", Some("claude-opus"));
  let launch = format!("{}\n{}\n", resume_line("run-first"), resume_line("run-gap"));

  let run = world.switch_forward_with_gap_run("run-gap", &gap_record, &launch);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  let log = world.switch_logs_text();
  let passed = log.find("switch: preflight passed: ").expect("the pass line");
  let stop = log.find("stopping the old server").expect("the stop");
  assert!(passed < stop, "{log}");
  let runs =
    fs::read_to_string(world.logs.join("switch_test.runs")).expect("the switch's runs file");
  let recorded: Vec<&str> = runs.lines().filter_map(|line| line.split('\t').nth(2)).collect();
  assert_eq!(recorded, ["run-first", "run-gap"], "the runs file: {runs}");

  // The server the switch's stop led to reattached both runs, and the record of the switch is the log and runs file
  // above. Check A of the next switch must account for both.
  // The switch reads the clock as UTC (`World` pins TZ), so the stamp the server log carries is UTC too.
  let server_started = Utc::now().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
  world.seed_server_log_launched_at(
    &server_started,
    &[("task_recovery_resume", "run-first"), ("task_recovery_resume", "run-gap")],
  );
  let next = world.stubbed_preflight(&format!("rust {}", world.rust_sha), "rust", &world.old_sha);

  assert_eq!(next.code, 0, "{}", world.report(&next));
  assert!(
    next.stdout.contains("check A: every run of the prior switch switch_test.log is accounted for"),
    "{}",
    world.report(&next)
  );
}

#[test]
#[ignore = "integration"]
fn test_a_run_that_starts_during_the_rescan_is_recorded_before_the_stop() {
  // The re-scan reads each build's declarations before it lists the home, and those reads take longer than a run
  // takes to start. A run whose record lands during them is in the home the re-scan lists, so the switch's second
  // read records it before the SIGTERM. The record lands on the re-scan's first registration read, the moment a run
  // starts while the re-scan works.
  let mut world = World::new();
  world.seed_live_run("run-first", Some("claude-opus"));
  let gap_record = world.stage_live_run("run-gap", Some("claude-opus"));
  let launch = format!("{}\n{}\n", resume_line("run-first"), resume_line("run-gap"));

  let run = world.switch_forward_with_run_during_rescan("run-gap", &gap_record, &launch);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  let runs =
    fs::read_to_string(world.logs.join("switch_test.runs")).expect("the switch's runs file");
  let recorded: Vec<&str> = runs.lines().filter_map(|line| line.split('\t').nth(2)).collect();
  assert_eq!(recorded, ["run-first", "run-gap"], "the runs file: {runs}");

  // The re-scan logs each run it reads and each run it adds, so a later switch report can show them.
  let switch_log =
    fs::read_to_string(world.logs.join("switch_test.log")).expect("the switch's log");
  for run_id in ["run-first", "run-gap"] {
    assert!(
      switch_log.lines().any(|line| line.contains("re-scan") && line.contains(run_id)),
      "the re-scan logs {run_id}:\n{switch_log}"
    );
  }
}

#[test]
#[ignore = "integration"]
fn test_adoption_passes_when_the_recorded_run_ended_during_the_switch() {
  let mut world = World::new();
  let run_id = "run-ended";
  world.seed_live_run(run_id, Some("claude-opus"));
  let run_path =
    world.home.join("sessions").join(SESSION).join("data/runs").join(run_id).join("metadata.json");
  let mut run: Value =
    serde_json::from_str(&fs::read_to_string(&run_path).expect("the run record"))
      .expect("a record");
  run["kind"] = json!("manager_turn");
  fs::write(&run_path, run.to_string()).expect("the manager-turn record");
  let events_path = world.home.join("sessions").join(SESSION).join("data/chat_events.jsonl");
  OpenOptions::new().create(true).append(true).open(&events_path).expect("the chat events file");
  // Recorded while the process still ran, as the preflight scan does.
  let runs_file = world.scanned_runs_file();
  world.live[0].kill().expect("kill the run's process");
  world.live[0].wait().expect("reap the run's process");

  let (done_tx, done_rx) = mpsc::channel();
  let home = world.home.clone();
  thread::spawn(move || {
    thread::sleep(Duration::from_millis(200));
    world::record_outcome(&home, run_id, "success");
    done_tx.send(()).expect("the test waits for the writer");
  });
  let run = world.adopted(&runs_file, &drain_line(run_id));

  assert!(
    done_rx.recv_timeout(Duration::from_secs(1)).is_ok(),
    "the outcome writer did not finish"
  );
  assert_eq!(run.code, 0, "{}", run.describe());
  let outcome = format!("readback: run {run_id} ended during the switch: outcome success");
  assert!(run.stdout.contains(&outcome), "{}", run.describe());
  assert!(!run.stdout.contains("was not adopted"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_adoption_fails_only_for_a_recorded_run_that_still_runs() {
  let mut world = World::new();
  world.seed_live_run("run-ended", Some("claude-opus"));
  let ended_pid = world.live[0].id();
  world.seed_live_run("run-live", Some("claude-opus"));
  let live_pid = world.live[1].id();
  let runs_file = world.runs_file(&[
    format!("live\t{SESSION}\trun-ended\tclaude-opus\t{ended_pid}\t{}", pid_start(ended_pid)),
    format!("live\t{SESSION}\trun-live\tclaude-opus\t{live_pid}\t{}", pid_start(live_pid)),
  ]);
  world.live[0].kill().expect("kill the ended run's process");
  world.live[0].wait().expect("reap the ended run's process");
  world.record_outcome("run-ended", "success");
  let events = world.home.join("sessions").join(SESSION).join("data/chat_events.jsonl");
  let archive =
    world.home.join("sessions").join(SESSION).join("data/archives/chat_events.2026-W01.jsonl");
  fs::create_dir_all(archive.parent().expect("the archive directory"))
    .expect("the archive directory");
  fs::rename(&events, &archive).expect("archive the chat events");

  let run = world.adopted(&runs_file, "");

  assert_eq!(run.code, 1, "{}", run.describe());
  let ended = "readback: run run-ended ended during the switch: outcome success";
  assert!(run.stdout.contains(ended), "{}", run.describe());
  assert!(run.stdout.contains("readback: run run-live was not adopted"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_adoption_treats_a_reused_pid_as_an_ended_run() {
  let mut world = World::new();
  world.seed_live_run("run-reused", Some("claude-opus"));
  let pid = world.live[0].id();
  // This pid now belongs to a process with another start time, so the recorded run ended.
  let start: u64 = pid_start(pid).parse().expect("a start time");
  let runs_file =
    world.runs_file(&[format!("live\t{SESSION}\trun-reused\tclaude-opus\t{pid}\t{}", start + 1)]);
  world.record_outcome("run-reused", "success");

  let run = world.adopted(&runs_file, "");

  assert_eq!(run.code, 0, "{}", run.describe());
  let ended = "readback: run run-reused ended during the switch: outcome success";
  assert!(run.stdout.contains(ended), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_adoption_names_a_run_that_failed_over_on_its_quota_end_and_does_not_count_it_died() {
  let mut world = World::new();
  world.seed_live_run("run-failover", Some("claude-opus"));
  let runs_file = world.scanned_runs_file();
  world.live[0].kill().expect("kill the run's process");
  world.live[0].wait().expect("reap the run's process");
  world.record_outcome("run-failover", "failed");
  world.seed_quota_rejection("run-failover");
  world.seed_retry("run-failover", "run-retry");

  let run = world.adopted(&runs_file, "");

  assert_eq!(run.code, 0, "{}", run.describe());
  let named = "readback: run run-failover ended on its own failure during the switch: outcome failed, \
    failure kind quota, successor run run-retry";
  assert!(run.stdout.contains(named), "{}", run.describe());
  assert!(!run.stdout.contains("died during the switch"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_adoption_judges_a_run_that_ended_after_the_stop_by_the_refusal_its_record_states() {
  for case in REFUSAL_CASES.iter() {
    let mut world = World::new();
    world.seed_live_run("run-ended", Some("claude-opus"));
    let runs_file = world.scanned_runs_file();
    world.live[0].kill().expect("kill the run's process");
    world.live[0].wait().expect("reap the run's process");
    world.seed_switch_stop("2026-11-26 17:27:00.000");
    seed_refusal_case(&world, case);

    let run = world.adopted(&runs_file, "");

    assert_eq!(run.code, 0, "{case:?}: {}", run.describe());
    let verdict = match case.3 {
      Some((kind, successor)) => format!("failure kind {kind}, successor run {successor}"),
      None => "readback: run run-ended died during the switch: outcome failed".to_string(),
    };
    assert!(run.stdout.contains(&verdict), "{case:?}: {}", run.describe());
  }
}

// ---- a refused review the server followed with a new review of the same work -------------------------------------

/// The recorded 2026-12-30 case's stamps: the refused review ran 16:10:30.886858–16:10:35.623777Z, and the server's
/// new review of the same work started 16:10:42.451676Z.
const REFUSED_REVIEW_STARTED: &str = "2026-12-30T16:10:30.886858Z";
const REFUSED_REVIEW_ENDED: &str = "2026-12-30T16:10:35.623777Z";
const FOLLOW_REVIEW_STARTED: &str = "2026-12-30T16:10:42.451676Z";
/// A review of the same work that started while the refused review still ran.
const EARLY_REVIEW_STARTED: &str = "2026-12-30T16:10:33.000000Z";
/// The recorded refusal's error text.
const OUT_OF_CREDITS: &str =
  "Your workspace is out of credits. Ask your workspace owner to refill in order to continue.";

/// A review run a case seeds beside the failed review.
#[derive(Debug)]
struct ReviewSeed {
  /// Its run id, which a verdict names as the successor.
  id: &'static str,
  /// Its `review_of_run_id`: the work run it reviews.
  review_of: Option<&'static str>,
  /// Its `retry_of_run_id`: the run it retries.
  retry_of: Option<&'static str>,
  /// Its `started_at` and `ended_at` stamps (null while unset).
  started_at: Option<&'static str>,
  ended_at: Option<&'static str>,
  /// The outcome its `run_finished` fact records, when the case gives it one.
  outcome: Option<&'static str>,
}

impl ReviewSeed {
  /// A review of `work` that started at `started` and has not ended.
  fn started(id: &'static str, work: &'static str, started: &'static str) -> Self {
    Self {
      id,
      review_of: Some(work),
      retry_of: None,
      started_at: Some(started),
      ended_at: None,
      outcome: None,
    }
  }

  /// A review of `work` that started at `started` and ended at `ended`.
  fn ended(
    id: &'static str,
    work: &'static str,
    started: &'static str,
    ended: &'static str,
  ) -> Self {
    Self { ended_at: Some(ended), ..Self::started(id, work, started) }
  }

  /// A review of `work` that never started.
  fn unstarted(id: &'static str, work: &'static str) -> Self {
    Self {
      id,
      review_of: Some(work),
      retry_of: None,
      started_at: None,
      ended_at: None,
      outcome: None,
    }
  }

  /// A review that names `run` as its retry, started at `started`, reviewing no work run, still running.
  fn retry(id: &'static str, run: &'static str, started: &'static str) -> Self {
    Self {
      id,
      review_of: None,
      retry_of: Some(run),
      started_at: Some(started),
      ended_at: None,
      outcome: None,
    }
  }
}

/// A refused review's case: the failed review's error, work run, start and end, the review runs the session holds
/// beside it, and the `own-failure` kind and successor that account for it.
#[derive(Debug)]
struct ReviewRefusalCase {
  /// The failed review's stored `error` text; none states no refusal.
  error: Option<&'static str>,
  /// The failed review's `review_of_run_id`: the work run it reviews (null when it names none).
  review_of: Option<&'static str>,
  /// The failed review's `started_at` and `ended_at` stamps.
  started_at: &'static str,
  ended_at: &'static str,
  /// The review runs seeded beside the failed one.
  reviews: Vec<ReviewSeed>,
  /// The `own-failure` kind and successor that account for the failed review.
  verdict: Option<(&'static str, &'static str)>,
}

static REVIEW_REFUSAL_CASES: LazyLock<Vec<ReviewRefusalCase>> = LazyLock::new(|| {
  vec![
    // The recorded 2026-12-30 case: the provider refused the review on a spent workspace, and the server started a
    // new review of the same work on another login before the readback judged.
    ReviewRefusalCase {
      error: Some(OUT_OF_CREDITS),
      review_of: Some("run-work"),
      started_at: REFUSED_REVIEW_STARTED,
      ended_at: REFUSED_REVIEW_ENDED,
      reviews: vec![ReviewSeed::started("run-follow", "run-work", FOLLOW_REVIEW_STARTED)],
      verdict: Some(("quota", "run-follow")),
    },
    // A refused review that nothing followed stays unaccounted.
    ReviewRefusalCase {
      error: Some(OUT_OF_CREDITS),
      review_of: Some("run-work"),
      started_at: REFUSED_REVIEW_STARTED,
      ended_at: REFUSED_REVIEW_ENDED,
      reviews: vec![],
      verdict: None,
    },
    // A review of the same work that started before the refused review ended is no successor.
    ReviewRefusalCase {
      error: Some(OUT_OF_CREDITS),
      review_of: Some("run-work"),
      started_at: REFUSED_REVIEW_STARTED,
      ended_at: REFUSED_REVIEW_ENDED,
      reviews: vec![ReviewSeed::started("run-early", "run-work", EARLY_REVIEW_STARTED)],
      verdict: None,
    },
    // A review of another work run is no successor.
    ReviewRefusalCase {
      error: Some(OUT_OF_CREDITS),
      review_of: Some("run-work"),
      started_at: REFUSED_REVIEW_STARTED,
      ended_at: REFUSED_REVIEW_ENDED,
      reviews: vec![ReviewSeed::started("run-other", "run-other-work", FOLLOW_REVIEW_STARTED)],
      verdict: None,
    },
    // A review of the same work that never started is no successor.
    ReviewRefusalCase {
      error: Some(OUT_OF_CREDITS),
      review_of: Some("run-work"),
      started_at: REFUSED_REVIEW_STARTED,
      ended_at: REFUSED_REVIEW_ENDED,
      reviews: vec![ReviewSeed::unstarted("run-queued", "run-work")],
      verdict: None,
    },
    // A connection error states no refusal, so the later review accounts for nothing.
    ReviewRefusalCase {
      error: Some("APIConnectionError: Connection error."),
      review_of: Some("run-work"),
      started_at: REFUSED_REVIEW_STARTED,
      ended_at: REFUSED_REVIEW_ENDED,
      reviews: vec![ReviewSeed::started("run-follow", "run-work", FOLLOW_REVIEW_STARTED)],
      verdict: None,
    },
    // A failure that records no error states no refusal either.
    ReviewRefusalCase {
      error: None,
      review_of: Some("run-work"),
      started_at: REFUSED_REVIEW_STARTED,
      ended_at: REFUSED_REVIEW_ENDED,
      reviews: vec![ReviewSeed::started("run-follow", "run-work", FOLLOW_REVIEW_STARTED)],
      verdict: None,
    },
    // A review that names the failed run as its retry counts as it did before; it reviews no work run, so only the
    // retry rule can account for it.
    ReviewRefusalCase {
      error: Some(OUT_OF_CREDITS),
      review_of: Some("run-work"),
      started_at: REFUSED_REVIEW_STARTED,
      ended_at: REFUSED_REVIEW_ENDED,
      reviews: vec![ReviewSeed::retry("run-retry", "run-ended", FOLLOW_REVIEW_STARTED)],
      verdict: Some(("quota", "run-retry")),
    },
    // A review that started as the refused review ended is at the window's edge and counts.
    ReviewRefusalCase {
      error: Some(OUT_OF_CREDITS),
      review_of: Some("run-work"),
      started_at: REFUSED_REVIEW_STARTED,
      ended_at: REFUSED_REVIEW_ENDED,
      reviews: vec![ReviewSeed::started("run-edge", "run-work", REFUSED_REVIEW_ENDED)],
      verdict: Some(("quota", "run-edge")),
    },
    // Of several reviews that qualify, the one that started first is the successor, whatever its own outcome.
    ReviewRefusalCase {
      error: Some(OUT_OF_CREDITS),
      review_of: Some("run-work"),
      started_at: REFUSED_REVIEW_STARTED,
      ended_at: REFUSED_REVIEW_ENDED,
      reviews: vec![
        ReviewSeed::started("run-later", "run-work", "2026-12-30T16:10:50.000000Z"),
        ReviewSeed {
          outcome: Some("failed"),
          ..ReviewSeed::ended(
            "run-first",
            "run-work",
            FOLLOW_REVIEW_STARTED,
            "2026-12-30T16:11:00.000000Z",
          )
        },
      ],
      verdict: Some(("quota", "run-first")),
    },
    // A refused review that names no work run has no review successor.
    ReviewRefusalCase {
      error: Some(OUT_OF_CREDITS),
      review_of: None,
      started_at: REFUSED_REVIEW_STARTED,
      ended_at: REFUSED_REVIEW_ENDED,
      reviews: vec![ReviewSeed::started("run-follow", "run-work", FOLLOW_REVIEW_STARTED)],
      verdict: None,
    },
  ]
});

/// Seeds `run-ended` as the failed review of `case`, with its error text, failed outcome and the review runs it lists.
fn seed_review_refusal_case(world: &World, case: &ReviewRefusalCase) {
  world.seed_review_run(
    "run-ended",
    case.review_of,
    None,
    Some(case.started_at),
    Some(case.ended_at),
  );
  world.set_run_error("run-ended", "review", case.error);
  world.record_outcome("run-ended", "failed");
  for review in &case.reviews {
    world.seed_review_run(
      review.id,
      review.review_of,
      review.retry_of,
      review.started_at,
      review.ended_at,
    );
    if let Some(outcome) = review.outcome {
      world.record_outcome(review.id, outcome);
    }
  }
}

#[test]
#[ignore = "integration"]
fn test_prior_switch_judges_a_refused_review_by_the_review_that_followed_it() {
  for case in REVIEW_REFUSAL_CASES.iter() {
    let world = World::new();
    seed_review_refusal_case(&world, case);
    world.seed_prior_switch(&[], &["run-ended"]);
    world.seed_new_server_log(&[]);
    let running = format!("rust {}", world.old_sha);

    let run = world.stubbed_preflight(&running, "rust", &world.rust_sha);

    let (code, verdict) = match case.verdict {
      Some((kind, successor)) => (
        0,
        format!(
          "check A: run run-ended ended on its own failure, failure kind {kind}, successor run {successor}"
        ),
      ),
      None => (1, "unaccounted: run-ended;".to_string()),
    };
    assert_eq!(run.code, code, "{case:?}: {}", world.report(&run));
    assert!(run.stdout.contains(&verdict), "{case:?}: {}", world.report(&run));
  }
}

#[test]
#[ignore = "integration"]
fn test_adoption_judges_a_refused_review_by_the_review_that_followed_it() {
  for case in REVIEW_REFUSAL_CASES.iter() {
    let mut world = World::new();
    world.seed_live_run("run-ended", Some("claude-opus"));
    let runs_file = world.scanned_runs_file();
    world.live[0].kill().expect("kill the run's process");
    world.live[0].wait().expect("reap the run's process");
    world.seed_switch_stop("2026-11-26 17:27:00.000");
    seed_review_refusal_case(&world, case);

    let run = world.adopted(&runs_file, "");

    assert_eq!(run.code, 0, "{case:?}: {}", run.describe());
    let verdict = match case.verdict {
      Some((kind, successor)) => format!("failure kind {kind}, successor run {successor}"),
      None => "readback: run run-ended died during the switch: outcome failed".to_string(),
    };
    assert!(run.stdout.contains(&verdict), "{case:?}: {}", run.describe());
  }
}

// ---- the readback's wait for the outcome of a run that ended during the switch ------------------------------------

/// Seeds a worker run, scans it while its process still runs, and kills the process, so the run ended with no outcome
/// recorded. Returns the runs file the scan wrote.
fn ended_run_without_outcome(world: &mut World, run_id: &str) -> PathBuf {
  world.seed_live_run(run_id, Some("claude-opus"));
  let runs_file = world.scanned_runs_file();
  world.live[0].kill().expect("kill the run's process");
  world.live[0].wait().expect("reap the run's process");
  runs_file
}

#[test]
#[ignore = "integration"]
fn test_readback_waits_for_an_outcome_recorded_after_the_readback_starts() {
  let mut world = World::new();
  let run_id = "run-late";
  let runs_file = ended_run_without_outcome(&mut world, run_id);
  world.env.insert(world::OUTCOME_WAIT.to_string(), "15".to_string());

  let (done_tx, done_rx) = mpsc::channel();
  let home = world.home.clone();
  thread::spawn(move || {
    // The new server writes the outcome after the readback has read the run and found none.
    thread::sleep(Duration::from_secs(1));
    world::record_outcome(&home, run_id, "success");
    done_tx.send(()).expect("the test waits for the writer");
  });
  let run = world.adopted(&runs_file, "");

  assert!(
    done_rx.recv_timeout(Duration::from_secs(1)).is_ok(),
    "the outcome writer did not finish"
  );
  assert_eq!(run.code, 0, "{}", run.describe());
  let waited = format!("readback: run {run_id} waited ");
  assert!(run.stdout.contains(&waited), "{}", run.describe());
  assert!(run.stdout.contains("for its outcome: recorded"), "{}", run.describe());
  let ended = format!("readback: run {run_id} ended during the switch: outcome success");
  assert!(run.stdout.contains(&ended), "{}", run.describe());
  assert!(!run.stdout.contains("died during the switch"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_readback_judges_a_run_with_no_outcome_died_after_the_bound() {
  let mut world = World::new();
  let run_id = "run-silent";
  let runs_file = ended_run_without_outcome(&mut world, run_id);
  // World::new sets the bound to 2 s, and the wait runs from the readback's start.
  let started = Instant::now();

  let run = world.adopted(&runs_file, "");

  let elapsed = started.elapsed();
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    elapsed >= Duration::from_secs(2),
    "the readback returned after {elapsed:?}, before its bound"
  );
  assert!(elapsed < Duration::from_secs(60), "the readback ran {elapsed:?}, past its bound");
  assert!(run.stdout.contains("none within 2s; recovery drained it: no"), "{}", run.describe());
  let died = format!("readback: run {run_id} died during the switch: outcome none recorded");
  assert!(run.stdout.contains(&died), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_readback_does_not_judge_a_run_the_new_server_relaunched() {
  let mut world = World::new();
  let run_id = "run-relaunch";
  let runs_file = ended_run_without_outcome(&mut world, run_id);

  let launch = format!("{}\n", spawned_line(run_id));
  let run = world.adopted(&runs_file, &launch);

  assert_eq!(run.code, 0, "{}", run.describe());
  let relaunched = format!("readback: run {run_id} waited ");
  assert!(run.stdout.contains(&relaunched), "{}", run.describe());
  assert!(
    run.stdout.contains("relaunched by the new server, so it is not judged"),
    "{}",
    run.describe()
  );
  assert!(!run.stdout.contains("died during the switch"), "{}", run.describe());
}

// ---- the forward path's exit by the outcome of a stopped run --------------------------------------------------------

#[test]
#[ignore = "integration"]
fn test_switch_exits_by_the_recorded_outcome_of_a_run_the_stop_ended_completed() {
  switch_exits_by_the_recorded_outcome_of_a_run_the_stop_ended(Some("success"));
}

#[test]
#[ignore = "integration"]
fn test_switch_exits_by_the_recorded_outcome_of_a_run_the_stop_ended_interrupted() {
  switch_exits_by_the_recorded_outcome_of_a_run_the_stop_ended(Some("interrupted"));
}

#[test]
#[ignore = "integration"]
fn test_switch_exits_by_the_recorded_outcome_of_a_run_the_stop_ended_failed() {
  switch_exits_by_the_recorded_outcome_of_a_run_the_stop_ended(Some("failed"));
}

#[test]
#[ignore = "integration"]
fn test_switch_exits_by_the_recorded_outcome_of_a_run_the_stop_ended_no_outcome() {
  switch_exits_by_the_recorded_outcome_of_a_run_the_stop_ended(None);
}

/// A run the stop ended passes the switch only on a recorded completion. Any other outcome keeps the new server, exits
/// 4 and restores nothing. A run with no outcome counts as not completed.
fn switch_exits_by_the_recorded_outcome_of_a_run_the_stop_ended(outcome: Option<&str>) {
  let mut world = World::new();
  world.seed_live_run("run-stopped", Some("claude-opus"));
  if let Some(outcome) = outcome {
    world.record_outcome("run-stopped", outcome);
  }
  let home_before = world.home_snapshot();
  let pid = world.live[0].id();

  let run = world.switch_forward(pid, &drain_line("run-stopped"), ":");

  assert!(!world.root().join("restored").exists(), "{}", world.report(&run));
  assert_eq!(world.home_snapshot(), home_before, "{}", world.report(&run));
  if outcome == Some("success") {
    assert_eq!(run.code, 0, "{}", world.report(&run));
    let completed = "readback: run run-stopped ended during the switch: outcome success";
    assert!(run.stdout.contains(completed), "{}", world.report(&run));
    assert!(run.stdout.contains("SWITCH COMPLETE:"), "{}", world.report(&run));
  } else {
    assert_eq!(run.code, 4, "{}", world.report(&run));
    let died = format!(
      "readback: run run-stopped died during the switch: outcome {}",
      outcome.unwrap_or("none recorded")
    );
    assert!(run.stdout.contains(&died), "{}", world.report(&run));
    assert!(
      run.stdout.contains("SWITCH COMPLETE, BUT A RECORDED RUN DIED DURING THE SWITCH"),
      "{}",
      world.report(&run)
    );
  }
}

#[test]
#[ignore = "integration"]
fn test_readback_accepts_a_run_that_failed_before_the_old_server_stopped() {
  switch_readback_by_the_recorded_end("2025-01-01T00:00:00.500000Z", 0);
}

#[test]
#[ignore = "integration"]
fn test_readback_refuses_a_run_the_stop_killed_whose_ended_at_lies_before_the_stop() {
  switch_readback_by_the_recorded_end("2025-01-01T00:00:02.000000Z", 4);
}

/// The readback of a live run that failed, with an `ended_at` before the switch's stop at 00:00:01 and its end recorded
/// at `recorded_at`. The run is accounted for only when the end was recorded before that stop.
fn switch_readback_by_the_recorded_end(recorded_at: &str, code: i32) {
  let mut world = World::new();
  world.seed_live_run("run-failed", Some("claude-opus"));
  world.record_outcome_at("run-failed", "failed", recorded_at);
  world.seed_switch_stop("2025-01-01 00:00:01.000");
  let pid = world.live[0].id();

  let run = world.switch_forward_ending_run_at_stop(
    "run-failed",
    pid,
    &drain_line("run-failed"),
    "2025-01-01T00:00:00.500000Z",
  );

  assert_eq!(run.code, code, "{}", world.report(&run));
  let (verdict, end) = if code == 0 {
    (
      "readback: run run-failed ended before the old server stopped: outcome failed",
      "SWITCH COMPLETE:",
    )
  } else {
    (
      "readback: run run-failed died during the switch: outcome failed",
      "SWITCH COMPLETE, BUT A RECORDED RUN DIED DURING THE SWITCH",
    )
  };
  assert!(run.stdout.contains(verdict), "{}", world.report(&run));
  assert!(run.stdout.contains(end), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_switch_completes_when_a_run_failed_over_on_its_quota_end() {
  // The stop ends the run, and its failed outcome is accounted for by its quota end and the retry the server started.
  // So the switch exits 0 and names no died run.
  let mut world = World::new();
  world.seed_live_run("run-failover", Some("claude-opus"));
  world.record_outcome("run-failover", "failed");
  world.seed_quota_rejection("run-failover");
  world.seed_retry("run-failover", "run-retry");
  let pid = world.live[0].id();

  let run = world.switch_forward(pid, &drain_line("run-failover"), ":");

  assert_eq!(run.code, 0, "{}", world.report(&run));
  let named =
    "readback: run run-failover ended on its own failure during the switch: outcome failed";
  assert!(run.stdout.contains(named), "{}", world.report(&run));
  assert!(run.stdout.contains("SWITCH COMPLETE: "), "{}", world.report(&run));
  assert!(!run.stdout.contains("RECORDED RUN DIED"), "{}", world.report(&run));
}

// ---- the switch installs the slice units ---------------------------------------------------------------------------

#[test]
#[ignore = "integration"]
fn test_switch_forward_installs_the_slice_units_and_reloads_before_the_new_server_starts() {
  let mut world = World::new();
  world.seed_live_run("run-install", Some("claude-opus"));
  world.record_outcome("run-install", "success");
  let pid = world.live[0].id();

  let run = world.switch_forward(pid, &drain_line("run-install"), ":");

  assert_eq!(run.code, 0, "{}", world.report(&run));
  // The clone moved to the target release, so the installed text is the release's.
  for unit in ["charliebot.slice", "charliebot-agents.slice"] {
    let installed = fs::read_to_string(world.user_units().join(unit)).expect("the installed unit");
    let release = fs::read_to_string(world.clone.join("scripts/systemd").join(unit))
      .expect("the release's unit file");
    assert_eq!(installed, release, "the installed {unit} is not the release's text");
  }
  // The reload precedes the server start: the records hold the reload, then the launch's marker.
  let records = world.systemctl_records();
  let reload =
    records.iter().position(|line| line == "daemon-reload").expect("no daemon-reload ran");
  let start =
    records.iter().position(|line| line == "server-start").expect("the server did not start");
  assert!(reload < start, "the reload ran after the server start: {records:?}");
}

#[test]
#[ignore = "integration"]
fn test_a_switch_to_a_release_whose_checkout_predates_the_slice_install_owner_installs_its_units() {
  let mut world = World::new();
  let pane = world.start_pane();
  world.start_server(&pane);
  world.seed_live_run("run-live", Some("claude-opus"));
  let target = world.no_owner_sha.clone();

  let run = world.switch(&["rust", &target]);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert_eq!(
    fs::read_link(world.releases.join("current")).expect("current"),
    PathBuf::from(&target)
  );
  assert_eq!(world.git(&world.clone, &["rev-parse", "HEAD"]), target);
  assert!(world.serves_release(&target), "the target release does not serve");
  // The clone is at the target, whose checkout holds no owner, so the install could only run from the copy kept
  // outside the checkout.
  assert!(
    !world.clone.join("scripts/install-slice-units.sh").exists(),
    "the target's checkout holds the owner"
  );
  let installed = fs::read_to_string(world.user_units().join("charliebot-agents.slice"))
    .expect("the installed unit");
  let target_text = fs::read_to_string(world.clone.join("scripts/systemd/charliebot-agents.slice"))
    .expect("the target's unit file");
  assert_eq!(installed, target_text, "{}", world.report(&run));
  // The clone has no example config, so the settings report's read fails: the switch goes on, and the log says so in
  // the preflight and again beside the verdict.
  let log = world.report(&run);
  // The report repeats the log's lines, so the stamped lines count once each.
  let lines: BTreeSet<&str> = log
    .lines()
    .filter(|line| line.contains("missing settings: the read failed (exit 1)"))
    .collect();
  assert_eq!(lines.len(), 2, "{log}");
}

/// The agents slice the user manager runs: the installed copy that the switch's unit install writes.
fn installed_slice_text(world: &World) -> String {
  fs::read_to_string(world.user_units().join("charliebot-agents.slice"))
    .expect("the installed unit")
}

/// The agents slice that `rev` ships, read from the runtime clone's history.
fn slice_at(world: &World, rev: &str) -> String {
  world.git(&world.clone, &["show", &format!("{rev}:scripts/systemd/charliebot-agents.slice")])
}

fn cpu_weight_of(text: &str) -> &str {
  text.lines().find_map(|line| line.strip_prefix("CPUWeight=")).expect("a CPUWeight line")
}

#[test]
#[ignore = "integration"]
fn test_switch_carries_a_cpu_weight_change_forward_and_back() {
  let mut world = World::new();
  // The serving release's agents slice says 20; the target's says 100.
  world.retarget_cpu_weight(100);
  let old = world.old_sha.clone();
  let target = world.new_sha.clone();
  let pane = world.start_pane();
  world.start_server(&pane);

  let run = world.switch(&["rust", &target]);
  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert!(world.serves_release(&target), "the target release does not serve");
  let installed = installed_slice_text(&world);
  assert_eq!(installed.trim_end(), slice_at(&world, &target).trim_end(), "{}", world.report(&run));
  assert_eq!(cpu_weight_of(&installed), "100");

  let run = world.switch(&["rust", &old]);
  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert!(world.serves_release(&old), "the old release does not serve");
  let installed = installed_slice_text(&world);
  assert_eq!(installed.trim_end(), slice_at(&world, &old).trim_end(), "{}", world.report(&run));
  assert_eq!(cpu_weight_of(&installed), "20");
}

#[test]
#[ignore = "integration"]
fn test_preflight_refuses_a_live_cpu_weight_that_the_installed_unit_does_not_name() {
  let mut world = World::new();
  world.retarget_cpu_weight(100);
  let target = world.new_sha.clone();
  let pane = world.start_pane();
  world.start_server(&pane);
  // The live weight is the target's 100, which the installed unit (20) does not name. A check against the target's
  // file would pass it and stop the old server; the installed file refuses it before the stop.
  world.env.insert("SYSTEMCTL_CPU_WEIGHT".to_string(), "100".to_string());
  let installed_before = installed_slice_text(&world);

  let run = world.switch(&["rust", &target]);
  assert_eq!(run.code, 1, "{}", world.report(&run));
  let output = format!("{}{}", run.stdout, run.stderr);
  assert!(output.contains("CPUWeight is '100', unit file says '20'"), "{}", world.report(&run));
  world.assert_untouched();
  assert_eq!(installed_slice_text(&world), installed_before, "{}", world.report(&run));
  world.assert_live_running();
}

// ---- a pane's shell, whose one child is a stand-in server ----------------------------------------------

/// A pane's shell, whose one child is a stand-in server in `mode`. Dropping it kills what is left.
pub(crate) struct Pane {
  shell: Child,
  env: Env,
}

impl Pane {
  pub(crate) fn start(sandbox: &Sandbox, releases: &Path, mode: &str) -> Self {
    let directory = releases.join("pane");
    fs::create_dir_all(&directory).expect("the pane's release directory");
    let server = directory.join("charliebot-server");
    harness::copy_file(&fake_pane_server(), &server);
    let env = sandbox.env();
    require_setpriv(&env);
    let mut command = harness::command("bash", &env);
    command
      .args(["-c", "setpriv --pdeathsig KILL \"$1\" \"$2\"; true", "bash"])
      .arg(&server)
      .arg(mode)
      .stdin(Stdio::null())
      .stdout(Stdio::null())
      .stderr(Stdio::null());
    let shell = harness::spawn(&mut command);
    Self { shell, env }
  }

  pub(crate) fn pid(&self) -> u32 {
    self.shell.id()
  }

  /// The stand-in server forked under the pane shell, once exec has run and its argv names charliebot-server.
  pub(crate) fn server_under(&self) -> u32 {
    wait_until(
      || {
        children_of(&self.env, self.pid())
          .iter()
          .any(|child| cmdline_contains(*child, "charliebot-server"))
      },
      Duration::from_secs(10),
    );
    children_of(&self.env, self.pid())[0]
  }
}

impl Drop for Pane {
  fn drop(&mut self) {
    for child in children_of(&self.env, self.pid()) {
      match kill(Pid::from_raw(child as i32), Signal::SIGKILL) {
        Ok(()) | Err(Errno::ESRCH) => {}
        Err(error) => eprintln!("cannot kill pid {child}: {error}"),
      }
    }
    stop(&mut self.shell);
  }
}

/// The `setpriv` requirement, failed with the command named when the pane shell cannot set its server's
/// parent-death signal. Without setpriv the server would outlive the test, which is the leak these checks close.
fn require_setpriv(env: &Env) {
  let on_path = env
    .get("PATH")
    .expect("the test environment sets PATH")
    .split(':')
    .map(|dir| Path::new(dir).join("setpriv"))
    .any(|candidate| {
      candidate
        .metadata()
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    });
  assert!(on_path, "the missing command is setpriv: the pane's shell starts its server through it");
  let mut command = harness::command("setpriv", env);
  command.arg("--help");
  let run = harness::run(&mut command);
  assert_eq!(run.code, 0, "setpriv --help failed: {}", run.describe());
  assert!(
    run.stdout.contains("--pdeathsig"),
    "setpriv has no --pdeathsig option: {}",
    run.describe()
  );
}

/// The pids of the processes whose parent is `pid`, from pgrep. pgrep exits 1 when none matches, which is no child.
fn children_of(env: &Env, pid: u32) -> Vec<u32> {
  let mut command = harness::command("pgrep", env);
  command.args(["-P", pid.to_string().as_str()]);
  let run = harness::run(&mut command);
  run.stdout.split_whitespace().map(|field| field.parse().expect("a pid")).collect()
}

fn cmdline_contains(pid: u32, needle: &str) -> bool {
  match fs::read(format!("/proc/{pid}/cmdline")) {
    Ok(bytes) => String::from_utf8_lossy(&bytes).contains(needle),
    // The process ended between the child listing and this read, so it runs no server.
    Err(error) if is_process_gone(&error) => false,
    Err(error) => panic!("read the argv of pid {pid}: {error}"),
  }
}

// ---- the helper binary: the target release's `charliebot` ----------------------------------------------------------

/// A release's `charliebot` that records each switch-helper call at `marker` and then runs the built stand-in.
fn logging_charliebot(marker: &Path) -> String {
  format!("printf '%s\\n' \"$*\" >> {}\nexec {} \"$@\"\n", quote(marker), quote(&fake_charliebot()))
}

#[test]
#[ignore = "integration"]
fn test_switch_helper_binary_refuses_when_the_target_lacks_it() {
  let world = World::new();
  replace_charliebot(&world.releases.join(&world.new_sha), "exit 2\n");
  let marker = world.root().join("helper-calls.log");
  replace_charliebot(&world.releases.join(&world.old_sha), &logging_charliebot(&marker));

  let run = world.stubbed_preflight(&format!("rust {}", world.rust_sha), "rust", &world.new_sha);

  assert_eq!(run.code, 2, "{}", world.report(&run));
  assert!(!marker.exists(), "the current release must not supply the helper");
}

#[test]
#[ignore = "integration"]
fn test_switch_helper_binary_refuses_when_the_target_lacks_access_key() {
  let world = World::new();
  let band = format!(
    "if [ \"$2\" = home-helper ] && [ \"$3\" = access-key ]; then\n  echo 'unknown switch helper' >&2\n  exit 2\nfi\n\
     exec {} \"$@\"\n",
    fake_charliebot().display()
  );
  replace_charliebot(&world.releases.join(&world.new_sha), &band);
  let marker = world.root().join("helper-calls.log");
  replace_charliebot(&world.releases.join(&world.old_sha), &logging_charliebot(&marker));

  let run = world.stubbed_preflight(&format!("rust {}", world.rust_sha), "rust", &world.new_sha);

  assert_eq!(run.code, 2, "{}", world.report(&run));
  assert!(!marker.exists(), "the current release must not supply the helper");
}

#[test]
#[ignore = "integration"]
fn test_switch_helper_binary_uses_the_target_release_when_it_has_the_subcommand() {
  let world = World::new();
  replace_charliebot(&world.releases.join(&world.old_sha), "exit 2\n");
  let marker = world.root().join("helper-calls.log");
  replace_charliebot(&world.releases.join(&world.rust_sha), &logging_charliebot(&marker));

  let run = world.stubbed_preflight(&format!("rust {}", world.rust_sha), "rust", &world.rust_sha);

  assert_eq!(run.code, 0, "{}", world.report(&run));
  let calls = fs::read_to_string(&marker).expect("the helper calls");
  assert!(calls.contains("switch-helper home-helper config"), "{calls}");
  assert!(calls.contains("switch-helper home-helper access-key"), "{calls}");
}

#[test]
#[ignore = "integration"]
fn test_preflight_exits_2_when_the_target_has_no_switch_helper() {
  let world = World::new();
  replace_charliebot(&world.releases.join(&world.rust_sha), "exit 2\n");
  replace_charliebot(&world.releases.join(&world.old_sha), "exit 2\n");
  let home_before = world.home_snapshot();
  let current_before = readlink_opt(&world.releases.join("current"));
  let rust_sha = world.rust_sha.clone();

  let run = world.switch(&["rust", &rust_sha]);

  assert_eq!(run.code, 2, "{}", world.report(&run));
  assert_eq!(
    readlink_opt(&world.releases.join("current")),
    current_before,
    "{}",
    world.report(&run)
  );
  assert_eq!(
    world.git(&world.clone, &["rev-parse", "HEAD"]),
    world.old_sha,
    "{}",
    world.report(&run)
  );
  assert_eq!(world.home_snapshot(), home_before, "{}", world.report(&run));
  assert!(world.report(&run).contains("lacks the switch-helper"), "{}", world.report(&run));
}

// ---- the pane lookup: a server whose parent is not the launcher ----------------------------------------------------

/// Makes this test process the subreaper of everything it starts, so a server that loses its parent comes here and
/// not to the host's user manager. Call it before the process that will lose its parent starts. The flag covers the
/// whole process, so under `cargo test` it stays set for the other tests: an orphan of theirs stays in /proc as a zombie
/// until it is reaped, and a test that waits for an orphan to end reaps it itself.
fn adopt_orphans() {
  // SAFETY: PR_SET_CHILD_SUBREAPER takes an integer and touches no memory.
  assert_eq!(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) }, 0, "become a subreaper");
}

/// The fields of `ps -o <format>` for `pid`.
fn ps_fields(env: &Env, pid: u32, format: &str) -> Vec<String> {
  let mut command = harness::command("ps", env);
  command.args(["-o", format, "-p", &pid.to_string()]);
  let run = harness::run(&mut command);
  assert_eq!(run.code, 0, "{}", run.describe());
  run.stdout.split_whitespace().map(str::to_string).collect()
}

/// The pid of the port's one listener, once this test process has adopted it.
fn adopted_listener(world: &World) -> u32 {
  let listener = *world.listener_pids().iter().next().expect("the listener");
  let me = std::process::id().to_string();
  wait_until(|| ps_fields(&world.env, listener, "ppid=") == [me.as_str()], Duration::from_secs(10));
  listener
}

/// Closes the world's panes and reaps the adopted server, so the test leaves no process behind.
fn close_and_reap(world: World, listener: u32) {
  drop(world);
  let pid = Pid::from_raw(listener as i32);
  wait_until(
    || {
      waitpid(pid, Some(WaitPidFlag::WNOHANG)).expect("wait for the server")
        != WaitStatus::StillAlive
    },
    Duration::from_secs(10),
  );
}

#[test]
#[ignore = "integration"]
fn test_pane_lookup_finds_the_pane_of_a_server_left_to_the_subreaper() {
  adopt_orphans();
  let world = World::new();
  world.detach_server_scopes();
  let pane = world.start_pane();
  world.start_server(&pane);
  let listener = adopted_listener(&world);

  let run = world.real_pane_preflight(&world.new_sha);
  assert_eq!(run.code, 0, "{}", world.report(&run));
  assert!(run.stdout.contains(&format!("pane {pane};")), "{}", world.report(&run));
  close_and_reap(world, listener);
}

#[test]
#[ignore = "integration"]
fn test_pane_lookup_refuses_a_listener_with_no_terminal() {
  let mut world = World::new();
  world.start_pane();
  world.start_release_without_terminal();
  let listener = *world.listener_pids().iter().next().expect("the listener");
  assert_eq!(ps_fields(&world.env, listener, "tty="), ["?"], "the server kept a terminal");

  let run = world.real_pane_preflight(&world.new_sha);
  assert_eq!(run.code, 1, "{}", world.report(&run));
  assert!(run.stdout.contains("no tmux pane runs the server"), "{}", world.report(&run));
}

#[test]
#[ignore = "integration"]
fn test_pane_lookup_refuses_a_pane_without_a_launcher() {
  adopt_orphans();
  let world = World::new();
  let pane = world.start_pane();
  world.start_server_without_launcher(&pane);
  let listener = adopted_listener(&world);
  // The server is in the foreground of the pane's terminal, so only the missing launcher can refuse it.
  let fields = ps_fields(&world.env, listener, "tty=,pgrp=,tpgid=");
  assert_eq!(format!("/dev/{}", fields[0]), world.pane_tty(&pane));
  assert_eq!(fields[1], fields[2], "the server is not in the foreground group");

  let run = world.real_pane_preflight(&world.new_sha);
  assert_eq!(run.code, 1, "{}", world.report(&run));
  assert!(run.stdout.contains("no tmux pane runs the server"), "{}", world.report(&run));
  close_and_reap(world, listener);
}

// ---- the switch on a real pane --------------------------------------------------------------------------------------

#[test]
#[ignore = "integration"]
fn test_switch_on_a_real_pane_restores_then_round_trips_then_refuses_at_preflight() {
  let mut world = World::new();
  // This release ignores SIGTERM, so a zero stop wait reaches the SIGKILL path at once.
  world.env.insert("CHARLIEBOT_SWITCH_STOP_WAIT_S".to_string(), "0".to_string());
  let pane = world.start_pane();
  world.start_server(&pane);
  world.seed_live_run("run-live", Some("claude-opus"));
  let new_sha = world.new_sha.clone();
  let old_sha = world.old_sha.clone();

  // The new release's readback cannot adopt the live run: the switch fails after it stopped the old release and
  // restores it.
  write_behavior(&world.releases.join(&new_sha), &[("adopt", json!(false))]);
  let run = world.switch(&["rust", &new_sha]);
  assert_eq!(run.code, 2, "{}", world.report(&run));
  world.assert_server_scope_records(3);
  world.assert_untouched();
  // The failed switch installed the new release's units first, so the restore must put the old release's text back.
  let installed = fs::read_to_string(world.user_units().join("charliebot-agents.slice"))
    .expect("the installed unit");
  let old_text = fs::read_to_string(world.clone.join("scripts/systemd/charliebot-agents.slice"))
    .expect("the old unit");
  assert_eq!(installed, old_text, "{}", world.report(&run));

  // With a passing readback the live run is adopted, and the clone moves to the new release's commit. This release
  // ignores SIGTERM, so the switch back has to SIGKILL it.
  write_behavior(&world.releases.join(&new_sha), &[("ignore_sigterm", json!(true))]);
  let run = world.switch(&["rust", &new_sha]);
  assert_eq!(run.code, 0, "{}", world.report(&run));
  world.assert_server_scope_records(4);
  assert_eq!(
    fs::read_link(world.releases.join("current")).expect("current"),
    PathBuf::from(&new_sha)
  );
  assert_eq!(world.git(&world.clone, &["rev-parse", "HEAD"]), new_sha);
  assert!(world.serves_release(&new_sha), "the new release does not serve");
  assert_eq!(world.version_status(), 200);
  assert!(
    world
      .latest_log()
      .lines()
      .filter_map(logline::parse)
      .any(|row| row.field("run_id") == Some("run-live")),
    "{}",
    world.latest_log()
  );

  // The way back moves the clone to the earlier release commit.
  let run = world.switch(&["rust", &old_sha]);
  assert_eq!(run.code, 0, "{}", world.report(&run));
  world.assert_server_scope_records(5);
  assert_eq!(
    fs::read_link(world.releases.join("current")).expect("current"),
    PathBuf::from(&old_sha)
  );
  assert_eq!(world.git(&world.clone, &["rev-parse", "HEAD"]), old_sha);
  assert!(world.serves_release(&old_sha), "the old release does not serve");

  // An old release that rejects its config is refused by the preflight, before the switch stops anything, so the old
  // server keeps serving. The switch back's refusal, which leaves the port empty, is exit 3 in its own test.
  write_behavior(&world.releases.join(&old_sha), &[("check_config", json!("fail"))]);
  write_behavior(&world.releases.join(&new_sha), &[("adopt", json!(false))]);
  let run = world.switch(&["rust", &new_sha]);
  assert_eq!(run.code, 1, "{}", world.report(&run));
  assert!(run.stdout.contains("rejects the home"), "{}", world.report(&run));
  // The preflight launched nothing, so the scope count stays where the round trip left it.
  world.assert_server_scope_records(5);
  world.assert_untouched();
}

/// Switches from `new_sha` to the older `old_sha` and back, and checks that each target serves. Each switch checks only
/// its target's own checksums, so a release missing a served tree is not a refusal.
fn assert_switch_to_older_release_and_back(world: &World, new_sha: &str, old_sha: &str) {
  let forward = world.switch(&["rust", new_sha]);
  assert_eq!(forward.code, 0, "{}", world.report(&forward));
  assert!(world.serves_release(new_sha), "the new release does not serve");

  let older = world.switch(&["rust", old_sha]);
  assert_eq!(older.code, 0, "{}", world.report(&older));
  assert_eq!(
    fs::read_link(world.releases.join("current")).expect("current"),
    PathBuf::from(old_sha)
  );
  assert_eq!(world.git(&world.clone, &["rev-parse", "HEAD"]), old_sha);
  assert!(world.serves_release(old_sha), "the older release does not serve");

  let back = world.switch(&["rust", new_sha]);
  assert_eq!(back.code, 0, "{}", world.report(&back));
  assert!(world.serves_release(new_sha), "the new release does not serve after the switch back");
}

/// A release with its served trees (`web/`, `prompts/` and `skills/`) switches to an older release that holds none of
/// them, and back.
#[test]
#[ignore = "integration"]
fn test_switch_to_an_older_release_without_served_trees_and_back_both_succeed() {
  let world = World::new();
  let pane = world.start_pane();
  world.start_server(&pane);
  let new_release = world.releases.join(&world.new_sha);
  let old_release = world.releases.join(&world.old_sha);
  write_release_file(&new_release, "web/templates/index.html", "<html>index</html>\n");
  write_release_file(&new_release, "prompts/task_base.md", "<!-- section: shared_rules -->\n");
  write_release_file(&new_release, "skills/plan-approval/SKILL.md", "plan approval\n");
  for tree in ["web", "prompts", "skills"] {
    assert!(!old_release.join(tree).exists(), "the older release holds {tree}");
  }

  assert_switch_to_older_release_and_back(&world, &world.new_sha, &world.old_sha);
}

/// A release that holds `web/` only, as an older release.sh installs it, switches to and back from a release with every
/// served tree. The prompt documents and skill files of the web-only release are the checkout's, and the switch checks
/// only the checksums that the release lists.
#[test]
#[ignore = "integration"]
fn test_switch_to_a_release_with_only_web_files_and_back_both_succeed() {
  let world = World::new();
  let pane = world.start_pane();
  world.start_server(&pane);
  let new_release = world.releases.join(&world.new_sha);
  let old_release = world.releases.join(&world.old_sha);
  write_release_file(&new_release, "web/templates/index.html", "<html>index</html>\n");
  write_release_file(&new_release, "prompts/task_base.md", "<!-- section: shared_rules -->\n");
  write_release_file(&new_release, "skills/plan-approval/SKILL.md", "plan approval\n");
  write_release_file(&old_release, "web/templates/index.html", "<html>older index</html>\n");
  for tree in ["prompts", "skills"] {
    assert!(!old_release.join(tree).exists(), "the web-only release holds {tree}");
  }

  assert_switch_to_older_release_and_back(&world, &world.new_sha, &world.old_sha);
}

// ---- cron prompt gate: `switch-helper cron-prompts` ---------------------------------------

/// Runs `git` in `clone` with a fixed test identity, and returns its stdout. The command must succeed.
fn git_in(clone: &Path, args: &[&str]) -> String {
  let output = Command::new("git")
    .arg("-C")
    .arg(clone)
    .args([
      "-c",
      "user.name=CharlieBot Test",
      "-c",
      "user.email=test@example.invalid",
      "-c",
      "commit.gpgsign=false",
    ])
    .args(args)
    .output()
    .expect("git runs");
  assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
  String::from_utf8(output.stdout).expect("git prints UTF-8")
}

/// A runtime clone whose first commit holds `prompts/cron/failure_triage.md` and whose second commit renames it.
/// Returns the clone and the two commits.
fn clone_with_renamed_prompt(sandbox: &Sandbox) -> (PathBuf, String, String) {
  let clone = sandbox.dir("clone");
  git_in(&clone, &["init", "-q"]);
  fs::create_dir_all(clone.join("prompts/cron")).expect("the prompt directory");
  fs::write(clone.join("prompts/cron/failure_triage.md"), "Triage\n").expect("the prompt");
  git_in(&clone, &["add", "-A"]);
  git_in(&clone, &["commit", "-q", "-m", "first"]);
  let first = git_in(&clone, &["rev-parse", "HEAD"]).trim().to_string();
  git_in(&clone, &["mv", "prompts/cron/failure_triage.md", "prompts/cron/failure_triage_v2.md"]);
  git_in(&clone, &["commit", "-q", "-m", "rename the prompt"]);
  let second = git_in(&clone, &["rev-parse", "HEAD"]).trim().to_string();
  (clone, first, second)
}

/// A cron directory with two task files that name the triage prompt: one at the task level and one in a step.
fn write_cron_tasks_naming_triage_prompt(sandbox: &Sandbox) -> PathBuf {
  let cron = sandbox.dir("home/config.d/cron.d");
  fs::write(
    cron.join("failure-triage.yaml"),
    "cron: 7 8 * * *\nprompt_file: prompts/cron/failure_triage.md\n",
  )
  .expect("the task file");
  fs::write(
    cron.join("steps-task.yaml"),
    "cron: 0 9 * * *\nsteps:\n- name: select\n  prompt_file: prompts/cron/failure_triage.md\n",
  )
  .expect("the steps task file");
  cron
}

/// Runs `switch-helper cron-prompts` over `cron`, for `clone` at `commit`, through the fake release binary.
fn run_cron_prompt_check(sandbox: &Sandbox, cron: &Path, clone: &Path, commit: &str) -> Run {
  let mut command = harness::command(fake_charliebot(), &sandbox.env());
  command.arg("switch-helper").arg("cron-prompts").arg(cron).arg(clone).arg(commit);
  harness::run(&mut command)
}

#[test]
fn test_cron_prompt_gate_refuses_a_task_whose_prompt_the_target_commit_lacks() {
  let sandbox = Sandbox::new();
  let (clone, _first, second) = clone_with_renamed_prompt(&sandbox);
  let cron = write_cron_tasks_naming_triage_prompt(&sandbox);

  let run = run_cron_prompt_check(&sandbox, &cron, &clone, &second);

  assert_eq!(run.code, 1, "{}", run.describe());
  let missing = format!("prompt_file prompts/cron/failure_triage.md is not in {second}");
  assert_eq!(
    run.stdout,
    format!("failure-triage.yaml: {missing}\nsteps-task.yaml: {missing}\n"),
    "{}",
    run.describe()
  );
}

/// A commit of this repository's development cron prompts.
#[test]
fn test_cron_prompt_gate_accepts_the_dev_cron_paths() {
  let sandbox = Sandbox::new();
  let clone = sandbox.dir("clone");
  git_in(&clone, &["init", "-q"]);
  let paths = ["dev/cron/failure_triage.md", "dev/cron/tenx_project/prompt.md"];
  let cron = sandbox.dir("home/config.d/cron.d");
  for (index, path) in paths.iter().enumerate() {
    let target = clone.join(path);
    fs::create_dir_all(target.parent().expect("a parent")).expect("the prompt directory");
    harness::copy_file(&harness::repo_root().join(path), &target);
    fs::write(cron.join(format!("task-{index}.yaml")), format!("prompt_file: {path}\n"))
      .expect("the task file");
  }
  git_in(&clone, &["add", "-A"]);
  git_in(&clone, &["commit", "-q", "-m", "the prompts"]);
  let commit = git_in(&clone, &["rev-parse", "HEAD"]).trim().to_string();

  let run = run_cron_prompt_check(&sandbox, &cron, &clone, &commit);

  assert_eq!(run.code, 0, "{}", run.describe());
}

#[test]
fn test_cron_prompt_gate_passes_when_the_target_commit_holds_every_prompt() {
  let sandbox = Sandbox::new();
  let (clone, first, _second) = clone_with_renamed_prompt(&sandbox);
  let cron = write_cron_tasks_naming_triage_prompt(&sandbox);

  let run = run_cron_prompt_check(&sandbox, &cron, &clone, &first);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(run.stdout, "", "{}", run.describe());
}
