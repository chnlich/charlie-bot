use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::ops::RangeInclusive;
use std::os::unix::fs::{MetadataExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

// The hold module serves two test binaries. Each uses part of it, so the rest is not dead code there.
#[path = "../common/hold.rs"]
#[allow(dead_code)]
mod hold;

use charliebot_shell_harness::{self as harness, Env, Run, Sandbox, write_executable};
use nix::errno::Errno;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use regex::Regex;
use serde_json::json;

const RELEASE_SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const READY_LINE: &str = "fake_server_ready";
const MARKER_LINE: &str = "fake_server_shutdown_marker";
const EXIT_LINE: &str = "launcher: server exited rc=0";
const UNIT_FILES: [&str; 2] = ["charliebot.slice", "charliebot-agents.slice"];

/// How long a held test waits to be killed. The check kills it long before this.
const HOLD_WAIT: Duration = Duration::from_secs(60);

const FAKE_RELEASE_BINARY: &str = r#"#!/usr/bin/env bash
if [ "${1:-}" = "--check-config" ]; then
  if [ -f "$(dirname "$0")/check-config-fails" ]; then
    echo "config error: unknown key server.bogus" >&2
    exit 3
  fi
  exit 0
fi
here=$(dirname "$0")
printf '{"CHARLIEBOT_REPO_ROOT":"%s"}\n' "$CHARLIEBOT_REPO_ROOT" > "$here/run.json"
printf '%s\n' "fake_release_ready"
"#;

// The server waits in `wait`, not in a foreground `sleep`. Bash runs a trap only after its foreground child ends. A
// sleep forked but not yet exec'd when the group's SIGINT arrives keeps bash's handler, misses the signal, and runs
// for an hour. `wait` returns on the trapped signal whatever the child did. The sleep's output goes to /dev/null, so
// the pipe to the log writer closes when the server exits.
const SIGINT_RELEASE_BINARY: &str = r#"#!/usr/bin/env bash
if [ "${1:-}" = "--check-config" ]; then
  exit 0
fi
trap 'printf "%s\n" "fake_server_shutdown_marker"; exit 0' INT
printf '%s\n' "fake_server_ready"
while :; do
  sleep 3600 >/dev/null 2>&1 &
  wait "$!"
done
"#;

// Each start appends its own command line, NUL bytes as spaces, to command-lines beside the release binary.
const COMMAND_LINE_RECORDING_BINARY: &str = r#"#!/usr/bin/env bash
record="$(dirname "$0")/command-lines"
tr '\0' ' ' < "/proc/$$/cmdline" >> "$record"
printf '\n' >> "$record"
"#;

const FAKE_UV_RECORDING: &str = r#"printf 'called\n' > "$FAKE_RECORD"
printf '%s\n' "fake_server_ready"
"#;

#[test]
#[ignore = "integration"]
fn launcher_log_writer_outlives_sigint_and_records_the_exit_line() {
  let sandbox = Sandbox::new();
  sandbox.install_systemd_stubs();
  let releases = sandbox.dir("releases");
  install_release(&releases, SIGINT_RELEASE_BINARY);
  let (env, log_dir) = launcher_environment(&sandbox, &releases);
  let mut child = start_launcher(&env);

  wait_for_log(&mut child, &log_dir, READY_LINE, Duration::from_secs(8));
  child.signal(Signal::SIGINT);
  let deadline = Instant::now() + Duration::from_secs(8);
  loop {
    let log_text = read_log(&log_dir);
    if log_text.contains(EXIT_LINE)
      || child.try_wait().expect("check the launcher status").is_some()
    {
      break;
    }
    assert!(Instant::now() < deadline, "the launcher did not exit after SIGINT: {log_text:?}");
    thread::sleep(Duration::from_millis(50));
  }
  let log_text = read_log(&log_dir);
  let status = child.wait().expect("wait for the launcher");
  assert_eq!(status.code(), Some(0), "launcher status={status:?}, log tail: {:?}", tail(&log_text));
  assert!(
    log_text.contains(MARKER_LINE),
    "the shutdown marker did not reach the log: {log_text:?}"
  );
  assert!(log_text.contains(EXIT_LINE), "the exit line did not reach the log: {log_text:?}");
  assert!(
    log_text.find(MARKER_LINE).expect("the shutdown marker")
      < log_text.find(EXIT_LINE).expect("the exit line"),
    "the exit line must follow the shutdown marker: {log_text:?}"
  );
  // The launcher's exit leaves the group to the guard's drop. Closing the pipe's write end makes the watchdog kill
  // what is left of the group, itself included, and wait reaps it.
  let group_id = child.group_id();
  drop(child);
  assert!(
    hold::within(hold::END_WAIT, || hold::group_members(group_id).is_empty()),
    "the launcher group outlived its test: {:?}",
    hold::group_members(group_id)
  );
  assert!(
    hold::all_ended_within(hold::END_WAIT, &[group_id]),
    "the watchdog still runs: {group_id}"
  );
}

/// A Ctrl-C in the launcher's checks is a deliberate stop as much as one that the server handles: the log ends with the
/// same exit line, after a launch line, which the switch's check requires of every server log.
#[test]
#[ignore = "integration"]
fn a_ctrl_c_during_the_launcher_checks_leaves_the_deliberate_exit_line() {
  for hang_in_preflight in [true, false] {
    let sandbox = Sandbox::new();
    sandbox.install_systemd_stubs();
    let releases = sandbox.dir("releases");
    let marker = sandbox.root().join("in-check");
    let hang = format!("touch '{}'\nsleep 60\n", marker.display());
    if hang_in_preflight {
      sandbox.stub("systemctl", &hang);
    }
    install_release(&releases, &format!("#!/usr/bin/env bash\n{hang}"));
    let (env, log_dir) = launcher_environment(&sandbox, &releases);
    let mut child = start_launcher(&env);
    assert!(hold::within(Duration::from_secs(8), || marker.exists()), "the check never ran");

    child.signal(Signal::SIGINT);
    child.wait().expect("wait for the launcher");

    let log_text = read_log(&log_dir);
    let first = log_text.lines().next().unwrap_or_default();
    assert!(first.contains("launcher: implementation="), "{log_text:?}");
    assert!(log_text.trim_end().ends_with(EXIT_LINE), "{log_text:?}");
  }
}

/// The launcher's whole group ends with its test process, which is killed here with SIGKILL. No guard runs, and the
/// watchdog kills the group when the pipe's write end closes.
#[test]
#[ignore = "integration"]
fn the_launcher_group_ends_with_a_killed_test_process() {
  let mut held_test = hold::HeldTest::start("hold_the_launcher_group_subprocess_entry");
  let text = held_test.recorded();
  let field = |name: &str| {
    text
      .lines()
      .find_map(|line| line.strip_prefix(name))
      .unwrap_or_else(|| panic!("the marker has no {name} line: {text:?}"))
      .to_string()
  };
  let group_id: u32 = field("group=").parse().expect("a group id in the marker");
  let server_current = field("server=");
  let server_release = field("release=");
  let root = PathBuf::from(field("root="));
  assert!(
    !hold::group_members(group_id).is_empty(),
    "no process in group {group_id} before the kill"
  );
  assert!(
    !hold::processes_with_arg(&server_current).is_empty(),
    "the release server does not run before the kill"
  );
  held_test.kill_and_reap();

  let server_gone = || {
    hold::processes_with_arg(&server_current).is_empty()
      && hold::processes_with_arg(&server_release).is_empty()
  };
  assert!(
    hold::within(hold::END_WAIT, || hold::group_members(group_id).is_empty() && server_gone()),
    "group {group_id} outlived the killed test: members {:?}, servers {:?} {:?}",
    hold::group_members(group_id),
    hold::processes_with_arg(&server_current),
    hold::processes_with_arg(&server_release)
  );
  assert!(
    hold::all_ended_within(hold::END_WAIT, &[group_id]),
    "the watchdog still runs: {group_id}"
  );
  remove_killed_test_root(&root);
}

/// Started by `the_launcher_group_ends_with_a_killed_test_process` in a second copy of this binary. Without
/// `LEAK_CHECK_HOLD` it does nothing. The ignore attribute keeps an ordinary run from holding.
#[test]
#[ignore = "held by a kill check in a second copy of this binary"]
fn hold_the_launcher_group_subprocess_entry() {
  let Some(marker) = hold::marker() else { return };
  let sandbox = Sandbox::new();
  sandbox.install_systemd_stubs();
  let releases = sandbox.dir("releases");
  let release = install_release(&releases, SIGINT_RELEASE_BINARY);
  let (env, log_dir) = launcher_environment(&sandbox, &releases);
  let mut group = start_launcher(&env);
  wait_for_log(&mut group, &log_dir, READY_LINE, Duration::from_secs(8));
  let text = format!(
    "group={}\nserver={}\nrelease={}\nroot={}\n",
    group.group_id(),
    releases.join("current/charliebot-server").display(),
    release.join("charliebot-server").display(),
    sandbox.root().display()
  );
  hold::write_marker(&marker, &text);
  thread::sleep(HOLD_WAIT);
}

/// A test process killed with SIGKILL never drops its sandbox, so its root stays on disk. The check removes it.
fn remove_killed_test_root(root: &Path) {
  if let Err(error) = fs::remove_dir_all(root) {
    eprintln!("cannot remove the killed test's root {}: {error}", root.display());
  }
}

#[test]
#[ignore = "integration"]
fn launcher_without_current_refuses_to_start_and_names_the_missing_release() {
  let sandbox = Sandbox::new();
  sandbox.install_systemd_stubs();
  let releases = sandbox.dir("releases");
  let (run, log_dir) = run_launcher(&sandbox, &releases);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains(&releases.join("current").display().to_string()));
  assert!(!log_dir.exists());
  assert!(!sandbox.root().join("uv-record.json").exists());
}

#[test]
#[ignore = "integration"]
fn launcher_with_current_runs_the_release_binary_with_the_repo_root() {
  let sandbox = Sandbox::new();
  sandbox.install_systemd_stubs();
  let releases = sandbox.dir("releases");
  let release = install_release(&releases, FAKE_RELEASE_BINARY);
  let (run, log_dir) = run_launcher(&sandbox, &releases);

  let record_path = release.join("run.json");
  assert!(record_path.exists(), "{}", run.stderr);
  assert_eq!(run.code, 0, "{}", run.stderr);
  assert_server_scope(&run, &sandbox, "charliebot-server", &releases);
  let record: serde_json::Value =
    serde_json::from_slice(&fs::read(&record_path).expect("read the release environment record"))
      .expect("the release environment record is JSON");
  assert_eq!(record, json!({"CHARLIEBOT_REPO_ROOT": harness::repo_root().display().to_string()}));
  assert!(
    !sandbox.root().join("uv-record.json").exists(),
    "no uv command runs for a current release"
  );
  let log_text = read_log(&log_dir);
  let log_lines = log_text.lines().collect::<Vec<_>>();
  let first_line = log_lines.first().expect("the launcher line");
  assert!(first_line.contains("rust") && first_line.contains(RELEASE_SHA));
  assert!(log_lines.contains(&"fake_release_ready"));
}

/// A launch from the host release root is the production server. Its check and its server run as charliebot-prod, so
/// no command line the launcher starts holds the default name that a `pgrep -f charliebot-server` matches.
#[test]
#[ignore = "integration"]
fn launcher_from_the_host_release_root_runs_the_server_as_charliebot_prod() {
  let sandbox = Sandbox::new();
  sandbox.install_systemd_stubs();
  let user_home = sandbox.dir("user-home");
  let releases = sandbox.dir("user-home/tools/charliebot-releases");
  let release = install_release(&releases, COMMAND_LINE_RECORDING_BINARY);
  std::os::unix::fs::symlink("charliebot-server", release.join("charliebot-prod"))
    .expect("the production name link, as scripts/release.sh installs it");
  let (mut env, _) = launcher_environment(&sandbox, &releases);
  env.insert("HOME".to_string(), user_home.display().to_string());
  let mut command = harness::command("bash", &env);
  command.arg(harness::repo_root().join("scripts/start-server.sh"));
  let run = harness::run(&mut command);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_server_scope(&run, &sandbox, "charliebot-prod", &releases);
  let text = fs::read_to_string(release.join("command-lines")).expect("the recorded command lines");
  let lines = text.lines().collect::<Vec<_>>();
  assert_eq!(lines.len(), 2, "one --check-config and one server start: {text:?}");
  let default_name = Regex::new("charliebot-server").expect("the default-name pattern");
  let launch_path = releases.join("current/charliebot-prod").display().to_string();
  for line in lines {
    assert!(line.contains(&launch_path), "{line:?}");
    assert!(!default_name.is_match(line), "{line:?}");
  }
}

#[test]
#[ignore = "integration"]
fn launcher_with_current_stops_when_check_config_fails_and_names_the_rollback() {
  let sandbox = Sandbox::new();
  sandbox.install_systemd_stubs();
  let releases = sandbox.dir("releases");
  let release = install_release(&releases, FAKE_RELEASE_BINARY);
  fs::write(release.join("check-config-fails"), "").expect("write the failing config marker");
  let (run, _) = run_launcher(&sandbox, &releases);

  assert_eq!(run.code, 3, "{}", run.describe());
  assert!(run.stderr.contains("config error"));
  assert!(run.stdout.contains("scripts/switch-server.sh rust"));
  assert!(!release.join("run.json").exists());
  assert!(!sandbox.root().join("uv-record.json").exists());
}

#[test]
#[ignore = "integration"]
fn preflight_accepts_limits_that_match_the_unit_files() {
  let sandbox = Sandbox::new();
  let launcher = stash_launcher(&sandbox);
  sandbox.install_systemd_stubs();
  let run = run_preflight(&launcher, &sandbox.env());

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.is_empty());
}

#[test]
#[ignore = "integration"]
fn preflight_rejects_a_nonzero_swap_limit() {
  let sandbox = Sandbox::new();
  let launcher = stash_launcher(&sandbox);
  let unit_file =
    launcher.parent().expect("the scripts directory").join("systemd/charliebot-agents.slice");
  replace_text(&unit_file, "MemorySwapMax=0", "MemorySwapMax=1G");
  sandbox.install_systemd_stubs();
  let mut env = sandbox.env();
  env.insert("SYSTEMCTL_MEMORY_SWAP_MAX".to_string(), 1024_u64.pow(3).to_string());
  let run = run_preflight(&launcher, &env);

  assert_ne!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("MemorySwapMax='1G', expected 0"));
}

#[test]
#[ignore = "integration"]
fn preflight_reads_a_unit_file_whose_last_line_has_no_newline() {
  let sandbox = Sandbox::new();
  let launcher = stash_launcher(&sandbox);
  let unit_file =
    launcher.parent().expect("the scripts directory").join("systemd/charliebot-agents.slice");
  fs::write(&unit_file, "[Slice]\nMemoryMax=80%\nMemorySwapMax=0\nCPUWeight=20\nIOWeight=100")
    .expect("write the unterminated unit file");
  sandbox.install_systemd_stubs();
  let run = run_preflight(&launcher, &sandbox.env());

  assert_eq!(run.code, 0, "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn percentage_limit_rounds_down_to_whole_pages() {
  let sandbox = Sandbox::new();
  let script = harness::repo_root().join("scripts/start-server.sh");
  let mut command = harness::command("bash", &sandbox.env());
  command.args(["-c", "source \"$1\"; _percent_bytes 80 64428228", "bash"]).arg(script);
  let run = harness::run(&mut command);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(run.stdout, "52779601920");
}

#[test]
#[ignore = "integration"]
fn preflight_rejects_a_slice_limit_that_differs_from_its_unit_file() {
  let sandbox = Sandbox::new();
  let launcher = stash_launcher(&sandbox);
  let unit_file =
    launcher.parent().expect("the scripts directory").join("systemd/charliebot-agents.slice");
  replace_text(&unit_file, "MemoryMax=80%", "MemoryMax=40%");
  sandbox.install_systemd_stubs();
  let run = run_preflight(&launcher, &sandbox.env());

  assert_ne!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("charliebot-agents.slice"));
  assert!(run.stderr.contains("MemoryMax"));
  assert!(run.stderr.contains(&harness::memtotal_percent_bytes(80).to_string()));
  assert!(run.stderr.contains(&harness::memtotal_percent_bytes(40).to_string()));
}

#[test]
#[ignore = "integration"]
fn preflight_rejects_a_missing_required_unit_limit() {
  let sandbox = Sandbox::new();
  let launcher = stash_launcher(&sandbox);
  let unit_file =
    launcher.parent().expect("the scripts directory").join("systemd/charliebot-agents.slice");
  replace_text(&unit_file, "MemoryMax=80%\n", "");
  sandbox.install_systemd_stubs();
  let mut env = sandbox.env();
  env.insert("SYSTEMCTL_MEMORY_MAX".to_string(), "infinity".to_string());
  let run = run_preflight(&launcher, &env);

  assert_ne!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("charliebot-agents.slice unit file has no finite MemoryMax"));
}

#[test]
#[ignore = "integration"]
fn preflight_rejects_a_cpu_weight_that_differs_from_its_unit_file() {
  let sandbox = Sandbox::new();
  let launcher = stash_launcher(&sandbox);
  sandbox.install_systemd_stubs();
  let mut env = sandbox.env();
  env.insert("SYSTEMCTL_CPU_WEIGHT".to_string(), "200".to_string());
  let run = run_preflight(&launcher, &env);

  assert_ne!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.contains("charliebot-agents.slice CPUWeight is '200', unit file says '20'"),
    "{}",
    run.stderr
  );
}

#[test]
#[ignore = "integration"]
fn preflight_rejects_an_io_weight_that_differs_from_its_unit_file() {
  let sandbox = Sandbox::new();
  let launcher = stash_launcher(&sandbox);
  let unit_file =
    launcher.parent().expect("the scripts directory").join("systemd/charliebot-agents.slice");
  replace_text(&unit_file, "IOWeight=100", "IOWeight=200");
  sandbox.install_systemd_stubs();
  let run = run_preflight(&launcher, &sandbox.env());

  assert_ne!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.contains("charliebot-agents.slice IOWeight is '100', unit file says '200'"),
    "{}",
    run.stderr
  );
}

#[test]
#[ignore = "integration"]
fn preflight_rejects_a_unit_file_without_a_required_weight() {
  let sandbox = Sandbox::new();
  let launcher = stash_launcher(&sandbox);
  let unit_file =
    launcher.parent().expect("the scripts directory").join("systemd/charliebot-agents.slice");
  replace_text(&unit_file, "CPUWeight=20\n", "");
  sandbox.install_systemd_stubs();
  let run = run_preflight(&launcher, &sandbox.env());

  assert_ne!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.contains("charliebot-agents.slice unit file has no CPUWeight"),
    "{}",
    run.stderr
  );
}

#[test]
#[ignore = "integration"]
fn preflight_rejects_an_unset_live_weight() {
  let sandbox = Sandbox::new();
  let launcher = stash_launcher(&sandbox);
  sandbox.install_systemd_stubs();
  let mut env = sandbox.env();
  env.insert("SYSTEMCTL_CPU_WEIGHT".to_string(), "[not set]".to_string());
  let run = run_preflight(&launcher, &env);

  assert_ne!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.contains("charliebot-agents.slice CPUWeight is '[not set]', unit file says '20'"),
    "{}",
    run.stderr
  );
}

#[test]
#[ignore = "integration"]
fn preflight_rejects_an_inactive_slice() {
  let sandbox = Sandbox::new();
  let launcher = stash_launcher(&sandbox);
  sandbox.install_systemd_stubs();
  let mut env = sandbox.env();
  env.insert("SYSTEMCTL_ACTIVE_STATE".to_string(), "inactive".to_string());
  let run = run_preflight(&launcher, &env);

  assert_ne!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("charliebot-agents.slice"));
  assert!(run.stderr.contains("inactive"));
}

#[test]
#[ignore = "integration"]
fn launcher_preflight_checks_slices_and_records_a_trial_scope() {
  let sandbox = Sandbox::new();
  let launcher = stash_launcher(&sandbox);
  sandbox.install_systemd_stubs();
  let log_dir = sandbox.root().join("logs");
  let run = run_launcher_preflight(&launcher, &log_dir, &sandbox.env());

  assert_eq!(run.code, 0, "{}", run.describe());
  let records = sandbox.scope_records();
  assert_eq!(records.len(), 1);
  let record = &records[0];
  let unit_name = &record.unit_name;
  assert!(
    Regex::new(r"^charliebot-preflight-\d{8}_\d{6}-\d+$")
      .expect("the unit pattern")
      .is_match(unit_name)
  );
  let expected_arguments = vec![
    "--user".to_string(),
    "--scope".to_string(),
    format!("--unit={unit_name}"),
    "--slice=charliebot.slice".to_string(),
    "-p".to_string(),
    "MemorySwapMax=0".to_string(),
    "--".to_string(),
    "true".to_string(),
  ];
  assert_eq!(record.arguments, expected_arguments);
  assert!(!log_dir.exists());
}

#[test]
#[ignore = "integration"]
fn launcher_preflight_exits_1_when_systemd_refuses_the_trial_scope() {
  let sandbox = Sandbox::new();
  let launcher = stash_launcher(&sandbox);
  sandbox.install_systemd_stubs();
  let log_dir = sandbox.root().join("logs");
  let mut env = sandbox.env();
  env.insert("SYSTEMD_RUN_REFUSE_ALL".to_string(), "1".to_string());
  let run = run_launcher_preflight(&launcher, &log_dir, &env);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains("start refused by test"));
  assert!(sandbox.scope_records().is_empty());
  assert!(!log_dir.exists());
}

#[test]
#[ignore = "integration"]
fn launcher_preflight_exits_1_when_a_slice_limit_differs() {
  let sandbox = Sandbox::new();
  let launcher = stash_launcher(&sandbox);
  sandbox.install_systemd_stubs();
  let mut env = sandbox.env();
  env.insert(
    "SYSTEMCTL_MEMORY_MAX".to_string(),
    (harness::memtotal_percent_bytes(80) + 1).to_string(),
  );
  let log_dir = sandbox.root().join("logs");
  let run = run_launcher_preflight(&launcher, &log_dir, &env);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains("charliebot-agents.slice MemoryMax"));
  assert!(sandbox.scope_records().is_empty());
  assert!(!log_dir.exists());
}

#[test]
#[ignore = "integration"]
fn launcher_preflight_checks_cpu_weight_against_the_installed_unit_file() {
  let sandbox = Sandbox::new();
  let launcher = stash_launcher(&sandbox);
  sandbox.install_systemd_stubs();
  // This tree's file says 20; the host installed 100 and runs 100, so the installed file is the reference.
  let installed = installed_units(&sandbox, 100);
  let mut env = sandbox.env();
  env.insert("SYSTEMCTL_CPU_WEIGHT".to_string(), "100".to_string());
  let log_dir = sandbox.root().join("logs");
  let run = run_launcher_preflight_with(
    &launcher,
    &log_dir,
    &env,
    &["--installed-units", installed.to_str().expect("a utf-8 path")],
  );

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(sandbox.scope_records().len(), 1);
}

#[test]
#[ignore = "integration"]
fn launcher_preflight_refuses_a_cpu_weight_that_only_this_tree_names() {
  let sandbox = Sandbox::new();
  let launcher = stash_launcher(&sandbox);
  sandbox.install_systemd_stubs();
  // The live 20 matches this tree's file, but the host installed 100: a weight changed by hand refuses.
  let installed = installed_units(&sandbox, 100);
  let mut env = sandbox.env();
  env.insert("SYSTEMCTL_CPU_WEIGHT".to_string(), "20".to_string());
  let log_dir = sandbox.root().join("logs");
  let run = run_launcher_preflight_with(
    &launcher,
    &log_dir,
    &env,
    &["--installed-units", installed.to_str().expect("a utf-8 path")],
  );

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    run.stderr.contains("charliebot-agents.slice CPUWeight is '20', unit file says '100'"),
    "{}",
    run.stderr
  );
  assert!(sandbox.scope_records().is_empty());
}

#[test]
#[ignore = "integration"]
fn launcher_preflight_refuses_an_empty_installed_units_value() {
  let sandbox = Sandbox::new();
  let launcher = stash_launcher(&sandbox);
  sandbox.install_systemd_stubs();
  let log_dir = sandbox.root().join("logs");
  // An empty value must refuse, not fall back to this tree's file.
  let run =
    run_launcher_preflight_with(&launcher, &log_dir, &sandbox.env(), &["--installed-units", ""]);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains("is not a directory"), "{}", run.stderr);
  assert!(sandbox.scope_records().is_empty());
}

#[test]
#[ignore = "integration"]
fn launcher_rejects_an_unknown_argument_before_writing_a_server_log() {
  let sandbox = Sandbox::new();
  let launcher = harness::repo_root().join("scripts/start-server.sh");
  let log_dir = sandbox.root().join("logs");
  let mut env = sandbox.env();
  env.insert("CHARLIEBOT_LOG_DIR".to_string(), log_dir.display().to_string());
  let mut command = harness::command("bash", &env);
  command.arg(launcher).arg("--unknown");
  let run = harness::run(&mut command);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains("usage: start-server.sh [--preflight [--installed-units DIR]]"));
  assert!(!log_dir.exists());
}

/// A full disk fails the writer's appends. A `ulimit -f` limit on the log fails each append past it the same way, and
/// truncating the log frees the space. The console copy goes on through the failure, and the first append after it
/// writes the marker line before the line.
#[test]
#[ignore = "integration"]
fn log_writer_keeps_the_console_copy_and_resumes_the_log_after_a_failed_append() {
  let sandbox = Sandbox::new();
  let log = sandbox.root().join("server.log");
  let mut command = harness::command("bash", &sandbox.env());
  // The shell sets the limit, then execs the writer. The writer ignores the SIGXFSZ that the limit raises.
  command.args(["-c", r#"ulimit -f 1 && exec "$@""#, "bash"]).arg(log_writer()).arg(&log);
  let (mut child, mut console) = spawn_log_writer(&mut command);
  let mut stdin = child.stdin.take().expect("the writer's stdin");

  write_lines(&mut stdin, 1..=500);
  console.wait_for(&writer_line(500));
  // Line 500 reached the console while the 1 KiB limit kept only the first few lines in the log.
  let before = fs::read_to_string(&log).expect("read the log before it is freed");
  let kept = before.matches('\n').count();
  assert!(kept > 0 && kept < 500, "the log held {kept} complete lines: {before:?}");

  // Freeing the space: the writer appends with O_APPEND, so its next append lands after the truncation.
  fs::write(&log, "").expect("free the log's space");
  write_lines(&mut stdin, 501..=510);
  console.wait_for(&writer_line(510));
  drop(stdin);
  let status = wait_for_exit(&mut child);
  console.drain();
  let mut stderr = String::new();
  child
    .stderr
    .take()
    .expect("the writer's stderr")
    .read_to_string(&mut stderr)
    .expect("read the writer's notices");

  assert_eq!(status.code(), Some(0), "stderr: {stderr:?}");
  let all_lines = (1..=510).map(writer_line).collect::<Vec<_>>();
  assert_eq!(console.seen, all_lines, "the console copy must hold every line, in order");
  assert!(stderr.contains("log-writer: append to"), "no failure notice: {stderr:?}");

  let after = fs::read_to_string(&log).expect("read the recovered log");
  let (blank, rest) = after.split_once('\n').expect("the recovered log starts with a line break");
  assert_eq!(blank, "", "the marker starts on a line of its own");
  let (marker, recovered) = rest.split_once('\n').expect("the marker line");
  let pattern = Regex::new(concat!(
    r"^\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2} log-writer: (\d+) lines dropped ",
    r"since the first failed write at \d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}$",
  ))
  .expect("the marker pattern");
  let captures = pattern.captures(marker).unwrap_or_else(|| panic!("no marker in {marker:?}"));
  assert_eq!(captures[1].parse::<usize>(), Ok(500 - kept), "the marker counts the dropped lines");
  let expected = (501..=510).map(|number| format!("{}\n", writer_line(number))).collect::<String>();
  assert_eq!(recovered, expected, "the lines after the marker, in order");
  assert!(stderr.lines().any(|line| line == marker), "the console did not show the marker");
}

/// Ctrl-C reaches the foreground group. The writer ignores it, records every line written after it, and ends at EOF.
#[test]
#[ignore = "integration"]
fn log_writer_records_lines_written_after_sigint_and_ends_at_eof() {
  let sandbox = Sandbox::new();
  let log = sandbox.root().join("server.log");
  let mut command = harness::command("bash", &sandbox.env());
  // A group of its own, so the signal below reaches the writer alone.
  command.arg(log_writer()).arg(&log).process_group(0);
  let (mut child, mut console) = spawn_log_writer(&mut command);
  let mut stdin = child.stdin.take().expect("the writer's stdin");

  write_lines(&mut stdin, 1..=1);
  // The first line on the console means the writer has set its trap. A signal before that would end it.
  console.wait_for(&writer_line(1));
  killpg(Pid::from_raw(child.id() as i32), Signal::SIGINT).expect("signal the writer's group");
  // The lines below follow the signal. A writer without the trap would end here and fail the writes.
  thread::sleep(Duration::from_millis(100));
  write_lines(&mut stdin, 2..=20);
  drop(stdin);
  let status = wait_for_exit(&mut child);
  console.drain();

  assert_eq!(status.code(), Some(0));
  let all_lines = (1..=20).map(writer_line).collect::<Vec<_>>();
  assert_eq!(console.seen, all_lines);
  let text = fs::read_to_string(&log).expect("read the log");
  let expected = all_lines.iter().map(|line| format!("{line}\n")).collect::<String>();
  assert_eq!(text, expected, "the log holds every line, including those after the signal");
}

/// The log writer script the launcher pipes the server's output through.
fn log_writer() -> PathBuf {
  harness::repo_root().join("scripts/log-writer.sh")
}

/// Input line `number` for the writer: 70 bytes with its newline.
fn writer_line(number: usize) -> String {
  format!("line {number:03} {}", "x".repeat(60))
}

/// How long a writer test waits for the console or for the writer to end. A writer that does not block on the log
/// finishes in well under a second.
const LOG_WRITER_WAIT: Duration = Duration::from_secs(20);

fn write_lines(stdin: &mut ChildStdin, numbers: RangeInclusive<usize>) {
  for number in numbers {
    writeln!(stdin, "{}", writer_line(number)).expect("write a line to the writer");
  }
  stdin.flush().expect("flush the writer's input");
}

/// Starts the log writer from `command`, with its stdin, stdout and stderr piped. The console copy is read on a
/// thread, so a test waits for a line with a deadline.
fn spawn_log_writer(command: &mut Command) -> (Child, Console) {
  command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
  let mut child = harness::spawn(command);
  let console = Console::new(child.stdout.take().expect("the writer's stdout"));
  (child, console)
}

/// The writer's exit, waited for with a deadline so a writer that does not end fails the test.
fn wait_for_exit(child: &mut Child) -> ExitStatus {
  let deadline = Instant::now() + LOG_WRITER_WAIT;
  loop {
    if let Some(status) = child.try_wait().expect("check the writer's status") {
      return status;
    }
    assert!(Instant::now() < deadline, "the log writer did not end at EOF");
    thread::sleep(Duration::from_millis(20));
  }
}

/// The writer's console copy: its stdout lines, received on a channel from a reader thread.
struct Console {
  lines: mpsc::Receiver<String>,
  seen: Vec<String>,
}

impl Console {
  fn new(stdout: ChildStdout) -> Self {
    let (sender, lines) = mpsc::channel();
    thread::spawn(move || {
      for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        if sender.send(line).is_err() {
          break;
        }
      }
    });
    Console { lines, seen: Vec::new() }
  }

  /// Waits until `wanted` has reached the console, keeping each line before it.
  fn wait_for(&mut self, wanted: &str) {
    let deadline = Instant::now() + LOG_WRITER_WAIT;
    while !self.seen.iter().any(|line| line == wanted) {
      let remaining = deadline.saturating_duration_since(Instant::now());
      match self.lines.recv_timeout(remaining) {
        Ok(line) => self.seen.push(line),
        Err(error) => panic!("the console did not show {wanted:?}: {error}; saw {:?}", self.seen),
      }
    }
  }

  /// Keeps every line until the console closes, which happens when the writer ends.
  fn drain(&mut self) {
    while let Ok(line) = self.lines.recv_timeout(LOG_WRITER_WAIT) {
      self.seen.push(line);
    }
  }
}

#[test]
#[ignore = "integration"]
fn shell_entry_points_parse_start_server() {
  assert_shell_entry_point_parses("start-server.sh");
}

#[test]
#[ignore = "integration"]
fn shell_entry_points_parse_setup() {
  assert_shell_entry_point_parses("setup.sh");
}

#[test]
#[ignore = "integration"]
fn shell_entry_points_parse_trial() {
  assert_shell_entry_point_parses("release/trial.sh");
}

fn assert_shell_entry_point_parses(script: &str) {
  let sandbox = Sandbox::new();
  let path = harness::repo_root().join("scripts").join(script);
  let mut command = harness::command("bash", &sandbox.env());
  command.arg("-n").arg(path);
  let run = harness::run(&mut command);

  assert_eq!(run.code, 0, "{}", run.describe());
}

fn stash_launcher(sandbox: &Sandbox) -> PathBuf {
  let scripts = sandbox.dir("scripts");
  let systemd = sandbox.dir("scripts/systemd");
  sandbox.dir("scripts/runtime");
  let launcher = scripts.join("start-server.sh");
  harness::copy_file(&harness::repo_root().join("scripts/start-server.sh"), &launcher);
  harness::copy_file(
    &harness::repo_root().join("scripts/home-paths.sh"),
    &scripts.join("home-paths.sh"),
  );
  harness::copy_file(
    &harness::repo_root().join("scripts/systemd-user.sh"),
    &scripts.join("systemd-user.sh"),
  );
  for unit in UNIT_FILES {
    harness::copy_file(
      &harness::repo_root().join("scripts/systemd").join(unit),
      &systemd.join(unit),
    );
  }
  launcher
}

fn run_preflight(launcher: &Path, env: &Env) -> Run {
  let mut env = env.clone();
  env.insert(
    "XDG_RUNTIME_DIR".to_string(),
    launcher.parent().expect("the scripts directory").join("runtime").display().to_string(),
  );
  env.insert("DBUS_SESSION_BUS_ADDRESS".to_string(), "disabled:".to_string());
  let mut command = harness::command("bash", &env);
  command.args(["-c", "source \"$1\"; preflight_slices", "bash"]).arg(launcher);
  harness::run(&mut command)
}

fn run_launcher_preflight(launcher: &Path, log_dir: &Path, env: &Env) -> Run {
  run_launcher_preflight_with(launcher, log_dir, env, &[])
}

/// The launcher's `--preflight` with `flags` after it, such as `--installed-units DIR`.
fn run_launcher_preflight_with(launcher: &Path, log_dir: &Path, env: &Env, flags: &[&str]) -> Run {
  let mut env = env.clone();
  env.insert(
    "XDG_RUNTIME_DIR".to_string(),
    launcher.parent().expect("the scripts directory").join("runtime").display().to_string(),
  );
  env.insert("DBUS_SESSION_BUS_ADDRESS".to_string(), "disabled:".to_string());
  env.insert("CHARLIEBOT_LOG_DIR".to_string(), log_dir.display().to_string());
  let mut command = harness::command("bash", &env);
  command.arg(launcher).arg("--preflight").args(flags);
  harness::run(&mut command)
}

/// A unit directory holding the agents slice that the user manager was installed with, its CPUWeight `weight`.
fn installed_units(sandbox: &Sandbox, weight: u32) -> PathBuf {
  let dir = sandbox.dir(&format!("installed-{weight}"));
  fs::write(dir.join("charliebot-agents.slice"), format!("[Slice]\nCPUWeight={weight}\n"))
    .expect("the installed agents slice");
  dir
}

fn launcher_environment(sandbox: &Sandbox, releases: &Path) -> (Env, PathBuf) {
  let log_dir = sandbox.root().join("logs");
  let uv_record = sandbox.root().join("uv-record.json");
  let runtime = sandbox.dir("runtime");
  let mut env = sandbox.env();
  env.insert("CHARLIEBOT_LOG_DIR".to_string(), log_dir.display().to_string());
  env.insert("CHARLIEBOT_RELEASES_DIR".to_string(), releases.display().to_string());
  env.insert("FAKE_RECORD".to_string(), uv_record.display().to_string());
  env.insert("XDG_RUNTIME_DIR".to_string(), runtime.display().to_string());
  env.insert("DBUS_SESSION_BUS_ADDRESS".to_string(), "disabled:".to_string());
  (env, log_dir)
}

fn run_launcher(sandbox: &Sandbox, releases: &Path) -> (Run, PathBuf) {
  sandbox.stub("uv", FAKE_UV_RECORDING);
  let (env, log_dir) = launcher_environment(sandbox, releases);
  let mut command = harness::command("bash", &env);
  command.arg(harness::repo_root().join("scripts/start-server.sh"));
  (harness::run(&mut command), log_dir)
}

fn install_release(releases: &Path, binary: &str) -> PathBuf {
  let release = releases.join(RELEASE_SHA);
  fs::create_dir_all(&release).expect("create the release directory");
  write_executable(&release.join("charliebot-server"), binary);
  std::os::unix::fs::symlink(RELEASE_SHA, releases.join("current"))
    .expect("write the current release link");
  release
}

/// The one scope the launcher started: named for `server_name`, and running that name in the `current` release.
fn assert_server_scope(run: &Run, sandbox: &Sandbox, server_name: &str, releases: &Path) {
  let records = sandbox.scope_records();
  assert_eq!(records.len(), 1);
  let record = &records[0];
  let unit_name = &record.unit_name;
  assert!(
    Regex::new(&format!(r"^{server_name}-\d{{8}}_\d{{6}}-\d+$"))
      .expect("the unit pattern")
      .is_match(unit_name),
    "{unit_name}"
  );
  let separator =
    record.arguments.iter().position(|argument| argument == "--").expect("the command separator");
  assert_eq!(
    record.arguments[separator + 1..],
    [releases.join("current").join(server_name).display().to_string()]
  );
  let expected_scope_line = format!("  scope  -> {unit_name}");
  assert!(run.stdout.lines().any(|line| line == expected_scope_line));
  assert!(record.arguments.contains(&format!("--unit={unit_name}")));
  assert!(record.arguments.contains(&"--slice=charliebot.slice".to_string()));
  let property_index =
    record.arguments.iter().position(|argument| argument == "-p").expect("the scope property");
  assert_eq!(record.arguments[property_index + 1], "MemorySwapMax=0");
}

fn read_log(log_dir: &Path) -> String {
  let latest = log_dir.join("server-latest.log");
  if !latest.exists() {
    return String::new();
  }
  fs::read_to_string(&latest).unwrap_or_else(|error| panic!("read {}: {error}", latest.display()))
}

fn wait_for_log(child: &mut ProcessGroup, log_dir: &Path, needle: &str, timeout: Duration) {
  let deadline = Instant::now() + timeout;
  loop {
    let log_text = read_log(log_dir);
    if log_text.contains(needle) {
      return;
    }
    if let Some(status) = child.try_wait().expect("check the launcher status") {
      panic!("launcher exited before its server was ready: status={status:?}; log={log_text:?}");
    }
    assert!(Instant::now() < deadline, "the ready line never reached the log: {log_text:?}");
    thread::sleep(Duration::from_millis(50));
  }
}

fn tail(text: &str) -> &str {
  let start = text.len().saturating_sub(400);
  &text[start..]
}

fn replace_text(path: &Path, old: &str, new: &str) {
  let contents =
    fs::read_to_string(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
  assert!(contents.contains(old), "{} does not contain {old:?}", path.display());
  fs::write(path, contents.replace(old, new))
    .unwrap_or_else(|error| panic!("write {}: {error}", path.display()));
}

/// The launcher started in a process group of its own, under a watchdog that reads a pipe. The watchdog kills
/// the group when the pipe's write end closes, which happens when this process ends however it ends. It is the
/// only cleanup when this process is killed and no guard runs. The launcher gets SIGINT's default action,
/// because the test sends SIGINT to the whole group.
fn start_launcher(env: &Env) -> ProcessGroup {
  // The watchdog's `$$` is its pid, and as group leader its group id. It ignores the group's SIGINT. `kill -s` is the
  // spelling dash, the /bin/sh of Debian and Ubuntu, accepts with a group id.
  const WATCHDOG: &str = "trap '' INT; read _; kill -s KILL -- -$$";
  // Both ends are close-on-exec and the write end is kept here alone, so no child holds it past exec: the read ends
  // exactly when this process's write end drops.
  let (reader, writer) = std::io::pipe().expect("the watchdog's pipe");
  let mut watchdog = Command::new("/bin/sh");
  watchdog
    .args(["-c", WATCHDOG])
    .stdin(Stdio::from(reader))
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .process_group(0);
  // Not harness::spawn: a parent-death signal would end the watchdog with this process, before it kills the group.
  let watchdog = watchdog.spawn().expect("start the watchdog");
  let mut command = harness::command("bash", env);
  command
    .arg(harness::repo_root().join("scripts/start-server.sh"))
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .process_group(watchdog.id() as i32);
  // SAFETY: the closure runs between fork and exec and calls only `signal` and reads `errno`, both async-signal-safe.
  unsafe {
    command.pre_exec(|| {
      if libc::signal(libc::SIGINT, libc::SIG_DFL) == libc::SIG_ERR {
        return Err(std::io::Error::last_os_error());
      }
      Ok(())
    });
  }
  let launcher = harness::spawn(&mut command);
  ProcessGroup { launcher, watchdog, pipe: Some(writer) }
}

/// The launcher's process group, whose id is the watchdog's pid.
struct ProcessGroup {
  launcher: Child,
  watchdog: Child,
  /// The pipe's write end, held only here: dropping it ends the watchdog's read, and with it the group.
  pipe: Option<std::io::PipeWriter>,
}

impl ProcessGroup {
  fn signal(&self, signal: Signal) {
    killpg(Pid::from_raw(self.group_id() as i32), signal)
      .expect("signal the launcher process group");
  }

  fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
    self.launcher.try_wait()
  }

  fn wait(&mut self) -> std::io::Result<ExitStatus> {
    self.launcher.wait()
  }

  /// The group's id, which is the watchdog's pid.
  fn group_id(&self) -> u32 {
    self.watchdog.id()
  }
}

impl Drop for ProcessGroup {
  fn drop(&mut self) {
    // A launcher that still runs is killed directly. One that has exited leaves the group to the watchdog: the
    // write end closes below, the watchdog reads its end, kills the group, itself included, and is reaped here.
    if self.launcher.try_wait().expect("check the launcher before cleanup").is_none() {
      match killpg(Pid::from_raw(self.group_id() as i32), Signal::SIGKILL) {
        Ok(()) | Err(Errno::ESRCH) => {}
        Err(error) => panic!("kill the launcher process group: {error}"),
      }
      self.launcher.wait().expect("reap the launcher process");
    }
    self.pipe.take();
    self.watchdog.wait().expect("reap the watchdog");
  }
}

/// Writes `contents` to `path` and sets its last write `days` days back.
fn write_aged(path: &Path, contents: &str, days: u64) {
  fs::write(path, contents).expect("write the fixture log");
  let when = SystemTime::now() - Duration::from_secs(days * 86_400);
  fs::OpenOptions::new()
    .write(true)
    .open(path)
    .and_then(|file| file.set_modified(when))
    .expect("age the fixture log");
}

/// The retention script keeps each server log and switch record inside the 14-day window, and keeps the newest switch
/// record whose preflight passed at any age, since check_prior_switch reads that record.
#[test]
#[ignore = "integration"]
fn server_log_retention_keeps_the_window_and_the_newest_passing_switch_record() {
  let sandbox = Sandbox::new();
  let logs = sandbox.dir("logs");
  write_aged(&logs.join("server_20261001_000000.log"), "past the window\n", 15);
  write_aged(&logs.join("server_20261110_000000.log"), "inside the window\n", 13);
  write_aged(&logs.join("server_20261218_000000.log"), "recent\n", 3);
  for (name, line, days) in [
    ("switch_20261001_000000", "switch: preflight passed: an older record\n", 30),
    ("switch_20261005_000000", "switch: preflight passed: the prior switch\n", 20),
    ("switch_20261006_000000", "switch: preflight refused\n", 15),
    ("switch_20261007_000000", "switch: preflight refused\n", 13),
  ] {
    write_aged(&logs.join(format!("{name}.log")), line, days);
    write_aged(&logs.join(format!("{name}.runs")), "run\n", days);
  }
  symlink("server_20261218_000000.log", logs.join("server-latest.log"))
    .expect("the newest-log pointer");

  let mut command = harness::command("bash", &sandbox.env());
  command.arg(harness::repo_root().join("scripts/server-log-retention.sh")).arg(&logs);
  let run = harness::run(&mut command);
  assert_eq!(run.code, 0, "{}", run.describe());

  for kept in [
    "server_20261110_000000.log",
    "server_20261218_000000.log",
    "switch_20261005_000000.log",
    "switch_20261005_000000.runs",
    "switch_20261007_000000.log",
    "switch_20261007_000000.runs",
  ] {
    assert!(logs.join(kept).is_file(), "{kept} was pruned: {}", run.describe());
  }
  for pruned in [
    "server_20261001_000000.log",
    "switch_20261001_000000.log",
    "switch_20261001_000000.runs",
    "switch_20261006_000000.log",
    "switch_20261006_000000.runs",
  ] {
    assert!(!logs.join(pruned).exists(), "{pruned} was kept: {}", run.describe());
  }
  let pointer =
    fs::symlink_metadata(logs.join("server-latest.log")).expect("the newest-log pointer");
  assert!(pointer.file_type().is_symlink(), "the pointer was replaced");
}

/// Sets the last change of the directory at `path` `days` days back.
fn age_dir(path: &Path, days: u64) {
  let when = SystemTime::now() - Duration::from_secs(days * 86_400);
  fs::File::open(path).and_then(|dir| dir.set_modified(when)).expect("age the fixture directory");
}

/// The retention script removes a live-capture stage whose directory is past the window and keeps the recent stage and
/// the live-screenshots directory itself.
#[test]
#[ignore = "integration"]
fn server_log_retention_prunes_live_capture_stages_past_the_window() {
  let sandbox = Sandbox::new();
  let logs = sandbox.dir("logs");
  let stages = logs.join("live-screenshots");
  for (name, days) in [("switch_20261001_000000", 15), ("switch_20261218_000000", 13)] {
    let commit = stages.join(name).join("commit");
    fs::create_dir_all(&commit).expect("the stage's commit directory");
    write_aged(&commit.join("view.png"), "capture\n", days);
    age_dir(&commit, days);
    age_dir(&stages.join(name), days);
  }

  let mut command = harness::command("bash", &sandbox.env());
  command.arg(harness::repo_root().join("scripts/server-log-retention.sh")).arg(&logs);
  let run = harness::run(&mut command);
  assert_eq!(run.code, 0, "{}", run.describe());

  assert!(!stages.join("switch_20261001_000000").exists(), "{}", run.describe());
  assert!(stages.join("switch_20261218_000000").is_dir(), "{}", run.describe());
  assert!(stages.is_dir(), "{}", run.describe());
}

/// A launch prunes the server logs past the window before it writes its own log, so the directory stays bounded.
#[test]
#[ignore = "integration"]
fn launcher_prunes_server_logs_past_the_window_before_it_writes_its_log() {
  let sandbox = Sandbox::new();
  sandbox.install_systemd_stubs();
  let releases = sandbox.dir("releases");
  install_release(&releases, FAKE_RELEASE_BINARY);
  let stale = sandbox.dir("logs").join("server_20260101_000000.log");
  write_aged(&stale, "stale\n", 60);

  let (run, log_dir) = run_launcher(&sandbox, &releases);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(!stale.exists(), "the launch kept a log past the window: {}", run.describe());
  assert!(run.stdout.contains("server_20260101_000000.log"), "{}", run.describe());
  assert!(read_log(&log_dir).contains("fake_release_ready"), "{}", run.describe());
}

/// Runs the legacy log move between two sandbox directories, with the release lock in the sandbox. Without `apply`
/// the run prints its plan only.
fn run_log_move(sandbox: &Sandbox, legacy: &Path, new: &Path, apply: bool) -> Run {
  let mut env = sandbox.env();
  env.insert("CHARLIEBOT_HOME".to_string(), sandbox.root().join("profile").display().to_string());
  env.insert(
    "CHARLIEBOT_RELEASE_LOCK".to_string(),
    sandbox.root().join("run/release.lock").display().to_string(),
  );
  let mut command = harness::command("bash", &env);
  command
    .arg(harness::repo_root().join("scripts/server-log-move.sh"))
    .arg("--from")
    .arg(legacy)
    .arg("--to")
    .arg(new);
  if apply {
    command.arg("--apply");
  }
  harness::run(&mut command)
}

/// Waits until the file at `path` holds `needle`, with the writer tests' deadline.
fn wait_for_file_text(path: &Path, needle: &str) {
  let deadline = Instant::now() + LOG_WRITER_WAIT;
  loop {
    if fs::read_to_string(path).is_ok_and(|text| text.contains(needle)) {
      return;
    }
    assert!(Instant::now() < deadline, "{} never held {needle:?}", path.display());
    thread::sleep(Duration::from_millis(20));
  }
}

/// A server that still appends to its legacy log while the move runs keeps appending to the same file, through the old
/// name. The lines written before, during and after the move all reach the new file, and the legacy names read the same
/// content. A rerun moves nothing and changes nothing.
#[test]
#[ignore = "integration"]
fn server_log_move_hands_a_live_writer_to_the_new_directory_without_losing_a_line() {
  let sandbox = Sandbox::new();
  let legacy = sandbox.dir("legacy");
  let new = sandbox.dir("profile/logs/server");
  let live = legacy.join("server_20261220_095541.log");
  fs::write(&live, "launch line\n").expect("the legacy server log");
  fs::write(legacy.join("switch_20261219_141536.log"), "switch: preflight passed: prior\n")
    .expect("the switch record");
  symlink(&live, legacy.join("server-latest.log")).expect("the legacy pointer");

  let mut command = harness::command(log_writer(), &sandbox.env());
  command.arg(&live);
  let (mut writer, _console) = spawn_log_writer(&mut command);
  let mut stdin = writer.stdin.take().expect("the writer's stdin");
  writeln!(stdin, "before the move").expect("write to the writer");
  stdin.flush().expect("flush the writer's input");
  wait_for_file_text(&live, "before the move");

  let run = run_log_move(&sandbox, &legacy, &new, true);
  assert_eq!(run.code, 0, "{}", run.describe());

  writeln!(stdin, "after the move").expect("write to the writer");
  stdin.flush().expect("flush the writer's input");
  drop(stdin);
  let status = wait_for_exit(&mut writer);
  assert!(status.success(), "the writer failed: {status:?}");

  let moved = new.join("server_20261220_095541.log");
  let text = fs::read_to_string(&moved).expect("the moved server log");
  assert_eq!(text, "launch line\nbefore the move\nafter the move\n", "{}", run.describe());
  // A link at the legacy name would be aged by its own timestamp and removed by the /tmp sweep while the server writes.
  let legacy_meta = fs::symlink_metadata(&live).expect("the legacy name");
  assert!(legacy_meta.file_type().is_file(), "the legacy name is not a regular file");
  let moved_meta = fs::metadata(&moved).expect("the moved server log");
  assert_eq!(
    (legacy_meta.dev(), legacy_meta.ino()),
    (moved_meta.dev(), moved_meta.ino()),
    "the legacy name is not the moved file"
  );
  assert_eq!(fs::read_to_string(&live).expect("the legacy name reads"), text);
  assert_eq!(
    fs::read_to_string(legacy.join("server-latest.log")).expect("the legacy pointer"),
    text
  );
  assert!(new.join("switch_20261219_141536.log").is_file(), "the switch record did not move");

  let rerun = run_log_move(&sandbox, &legacy, &new, true);
  assert_eq!(rerun.code, 0, "{}", rerun.describe());
  assert_eq!(fs::read_to_string(&moved).expect("the moved server log"), text);
}

/// A name that already exists in the new directory stops the move before any file moves. A run without `apply` changes
/// nothing either.
#[test]
#[ignore = "integration"]
fn server_log_move_refuses_a_name_that_exists_in_the_new_directory() {
  let sandbox = Sandbox::new();
  let legacy = sandbox.dir("legacy");
  let new = sandbox.dir("profile/logs/server");
  let first = legacy.join("server_20261201_000000.log");
  let clashing = legacy.join("server_20261202_000000.log");
  fs::write(&first, "first legacy\n").expect("the first legacy log");
  fs::write(&clashing, "clashing legacy\n").expect("the clashing legacy log");
  fs::write(new.join("server_20261202_000000.log"), "already here\n")
    .expect("the clashing new log");

  let dry = run_log_move(&sandbox, &legacy, &new, false);
  assert_eq!(dry.code, 0, "{}", dry.describe());
  assert!(dry.stdout.contains("would move 2 records"), "{}", dry.describe());
  assert!(fs::symlink_metadata(&first).expect("the first name").file_type().is_file());

  let run = run_log_move(&sandbox, &legacy, &new, true);
  assert_ne!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("already exists"), "{}", run.describe());
  assert!(
    fs::symlink_metadata(&first).expect("the first name").file_type().is_file(),
    "the first name moved before the check failed: {}",
    run.describe()
  );
  assert_eq!(fs::read_to_string(&first).expect("the first name"), "first legacy\n");
  assert_eq!(
    fs::read_to_string(new.join("server_20261202_000000.log")).expect("the clashing new log"),
    "already here\n"
  );
}
