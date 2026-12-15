//! The remote runner: `dev/remote-run/run.sh` reads the build hosts and their state base from `config.yaml` on each
//! run. The hosts are tried in their listed order: a run goes to the first that answers its connectivity check, and a
//! host that shows a Tailscale login link is skipped at once. It removes a tree once its last use is 3 days old by
//! default; `REMOTE_RUN_TREE_RETENTION_DAYS` sets the age, and `run.sh --dry-run` lists selections without deleting
//! them. It stops with exit 2 while the list is unset. When no listed host answers, a login link exits 86 and other
//! failures and the time limit exit 87; the exit 86 stop text names the `/host-auth` page. After the check, the
//! command's exit code comes back unchanged, 255 included, and a failed copy-back of its changes does not replace a
//! non-zero code. Owner records identify the caller host and local root, and a tree's name is its basename plus a
//! digest of that record, so two local directories with one basename get two trees. A tree whose current
//! record names a gone root, or a live root of a closed task, takes the gone-root removal unless an untracked or
//! uncommitted entry has no identical copy in the local root; a kept tree is logged with its reason. The checked entry
//! listing must still match when the sweep removes the tree. Every other tree, including one with a path-only legacy
//! record or no record, follows the age rule. The age is the last-use record, or the content age of a tree that has none.
//! Every removal checks the tree lock, the cwd, exe, open fds and command lines of live processes, and Git dirt when
//! the tree has `.git`. A pre-sync replacement checks the tree lock and process references. Neither stops a process. For
//! commands, the runner uses a short TMPDIR on the `/dev/shm` tmpfs, stops descendants on exit or signal, and
//! detects a closed SSH output channel. The local work guard's refusal names the same host and prints in full
//! while the host is unset. `run.sh -h` and `--help` print the usage with exit 0, and any other first argument that
//! starts with `-`, except a lone `--dry-run`, exits 2. Both stop before the config read, the sync, the sweep and ssh.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use base64::Engine as _;
use charliebot_shell_harness::{self as harness, Env, Sandbox};
use nix::sys::signal::{self, Signal};
use nix::unistd::Pid;

const HOST: &str = "build-host";
const PAGE_URL: &str = "https://charlie.example.test:18498/host-auth";
const SCRIPTS: &str = "dev/remote-run";

fn run_sh() -> PathBuf {
  harness::repo_root().join(format!("{SCRIPTS}/run.sh"))
}

fn remote_exec_pl() -> PathBuf {
  harness::repo_root().join(format!("{SCRIPTS}/remote-exec.pl"))
}

fn refuse_sh() -> PathBuf {
  harness::repo_root().join("dev/local-work-guard/refuse.sh")
}

/// The CharlieBot home's config that the runner reads on each run: the build host, and the address the stop text links.
const CONFIG: &str =
  "server:\n  public_url: https://charlie.example.test:18498\nremote_run:\n  hosts: [build-host]\n";

/// The config of two listed build hosts, tried in this order.
const TWO_HOSTS: &str = "server:\n  public_url: https://charlie.example.test:18498\nremote_run:\n  hosts: [build-a, build-b]\n";

/// Free space in KiB that passes the default floor of 100 GiB: the probe's answer for a roomy host, 1 TiB.
const ROOMY_KIB: u64 = 1024 * 1024 * 1024;
/// Free space in KiB below the default floor: 45 GiB, a level that a build host's root can reach.
const LOW_KIB: u64 = 45 * 1024 * 1024;

/// The fake ssh answers the runner's remote queries and plays the cases the connectivity check
/// must tell apart. Its behavior comes from the environment, one case per variable. With
/// `FAKE_BUILD_HOME` set, the sweep and marker commands run against a local stand-in for the build
/// host's `$HOME`. The sweep state therefore carries from one remote command to the next, and so do the commits that
/// a base-relative run writes. The preflight and the non-base git-commit command return success without state.
const FAKE_SSH: &str = r##"
log="${FAKE_SSH_LOG:?}"
printf '%s\n' "$*" >>"$log"
last="${*: -1}"
case "$last" in
  *--sweep-tree*)
    # A tree that vanishes after the sweep listed it: the state a concurrent run's removal leaves.
    if [[ -n "${FAKE_VANISH_TREE:-}" ]]; then
      rm -rf -- "$FAKE_VANISH_TREE"
    fi
    if [[ -n "${FAKE_CHANGE_TREE:-}" ]]; then
      printf 'written after the precheck\n' >"$FAKE_CHANGE_TREE/raced.txt"
    fi
    [[ -n "${FAKE_BUILD_HOME:-}" ]] || exit 0
    HOME="$FAKE_BUILD_HOME" eval "$last"
    exit $?
    ;;
  *--claim-tree*)
    [[ -n "${FAKE_BUILD_HOME:-}" ]] || exit 0
    HOME="$FAKE_BUILD_HOME" eval "$last"
    exit $?
    ;;
  *--check-tree*)
    if [[ -n "${FAKE_SYNC_CHECK_FAIL:-}" ]]; then
      echo 'remote-exec: cannot check the build tree before replacing it' >&2
      exit 23
    fi
    if [[ -n "${FAKE_SYNC_CHECK_SUCCESS:-}" ]]; then
      echo ready
      exit 0
    fi
    HOME="$FAKE_BUILD_HOME" eval "$last"
    ;;
  *" exec "*) exit "${FAKE_REMOTE_STATUS:-0}" ;;
  true|*remote-run-probe*)
    # The check names its host as the second word from the end. FAKE_LINK_HOST and FAKE_CHECK_FAIL_HOST limit the link
    # and the failure to one host; unset, each applies to every host.
    check_host="${*: -2:1}"
    if [[ -n "${FAKE_LINK:-}" && ( -z "${FAKE_LINK_HOST:-}" || "$check_host" == "$FAKE_LINK_HOST" ) ]]; then
      echo "# To authenticate, visit: https://login.tailscale.com/a/l0000000000000" >&2
      exec sleep "${FAKE_LINK_HOLD:-5}"
    fi
    if [[ -n "${FAKE_CHECK_FAIL:-}" && ( -z "${FAKE_CHECK_FAIL_HOST:-}" || "$check_host" == "$FAKE_CHECK_FAIL_HOST" ) ]]; then
      exit 7
    fi
    [[ -n "${FAKE_CHECK_HANG:-}" ]] && exec sleep 30
    if [[ "$last" == *remote-run-probe* ]]; then
      # The probe runs in the host's probe home, and its df reports the free space that the test set for the host.
      probe_home="${FAKE_PROBE_ROOT:?}/$check_host"
      FAKE_DF_KIB=$(cat -- "$probe_home/free-kib") HOME="$probe_home" eval "$last"
      exit $?
    fi
    ;;
  *commit-tree*)
    [[ -n "${FAKE_BUILD_HOME:-}" ]] || exit 0
    HOME="$FAKE_BUILD_HOME" eval "$last"
    exit $?
    ;;
  *update-ref*) exit 0 ;;
  *'missing build host tool'*)
    # The toolchain preflight: FAKE_MISSING_TOOL names a tool the host lacks.
    if [[ -n "${FAKE_MISSING_TOOL:-}" ]]; then
      echo "missing build host tool: $FAKE_MISSING_TOOL" >&2
      exit 2
    fi
    exit 0
    ;;
  *)
    if [[ -n "${FAKE_BUILD_HOME:-}" ]]; then
      if [[ -n "${FAKE_VANISH_OWNER:-}" && "$last" == *"tree-owners/$FAKE_VANISH_OWNER"* ]]; then
        rm -rf -- "$FAKE_BUILD_HOME/scripts/remote-run/trees/$FAKE_VANISH_OWNER" \
          "$FAKE_BUILD_HOME/scripts/remote-run/tree-owners/$FAKE_VANISH_OWNER"
      fi
      HOME="$FAKE_BUILD_HOME" eval "$last"
    elif [[ "$last" == *tree-owners* ]]; then
      printf '__NO_LOCAL_ROOT_RECORD__'
    fi
    ;;
esac
exit 0
"##;

const FAKE_RSYNC: &str = r##"
printf '%s\n' "rsync $*" >>"${FAKE_SSH_LOG:?}"
if [[ -n "${FAKE_UPLOAD_STATUS:-}" && "${*: -1}" == *"/trees/"* ]]; then
  exit "$FAKE_UPLOAD_STATUS"
fi
if [[ -n "${FAKE_COPY_BACK_STATUS:-}" && "${@: -2:1}" == *:~/*/trees/* ]]; then
  exit "$FAKE_COPY_BACK_STATUS"
fi
if [[ -n "${FAKE_BUILD_HOME:-}" ]]; then
  source="${@: -2:1}"
  destination="${@: -1}"
  if [[ "$source" == */remote-exec.pl ]]; then
    install -D -m 755 "$source" "$FAKE_BUILD_HOME/scripts/remote-run/${destination##*/}"
  fi
fi
exit "${FAKE_RSYNC_STATUS:-0}"
"##;

/// A `charliebot` stand-in for the runs that must read no config: each call is logged to `cli.log`, then fails.
const CLI_RECORDER: &str = r##"
printf '%s\n' "$*" >>"${FAKE_CLI_LOG:?}"
exit 99
"##;

/// A project directory for the runner to sync: no git, so the run takes the directory mode.
fn project(sandbox: &Sandbox) -> PathBuf {
  let project = sandbox.dir("project");
  std::fs::write(project.join("file.txt"), "content\n").expect("write the project file");
  project
}

/// The `df` that the probe reads: its available column is the free space the fake ssh set for the host.
const FAKE_DF: &str = r##"
printf 'Filesystem 1024-blocks Used Available Capacity Mounted on\nfake 1 1 %s 1%% /\n' "${FAKE_DF_KIB:?}"
"##;

/// The `charliebot` on PATH is the built CLI, which reads `config.yaml` from `CHARLIEBOT_HOME` on each call.
fn install_cli(sandbox: &Sandbox) {
  let cli = harness::built_binary("charliebot");
  sandbox.stub("charliebot", &format!("exec \"{}\" \"$@\"\n", cli.display()));
}

/// The environment of one run: a CharlieBot home whose `config.yaml` is `config`, and the fake ssh's log.
fn run_env(sandbox: &Sandbox, config: &str) -> Env {
  sandbox.stub("hostname", "printf 'host-a\\n'\n");
  sandbox.stub("df", FAKE_DF);
  let home = sandbox.dir("home");
  fs::write(home.join("config.yaml"), config).expect("write the config");
  for host in ["build-host", "build-a", "build-b"] {
    set_free_kib(sandbox, host, ROOMY_KIB);
  }
  let mut env = sandbox.env();
  env.insert("CHARLIEBOT_HOME".to_string(), home.display().to_string());
  env.insert("FAKE_SSH_LOG".to_string(), sandbox.root().join("ssh.log").display().to_string());
  env.insert("FAKE_PROBE_ROOT".to_string(), sandbox.root().join("probe").display().to_string());
  env
}

/// Sets the free space, in KiB, that the fake probe reports for `host`.
fn set_free_kib(sandbox: &Sandbox, host: &str, kib: u64) {
  let home = sandbox.root().join("probe").join(host);
  fs::create_dir_all(&home).expect("the probe home");
  fs::write(home.join("free-kib"), format!("{kib}\n")).expect("the free space");
}

/// Makes the build tree `name` exist in `host`'s probe home, as an earlier run on that host left it.
fn install_remote_tree(sandbox: &Sandbox, host: &str, name: &str) {
  let tree = sandbox.root().join("probe").join(host).join("scripts/remote-run/trees").join(name);
  fs::create_dir_all(&tree).expect("the remote tree");
}

/// Runs the runner from `directory`, the run's working directory (the project root unless a test names another).
fn run_runner(env: &Env, directory: &Path, arguments: &[&str]) -> harness::Run {
  let mut command = Command::new("bash");
  command.arg(run_sh()).args(arguments);
  command.env_clear();
  command.envs(env);
  command.current_dir(directory);
  harness::run(&mut command)
}

fn stop_text_is_printed(run: &harness::Run) {
  assert!(run.stderr.contains("End this run and report the blocker"), "{}", run.describe());
  assert!(run.stderr.contains("Do not retry the command"), "{}", run.describe());
}

fn host_auth_page_is_printed(run: &harness::Run) {
  assert!(run.stderr.contains(PAGE_URL), "{}", run.describe());
}

fn host_auth_page_is_not_printed(run: &harness::Run) {
  assert!(!run.stderr.contains("/host-auth"), "{}", run.describe());
}

fn ssh_log(sandbox: &Sandbox) -> String {
  fs::read_to_string(sandbox.root().join("ssh.log")).unwrap_or_default()
}

fn cli_log(sandbox: &Sandbox) -> String {
  fs::read_to_string(sandbox.root().join("cli.log")).unwrap_or_default()
}

/// The environment of a run that must make no remote call and read no config: `ssh`, `rsync` and `charliebot` are
/// stand-ins, and each records its calls under the sandbox root.
fn recording_env(sandbox: &Sandbox) -> Env {
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  sandbox.stub("charliebot", CLI_RECORDER);
  let mut env = run_env(sandbox, CONFIG);
  env.insert("FAKE_CLI_LOG".to_string(), sandbox.root().join("cli.log").display().to_string());
  env
}

/// Every path under `root` with its modification time, sorted. A run that creates, removes or rewrites anything under
/// `root` changes this list.
fn tree_state(root: &Path) -> Vec<(PathBuf, SystemTime)> {
  fn collect(path: &Path, state: &mut Vec<(PathBuf, SystemTime)>) {
    let modified = fs::symlink_metadata(path)
      .expect("stat the entry")
      .modified()
      .expect("read the modification time");
    state.push((path.to_path_buf(), modified));
    if path.is_dir() {
      for entry in fs::read_dir(path).expect("read the directory") {
        collect(&entry.expect("read the directory entry").path(), state);
      }
    }
  }

  let mut state = Vec::new();
  collect(root, &mut state);
  state.sort();
  state
}

#[test]
#[ignore = "integration"]
fn a_login_link_in_the_check_gives_86_and_the_stop_text() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let mut env = run_env(&sandbox, CONFIG);
  env.insert("FAKE_LINK".to_string(), "1".to_string());
  let run = run_runner(&env, &project, &["echo", "remote"]);
  assert_eq!(run.code, 86, "{}", run.describe());
  stop_text_is_printed(&run);
  host_auth_page_is_printed(&run);
  assert!(run.stderr.contains("its Tailscale SSH approval is required"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_check_failure_gives_87_and_the_stop_text() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let mut env = run_env(&sandbox, CONFIG);
  env.insert("FAKE_CHECK_FAIL".to_string(), "1".to_string());
  let run = run_runner(&env, &project, &["echo", "remote"]);
  assert_eq!(run.code, 87, "{}", run.describe());
  stop_text_is_printed(&run);
  host_auth_page_is_not_printed(&run);
}

#[test]
#[ignore = "integration"]
fn a_check_past_its_limit_gives_87() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let mut env = run_env(&sandbox, CONFIG);
  env.insert("FAKE_CHECK_HANG".to_string(), "1".to_string());
  env.insert("REMOTE_RUN_CONNECT_TIMEOUT".to_string(), "2".to_string());
  let run = run_runner(&env, &project, &["echo", "remote"]);
  assert_eq!(run.code, 87, "{}", run.describe());
  stop_text_is_printed(&run);
  host_auth_page_is_not_printed(&run);
}

#[test]
#[ignore = "integration"]
fn a_missing_public_url_names_the_key() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let mut env = run_env(&sandbox, "remote_run:\n  hosts: [build-host]\n");
  env.insert("FAKE_LINK".to_string(), "1".to_string());
  let run = run_runner(&env, &project, &["echo", "remote"]);
  assert_eq!(run.code, 86, "{}", run.describe());
  assert!(run.stderr.contains("server.public_url"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn an_unset_host_stops_before_any_ssh_call_and_names_the_key() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let mut env = run_env(&sandbox, "server:\n  public_url: https://charlie.example.test:18498\n");
  // The environment no longer names the host, so an exported value does not stand in for the config.
  env.insert("REMOTE_RUN_HOST".to_string(), "env-host".to_string());
  let run = run_runner(&env, &project, &["echo", "remote"]);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("remote_run.hosts"), "{}", run.describe());
  assert!(!ssh_log(&sandbox).contains("env-host"), "the run reached ssh: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_host_written_after_the_start_reaches_the_next_run() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let env = run_env(&sandbox, "server:\n  public_url: https://charlie.example.test:18498\n");
  let unset = run_runner(&env, &project, &["echo", "remote"]);
  assert_eq!(unset.code, 2, "{}", unset.describe());

  // The host is written to config.yaml after the first run. The next run reads the file, with no server restart.
  fs::write(sandbox.root().join("home/config.yaml"), CONFIG).expect("write the config");
  let run = run_runner(&env, &project, &["echo", "remote"]);
  assert_ne!(run.code, 2, "{}", run.describe());
  assert!(
    ssh_log(&sandbox).contains(HOST),
    "the next run did not reach the written host: {}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_login_link_on_the_first_host_runs_the_command_on_the_next_listed_host() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let mut env = run_env(&sandbox, TWO_HOSTS);
  env.insert("FAKE_LINK".to_string(), "1".to_string());
  env.insert("FAKE_LINK_HOST".to_string(), "build-a".to_string());
  // The link would hold ssh for two minutes: the run reads the link and moves on rather than waiting for it.
  env.insert("FAKE_LINK_HOLD".to_string(), "120".to_string());
  env.insert("REMOTE_RUN_CONNECT_TIMEOUT".to_string(), "30".to_string());
  let run = run_runner(&env, &project, &["echo", "remote"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.contains("skipped build host build-a: its Tailscale SSH approval is required"),
    "{}",
    run.describe()
  );
  assert!(run.stderr.contains("using build host build-b"), "{}", run.describe());
  let log = ssh_log(&sandbox);
  assert!(
    log.lines().any(|line| line.contains("build-b") && line.contains(" exec ")),
    "the command never ran on build-b: {log}"
  );
  assert!(
    !log.lines().any(|line| line.contains("build-a") && line.contains(" exec ")),
    "the command ran on build-a: {log}"
  );
}

#[test]
#[ignore = "integration"]
fn a_failed_check_on_the_first_host_runs_the_command_on_the_next_listed_host() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let mut env = run_env(&sandbox, TWO_HOSTS);
  env.insert("FAKE_CHECK_FAIL".to_string(), "1".to_string());
  env.insert("FAKE_CHECK_FAIL_HOST".to_string(), "build-a".to_string());
  let run = run_runner(&env, &project, &["echo", "remote"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.contains("skipped build host build-a: its connectivity check failed (exit 7)"),
    "{}",
    run.describe()
  );
  assert!(run.stderr.contains("using build host build-b"), "{}", run.describe());
  let log = ssh_log(&sandbox);
  assert!(
    log.lines().any(|line| line.contains("build-b") && line.contains(" exec ")),
    "the command never ran on build-b: {log}"
  );
  assert!(
    !log.lines().any(|line| line.contains("build-a") && line.contains(" exec ")),
    "the command ran on build-a: {log}"
  );
}

#[test]
#[ignore = "integration"]
fn a_build_host_below_the_free_floor_is_skipped_for_the_next_listed_host() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let env = run_env(&sandbox, TWO_HOSTS);
  set_free_kib(&sandbox, "build-a", LOW_KIB);
  let run = run_runner(&env, &project, &["echo", "remote"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.contains("skipped build host build-a: free 45 GiB < floor 100 GiB"),
    "{}",
    run.describe()
  );
  assert!(run.stderr.contains("using build host build-b"), "{}", run.describe());
  let log = ssh_log(&sandbox);
  assert!(
    log.lines().any(|line| line.contains("build-b") && line.contains(" exec ")),
    "the command never ran on build-b: {log}"
  );
  assert!(
    !log.lines().any(|line| line.contains("build-a") && line.contains(" exec ")),
    "the command ran on build-a: {log}"
  );
}

#[test]
#[ignore = "integration"]
fn a_build_tree_on_a_listed_host_keeps_that_host_whatever_its_free_space() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let env = run_env(&sandbox, TWO_HOSTS);
  set_free_kib(&sandbox, "build-b", LOW_KIB);
  install_remote_tree(&sandbox, "build-b", &tree_name(&project));
  let run = run_runner(&env, &project, &["echo", "remote"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("using build host build-b"), "{}", run.describe());
  let log = ssh_log(&sandbox);
  assert!(
    log.lines().any(|line| line.contains("build-b") && line.contains(" exec ")),
    "the command never ran on build-b: {log}"
  );
  assert!(
    !log.lines().any(|line| line.contains("build-a") && line.contains(" exec ")),
    "the command ran on build-a: {log}"
  );
}

#[test]
#[ignore = "integration"]
fn every_build_host_below_the_free_floor_keeps_the_first_listed_host() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let env = run_env(&sandbox, TWO_HOSTS);
  set_free_kib(&sandbox, "build-a", LOW_KIB);
  set_free_kib(&sandbox, "build-b", LOW_KIB);
  let run = run_runner(&env, &project, &["echo", "remote"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("using build host build-a"), "{}", run.describe());
  assert!(!run.stderr.contains("skipped build host build-a"), "{}", run.describe());
  let log = ssh_log(&sandbox);
  assert!(
    !log.lines().any(|line| line.contains("build-b") && line.contains(" exec ")),
    "the command ran on build-b: {log}"
  );
}

#[test]
#[ignore = "integration"]
fn a_zero_free_floor_takes_the_first_answering_host_and_runs_no_probe() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let off = "server:\n  public_url: https://charlie.example.test:18498\nremote_run:\n  hosts: [build-a, build-b]\n  min_free_gib: 0\n";
  let env = run_env(&sandbox, off);
  set_free_kib(&sandbox, "build-a", LOW_KIB);
  install_remote_tree(&sandbox, "build-b", &tree_name(&project));
  let run = run_runner(&env, &project, &["echo", "remote"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("using build host build-a"), "{}", run.describe());
  let log = ssh_log(&sandbox);
  assert!(!log.contains("remote-run-probe"), "the floor probed a host with 0: {log}");
  assert!(
    !log.lines().any(|line| line.contains("build-b") && line.contains(" exec ")),
    "the command ran on build-b: {log}"
  );
}

#[test]
#[ignore = "integration"]
fn every_build_host_runs_its_command_at_nice_19() {
  // Each listed host is the only one above the floor in turn, so each one in turn runs the command.
  for (chosen, below) in [("build-a", "build-b"), ("build-b", "build-a")] {
    let sandbox = Sandbox::new();
    sandbox.stub("ssh", FAKE_SSH);
    sandbox.stub("rsync", FAKE_RSYNC);
    install_cli(&sandbox);
    let project = project(&sandbox);
    let env = run_env(&sandbox, TWO_HOSTS);
    set_free_kib(&sandbox, below, LOW_KIB);
    let run = run_runner(&env, &project, &["echo", "remote"]);
    assert_eq!(run.code, 0, "{}", run.describe());
    let log = ssh_log(&sandbox);
    assert!(
      log.lines().any(|line| line.contains(chosen)
        && line.contains(" exec ")
        && line.contains("REMOTE_RUN_NICE=19 ")),
      "{chosen}'s command did not run at nice 19: {log}"
    );
  }
}

#[test]
#[ignore = "integration"]
fn a_host_that_answers_without_a_listed_tool_stops_the_run_and_tries_no_next_host() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let mut env = run_env(&sandbox, TWO_HOSTS);
  env.insert("FAKE_MISSING_TOOL".to_string(), "cargo".to_string());
  let run = run_runner(&env, &project, &["echo", "remote"]);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("using build host build-a"), "{}", run.describe());
  assert!(run.stderr.contains("missing build host tool: cargo"), "{}", run.describe());
  assert!(run.stderr.contains("run setup.sh"), "{}", run.describe());
  assert!(!run.stderr.contains("build-b"), "{}", run.describe());
  let log = ssh_log(&sandbox);
  // The free-space probe reaches every listed host before the choice, and it is read-only. Only the
  // probe may reach the host after the first: no sync, preflight or command runs there.
  assert!(
    !log.lines().any(|line| line.contains("build-b") && !line.contains("remote-run-probe")),
    "a host after the first ran a command or its preflight: {log}"
  );
  assert!(
    !log.lines().any(|line| line.contains(" exec ")),
    "a command ran on a host without its toolchain: {log}"
  );
}

#[test]
#[ignore = "integration"]
fn every_listed_host_asking_for_a_login_gives_86_and_names_each_host() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let mut env = run_env(&sandbox, TWO_HOSTS);
  env.insert("FAKE_LINK".to_string(), "1".to_string());
  env.insert("FAKE_LINK_HOLD".to_string(), "120".to_string());
  env.insert("REMOTE_RUN_CONNECT_TIMEOUT".to_string(), "30".to_string());
  let run = run_runner(&env, &project, &["echo", "remote"]);
  assert_eq!(run.code, 86, "{}", run.describe());
  assert!(
    run.stderr.contains("build-a: its Tailscale SSH approval is required"),
    "{}",
    run.describe()
  );
  assert!(
    run.stderr.contains("build-b: its Tailscale SSH approval is required"),
    "{}",
    run.describe()
  );
  stop_text_is_printed(&run);
  host_auth_page_is_printed(&run);
  let log = ssh_log(&sandbox);
  assert!(
    !log.lines().any(|line| line.contains(" exec ")),
    "a command ran with no build host: {log}"
  );
}

#[test]
#[ignore = "integration"]
fn every_listed_host_failing_its_check_gives_87_and_names_each_host() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let mut env = run_env(&sandbox, TWO_HOSTS);
  env.insert("FAKE_CHECK_FAIL".to_string(), "1".to_string());
  let run = run_runner(&env, &project, &["echo", "remote"]);
  assert_eq!(run.code, 87, "{}", run.describe());
  assert!(
    run.stderr.contains("build-a: its connectivity check failed (exit 7)"),
    "{}",
    run.describe()
  );
  assert!(
    run.stderr.contains("build-b: its connectivity check failed (exit 7)"),
    "{}",
    run.describe()
  );
  stop_text_is_printed(&run);
  host_auth_page_is_not_printed(&run);
}

#[test]
#[ignore = "integration"]
fn a_login_on_one_host_and_a_failed_check_on_the_other_gives_86() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let mut env = run_env(&sandbox, TWO_HOSTS);
  env.insert("FAKE_CHECK_FAIL".to_string(), "1".to_string());
  env.insert("FAKE_CHECK_FAIL_HOST".to_string(), "build-a".to_string());
  env.insert("FAKE_LINK".to_string(), "1".to_string());
  env.insert("FAKE_LINK_HOST".to_string(), "build-b".to_string());
  env.insert("FAKE_LINK_HOLD".to_string(), "120".to_string());
  env.insert("REMOTE_RUN_CONNECT_TIMEOUT".to_string(), "30".to_string());
  let run = run_runner(&env, &project, &["echo", "remote"]);
  assert_eq!(run.code, 86, "{}", run.describe());
  assert!(
    run.stderr.contains("build-a: its connectivity check failed (exit 7)"),
    "{}",
    run.describe()
  );
  assert!(
    run.stderr.contains("build-b: its Tailscale SSH approval is required"),
    "{}",
    run.describe()
  );
  host_auth_page_is_printed(&run);
}

#[test]
#[ignore = "integration"]
fn failover_off_keeps_the_run_on_the_first_listed_host() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let mut env = run_env(&sandbox, TWO_HOSTS);
  env.insert("ENABLE_BUILD_HOST_FAILOVER".to_string(), "0".to_string());
  env.insert("FAKE_LINK".to_string(), "1".to_string());
  env.insert("FAKE_LINK_HOST".to_string(), "build-a".to_string());
  env.insert("FAKE_LINK_HOLD".to_string(), "120".to_string());
  env.insert("REMOTE_RUN_CONNECT_TIMEOUT".to_string(), "30".to_string());
  let run = run_runner(&env, &project, &["echo", "remote"]);
  assert_eq!(run.code, 86, "{}", run.describe());
  assert!(
    !ssh_log(&sandbox).contains("build-b"),
    "the pinned run reached the second host: {}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn an_unknown_failover_switch_value_is_refused_before_any_ssh_call() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let mut env = run_env(&sandbox, TWO_HOSTS);
  env.insert("ENABLE_BUILD_HOST_FAILOVER".to_string(), "maybe".to_string());
  let run = run_runner(&env, &project, &["echo", "remote"]);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.contains("ENABLE_BUILD_HOST_FAILOVER must be 1, true, 0 or false"),
    "{}",
    run.describe()
  );
  assert!(ssh_log(&sandbox).is_empty(), "the refused run reached ssh: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn the_sweep_covers_every_listed_host_and_skips_one_that_asks_for_a_login() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let mut env = run_env(&sandbox, TWO_HOSTS);
  env.insert("FAKE_LINK".to_string(), "1".to_string());
  env.insert("FAKE_LINK_HOST".to_string(), "build-a".to_string());
  env.insert("FAKE_LINK_HOLD".to_string(), "120".to_string());
  env.insert("REMOTE_RUN_CONNECT_TIMEOUT".to_string(), "30".to_string());
  let run = run_runner(&env, &project, &["--sweep"]);
  assert_eq!(run.code, 86, "{}", run.describe());
  assert!(run.stderr.contains("skipped build host build-a"), "{}", run.describe());
  assert!(
    run.stderr.contains("sweeping build host build-b"),
    "the sweep skipped build-b: {}",
    run.describe()
  );
  assert!(run.stdout.contains("sweep: removed 0 trees, kept 0 trees"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn failover_off_limits_the_sweep_to_the_first_listed_host() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let mut env = run_env(&sandbox, TWO_HOSTS);
  env.insert("ENABLE_BUILD_HOST_FAILOVER".to_string(), "0".to_string());
  let run = run_runner(&env, &project, &["--sweep"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("sweeping build host build-a"), "{}", run.describe());
  assert!(
    !run.stderr.contains("build-b"),
    "the pinned sweep reached the second host: {}",
    run.describe()
  );
  assert!(
    !ssh_log(&sandbox).contains("build-b"),
    "the pinned sweep reached the second host: {}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_passing_check_leaves_a_remote_255_unchanged() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let mut env = run_env(&sandbox, CONFIG);
  env.insert("FAKE_REMOTE_STATUS".to_string(), "255".to_string());
  let run = run_runner(&env, &project, &["echo", "remote"]);
  assert_eq!(run.code, 255, "{}", run.describe());
  let log = ssh_log(&sandbox);
  assert!(
    log.lines().any(|line| line.contains(" exec ") && line.contains("/remote-exec-")),
    "the remote command never ran this checkout's remote-exec copy: {log}"
  );
  assert!(
    log.lines().any(|line| line.contains(HOST) && line.contains("remote-run-probe")),
    "the check named no host: {log}"
  );
}

/// Runs one command through the runner from `project`. The fake ssh returns `remote_status` for the command, and
/// `copy_back_status` makes the copy-back of its changes fail with that status.
fn run_command_with_statuses(
  sandbox: &Sandbox,
  project: &Path,
  remote_status: &str,
  copy_back_status: Option<&str>,
) -> harness::Run {
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(sandbox);
  let mut env = run_env(sandbox, CONFIG);
  env.insert("FAKE_REMOTE_STATUS".to_string(), remote_status.to_string());
  if let Some(status) = copy_back_status {
    env.insert("FAKE_COPY_BACK_STATUS".to_string(), status.to_string());
  }
  run_runner(&env, project, &["echo", "remote"])
}

/// Whether the runner copied the project's changes back: an rsync whose destination is the project directory.
fn copy_back_ran(sandbox: &Sandbox, project: &Path) -> bool {
  let destination = format!(" {}/", project.display());
  ssh_log(sandbox).lines().any(|line| line.starts_with("rsync ") && line.ends_with(&destination))
}

#[test]
#[ignore = "integration"]
fn a_remote_exit_0_is_the_run_exit_code() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let run = run_command_with_statuses(&sandbox, &project, "0", None);
  assert_eq!(run.code, 0, "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_remote_exit_1_is_the_run_exit_code() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let run = run_command_with_statuses(&sandbox, &project, "1", None);
  assert_eq!(run.code, 1, "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_remote_exit_3_is_the_run_exit_code() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let run = run_command_with_statuses(&sandbox, &project, "3", None);
  assert_eq!(run.code, 3, "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_failed_copy_back_keeps_the_remote_exit_code() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let run = run_command_with_statuses(&sandbox, &project, "1", Some("23"));
  assert!(copy_back_ran(&sandbox, &project), "the copy-back never ran: {}", run.describe());
  assert_eq!(run.code, 1, "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_failed_copy_back_after_a_passing_command_fails_the_run() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let run = run_command_with_statuses(&sandbox, &project, "0", Some("23"));
  assert!(copy_back_ran(&sandbox, &project), "the copy-back never ran: {}", run.describe());
  assert_eq!(run.code, 23, "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_help_flag_prints_the_usage_and_touches_nothing() {
  for flag in ["--help", "-h"] {
    let sandbox = Sandbox::new();
    let project = project(&sandbox);
    let env = recording_env(&sandbox);
    let before = tree_state(sandbox.root());
    let run = run_runner(&env, &project, &[flag]);
    assert_eq!(run.code, 0, "{flag}: {}", run.describe());
    assert!(!run.stdout.is_empty(), "{flag} printed nothing on stdout: {}", run.describe());
    assert!(run.stderr.is_empty(), "{flag} wrote to stderr: {}", run.describe());
    assert!(cli_log(&sandbox).is_empty(), "{flag} read the config: {}", run.describe());
    assert!(ssh_log(&sandbox).is_empty(), "{flag} reached ssh: {}", run.describe());
    assert_eq!(
      tree_state(sandbox.root()),
      before,
      "{flag} changed the sandbox: {}",
      run.describe()
    );
  }
}

#[test]
#[ignore = "integration"]
fn an_unknown_option_is_refused_before_any_remote_call() {
  let refused: [&[&str]; 6] = [
    &["--bogus"],
    &["-x"],
    &["--dry-run", "extra"],
    &["--sweep", "extra"],
    &["--help", "extra"],
    &["--", "echo", "remote"],
  ];
  for arguments in refused {
    let label = arguments.join(" ");
    let sandbox = Sandbox::new();
    let project = project(&sandbox);
    let env = recording_env(&sandbox);
    let before = tree_state(sandbox.root());
    let run = run_runner(&env, &project, arguments);
    assert_eq!(run.code, 2, "{label}: {}", run.describe());
    assert!(!run.stderr.is_empty(), "{label} printed nothing on stderr: {}", run.describe());
    assert!(run.stdout.is_empty(), "{label} wrote to stdout: {}", run.describe());
    assert!(cli_log(&sandbox).is_empty(), "{label} read the config: {}", run.describe());
    assert!(ssh_log(&sandbox).is_empty(), "{label} reached ssh: {}", run.describe());
    assert_eq!(
      tree_state(sandbox.root()),
      before,
      "{label} changed the sandbox: {}",
      run.describe()
    );
  }
}

#[test]
#[ignore = "integration"]
fn a_command_keeps_its_dashed_arguments_on_the_build_host() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let env = run_env(&sandbox, CONFIG);
  let run = run_runner(&env, &project, &["echo", "--help"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  let log = ssh_log(&sandbox);
  let exec_line = log
    .lines()
    .find(|line| line.contains(" --run-tree "))
    .unwrap_or_else(|| panic!("the command never reached the build host: {log}"));
  // The remote command ends with the base64 payload: the NUL-separated tree root, relative directory, Python version,
  // then the command and its arguments.
  let payload = exec_line.rsplit('"').nth(1).expect("the remote command ends with the payload");
  let decoded =
    base64::engine::general_purpose::STANDARD.decode(payload).expect("the payload is base64");
  let text = String::from_utf8(decoded).expect("the payload is UTF-8");
  let fields: Vec<&str> = text.trim_end_matches('\0').split('\0').collect();
  assert_eq!(&fields[3..], &["echo", "--help"], "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn the_browser_variables_reach_the_build_host_and_no_other_caller_variable_does() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let mut env = run_env(&sandbox, CONFIG);
  env.insert("IMPROVE_BROWSER".to_string(), "/home/build/chrome-linux/chrome".to_string());
  env.insert("POOR_NETWORK_CHROME".to_string(), "/home/build/chrome-wrapper".to_string());
  env.insert("UNFORWARDED_CALLER_VARIABLE".to_string(), "not-for-the-build-host".to_string());
  let run = run_runner(&env, &project, &["echo", "ok"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  let log = ssh_log(&sandbox);
  assert!(
    log.contains(
      "IMPROVE_BROWSER=/home/build/chrome-linux/chrome POOR_NETWORK_CHROME=/home/build/chrome-wrapper REMOTE_RUN_REMOTE_BASE="
    ),
    "the pinned browsers did not reach the build host: {log}"
  );
  assert!(!log.contains("UNFORWARDED_CALLER_VARIABLE"), "a caller variable reached ssh: {log}");
}

/// The build-host base the fake ssh evaluates the sweep and marker commands against: the tree
/// directory and the owner-record directory the runner reads and removes.
fn install_fake_build_home(sandbox: &Sandbox) -> PathBuf {
  let base = sandbox.root().join("build-home/scripts/remote-run");
  std::fs::create_dir_all(base.join("trees")).expect("the tree directory");
  std::fs::create_dir_all(base.join("tree-owners")).expect("the owner records");
  std::fs::set_permissions(&base, fs::Permissions::from_mode(0o700))
    .expect("make the remote base private");
  base
}

fn owner_record(host: &str, root: &Path) -> String {
  format!("host={host}\nroot={}\n", root.display())
}

/// The build host tree name that the runner gives `project` on the caller host `host-a`: its basename, a dash, and the
/// first 12 hex digits of the SHA-256 of the owner record the claim writes.
fn tree_name(project: &Path) -> String {
  let root = fs::canonicalize(project).expect("canonicalize the project");
  let digest = sha256_digest(owner_record("host-a", &root).as_bytes());
  format!(
    "{}-{}",
    project.file_name().expect("the project has a name").to_string_lossy(),
    &digest[..12]
  )
}

fn set_tree_old(tree: &Path) {
  fn collect(path: &Path, paths: &mut Vec<PathBuf>) {
    paths.push(path.to_path_buf());
    if path.is_dir() {
      for entry in fs::read_dir(path).expect("read tree entry") {
        collect(&entry.expect("read tree entry").path(), paths);
      }
    }
  }

  let mut paths = Vec::new();
  collect(tree, &mut paths);
  let reversed_paths = paths.into_iter().rev();
  for path in reversed_paths {
    fs::File::open(&path)
      .expect("open tree entry to set its age")
      .set_modified(SystemTime::UNIX_EPOCH)
      .expect("set old tree entry mtime");
  }
}

/// A Git repository in `tree` with one commit of its files. Auto maintenance is off. Otherwise `git commit` starts
/// `git maintenance run --auto`, and a Git that has `maintenance.autoDetach` (default true) runs it in a detached
/// process. That process removes `.git/objects/maintenance.lock` after the commit returns, which sets the mtime of
/// `.git/objects` to the present. A removal after `set_tree_old` makes the sweep judge the tree young.
fn make_git_repo(tree: &Path) {
  for args in [
    vec!["init", "-q"],
    vec!["config", "user.name", "remote-run-test"],
    vec!["config", "user.email", "test@example.invalid"],
    vec!["config", "maintenance.auto", "false"],
  ] {
    let result = Command::new("git").current_dir(tree).args(args).output().expect("run git setup");
    assert!(
      result.status.success(),
      "git setup failed: {}",
      String::from_utf8_lossy(&result.stderr)
    );
  }
  let add =
    Command::new("git").current_dir(tree).args(["add", "-A"]).output().expect("stage tree files");
  assert!(add.status.success(), "git add failed: {}", String::from_utf8_lossy(&add.stderr));
  let commit = Command::new("git")
    .current_dir(tree)
    .args(["commit", "-q", "-m", "initial"])
    .output()
    .expect("commit tree files");
  assert!(
    commit.status.success(),
    "git commit failed: {}",
    String::from_utf8_lossy(&commit.stderr)
  );
}

fn install_sweep_tree(sandbox: &Sandbox, name: &str, record: &str) -> (PathBuf, Env) {
  let base = sandbox.root().join("scripts/remote-run");
  let tree = base.join("trees").join(name);
  fs::create_dir_all(&tree).expect("create tree for sweep test");
  fs::create_dir_all(base.join("tree-owners")).expect("create owner records for sweep test");
  fs::set_permissions(&base, fs::Permissions::from_mode(0o700))
    .expect("make sweep test base private");
  fs::write(tree.join("content.txt"), "tree contents\n").expect("write sweep test content");
  fs::write(base.join("tree-owners").join(name), record).expect("write sweep test owner record");
  (tree, remote_exec_env(sandbox))
}

fn sha256_digest(bytes: &[u8]) -> String {
  let mut child = Command::new("sha256sum")
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .spawn()
    .expect("start sha256sum");
  child.stdin.take().expect("sha256sum stdin").write_all(bytes).expect("write sha256sum input");
  let output = child.wait_with_output().expect("wait for sha256sum");
  assert!(output.status.success(), "sha256sum failed: {}", String::from_utf8_lossy(&output.stderr));
  String::from_utf8(output.stdout)
    .expect("sha256sum output is UTF-8")
    .split_whitespace()
    .next()
    .expect("sha256sum digest")
    .to_string()
}

fn tree_entry_listing_digest(tree: &Path) -> Option<String> {
  let status = Command::new("git")
    .current_dir(tree)
    .args(["status", "--porcelain", "-z", "--untracked-files=all", "--no-renames"])
    .output()
    .expect("run git status for the tree listing");
  if !status.status.success() {
    return None;
  }
  let mut entries = Vec::new();
  let records = status.stdout.split(|byte| *byte == 0).filter(|entry| !entry.is_empty());
  for entry in records {
    assert!(entry.len() >= 4 && entry[2] == b' ', "Git returned a malformed tree entry: {entry:?}");
    let code = &entry[..2];
    let path = &entry[3..];
    if code.contains(&b'D') {
      continue;
    }
    let relative = Path::new(std::ffi::OsStr::from_bytes(path));
    let file = tree.join(relative);
    let metadata = fs::symlink_metadata(&file);
    let path_b64 = base64::engine::general_purpose::STANDARD.encode(path);
    if metadata
      .as_ref()
      .map_or(true, |metadata| metadata.file_type().is_symlink() || !metadata.is_file())
    {
      entries.push(format!("U - {path_b64}"));
    } else {
      let bytes = fs::read(&file).expect("read the tree entry for its digest");
      entries.push(format!("H {} {path_b64}", sha256_digest(&bytes)));
    }
  }
  entries.push("C - ".to_string());
  Some(sha256_digest(entries.join("\n").as_bytes()))
}

fn sweep_tree(
  env: &Env,
  tree: &Path,
  root_state: &str,
  retention_days: &str,
  dry_run: bool,
) -> harness::Run {
  let listing_digest = if root_state == "gone" {
    tree_entry_listing_digest(tree).unwrap_or_else(|| "-".to_string())
  } else {
    "-".to_string()
  };
  let mut command = Command::new("perl");
  command
    .arg(remote_exec_pl())
    .arg("--sweep-tree")
    .arg("host-a")
    .arg(tree)
    .arg(root_state)
    .arg(retention_days)
    .arg(if dry_run { "1" } else { "0" })
    .arg(listing_digest);
  command.env_clear();
  command.envs(env);
  harness::run(&mut command)
}

fn check_tree_before_sync(env: &Env, tree: &Path, encoded_root: &str) -> harness::Run {
  let mut command = Command::new("perl");
  command.arg(remote_exec_pl()).arg("--check-tree").arg("host-a").arg(tree).arg(encoded_root);
  command.env_clear();
  command.envs(env);
  harness::run(&mut command)
}

/// Holds the activity lock of `tree`, as a running sync or run does, until the returned file is dropped.
fn hold_tree_activity_lock(tree: &Path) -> fs::File {
  let name = tree.file_name().expect("the tree has a name").to_string_lossy().into_owned();
  let lock_dir = tree.parent().unwrap().parent().unwrap().join("tree-locks");
  fs::create_dir_all(&lock_dir).expect("create tree lock directory");
  let lock = fs::OpenOptions::new()
    .read(true)
    .write(true)
    .create(true)
    .truncate(false)
    .open(lock_dir.join(format!("{name}.lock")))
    .expect("open tree activity lock");
  // SAFETY: `lock` is open in this function, so its descriptor is valid; `flock` reads no memory.
  assert_eq!(
    unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
    0,
    "lock tree activity"
  );
  lock
}

/// Writes a tree's last-use record, the epoch second the runner last synced or ran in it.
fn write_last_use(sandbox: &Sandbox, name: &str, epoch: u64) {
  let dir = sandbox.root().join("scripts/remote-run/tree-last-use");
  fs::create_dir_all(&dir).expect("create the last-use directory");
  fs::write(dir.join(name), format!("{epoch}\n")).expect("write the last-use record");
}

fn now_epoch() -> u64 {
  SystemTime::now()
    .duration_since(SystemTime::UNIX_EPOCH)
    .expect("the clock is after 1970")
    .as_secs()
}

/// The fake build home, with the hourly switch at 0: a command's call sweeps before it runs, as these tests expect.
fn fake_build_home_env(sandbox: &Sandbox) -> Env {
  let mut env = run_env(sandbox, CONFIG);
  env
    .insert("FAKE_BUILD_HOME".to_string(), sandbox.root().join("build-home").display().to_string());
  env.insert("ENABLE_HOURLY_TREE_SWEEP".to_string(), "0".to_string());
  env
}

/// The runner's run from `project`, with the fake ssh evaluating its state commands against the stand-in
/// build home.
fn run_with_fake_build_home(sandbox: &Sandbox, project: &Path) -> harness::Run {
  let env = fake_build_home_env(sandbox);
  run_runner(&env, project, &["echo", "remote"])
}

/// A build host holds a tree named like the sync root, and its owner record names a local directory that no longer
/// exists. The run sweeps that tree, then syncs.
#[test]
#[ignore = "integration"]
fn a_same_name_tree_whose_recorded_directory_is_gone_is_removed_and_the_run_succeeds() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let name = tree_name(&project);
  let stale_tree = base.join("trees").join(&name);
  std::fs::create_dir_all(&stale_tree).expect("the stale tree");
  std::fs::write(stale_tree.join("leftover.txt"), "stale\n").expect("the stale tree file");
  make_git_repo(&stale_tree);
  let gone_owner = sandbox.root().join("gone-owner/src");
  std::fs::write(base.join("tree-owners").join(&name), owner_record("host-a", &gone_owner))
    .expect("the stale owner record");

  let run = run_with_fake_build_home(&sandbox, &project);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.contains(&format!(
      "sweep: removed build host tree {name} because its recorded local directory is gone"
    )),
    "{}",
    run.describe()
  );
  assert!(
    !stale_tree.join("leftover.txt").exists(),
    "the stale tree survived the sweep: {}",
    run.describe()
  );
  let record =
    fs::read_to_string(base.join("tree-owners").join(&name)).expect("the new owner record");
  assert_eq!(record, owner_record("host-a", &project), "the run did not record the current owner");
}

/// A caller on host A cannot infer that a host B path is gone by checking the same string locally.
#[test]
#[ignore = "integration"]
fn a_sweep_keeps_a_tree_owned_by_another_caller_host() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let remote_tree = base.join("trees/host-b-tree");
  std::fs::create_dir_all(&remote_tree).expect("the host B tree");
  let host_b_root = sandbox.root().join("host-b/missing-root");
  let host_b_record = owner_record("host-b", &host_b_root);
  std::fs::write(base.join("tree-owners/host-b-tree"), &host_b_record)
    .expect("the host B owner record");

  let run = run_with_fake_build_home(&sandbox, &project);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(remote_tree.exists(), "the host B tree was swept: {}", run.describe());
  assert_eq!(
    fs::read_to_string(base.join("tree-owners/host-b-tree")).expect("the host B owner record"),
    host_b_record
  );
  assert!(run.stderr.contains("owned by caller host host-b"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn an_aged_legacy_owner_record_uses_the_age_selection() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let remote_tree = base.join("trees/legacy-tree");
  std::fs::create_dir_all(&remote_tree).expect("the legacy tree");
  let legacy_record = sandbox.dir("legacy-root");
  std::fs::write(base.join("tree-owners/legacy-tree"), format!("{}\n", legacy_record.display()))
    .expect("the legacy owner record");
  set_tree_old(&remote_tree);
  let mut env = fake_build_home_env(&sandbox);
  env.insert("REMOTE_RUN_TREE_RETENTION_DAYS".to_string(), "1".to_string());

  let run = run_runner(&env, &project, &["echo", "remote"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.contains(
      "sweep: removed build host tree legacy-tree because it was last used more than 1 days ago"
    ),
    "{}",
    run.describe()
  );
  assert!(!remote_tree.exists(), "the aged legacy tree survived the sweep: {}", run.describe());
  assert!(
    !base.join("tree-owners/legacy-tree").exists(),
    "the legacy owner record survived the sweep: {}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn the_runner_dry_run_reports_aged_trees_without_deleting_them() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let remote_tree = base.join("trees/dry-run-legacy");
  fs::create_dir_all(&remote_tree).expect("create legacy dry-run tree");
  fs::write(remote_tree.join("old.txt"), "old\n").expect("write old tree content");
  set_tree_old(&remote_tree);
  let local_root = sandbox.dir("legacy-root");
  let legacy_record = format!("{}\n", local_root.display());
  fs::write(base.join("tree-owners/dry-run-legacy"), &legacy_record)
    .expect("write legacy owner record");
  let mut env = fake_build_home_env(&sandbox);
  env.insert("REMOTE_RUN_TREE_RETENTION_DAYS".to_string(), "1".to_string());

  let run = run_runner(&env, &project, &["--dry-run"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stdout.contains("dry-run: selected build host tree dry-run-legacy"),
    "{}",
    run.describe()
  );
  assert!(
    run.stdout.contains("allocated bytes"),
    "the selection omitted allocated size: {}",
    run.describe()
  );
  assert!(run.stdout.contains("dry-run: selected 1 trees,"), "{}", run.describe());
  assert!(remote_tree.exists(), "the runner dry run removed the tree: {}", run.describe());
  assert_eq!(fs::read_to_string(base.join("tree-owners/dry-run-legacy")).unwrap(), legacy_record);
  assert!(
    !ssh_log(&sandbox)
      .lines()
      .any(|line| line.starts_with("rsync ") && line.contains("trees/dry-run-legacy/")),
    "the dry run uploaded to a tree: {}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn the_runner_reports_and_keeps_a_dirty_old_tree() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let remote_tree = base.join("trees/dirty-old");
  fs::create_dir_all(&remote_tree).expect("create old dirty tree");
  fs::write(remote_tree.join("content.txt"), "initial\n").expect("write Git content");
  make_git_repo(&remote_tree);
  fs::write(remote_tree.join("content.txt"), "uncommitted\n").expect("make remote tree dirty");
  set_tree_old(&remote_tree);
  let local_root = sandbox.dir("dirty-owner");
  fs::write(base.join("tree-owners/dirty-old"), owner_record("host-a", &local_root))
    .expect("write dirty tree owner record");
  let mut env = fake_build_home_env(&sandbox);
  env.insert("REMOTE_RUN_TREE_RETENTION_DAYS".to_string(), "1".to_string());

  let run = run_runner(&env, &project, &["echo", "remote"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.contains("sweep: kept build host tree dirty-old because it has uncommitted changes"),
    "{}",
    run.describe()
  );
  assert!(remote_tree.exists(), "the dirty tree was removed: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn an_old_clean_tree_is_removed_and_a_recent_tree_is_kept() {
  let sandbox = Sandbox::new();
  let root = sandbox.dir("owner-root");
  let old_record = owner_record("host-a", &root);
  let (old_tree, env) = install_sweep_tree(&sandbox, "old-tree", &old_record);
  set_tree_old(&old_tree);
  let old_run = sweep_tree(&env, &old_tree, "live", "1", false);
  assert_eq!(old_run.code, 0, "{}", old_run.describe());
  assert!(old_run.stdout.starts_with("removed-age:"), "{}", old_run.describe());
  assert!(!old_tree.exists(), "the old clean tree survived: {}", old_run.describe());
  assert!(!old_tree.parent().unwrap().parent().unwrap().join("tree-owners/old-tree").exists());

  let (recent_tree, recent_env) = install_sweep_tree(&sandbox, "recent-tree", &old_record);
  let recent_run = sweep_tree(&recent_env, &recent_tree, "live", "1", false);
  assert_eq!(recent_run.code, 0, "{}", recent_run.describe());
  assert_eq!(recent_run.stdout.trim(), "kept-young", "{}", recent_run.describe());
  assert!(recent_tree.exists(), "the recent tree was removed: {}", recent_run.describe());
}

#[test]
#[ignore = "integration"]
fn a_dirty_old_tree_is_reported_and_kept() {
  let sandbox = Sandbox::new();
  let root = sandbox.dir("owner-root");
  let (tree, env) = install_sweep_tree(&sandbox, "dirty-tree", &owner_record("host-a", &root));
  make_git_repo(&tree);
  fs::write(tree.join("content.txt"), "uncommitted change\n").expect("make the tree dirty");
  set_tree_old(&tree);

  let run = sweep_tree(&env, &tree, "live", "1", false);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(run.stdout.trim(), "kept-dirty", "{}", run.describe());
  assert!(tree.exists(), "the dirty tree was removed: {}", run.describe());
  assert!(tree.parent().unwrap().parent().unwrap().join("tree-owners/dirty-tree").exists());
}

/// A `charliebot` stand-in for the closure tests: `closed-task-roots` prints the file named by `FAKE_CLOSED_ROOTS`, and
/// every other subcommand runs the built CLI.
fn install_cli_with_closed_roots(sandbox: &Sandbox) {
  let cli = harness::built_binary("charliebot");
  sandbox.stub(
    "charliebot",
    &format!(
      "if [[ \"${{1:-}}\" == closed-task-roots ]]; then\n  cat -- \"${{FAKE_CLOSED_ROOTS:?}}\"\n  exit\nfi\nexec \"{}\" \"$@\"\n",
      cli.display()
    ),
  );
}

/// Writes the closed task roots that the stub CLI prints, one per line.
fn write_closed_roots(sandbox: &Sandbox, roots: &[&Path]) -> PathBuf {
  let path = sandbox.root().join("closed-roots.txt");
  let text: String = roots.iter().map(|root| format!("{}\n", root.display())).collect();
  fs::write(&path, text).expect("write the closed roots");
  path
}

/// The environment of a closure test: the fake build home, with the stub CLI reading `closed_roots`.
fn closed_roots_env(sandbox: &Sandbox, closed_roots: &Path) -> Env {
  let mut env = fake_build_home_env(sandbox);
  env.insert("FAKE_CLOSED_ROOTS".to_string(), closed_roots.display().to_string());
  env
}

/// A build-host tree `name` whose current owner record names `root`, with a last-use record of `last_use`.
fn install_build_tree(base: &Path, name: &str, root: &Path, last_use: u64) -> PathBuf {
  let tree = base.join("trees").join(name);
  fs::create_dir_all(&tree).expect("the tree");
  fs::write(tree.join("leftover.txt"), "stale\n").expect("the tree file");
  fs::write(base.join("tree-owners").join(name), owner_record("host-a", root))
    .expect("the owner record");
  fs::create_dir_all(base.join("tree-last-use")).expect("the last-use directory");
  fs::write(base.join("tree-last-use").join(name), format!("{last_use}\n"))
    .expect("the last-use record");
  tree
}

#[test]
#[ignore = "integration"]
fn a_closed_task_tree_is_removed_at_the_next_sweep_even_when_it_is_young() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli_with_closed_roots(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let closed_root = sandbox.dir("closed-worktree");
  let tree = install_build_tree(&base, "closed-task", &closed_root, now_epoch());
  make_git_repo(&tree);
  let closed_roots = write_closed_roots(&sandbox, &[&closed_root]);

  let run = run_runner(&closed_roots_env(&sandbox, &closed_roots), &project, &["--sweep"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(run.stdout, "sweep: removed 1 trees, kept 0 trees\n", "{}", run.describe());
  assert!(
    run.stderr.contains("sweep: removed build host tree closed-task because its task is closed"),
    "{}",
    run.describe()
  );
  assert!(
    !tree.join("leftover.txt").exists(),
    "the closed task's tree survived: {}",
    run.describe()
  );
  let log = ssh_log(&sandbox);
  assert!(
    !log.contains("--claim-tree") && !log.contains("--run-tree"),
    "--sweep synced or ran a command: {log}"
  );
}

/// `ENABLE_HOURLY_TREE_SWEEP` unset leaves a command's call without a sweep: the closed task's tree waits for the
/// hourly sweep.
#[test]
#[ignore = "integration"]
fn an_unset_hourly_switch_leaves_the_command_call_without_a_sweep() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli_with_closed_roots(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let closed_root = sandbox.dir("closed-worktree");
  let tree = install_build_tree(&base, "closed-task", &closed_root, now_epoch());
  make_git_repo(&tree);
  let closed_roots = write_closed_roots(&sandbox, &[&closed_root]);
  let mut env = closed_roots_env(&sandbox, &closed_roots);
  env.remove("ENABLE_HOURLY_TREE_SWEEP");

  let run = run_runner(&env, &project, &["echo", "remote"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(!run.stderr.contains("sweep:"), "the call swept: {}", run.describe());
  assert!(!ssh_log(&sandbox).contains("--sweep-tree"), "the call made a sweep call");
  assert!(
    tree.join("leftover.txt").exists(),
    "the call removed the closed task's tree: {}",
    run.describe()
  );
}

/// A switch value other than 1, true, 0 or false stops every run with exit 2, before any config read or ssh call.
#[test]
#[ignore = "integration"]
fn an_unknown_hourly_switch_value_is_refused_before_any_remote_call() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let mut env = recording_env(&sandbox);
  env.insert("ENABLE_HOURLY_TREE_SWEEP".to_string(), "2".to_string());

  let run = run_runner(&env, &project, &["echo", "remote"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.contains("ENABLE_HOURLY_TREE_SWEEP must be 1, true, 0 or false: 2"),
    "{}",
    run.describe()
  );
  assert!(cli_log(&sandbox).is_empty(), "the run read the config: {}", run.describe());
  assert!(ssh_log(&sandbox).is_empty(), "the run reached ssh: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn an_open_task_tree_is_kept_by_the_sweep() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli_with_closed_roots(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let open_root = sandbox.dir("open-worktree");
  let tree = install_build_tree(&base, "open-task", &open_root, now_epoch());
  make_git_repo(&tree);
  let closed_roots = write_closed_roots(&sandbox, &[]);

  let run = run_runner(&closed_roots_env(&sandbox, &closed_roots), &project, &["--sweep"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(!run.stderr.contains("removed build host tree open-task"), "{}", run.describe());
  assert!(
    tree.join("leftover.txt").exists(),
    "the open task's tree was removed: {}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_closed_task_tree_with_a_file_that_exists_nowhere_else_is_kept_and_logged() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli_with_closed_roots(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let closed_root = sandbox.dir("closed-worktree");
  let tree = install_build_tree(&base, "closed-task", &closed_root, now_epoch());
  make_git_repo(&tree);
  fs::write(tree.join("only-here.txt"), "build output\n").expect("the untracked file");
  let closed_roots = write_closed_roots(&sandbox, &[&closed_root]);

  let run = run_runner(&closed_roots_env(&sandbox, &closed_roots), &project, &["--sweep"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.contains("sweep: kept build host tree closed-task because its task is closed")
      && run.stderr.contains("exist nowhere else: only-here.txt"),
    "{}",
    run.describe()
  );
  assert!(
    tree.join("only-here.txt").exists(),
    "the untracked file was removed: {}",
    run.describe()
  );
  assert!(
    tree.join("leftover.txt").exists(),
    "the closed task's tree was removed: {}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_gone_root_tree_with_a_file_that_exists_nowhere_else_is_kept_and_logged() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli_with_closed_roots(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let gone_root = sandbox.root().join("gone-worktree");
  let tree = install_build_tree(&base, "gone-task", &gone_root, now_epoch());
  make_git_repo(&tree);
  fs::write(tree.join("only-here.txt"), "build output\n").expect("the unique remote file");
  let closed_roots = write_closed_roots(&sandbox, &[]);

  let run = run_runner(&closed_roots_env(&sandbox, &closed_roots), &project, &["--sweep"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.contains("its recorded local directory is gone")
      && run.stderr.contains("exist nowhere else: only-here.txt"),
    "{}",
    run.describe()
  );
  assert!(
    tree.join("only-here.txt").exists(),
    "the unique remote file was removed: {}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_missing_closed_task_tree_drops_its_owner_record() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli_with_closed_roots(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let closed_root = sandbox.dir("closed-worktree");
  fs::write(base.join("tree-owners/missing-tree"), owner_record("host-a", &closed_root))
    .expect("the stale owner record");
  let closed_roots = write_closed_roots(&sandbox, &[&closed_root]);

  let run = run_runner(&closed_roots_env(&sandbox, &closed_roots), &project, &["--sweep"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    !base.join("tree-owners/missing-tree").exists(),
    "the stale owner record survived: {}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_closed_task_untracked_file_with_an_identical_local_copy_lets_the_tree_go() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli_with_closed_roots(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let closed_root = sandbox.dir("closed-worktree");
  fs::write(closed_root.join("shared.txt"), "same output\n").expect("the local copy");
  let tree = install_build_tree(&base, "closed-task", &closed_root, now_epoch());
  make_git_repo(&tree);
  fs::write(tree.join("shared.txt"), "same output\n").expect("the untracked copy");
  let closed_roots = write_closed_roots(&sandbox, &[&closed_root]);

  let run = run_runner(&closed_roots_env(&sandbox, &closed_roots), &project, &["echo", "remote"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    !tree.join("leftover.txt").exists(),
    "the closed task's tree survived: {}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_closed_task_untracked_file_that_differs_from_the_local_copy_keeps_the_tree() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli_with_closed_roots(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let closed_root = sandbox.dir("closed-worktree");
  fs::write(closed_root.join("shared.txt"), "local version\n").expect("the local copy");
  let tree = install_build_tree(&base, "closed-task", &closed_root, now_epoch());
  make_git_repo(&tree);
  fs::write(tree.join("shared.txt"), "build output\n").expect("the differing untracked file");
  let closed_roots = write_closed_roots(&sandbox, &[&closed_root]);

  let run = run_runner(&closed_roots_env(&sandbox, &closed_roots), &project, &["echo", "remote"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("exist nowhere else: shared.txt"), "{}", run.describe());
  assert!(tree.join("shared.txt").exists(), "the differing file was removed: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_failed_read_of_the_closed_roots_stops_the_run_before_any_removal() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli_with_closed_roots(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let closed_root = sandbox.dir("closed-worktree");
  let tree = install_build_tree(&base, "closed-task", &closed_root, now_epoch());
  make_git_repo(&tree);
  let missing_roots = sandbox.root().join("no-closed-roots.txt");

  let run = run_runner(&closed_roots_env(&sandbox, &missing_roots), &project, &["echo", "remote"]);

  assert_ne!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("cannot read the closed task roots"), "{}", run.describe());
  assert!(!ssh_log(&sandbox).contains("--sweep-tree"), "the sweep ran: {}", ssh_log(&sandbox));
  assert!(tree.join("leftover.txt").exists(), "the tree was removed: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_dry_run_reports_a_closed_task_tree_without_deleting_it() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli_with_closed_roots(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let closed_root = sandbox.dir("closed-worktree");
  let tree = install_build_tree(&base, "closed-task", &closed_root, now_epoch());
  make_git_repo(&tree);
  let closed_roots = write_closed_roots(&sandbox, &[&closed_root]);

  let run = run_runner(&closed_roots_env(&sandbox, &closed_roots), &project, &["--dry-run"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stdout.contains("dry-run: selected build host tree closed-task because its task is closed"),
    "{}",
    run.describe()
  );
  assert!(tree.join("leftover.txt").exists(), "the dry run deleted the tree: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_closed_task_tree_changed_after_its_safety_check_is_kept() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli_with_closed_roots(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let closed_root = sandbox.dir("closed-worktree");
  let tree = install_build_tree(&base, "closed-task", &closed_root, now_epoch());
  make_git_repo(&tree);
  let closed_roots = write_closed_roots(&sandbox, &[&closed_root]);
  let mut env = closed_roots_env(&sandbox, &closed_roots);
  env.insert("FAKE_CHANGE_TREE".to_string(), tree.display().to_string());

  let run = run_runner(&env, &project, &["echo", "remote"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("changed after the safety check"), "{}", run.describe());
  assert!(tree.join("raced.txt").exists(), "the changed tree was removed: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_dry_run_reports_an_old_tree_without_deleting_it_or_its_record() {
  let sandbox = Sandbox::new();
  let root = sandbox.dir("owner-root");
  let (tree, env) = install_sweep_tree(&sandbox, "dry-tree", &owner_record("host-a", &root));
  set_tree_old(&tree);

  let run = sweep_tree(&env, &tree, "live", "1", true);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.starts_with("would-remove-age:"), "{}", run.describe());
  assert!(tree.exists(), "the dry run removed the tree: {}", run.describe());
  assert!(tree.parent().unwrap().parent().unwrap().join("tree-owners/dry-tree").exists());
}

#[test]
#[ignore = "integration"]
fn a_held_tree_activity_lock_keeps_an_old_tree() {
  let sandbox = Sandbox::new();
  let root = sandbox.dir("owner-root");
  let (tree, env) = install_sweep_tree(&sandbox, "locked-tree", &owner_record("host-a", &root));
  set_tree_old(&tree);
  let lock = hold_tree_activity_lock(&tree);

  let run = sweep_tree(&env, &tree, "live", "1", false);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(run.stdout.trim(), "kept-locked", "{}", run.describe());
  assert!(tree.exists(), "the tree with a held activity lock was removed: {}", run.describe());
  // SAFETY: `lock` is the file that `hold_tree_activity_lock` returned, still open here; `flock` reads no memory.
  assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN) }, 0, "unlock tree activity");
}

#[test]
#[ignore = "integration"]
fn a_pre_sync_check_keeps_a_tree_with_a_held_activity_lock() {
  let sandbox = Sandbox::new();
  let (tree, env) =
    install_sweep_tree(&sandbox, "sync-locked", &owner_record("host-a", Path::new("/")));
  let _lock = hold_tree_activity_lock(&tree);

  let run = check_tree_before_sync(&env, &tree, "Lw==");

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(run.stdout.trim(), "kept-locked", "{}", run.describe());
  assert!(tree.exists(), "the pre-sync check removed the tree: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pre_sync_check_keeps_a_tree_used_by_a_live_process() {
  let sandbox = Sandbox::new();
  let (tree, env) =
    install_sweep_tree(&sandbox, "sync-busy", &owner_record("host-a", Path::new("/")));
  let mut process =
    Command::new("sleep").arg("30").current_dir(&tree).spawn().expect("start tree process");
  let pid = process.id();

  let run = check_tree_before_sync(&env, &tree, "Lw==");
  let remains_alive = process.try_wait().expect("check the tree process").is_none();
  process.kill().expect("stop the test process");
  process.wait().expect("wait for the test process");

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(run.stdout.trim(), format!("kept-in-use:{pid}:cwd"), "{}", run.describe());
  assert!(remains_alive, "the pre-sync check stopped the process: {}", run.describe());
  assert!(tree.exists(), "the pre-sync check removed the tree: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn an_open_file_descriptor_keeps_an_old_tree() {
  let sandbox = Sandbox::new();
  let root = sandbox.dir("owner-root");
  let (tree, env) = install_sweep_tree(&sandbox, "fd-tree", &owner_record("host-a", &root));
  set_tree_old(&tree);
  let file = fs::File::open(tree.join("content.txt")).expect("open a tree file");

  let run = sweep_tree(&env, &tree, "live", "1", false);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains(":fd/"), "{}", run.describe());
  assert!(tree.exists(), "the tree with an open fd was removed: {}", run.describe());
  drop(file);
}

#[test]
#[ignore = "integration"]
fn a_process_working_directory_keeps_an_old_tree() {
  let sandbox = Sandbox::new();
  let root = sandbox.dir("owner-root");
  let (tree, env) = install_sweep_tree(&sandbox, "cwd-tree", &owner_record("host-a", &root));
  set_tree_old(&tree);
  let mut process =
    Command::new("sleep").arg("30").current_dir(&tree).spawn().expect("start tree process");
  let pid = process.id();

  let run = sweep_tree(&env, &tree, "live", "1", false);
  let remains_alive = process.try_wait().expect("check the tree process").is_none();
  process.kill().expect("stop the tree process after the sweep");
  process.wait().expect("wait for the tree process");

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains(&format!("kept-in-use:{pid}:cwd")), "{}", run.describe());
  assert!(remains_alive, "the sweep stopped the process: {}", run.describe());
  assert!(tree.exists(), "the tree with a live cwd was removed: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_process_executable_inside_an_old_tree_keeps_it() {
  let sandbox = Sandbox::new();
  let root = sandbox.dir("owner-root");
  let (tree, env) = install_sweep_tree(&sandbox, "exe-tree", &owner_record("host-a", &root));
  let executable = tree.join("sleeper");
  charliebot_shell_harness::copy_file(std::path::Path::new("/bin/sleep"), &executable);
  set_tree_old(&tree);
  let mut process = Command::new("/bin/bash")
    .arg("-c")
    .arg("exec -a sleeper \"$1\" 30")
    .arg("bash")
    .arg(&executable)
    .arg0("sleeper")
    .current_dir(sandbox.root())
    .spawn()
    .expect("start process from the tree executable");
  let pid = process.id();
  let deadline = Instant::now() + Duration::from_secs(5);
  while fs::read_link(format!("/proc/{pid}/exe")).ok().as_deref() != Some(executable.as_path()) {
    assert!(Instant::now() < deadline, "the process did not start from {}", executable.display());
    thread::sleep(Duration::from_millis(5));
  }

  let run = sweep_tree(&env, &tree, "live", "1", false);
  let remains_alive = process.try_wait().expect("check the tree process").is_none();
  process.kill().expect("stop the tree process after the sweep");
  process.wait().expect("wait for the tree process");

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains(&format!("kept-in-use:{pid}:exe")), "{}", run.describe());
  assert!(remains_alive, "the sweep stopped the process: {}", run.describe());
  assert!(tree.exists(), "the tree with a live executable was removed: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_process_command_line_naming_an_old_tree_keeps_it() {
  let sandbox = Sandbox::new();
  let root = sandbox.dir("owner-root");
  let (tree, env) = install_sweep_tree(&sandbox, "cmdline-tree", &owner_record("host-a", &root));
  set_tree_old(&tree);
  let mut process = Command::new("perl")
    .arg("-e")
    .arg("sleep 30")
    .arg(&tree)
    .current_dir(sandbox.root())
    .spawn()
    .expect("start a process whose command line names the tree");
  let pid = process.id();

  let run = sweep_tree(&env, &tree, "live", "1", false);
  let remains_alive = process.try_wait().expect("check the tree process").is_none();
  process.kill().expect("stop the tree process after the sweep");
  process.wait().expect("wait for the tree process");

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains(&format!("kept-in-use:{pid}:cmdline")), "{}", run.describe());
  assert!(remains_alive, "the sweep stopped the process: {}", run.describe());
  assert!(tree.exists(), "the tree named by a live command line was removed: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_running_remote_driver_holds_its_tree_lock_and_names_its_tree() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let env = remote_exec_env(&sandbox);
  let tree = sandbox.root().join("scripts/remote-run/trees/proj");
  let owner_root = sandbox.dir("owner-root");
  fs::create_dir_all(sandbox.root().join("scripts/remote-run/tree-owners"))
    .expect("the owner-record directory");
  fs::write(
    sandbox.root().join("scripts/remote-run/tree-owners/proj"),
    owner_record("host-a", &owner_root),
  )
  .expect("write the driver owner record");
  fs::write(tree.join("content.txt"), "tree\n").expect("write tree content");
  set_tree_old(&tree);
  let pid_file = sandbox.root().join("driver-child.pid");
  let command = format!("sleep 30 & echo $! > '{}'; wait", pid_file.display());
  let encoded = payload(".", "", &["sh", "-c", &command]);
  let mut driver = spawn_remote_exec(&env, &encoded);
  let child_pid = wait_for_pid_file(&pid_file);
  let driver_cmdline =
    fs::read(format!("/proc/{}/cmdline", driver.id())).expect("read driver command line");
  assert!(
    driver_cmdline
      .windows(tree.as_os_str().as_encoded_bytes().len())
      .any(|part| part == tree.as_os_str().as_encoded_bytes())
  );

  let run = sweep_tree(&env, &tree, "live", "1", false);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(run.stdout.trim(), "kept-locked", "{}", run.describe());
  assert!(tree.exists(), "the active driver's tree was removed: {}", run.describe());
  signal::kill(Pid::from_raw(driver.id() as i32), Signal::SIGTERM).expect("stop remote driver");
  let status = driver.wait().expect("wait for remote driver");
  assert_eq!(status.code(), Some(143));
  assert!(!Path::new(&format!("/proc/{child_pid}")).exists(), "the driver's child survived");
}

/// A gone-root sweep keeps a tree whose driver is running: the driver holds the tree's activity lock, and the sweep
/// neither stops the driver nor its child nor removes the tree.
#[test]
#[ignore = "integration"]
fn a_gone_root_sweep_keeps_a_running_driver_and_its_tree() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let env = remote_exec_env(&sandbox);
  let tree = sandbox.root().join("scripts/remote-run/trees/proj");
  let gone_root = sandbox.root().join("gone-owner-root");
  fs::create_dir_all(sandbox.root().join("scripts/remote-run/tree-owners"))
    .expect("the owner-record directory");
  fs::write(
    sandbox.root().join("scripts/remote-run/tree-owners/proj"),
    owner_record("host-a", &gone_root),
  )
  .expect("write the driver owner record");
  fs::write(tree.join("content.txt"), "tree\n").expect("write tree content");
  let pid_file = sandbox.root().join("driver-child.pid");
  let command = format!("sleep 30 & echo $! > '{}'; wait", pid_file.display());
  let encoded = payload(".", "", &["sh", "-c", &command]);
  let mut driver = spawn_remote_exec(&env, &encoded);
  let child_pid = wait_for_pid_file(&pid_file);

  let run = sweep_tree(&env, &tree, "gone", "1", false);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(run.stdout.trim(), "kept-locked", "{}", run.describe());
  assert!(
    tree.exists(),
    "the gone-root tree with a running driver was removed: {}",
    run.describe()
  );
  assert!(driver.try_wait().expect("check the driver").is_none(), "the sweep stopped the driver");
  assert!(
    Path::new(&format!("/proc/{child_pid}")).exists(),
    "the sweep stopped the driver's child"
  );
  signal::kill(Pid::from_raw(driver.id() as i32), Signal::SIGTERM).expect("stop remote driver");
  driver.wait().expect("wait for remote driver");
}

/// A gone root removes nothing while the tree's activity lock is held. The process running in the tree keeps running.
#[test]
#[ignore = "integration"]
fn a_gone_root_tree_with_a_held_lock_keeps_the_tree_and_its_process() {
  let sandbox = Sandbox::new();
  let gone_root = sandbox.root().join("gone-owner");
  let (tree, env) =
    install_sweep_tree(&sandbox, "gone-locked", &owner_record("host-a", &gone_root));
  let _lock = hold_tree_activity_lock(&tree);
  let mut process = Command::new("sleep")
    .arg("30")
    .current_dir(&tree)
    .spawn()
    .expect("start the process in the tree");

  let run = sweep_tree(&env, &tree, "gone", "3", false);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(run.stdout.trim(), "kept-locked", "{}", run.describe());
  assert!(tree.exists(), "the gone-root tree with a held lock was removed: {}", run.describe());
  assert!(
    process.try_wait().expect("check the process").is_none(),
    "the sweep stopped the process: {}",
    run.describe()
  );
  process.kill().expect("stop the test process");
  process.wait().expect("wait for the test process");
}

/// A gone root removes nothing while a process runs in the tree. The sweep names the process and neither stops it nor
/// removes the tree.
#[test]
#[ignore = "integration"]
fn a_gone_root_tree_with_a_live_process_is_kept_and_the_process_survives() {
  let sandbox = Sandbox::new();
  let gone_root = sandbox.root().join("gone-owner");
  let (tree, env) = install_sweep_tree(&sandbox, "gone-busy", &owner_record("host-a", &gone_root));
  let mut process = Command::new("sleep")
    .arg("30")
    .current_dir(&tree)
    .spawn()
    .expect("start the process in the tree");
  let pid = process.id();

  let run = sweep_tree(&env, &tree, "gone", "3", false);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(run.stdout.trim(), format!("kept-in-use:{pid}:cwd"), "{}", run.describe());
  assert!(tree.exists(), "the gone-root tree with a live process was removed: {}", run.describe());
  assert!(
    process.try_wait().expect("check the process").is_none(),
    "the sweep stopped the process: {}",
    run.describe()
  );
  process.kill().expect("stop the test process");
  process.wait().expect("wait for the test process");
}

/// A path-only legacy record proves no owner, so its gone root never removes the tree: the tree follows the age rule.
#[test]
#[ignore = "integration"]
fn a_legacy_record_whose_root_is_gone_takes_only_the_age_rule() {
  let sandbox = Sandbox::new();
  let legacy = format!("{}\n", sandbox.root().join("gone-legacy-root").display());
  let (tree, env) = install_sweep_tree(&sandbox, "legacy-gone", &legacy);

  let young = sweep_tree(&env, &tree, "gone", "3", false);

  assert_eq!(young.code, 0, "{}", young.describe());
  assert_eq!(young.stdout.trim(), "kept-young", "{}", young.describe());
  assert!(tree.exists(), "the legacy tree with a gone root was removed: {}", young.describe());

  write_last_use(&sandbox, "legacy-gone", 0);
  let aged = sweep_tree(&env, &tree, "gone", "3", false);

  assert_eq!(aged.code, 0, "{}", aged.describe());
  assert!(aged.stdout.starts_with("removed-age:"), "{}", aged.describe());
  assert!(!tree.exists(), "the aged legacy tree survived: {}", aged.describe());
}

/// A tree without an owner record has no record to drop, and the age rule selects it like any other.
#[test]
#[ignore = "integration"]
fn a_tree_without_an_owner_record_is_removed_by_the_age_rule() {
  let sandbox = Sandbox::new();
  let (tree, env) =
    install_sweep_tree(&sandbox, "recordless", &owner_record("host-a", &sandbox.dir("owner-root")));
  fs::remove_file(sandbox.root().join("scripts/remote-run/tree-owners/recordless"))
    .expect("remove the owner record");
  set_tree_old(&tree);

  let dry = sweep_tree(&env, &tree, "live", "1", true);

  assert_eq!(dry.code, 0, "{}", dry.describe());
  assert!(dry.stdout.starts_with("would-remove-age:"), "{}", dry.describe());
  assert!(tree.exists(), "the dry run removed the tree: {}", dry.describe());

  let run = sweep_tree(&env, &tree, "live", "1", false);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.starts_with("removed-age:"), "{}", run.describe());
  assert!(!tree.exists(), "the aged tree without a record survived: {}", run.describe());
}

/// The last-use record sets a tree's age, whatever its content's modification time says.
#[test]
#[ignore = "integration"]
fn a_last_use_record_sets_the_age_instead_of_the_content_mtime() {
  let sandbox = Sandbox::new();
  let record = owner_record("host-a", &sandbox.dir("owner-root"));
  let (used_recently, env) = install_sweep_tree(&sandbox, "used-recently", &record);
  set_tree_old(&used_recently);
  write_last_use(&sandbox, "used-recently", now_epoch());
  let (used_long_ago, _) = install_sweep_tree(&sandbox, "used-long-ago", &record);
  write_last_use(&sandbox, "used-long-ago", 0);

  let young = sweep_tree(&env, &used_recently, "live", "1", false);

  assert_eq!(young.code, 0, "{}", young.describe());
  assert_eq!(young.stdout.trim(), "kept-young", "{}", young.describe());
  assert!(used_recently.exists(), "the recently used tree was removed: {}", young.describe());

  let aged = sweep_tree(&env, &used_long_ago, "live", "1", false);

  assert_eq!(aged.code, 0, "{}", aged.describe());
  assert!(aged.stdout.starts_with("removed-age:"), "{}", aged.describe());
  assert!(!used_long_ago.exists(), "the long-unused tree survived: {}", aged.describe());
}

/// The dry run and the real sweep give each tree the same outcome, and the dry run deletes nothing. Each kind of tree
/// the sweep handles appears once.
#[test]
#[ignore = "integration"]
fn a_dry_run_and_a_real_sweep_select_the_same_trees() {
  let sandbox = Sandbox::new();
  let gone_root = sandbox.root().join("gone-owner");
  let live_root = sandbox.dir("owner-root");
  let legacy = format!("{}\n", sandbox.root().join("gone-legacy-root").display());

  let (gone_clean, env) =
    install_sweep_tree(&sandbox, "gone-clean", &owner_record("host-a", &gone_root));
  let (gone_locked, _) =
    install_sweep_tree(&sandbox, "gone-locked", &owner_record("host-a", &gone_root));
  make_git_repo(&gone_clean);
  make_git_repo(&gone_locked);
  let _lock = hold_tree_activity_lock(&gone_locked);
  let (aged_clean, _) =
    install_sweep_tree(&sandbox, "aged-clean", &owner_record("host-a", &live_root));
  write_last_use(&sandbox, "aged-clean", 0);
  let (young, _) = install_sweep_tree(&sandbox, "young", &owner_record("host-a", &live_root));
  write_last_use(&sandbox, "young", now_epoch());
  let (aged_dirty, _) =
    install_sweep_tree(&sandbox, "aged-dirty", &owner_record("host-a", &live_root));
  make_git_repo(&aged_dirty);
  fs::write(aged_dirty.join("content.txt"), "uncommitted change\n").expect("make the tree dirty");
  write_last_use(&sandbox, "aged-dirty", 0);
  let (legacy_aged, _) = install_sweep_tree(&sandbox, "legacy-aged", &legacy);
  set_tree_old(&legacy_aged);
  let (recordless, _) =
    install_sweep_tree(&sandbox, "recordless", &owner_record("host-a", &live_root));
  fs::remove_file(sandbox.root().join("scripts/remote-run/tree-owners/recordless"))
    .expect("remove the owner record");
  set_tree_old(&recordless);

  // Each case: the tree, its root state, and its dry-run outcome.
  let cases = [
    (&gone_clean, "gone"),
    (&gone_locked, "gone"),
    (&aged_clean, "live"),
    (&young, "live"),
    (&aged_dirty, "live"),
    (&legacy_aged, "live"),
    (&recordless, "live"),
  ];
  let dry_outcomes: Vec<String> = cases
    .iter()
    .map(|(tree, root_state)| {
      let run = sweep_tree(&env, tree, root_state, "1", true);
      assert_eq!(run.code, 0, "{}", run.describe());
      run.stdout.trim().to_string()
    })
    .collect();
  for (tree, _) in &cases {
    assert!(tree.exists(), "the dry run removed {}", tree.display());
  }

  let real_outcomes: Vec<String> = cases
    .iter()
    .map(|(tree, root_state)| {
      let run = sweep_tree(&env, tree, root_state, "1", false);
      assert_eq!(run.code, 0, "{}", run.describe());
      run.stdout.trim().to_string()
    })
    .collect();
  let expected = [
    "would-remove-gone:",
    "kept-locked",
    "would-remove-age:",
    "kept-young",
    "kept-dirty",
    "would-remove-age:",
    "would-remove-age:",
  ];
  let indexed_dry_outcomes = dry_outcomes.iter().enumerate();
  for (index, dry) in indexed_dry_outcomes {
    let real = &real_outcomes[index];
    assert!(dry.starts_with(expected[index]), "case {index} dry-run outcome {dry}");
    if dry.starts_with("would-remove-") {
      // A gone root's real removal reports no byte count, so the two runs agree on the outcome's kind.
      let dry_kind = dry.split(':').next().unwrap_or_default().replace("would-remove-", "removed-");
      let real_kind = real.split(':').next().unwrap_or_default();
      assert_eq!(real_kind, dry_kind, "case {index}: the real sweep differs from the dry run");
    } else {
      assert_eq!(real, dry, "case {index}: the real sweep differs from the dry run");
    }
  }
}

/// A sync that finds its own tree without a record reclaims it: the sweep removes the aged tree, and the claim writes
/// the owner record and the last-use record.
#[test]
#[ignore = "integration"]
fn a_record_less_aged_tree_of_the_current_name_is_removed_and_the_run_succeeds() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let name = tree_name(&project);
  let remote_tree = base.join("trees").join(&name);
  std::fs::create_dir_all(&remote_tree).expect("the record-less tree");
  std::fs::write(remote_tree.join("leftover.txt"), "stale\n").expect("the record-less tree file");
  set_tree_old(&remote_tree);
  let mut env = fake_build_home_env(&sandbox);
  env.insert("REMOTE_RUN_TREE_RETENTION_DAYS".to_string(), "1".to_string());

  let run = run_runner(&env, &project, &["echo", "remote"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.contains(&format!(
      "sweep: removed build host tree {name} because it was last used more than 1 days ago"
    )),
    "{}",
    run.describe()
  );
  assert!(
    !remote_tree.join("leftover.txt").exists(),
    "the record-less tree survived: {}",
    run.describe()
  );
  let record =
    fs::read_to_string(base.join("tree-owners").join(&name)).expect("the reclaimed owner record");
  assert_eq!(record, owner_record("host-a", &project), "{}", run.describe());
  let last_use =
    fs::read_to_string(base.join("tree-last-use").join(&name)).expect("the last-use record");
  assert!(
    last_use.trim().parse::<u64>().expect("the last-use epoch") + 60 >= now_epoch(),
    "{}",
    run.describe()
  );
}

/// A tree whose last-use record is young gets no sweep call from the sync: the record alone keeps it. An aged tree of
/// the same run still goes to the build host and is removed.
#[test]
#[ignore = "integration"]
fn a_young_last_use_record_keeps_its_tree_without_a_build_host_sweep() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let young_root = sandbox.dir("young-owner");
  let aged_root = sandbox.dir("aged-owner");
  for (name, root) in [("young-tree", &young_root), ("aged-tree", &aged_root)] {
    fs::create_dir_all(base.join("trees").join(name)).expect("the tree");
    fs::write(base.join("tree-owners").join(name), owner_record("host-a", root))
      .expect("the owner record");
  }
  fs::create_dir_all(base.join("tree-last-use")).expect("the last-use directory");
  fs::write(base.join("tree-last-use/young-tree"), format!("{}\n", now_epoch()))
    .expect("the young record");
  fs::write(base.join("tree-last-use/aged-tree"), "0\n").expect("the aged record");
  let mut env = fake_build_home_env(&sandbox);
  env.insert("REMOTE_RUN_TREE_RETENTION_DAYS".to_string(), "1".to_string());

  let run = run_runner(&env, &project, &["echo", "remote"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  let log = ssh_log(&sandbox);
  assert!(
    !log.lines().any(|line| line.contains("--sweep-tree") && line.contains("young-tree")),
    "the young tree had a build host sweep call: {log}"
  );
  assert!(
    log.lines().any(|line| line.contains("--sweep-tree") && line.contains("aged-tree")),
    "the aged tree had no build host sweep call: {log}"
  );
  assert!(!base.join("trees/aged-tree").exists(), "the aged tree survived: {}", run.describe());
  assert!(base.join("trees/young-tree").is_dir(), "the young tree was removed: {}", run.describe());
}

/// A record whose tree and local root are both gone is dropped, the drop is named, and the run succeeds.
#[test]
#[ignore = "integration"]
fn a_sweep_drops_a_record_whose_tree_and_local_root_are_gone() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let gone_owner = sandbox.root().join("gone-owner/src");
  std::fs::write(base.join("tree-owners/stale-tree"), owner_record("host-a", &gone_owner))
    .expect("the stale owner record");

  let run = run_with_fake_build_home(&sandbox, &project);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.contains("dropped the owner record of build host tree stale-tree"),
    "{}",
    run.describe()
  );
  assert!(
    !base.join("tree-owners/stale-tree").exists(),
    "the stale record survived the sweep: {}",
    run.describe()
  );
  assert!(
    !base.join("trees/stale-tree").exists(),
    "the sweep created the stale tree: {}",
    run.describe()
  );
}

/// A record whose tree is missing while its local root exists is dropped, and the sync of that root claims the name
/// again, so the tree and its record come back together.
#[test]
#[ignore = "integration"]
fn a_missing_tree_with_a_live_local_root_is_recreated_by_the_next_sync() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let name = tree_name(&project);
  std::fs::write(base.join("tree-owners").join(&name), owner_record("host-a", &project))
    .expect("the owner record");

  let run = run_with_fake_build_home(&sandbox, &project);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.contains(&format!("dropped the owner record of build host tree {name}")),
    "{}",
    run.describe()
  );
  assert!(
    base.join("trees").join(&name).is_dir(),
    "the sync did not recreate the tree: {}",
    run.describe()
  );
  let record = fs::read_to_string(base.join("tree-owners").join(&name)).expect("the owner record");
  assert_eq!(
    record,
    owner_record("host-a", &project),
    "the sync did not reclaim the name: {}",
    run.describe()
  );
}

/// A current-format record for another host stays untouched. A path-only legacy record with no tree is dropped.
#[test]
#[ignore = "integration"]
fn a_sweep_keeps_foreign_records_and_drops_missing_legacy_trees() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let host_b_record = owner_record("host-b", &sandbox.root().join("host-b/missing-root"));
  std::fs::write(base.join("tree-owners/host-b-stale"), &host_b_record)
    .expect("the host B owner record");
  let legacy_record = sandbox.root().join("missing-legacy-root").display().to_string();
  std::fs::write(base.join("tree-owners/legacy-stale"), &legacy_record)
    .expect("the legacy owner record");

  let run = run_with_fake_build_home(&sandbox, &project);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(
    fs::read_to_string(base.join("tree-owners/host-b-stale")).expect("the host B record"),
    host_b_record
  );
  assert!(
    !base.join("tree-owners/legacy-stale").exists(),
    "the missing legacy tree's record survived: {}",
    run.describe()
  );
  assert!(
    run.stderr.contains("dropped the owner record of build host tree legacy-stale"),
    "{}",
    run.describe()
  );
}

/// A tree that a concurrent run removes after this sweep listed it: the sweep drops the record it finds, and the run
/// succeeds. The fake removes the tree between the listing and the sweep's call, the interleaving that failed the run.
#[test]
#[ignore = "integration"]
fn a_tree_removed_after_the_listing_drops_its_record_and_the_run_succeeds() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let vanishing = base.join("trees/vanishing-tree");
  std::fs::create_dir_all(&vanishing).expect("the vanishing tree");
  std::fs::write(vanishing.join("leftover.txt"), "stale\n").expect("the vanishing tree file");
  make_git_repo(&vanishing);
  let gone_owner = sandbox.root().join("gone-owner");
  std::fs::write(base.join("tree-owners/vanishing-tree"), owner_record("host-a", &gone_owner))
    .expect("the stale owner record");
  let mut env = fake_build_home_env(&sandbox);
  env.insert("FAKE_VANISH_TREE".to_string(), vanishing.display().to_string());

  let run = run_runner(&env, &project, &["echo", "remote"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.contains("dropped the owner record of build host tree vanishing-tree"),
    "{}",
    run.describe()
  );
  assert!(!base.join("tree-owners/vanishing-tree").exists(), "{}", run.describe());
}

/// Another sweep can remove both entries after the listing; the current sync then reclaims the now-empty name.
#[test]
#[ignore = "integration"]
fn a_tree_and_record_removed_after_the_listing_allow_the_current_sync_to_reclaim_the_name() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let name = tree_name(&project);
  std::fs::create_dir_all(base.join("trees").join(&name)).expect("the stale tree");
  let gone_owner = sandbox.root().join("gone-owner");
  std::fs::write(base.join("tree-owners").join(&name), owner_record("host-a", &gone_owner))
    .expect("the stale owner record");
  let mut env = fake_build_home_env(&sandbox);
  env.insert("FAKE_VANISH_OWNER".to_string(), name.clone());

  let run = run_runner(&env, &project, &["echo", "remote"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    base.join("trees").join(&name).is_dir(),
    "the run did not recreate the tree: {}",
    run.describe()
  );
  let record =
    fs::read_to_string(base.join("tree-owners").join(&name)).expect("the reclaimed owner record");
  assert_eq!(
    record,
    owner_record("host-a", &project),
    "the run did not reclaim the name: {}",
    run.describe()
  );
}

/// A record entry that is not a regular file fails the sweep: a dangling symlink is never skipped as absent.
#[test]
#[ignore = "integration"]
fn a_dangling_owner_record_entry_fails_the_sweep() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  std::os::unix::fs::symlink(sandbox.root().join("nowhere"), base.join("tree-owners/odd-tree"))
    .expect("the dangling owner record");

  let run = run_with_fake_build_home(&sandbox, &project);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("odd-tree"), "{}", run.describe());
}

/// A symlink to a readable owner record is still an invalid record entry, even for a live tree and local root.
#[test]
#[ignore = "integration"]
fn a_symlink_to_a_regular_owner_record_fails_the_sweep() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  std::fs::create_dir_all(base.join("trees/linked-tree")).expect("the linked tree");
  let source = base.join("owner-record-source");
  std::fs::write(&source, owner_record("host-a", &project)).expect("the owner record target");
  std::os::unix::fs::symlink(&source, base.join("tree-owners/linked-tree"))
    .expect("the symlinked owner record");

  let run = run_with_fake_build_home(&sandbox, &project);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("not a regular file"), "{}", run.describe());
}

/// A claim whose tree cannot be created leaves no owner record: the record is written first and removed again when the
/// tree's creation fails.
#[test]
#[ignore = "integration"]
fn a_claim_whose_tree_cannot_be_created_leaves_no_owner_record() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  std::fs::set_permissions(base.join("trees"), fs::Permissions::from_mode(0o500))
    .expect("make the trees read-only");

  let run = run_with_fake_build_home(&sandbox, &project);
  std::fs::set_permissions(base.join("trees"), fs::Permissions::from_mode(0o700))
    .expect("restore the trees directory");

  let name = tree_name(&project);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    !base.join("tree-owners").join(&name).exists(),
    "a failed claim left its owner record: {}",
    run.describe()
  );
  assert!(
    !base.join("trees").join(&name).exists(),
    "a failed claim created its tree: {}",
    run.describe()
  );
}

/// An upload that fails after its claim keeps the claimed tree and its owner record together.
#[test]
#[ignore = "integration"]
fn a_failed_upload_keeps_the_claimed_tree_with_its_owner_record() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let mut env = fake_build_home_env(&sandbox);
  env.insert("FAKE_UPLOAD_STATUS".to_string(), "23".to_string());

  let run = run_runner(&env, &project, &["echo", "remote"]);

  assert_eq!(run.code, 23, "{}", run.describe());
  let name = tree_name(&project);
  assert!(
    base.join("trees").join(&name).is_dir(),
    "the claimed tree is missing: {}",
    run.describe()
  );
  assert!(
    ssh_log(&sandbox).contains(&format!(
      "--rsync-path=flock -n -x -- \"$HOME/scripts/remote-run/tree-locks/{name}.lock\" rsync"
    )),
    "the upload did not use the claimed tree's activity lock: {}",
    run.describe()
  );
  let record = fs::read_to_string(base.join("tree-owners").join(&name)).expect("the owner record");
  assert_eq!(record, owner_record("host-a", &project), "{}", run.describe());
}

/// A tree whose record names another local directory keeps the refusal while that directory exists. The runner names a
/// tree by its record's content, so this state needs a record written at the run's own name.
#[test]
#[ignore = "integration"]
fn a_same_name_tree_whose_recorded_directory_exists_keeps_the_refusal() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let name = tree_name(&project);
  std::fs::create_dir_all(base.join("trees").join(&name)).expect("the remote tree");
  let live_owner = sandbox.dir("other-root");
  std::fs::write(base.join("tree-owners").join(&name), owner_record("host-a", &live_owner))
    .expect("the live owner record");

  let run = run_with_fake_build_home(&sandbox, &project);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("belongs to local directory"), "{}", run.describe());
  assert!(!run.stderr.contains("sweep: removed"), "the live tree was swept: {}", run.describe());
  assert!(base.join("trees").join(&name).exists(), "the live tree was removed: {}", run.describe());
}

/// A tree an earlier runner left under the bare basename, with no owner record, does not block a run: the run's tree
/// has its own name, so both directories named `web` get their own trees and neither run is refused.
#[test]
#[ignore = "integration"]
fn two_directories_with_one_basename_get_distinct_trees_past_an_ownerless_leftover() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let leftover = base.join("trees/web");
  std::fs::create_dir_all(&leftover).expect("the ownerless leftover");
  std::fs::write(leftover.join("leftover.txt"), "stale\n").expect("the leftover file");
  let first = sandbox.root().join("first/web");
  let second = sandbox.root().join("second/web");
  for directory in [&first, &second] {
    std::fs::create_dir_all(directory).expect("the project directory");
    std::fs::write(directory.join("file.txt"), "content\n").expect("the project file");
  }
  let env = fake_build_home_env(&sandbox);

  let first_run = run_runner(&env, &first, &["echo", "remote"]);
  let second_run = run_runner(&env, &second, &["echo", "remote"]);

  assert_eq!(first_run.code, 0, "{}", first_run.describe());
  assert_eq!(second_run.code, 0, "{}", second_run.describe());
  let first_name = tree_name(&first);
  let second_name = tree_name(&second);
  assert_ne!(first_name, second_name, "two directories named web share one tree name");
  for (name, directory) in [(&first_name, &first), (&second_name, &second)] {
    assert!(
      base.join("trees").join(name).is_dir(),
      "no tree for {}: {}",
      name,
      first_run.describe()
    );
    let record = fs::read_to_string(base.join("tree-owners").join(name)).expect("the owner record");
    assert_eq!(record, owner_record("host-a", directory), "{}", first_run.describe());
  }
  assert!(
    leftover.join("leftover.txt").exists(),
    "the run touched the ownerless leftover: {}",
    first_run.describe()
  );
}

/// An upload checks that no process or run holds the tree first.
#[test]
#[ignore = "integration"]
fn a_sync_checks_the_existing_tree_before_uploading_replacements() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let name = tree_name(&project);
  std::fs::create_dir_all(base.join("trees").join(&name)).expect("the existing remote tree");
  std::fs::write(base.join("tree-owners").join(&name), owner_record("host-a", &project))
    .expect("the current owner record");
  let mut env = fake_build_home_env(&sandbox);
  env.insert("FAKE_SYNC_CHECK_SUCCESS".to_string(), "1".to_string());

  let run = run_runner(&env, &project, &["echo", "remote"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  let log = ssh_log(&sandbox);
  let check_index =
    log.lines().position(|line| line.contains("--check-tree")).expect("tree check call");
  let upload_index = log
    .lines()
    .position(|line| line.starts_with("rsync ") && line.contains(&format!("trees/{name}/")))
    .expect("tree upload");
  assert!(check_index < upload_index, "the upload ran before the tree check: {log}");
  assert!(!log.contains("--stop-tree"), "the sync still invokes a process-stopping mode: {log}");
}

#[test]
#[ignore = "integration"]
fn a_failed_sync_tree_check_keeps_the_tree_and_skips_upload() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let name = tree_name(&project);
  let remote_tree = base.join("trees").join(&name);
  std::fs::create_dir_all(&remote_tree).expect("the existing remote tree");
  std::fs::write(base.join("tree-owners").join(&name), owner_record("host-a", &project))
    .expect("the current owner record");
  let mut env = fake_build_home_env(&sandbox);
  env.insert("FAKE_SYNC_CHECK_FAIL".to_string(), "1".to_string());

  let run = run_runner(&env, &project, &["echo", "remote"]);

  assert_eq!(run.code, 23, "{}", run.describe());
  assert!(
    run.stderr.contains(&format!("failed to check build host tree {name} before replacing it")),
    "{}",
    run.describe()
  );
  assert!(
    remote_tree.exists(),
    "the tree was removed after its pre-sync check failed: {}",
    run.describe()
  );
  assert!(
    !ssh_log(&sandbox)
      .lines()
      .any(|line| line.starts_with("rsync ") && line.contains(&format!("trees/{name}/")))
  );
}

/// The local work guard's refusal for `tool`, with the environment `env`.
fn refuse(env: &Env, tool: &str) -> harness::Run {
  let mut command = Command::new("bash");
  command.arg(refuse_sh()).arg(tool);
  command.env_clear();
  command.envs(env);
  harness::run(&mut command)
}

#[test]
#[ignore = "integration"]
fn the_refusal_names_the_build_host_from_config() {
  let sandbox = Sandbox::new();
  install_cli(&sandbox);
  let env = run_env(&sandbox, CONFIG);
  let run = refuse(&env, "cargo");
  assert_eq!(run.code, 97, "{}", run.describe());
  assert!(run.stderr.contains("refused: cargo"), "{}", run.describe());
  assert!(run.stderr.contains(HOST), "{}", run.describe());
  assert!(run.stderr.contains("dev/remote-run/run.sh"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn the_refusal_prints_in_full_and_names_the_key_while_the_host_is_unset() {
  let sandbox = Sandbox::new();
  install_cli(&sandbox);
  let env = run_env(&sandbox, "server:\n  public_url: https://charlie.example.test:18498\n");
  let run = refuse(&env, "cargo");
  assert_eq!(run.code, 97, "{}", run.describe());
  assert!(run.stderr.contains("refused: cargo"), "{}", run.describe());
  assert!(run.stderr.contains("remote_run.hosts"), "{}", run.describe());
  assert!(run.stderr.contains("dev/remote-run/run.sh"), "{}", run.describe());
  assert_eq!(
    run.stderr.lines().count(),
    4,
    "the refusal is not the four-line text: {}",
    run.describe()
  );
}

/// The payload run.sh sends: NUL-separated tree, directory, Python version, and command words,
/// base64-encoded through the system base64 tool, as run.sh builds it.
fn payload(relative: &str, python: &str, argv: &[&str]) -> String {
  let tree = "~/scripts/remote-run/trees/proj".to_string();
  let mut fields: Vec<String> = vec![tree, relative.to_string(), python.to_string()];
  fields.extend(argv.iter().map(|word| word.to_string()));
  let script = fields
    .iter()
    .map(|field| format!("'{}'", field.replace('\'', "'\\''")))
    .collect::<Vec<_>>()
    .join(" ");
  let mut command = Command::new("bash");
  command.arg("-c").arg(format!("printf '%s\\0' {script} | base64 -w0"));
  let output = command.output().expect("base64 runs");
  String::from_utf8(output.stdout).expect("base64 is text").trim().to_string()
}

/// The build host state remote-exec.pl needs: the base with its build slots, plus the two tools a
/// cargo command requires before a slot is taken.
fn install_remote_state(sandbox: &Sandbox) {
  let base = sandbox.root().join("scripts/remote-run");
  std::fs::create_dir_all(base.join("slots")).expect("the slots directory");
  for index in 1..=4 {
    std::fs::write(base.join(format!("slots/slot-{index}.lock")), "").expect("a slot lock");
  }
  std::fs::create_dir_all(base.join("cargo/bin")).expect("the cargo directory");
  harness::write_executable(&base.join("cargo/bin/cargo"), "#!/usr/bin/env bash\nexit 0\n");
  std::fs::create_dir_all(base.join("bin")).expect("the bin directory");
  harness::write_executable(&base.join("bin/sccache"), "#!/usr/bin/env bash\nexit 0\n");
  let tree = sandbox.root().join("scripts/remote-run/trees/proj");
  std::fs::create_dir_all(&tree).expect("the synced tree");
  std::fs::set_permissions(&base, fs::Permissions::from_mode(0o700))
    .expect("make remote state private");
}

fn remote_exec_env(sandbox: &Sandbox) -> Env {
  let mut env = sandbox.env();
  env.insert("REMOTE_RUN_REMOTE_BASE".to_string(), "scripts/remote-run".to_string());
  env.insert("HOME".to_string(), sandbox.root().display().to_string());
  env
}

fn run_remote_exec(env: &Env, payload: &str) -> harness::Run {
  let tree = PathBuf::from(&env["HOME"]).join("scripts/remote-run/trees/proj");
  let mut command = Command::new("perl");
  command.arg(remote_exec_pl()).arg("--run-tree").arg(tree).arg(payload);
  command.env_clear();
  command.envs(env);
  harness::run(&mut command)
}

fn spawn_remote_exec(env: &Env, payload: &str) -> std::process::Child {
  let tree = PathBuf::from(&env["HOME"]).join("scripts/remote-run/trees/proj");
  let mut command = Command::new("perl");
  command.arg(remote_exec_pl()).arg("--run-tree").arg(tree).arg(payload);
  command.env_clear();
  command.envs(env);
  command.stdout(Stdio::piped()).stderr(Stdio::piped());
  command.spawn().expect("remote-exec starts")
}

/// The child pid the command writes to `path`. The shell creates the file before `echo` writes the pid, so the pid
/// counts as written only once the content ends with the newline that `echo` writes after it.
fn wait_for_pid_file(path: &Path) -> u32 {
  let deadline = Instant::now() + Duration::from_secs(5);
  loop {
    let content = match fs::read_to_string(path) {
      Ok(content) => content,
      Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
      Err(error) => panic!("read {}: {error}", path.display()),
    };
    if let Some(line) = content.strip_suffix('\n') {
      return line.parse().unwrap_or_else(|error| {
        panic!("{} does not hold a numeric pid: {error}; content: {content:?}", path.display())
      });
    }
    assert!(
      Instant::now() < deadline,
      "{} did not hold a complete child pid line within 5 s; content: {content:?}",
      path.display()
    );
    thread::sleep(Duration::from_millis(10));
  }
}

#[test]
#[ignore = "integration"]
fn a_command_gets_a_short_tmpdir_and_its_own_exit_code() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let env = remote_exec_env(&sandbox);
  let payload = payload(".", "", &["sh", "-c", "printf '%s' \"$TMPDIR\"; exit 42"]);
  let run = run_remote_exec(&env, &payload);
  assert_eq!(run.code, 42, "{}", run.describe());
  assert!(run.stdout.starts_with("/dev/shm/r"), "{}", run.describe());
  assert!(run.stdout.len() <= 25, "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_command_leaving_a_daemon_does_not_hold_the_runner() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let env = remote_exec_env(&sandbox);
  let payload =
    payload(".", "", &["sh", "-c", "setsid sh -c 'sleep 30' >/dev/null 2>&1 <&- & sleep 0.2"]);
  let started = Instant::now();
  let run = run_remote_exec(&env, &payload);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(started.elapsed().as_secs() < 5, "the daemon held the runner: {}", run.describe());
  assert!(run.stderr.contains("command left child processes"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_signal_to_remote_exec_stops_the_command_tree() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let env = remote_exec_env(&sandbox);
  let pid_file = sandbox.root().join("command-child.pid");
  let command = format!("sleep 30 & echo $! > '{}'; wait", pid_file.display());
  let encoded = payload(".", "", &["sh", "-c", &command]);
  let mut remote_exec = spawn_remote_exec(&env, &encoded);
  let child_pid = wait_for_pid_file(&pid_file);

  signal::kill(Pid::from_raw(remote_exec.id() as i32), Signal::SIGTERM)
    .expect("signal remote-exec");
  let status = remote_exec.wait().expect("wait for remote-exec");
  let mut stderr = String::new();
  remote_exec
    .stderr
    .take()
    .expect("remote-exec stderr")
    .read_to_string(&mut stderr)
    .expect("read stderr");

  assert_eq!(status.code(), Some(143), "{stderr}");
  assert!(
    !Path::new(&format!("/proc/{child_pid}")).exists(),
    "the command child survived: {stderr}"
  );
}

#[test]
#[ignore = "integration"]
fn a_closed_ssh_output_channel_stops_the_command_tree() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let env = remote_exec_env(&sandbox);
  let pid_file = sandbox.root().join("command-child.pid");
  let command = format!("sleep 30 & echo $! > '{}'; wait", pid_file.display());
  let encoded = payload(".", "", &["sh", "-c", &command]);
  let mut remote_exec = spawn_remote_exec(&env, &encoded);
  let child_pid = wait_for_pid_file(&pid_file);
  drop(remote_exec.stdout.take());

  let status = remote_exec.wait().expect("wait for remote-exec after SSH loss");
  let mut stderr = String::new();
  remote_exec
    .stderr
    .take()
    .expect("remote-exec stderr")
    .read_to_string(&mut stderr)
    .expect("read stderr");

  assert_eq!(status.code(), Some(143), "{stderr}");
  assert!(
    !Path::new(&format!("/proc/{child_pid}")).exists(),
    "the command child survived SSH loss: {stderr}"
  );
}

#[test]
#[ignore = "integration"]
fn a_cargo_command_without_slots_is_refused() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  std::fs::remove_dir_all(sandbox.root().join("scripts/remote-run/slots"))
    .expect("remove the slots");
  let env = remote_exec_env(&sandbox);
  let payload = payload(".", "", &["cargo", "test"]);
  let run = run_remote_exec(&env, &payload);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("build slot is missing"), "{}", run.describe());
}

/// `dev/poor-network/lock.sh` at `e9ba1d6535^`, the commit before the run-wide lock. It is the file verbatim from git
/// history: the bench host's synced tree carries no history to read it from.
const POOR_NETWORK_LOCK_BEFORE_RUN_LOCK: &str =
  include_str!("fixtures/poor-network-lock-before-e9ba1d6535.sh");

/// A git worktree in `sandbox` with one commit of `files` (relative path and content), as the project to sync.
fn committed_project(sandbox: &Sandbox, files: &[(&str, &str)]) -> PathBuf {
  let project = sandbox.dir("project");
  for (path, content) in files {
    let file = project.join(path);
    fs::create_dir_all(file.parent().expect("a project file has a parent"))
      .expect("create the file's directory");
    fs::write(&file, content).expect("write the project file");
  }
  make_git_repo(&project);
  project
}

fn head_commit(project: &Path) -> String {
  let output = Command::new("git")
    .current_dir(project)
    .args(["rev-parse", "HEAD"])
    .output()
    .expect("run git rev-parse");
  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
  String::from_utf8(output.stdout).expect("the commit id is UTF-8").trim().to_string()
}

/// The environment of a bench run: the bench holds the first listed host's bench lock, so the run is pinned to it.
fn bench_run_env(sandbox: &Sandbox) -> Env {
  let mut env = run_env(sandbox, CONFIG);
  env.insert("ENABLE_BUILD_HOST_FAILOVER".to_string(), "0".to_string());
  env
}

#[test]
#[ignore = "integration"]
fn a_poor_network_bench_run_that_could_move_to_another_host_is_refused_before_any_remote_call() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let current_lock = fs::read_to_string(harness::repo_root().join("dev/poor-network/lock.sh"))
    .expect("read the poor-network lock file of this checkout");
  let project = committed_project(&sandbox, &[("dev/poor-network/lock.sh", &current_lock)]);
  let env = run_env(&sandbox, CONFIG);
  let run = run_runner(&env, &project, &["dev/poor-network/run.sh", "--side", "after"]);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("ENABLE_BUILD_HOST_FAILOVER=0"), "{}", run.describe());
  assert_eq!(ssh_log(&sandbox), "", "the refused bench run made a remote call");
}

#[test]
#[ignore = "integration"]
fn a_remote_wake_bench_run_that_could_move_to_another_host_is_refused_before_any_remote_call() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = committed_project(&sandbox, &[("dev/remote-wake/run.sh", "exit 0\n")]);
  let env = run_env(&sandbox, CONFIG);
  let run = run_runner(&env, &project, &["bash", "dev/remote-wake/run.sh", "--before", "a"]);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("ENABLE_BUILD_HOST_FAILOVER=0"), "{}", run.describe());
  assert_eq!(ssh_log(&sandbox), "", "the refused bench run made a remote call");
}

#[test]
#[ignore = "integration"]
fn a_poor_network_run_from_a_tree_before_the_run_lock_is_refused_before_any_remote_call() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project =
    committed_project(&sandbox, &[("dev/poor-network/lock.sh", POOR_NETWORK_LOCK_BEFORE_RUN_LOCK)]);
  let env = bench_run_env(&sandbox);
  let run = run_runner(&env, &project, &["dev/poor-network/run.sh", "--side", "after"]);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.contains(&head_commit(&project)),
    "the refusal names the tree's commit: {}",
    run.describe()
  );
  assert!(
    run.stderr.contains("e9ba1d6535"),
    "the refusal names the commit that added the run lock: {}",
    run.describe()
  );
  assert_eq!(ssh_log(&sandbox), "", "the refused run made a remote call");
}

#[test]
#[ignore = "integration"]
fn a_poor_network_run_from_a_tree_with_the_run_lock_is_synced_and_run() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let current_lock = fs::read_to_string(harness::repo_root().join("dev/poor-network/lock.sh"))
    .expect("read the poor-network lock file of this checkout");
  let project = committed_project(&sandbox, &[("dev/poor-network/lock.sh", &current_lock)]);
  let env = bench_run_env(&sandbox);
  let run = run_runner(&env, &project, &["dev/poor-network/run.sh", "--side", "after"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  let log = ssh_log(&sandbox);
  assert!(
    log.lines().any(|line| line.contains(" exec ") && line.contains("/remote-exec-")),
    "the run never reached the build host: {log}"
  );
}

#[test]
#[ignore = "integration"]
fn a_poor_network_run_whose_lock_file_cannot_be_read_stops_with_its_error() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = committed_project(&sandbox, &[("file.txt", "content\n")]);
  let env = bench_run_env(&sandbox);
  let run = run_runner(&env, &project, &["dev/poor-network/run.sh", "--side", "after"]);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.contains("dev/poor-network/lock.sh"),
    "the error names the unreadable file: {}",
    run.describe()
  );
  assert_eq!(ssh_log(&sandbox), "", "the run made a remote call after its check failed");
}

#[test]
#[ignore = "integration"]
fn a_poor_network_run_from_a_tree_before_the_run_lock_is_refused_from_inside_its_directory() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project =
    committed_project(&sandbox, &[("dev/poor-network/lock.sh", POOR_NETWORK_LOCK_BEFORE_RUN_LOCK)]);
  let inside = project.join("dev/poor-network");
  let script_path = project.join("dev/poor-network/run.sh");
  let absolute = script_path.to_str().expect("the project path is UTF-8");
  let head = head_commit(&project);
  let env = bench_run_env(&sandbox);
  let spellings: [(&PathBuf, &str); 3] =
    [(&inside, "./run.sh"), (&inside, "run.sh"), (&project, absolute)];
  for (directory, script) in spellings {
    let run = run_runner(&env, directory, &[script, "--side", "after"]);
    assert_eq!(
      run.code,
      2,
      "a run of {script} from {} is refused: {}",
      directory.display(),
      run.describe()
    );
    assert!(run.stderr.contains(&head), "the refusal names the tree's commit: {}", run.describe());
  }
  assert_eq!(ssh_log(&sandbox), "", "a refused run made a remote call");
}

/// The standard output of one git command in `dir`, without its trailing newline.
fn git_stdout(dir: &Path, args: &[&str]) -> String {
  let output = Command::new("git").current_dir(dir).args(args).output().expect("run git");
  assert!(
    output.status.success(),
    "git {args:?} failed: {}",
    String::from_utf8_lossy(&output.stderr)
  );
  String::from_utf8(output.stdout).expect("git output is UTF-8").trim().to_string()
}

/// A run that names origin/main gives its build-host tree the caller's merge base with origin/main as origin/main, with
/// the upload on top of it. The check's three-dot diff then starts where the caller's does. A run that names no
/// origin/main keeps origin/main at HEAD.
#[test]
#[ignore = "integration"]
fn a_run_that_names_origin_main_gives_its_build_tree_the_merge_base_as_the_base() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let project = committed_project(&sandbox, &[("file.txt", "content\n")]);
  let merge_base = head_commit(&project);
  git_stdout(&project, &["update-ref", "refs/remotes/origin/main", merge_base.as_str()]);
  fs::write(project.join("file.txt"), "changed\n").expect("change the project file");
  git_stdout(&project, &["commit", "-q", "-am", "change"]);
  let base_tree_spec = format!("{merge_base}^{{tree}}");
  let tree = base.join("trees").join(tree_name(&project));
  let env = fake_build_home_env(&sandbox);

  let run = run_runner(&env, &project, &["dev/check-key-file-growth.sh", "origin/main"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(
    git_stdout(&tree, &["rev-parse", "origin/main^{tree}"]),
    git_stdout(&project, &["rev-parse", base_tree_spec.as_str()]),
    "origin/main on the build host is not the caller's merge base: {}",
    run.describe()
  );
  assert_eq!(
    git_stdout(&tree, &["rev-parse", "HEAD^"]),
    git_stdout(&tree, &["rev-parse", "origin/main"]),
    "the upload is not a child of the base: {}",
    run.describe()
  );

  let logged_before = ssh_log(&sandbox).len();

  let run = run_runner(&env, &project, &["echo", "remote"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  let logged_by_plain_run = &ssh_log(&sandbox)[logged_before..];
  assert!(
    logged_by_plain_run.contains("git update-ref refs/remotes/origin/main HEAD"),
    "a run that names no origin/main did not point origin/main at HEAD: {}",
    run.describe()
  );
  assert!(
    !logged_by_plain_run.contains("commit-tree"),
    "a run that names no origin/main took the base path"
  );
}
