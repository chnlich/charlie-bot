//! The remote runner: `dev/remote-run/run.sh` reads the build hosts and their state base from `config.yaml` on each
//! run. The hosts are tried in their listed order, and a host that shows a Tailscale login link is skipped at once. A
//! command with cargo in it needs room there: the run goes to the host where its tree was used last, else to the
//! first listed host, and that host removes its least recently used build directories (`rust/target`, `web/target`,
//! and a root `target` that holds CACHEDIR.TAG) until `remote_run.min_free_gib` is free.
//! Only the first listed host removes build directories;
//! the others report their free space, and the run goes to the next host with room. When no listed host answers or has
//! room, a login link exits 86 and other failures and the time limit exit 87; the exit 86 stop text names the `/host-auth`
//! page. A command without cargo goes to the host where its tree was used last, else to the first listed host that
//! answers, with no room check and no cleaning, also below the floor. The hourly sweep
//! removes a tree once its last use is 3 days old by default; `REMOTE_RUN_TREE_RETENTION_DAYS` sets the age, and
//! `run.sh --dry-run` lists selections and the build directories a removal would delete, without deleting either. It stops
//! with exit 2 while the list is unset. After the check, the
//! command's exit code comes back unchanged, 255 included, and a failed copy-back of its changes does not replace a
//! non-zero code. A login link at the sync, the command or the copy-back after the choice exits 86 with the stop text.
//! Owner records identify the caller host and local root, and a tree's name is its basename plus a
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

use std::ffi::OsStr;
use std::fs;
use std::fs::{File, OpenOptions, Permissions};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use base64::Engine as _;
use charliebot_shell_harness::{self as harness, Env, Run, Sandbox};
use nix::sys::signal::{self, Signal};
use nix::unistd::Pid;

mod cargo_slot;
mod sweep_owner_lock;
mod sweep_shares;
mod user_manager;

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

fn capture_sh() -> PathBuf {
  harness::repo_root().join("dev/readme-screenshots/capture.sh")
}

/// The CharlieBot home's config that the runner reads on each run: the build host, and the address the stop text links.
const CONFIG: &str =
  "server:\n  public_url: https://charlie.example.test:18498\nremote_run:\n  hosts: [build-host]\n";

/// The config of two listed build hosts, tried in this order.
const TWO_HOSTS: &str = "server:\n  public_url: https://charlie.example.test:18498\nremote_run:\n  hosts: [build-a, build-b]\n";
const TWO_HOSTS_NO_FLOOR: &str = concat!(
  "server:\n  public_url: https://charlie.example.test:18498\n",
  "remote_run:\n  hosts: [build-a, build-b]\n  min_free_gib: 0\n",
);

/// Free space in KiB that passes the default floor of 100 GiB: the probe's answer for a roomy host, 1 TiB.
const ROOMY_KIB: u64 = 1024 * 1024 * 1024;
/// Free space in KiB below the default floor: 45 GiB, a level that a build host's root can reach.
const LOW_KIB: u64 = 45 * 1024 * 1024;
/// MemAvailable in MiB above the runner's memory floor of 25,000 MiB, and below it.
const ROOMY_MIB: u64 = 100_000;
const LOW_MIB: u64 = 12_000;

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
  *--sweep-state*)
    [[ -n "${FAKE_BUILD_HOME:-}" ]] || exit 0
    HOME="$FAKE_BUILD_HOME" eval "$last"
    exit $?
    ;;
  *--sweep-list*)
    # A local root that vanishes after the sweep's first pass: the listing call removes it.
    if [[ -n "${FAKE_VANISH_ROOT_ON_LISTING:-}" ]]; then
      rm -rf -- "$FAKE_VANISH_ROOT_ON_LISTING"
    fi
    [[ -n "${FAKE_BUILD_HOME:-}" ]] || exit 0
    HOME="$FAKE_BUILD_HOME" eval "$last"
    exit $?
    ;;
  *--sweep-batch*)
    # A tree that vanishes after the sweep listed it, or that changes after its precheck: the state that a concurrent
    # run's removal or write leaves before the batch decides the tree.
    if [[ -n "${FAKE_VANISH_TREE:-}" ]]; then
      rm -rf -- "$FAKE_VANISH_TREE"
    fi
    if [[ -n "${FAKE_CHANGE_TREE:-}" ]]; then
      printf 'written after the precheck\n' >"$FAKE_CHANGE_TREE/raced.txt"
    fi
    [[ -n "${FAKE_BUILD_HOME:-}" ]] || exit 0
    # The batch reads its decisions on stdin: keep a copy for the tests, then pass it on.
    input="$(cat)"
    printf '%s\n' "$input" >>"${log}.batch-input"
    printf '%s\n' "$input" | HOME="$FAKE_BUILD_HOME" eval "$last"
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
  *"flock -w "*)
    # The stop of a signalled run, on a stand-in home that holds its tree-lock directory.
    stop_home="${FAKE_PROBE_ROOT:?}/stop-home"
    mkdir -p "$stop_home/scripts/remote-run/tree-locks"
    HOME="$stop_home" eval "$last"
    exit $?
    ;;
  *--make-room*)
    # The make-room request runs in the shared stand-in home when the test sets one, else in the host's probe home. Its
    # df reads the free space that the test set for the host.
    check_host="${*: -2:1}"
    make_room_home="${FAKE_BUILD_HOME:-${FAKE_PROBE_ROOT:?}/$check_host}"
    FAKE_DF_KIB=$(cat -- "${FAKE_PROBE_ROOT:?}/$check_host/free-kib") HOME="$make_room_home" eval "$last"
    exit $?
    ;;
  *--protection-form*)
    # FAKE_NAMESPACED_HOSTS lists the hosts whose runs take the PID namespace; every other host takes the signal scope.
    if [[ " ${FAKE_NAMESPACED_HOSTS:-} " == *" ${*: -2:1} "* ]]; then
      echo pid-namespace
    else
      echo signal-scope
    fi
    exit 0
    ;;
  *" exec "*)
    # FAKE_COMMAND_OUTLIVES_SSH names a tree lock: the command holds it in its own session, which the death of this ssh
    # does not reach, as under Tailscale SSH.
    if [[ -n "${FAKE_COMMAND_OUTLIVES_SSH:-}" ]]; then
      id="${last#*REMOTE_RUN_ID=}"
      REMOTE_RUN_ID="${id%% *}" setsid flock "$FAKE_COMMAND_OUTLIVES_SSH" sleep 30 >/dev/null 2>&1 </dev/null &
      exec sleep 30
    fi
    # FAKE_COMMAND_LINK stops the command's ssh at a login link, as the check does.
    if [[ -n "${FAKE_COMMAND_LINK:-}" ]]; then
      echo "# To authenticate, visit: https://login.tailscale.com/a/l0000000000000" >&2
      exec sleep "${FAKE_LINK_HOLD:-5}"
    fi
    # FAKE_COMMAND_HOOK names a script that runs as the command, so a test can change the build tree during the run.
    if [[ -n "${FAKE_COMMAND_HOOK:-}" ]]; then
      bash "$FAKE_COMMAND_HOOK" || exit $?
    fi
    exit "${FAKE_REMOTE_STATUS:-0}"
    ;;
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
      # The probe reads the host's memory from the file that the test set in its probe home.
      FAKE_DF_KIB=$(cat -- "$probe_home/free-kib") HOME="$probe_home" eval "${last//\/proc\/meminfo/$probe_home/meminfo}"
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
  *"test -x "*)
    # The executable check of the pick: the file is looked up in the host's probe home, where a test installs it. It
    # follows the toolchain case above, whose preflight command also contains `test -x`.
    check_host="${*: -2:1}"
    HOME="${FAKE_PROBE_ROOT:?}/$check_host" eval "$last"
    exit $?
    ;;
  *)
    if [[ -n "${FAKE_BUILD_HOME:-}" ]]; then
      if [[ -n "${FAKE_VANISH_OWNER:-}" && "$last" == *"tree-owners/$FAKE_VANISH_OWNER"* ]]; then
        rm -rf -- "$FAKE_BUILD_HOME/scripts/remote-run/trees/$FAKE_VANISH_OWNER" \
          "$FAKE_BUILD_HOME/scripts/remote-run/tree-owners/$FAKE_VANISH_OWNER"
      fi
      HOME="$FAKE_BUILD_HOME" eval "$last"
    elif [[ "$last" == *tree-owners/* ]]; then
      printf '__NO_LOCAL_ROOT_RECORD__'
    fi
    ;;
esac
exit 0
"##;

const FAKE_RSYNC: &str = r##"
printf '%s\n' "rsync $*" >>"${FAKE_SSH_LOG:?}"
# With FAKE_REAL_RSYNC set, a transfer to or from a build tree runs the real rsync against the stand-in build home, so the
# sync's copies, deletes and ignore rules act on real files. The build host prefix of each operand names that home.
if [[ -n "${FAKE_REAL_RSYNC:-}" && ( "${*: -1}" == *"/trees/"* || "${@: -2:1}" == *:~/*/trees/* ) ]]; then
  real_args=()
  for arg in "$@"; do
    case "$arg" in
      build-host:~/*) real_args+=("$FAKE_BUILD_HOME/${arg#"build-host:~/"}") ;;
      *) real_args+=("$arg") ;;
    esac
  done
  exec "$FAKE_REAL_RSYNC" "${real_args[@]}"
fi
# A login link stops the remote shell that rsync runs, as ssh-guard stops it: the guard runs against the ssh stand-in
# with the link, rsync then exits 12 and prints only its own error. The host is the first argument.
rsync_login() {
  local host=$1 rsh=''
  shift
  while (( $# )); do
    if [[ "$1" == --rsh ]]; then
      rsh=$2
      break
    fi
    shift
  done
  FAKE_LINK=1 eval "$rsh $host true" </dev/null >/dev/null
  echo 'rsync: connection unexpectedly closed (0 bytes received so far) [sender]' >&2
  exit 12
}
if [[ -n "${FAKE_UPLOAD_LOGIN:-}" && "${*: -1}" == *"/trees/"* ]]; then
  destination="${*: -1}"
  rsync_login "${destination%%:*}" "$@"
fi
if [[ -n "${FAKE_COPY_BACK_LOGIN:-}" && "${@: -2:1}" == *:~/*/trees/* ]]; then
  source="${@: -2:1}"
  rsync_login "${source%%:*}" "$@"
fi
if [[ -n "${FAKE_SYNC_LOGIN:-}" && "${*: -1}" == *":~/"*"/remote-exec-"* ]]; then
  destination="${*: -1}"
  if [[ -z "${FAKE_SYNC_LOGIN_HOST:-}" || "$destination" == "$FAKE_SYNC_LOGIN_HOST:"* ]]; then
    rsync_login "${destination%%:*}" "$@"
  fi
fi
if [[ -n "${FAKE_UPLOAD_STATUS:-}" && "${*: -1}" == *"/trees/"* ]]; then
  exit "$FAKE_UPLOAD_STATUS"
fi
if [[ -n "${FAKE_COPY_BACK_STATUS:-}" && "${@: -2:1}" == *:~/*/trees/* ]]; then
  exit "$FAKE_COPY_BACK_STATUS"
fi
source="${@: -2:1}"
destination="${@: -1}"
case "$source" in
  */remote-exec.pl|*/remote-exec.room.pl|*/remote-exec.sweep.pl|*/remote-exec.namespace.pl|*/remote-exec.limit.pl)
    # The sync copies the program with its modules to the host's probe home, which the make-room
    # request runs in, and to the shared stand-in home when the test sets one.
    host="${destination%%:*}"
    probe_base="${FAKE_PROBE_ROOT:?}/$host/scripts/remote-run"
    install -D -m 755 "$source" "$probe_base/${destination##*/}"
    chmod 700 "$probe_base"
    if [[ -n "${FAKE_BUILD_HOME:-}" ]]; then
      install -D -m 755 "$source" "$FAKE_BUILD_HOME/scripts/remote-run/${destination##*/}"
    fi
    ;;
esac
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

/// The `df` that the probe and the make-room request read. Its available column is the base free space the test set for
/// the host, less FAKE_TARGET_KIB for each build directory under the home's trees: rust/target, web/target, and a
/// target at a tree's root. Removing a build directory frees that much.
const FAKE_DF: &str = r##"
used=0
if [[ -n "${FAKE_TARGET_KIB:-}" ]]; then
  trees="$HOME/scripts/remote-run/trees"
  count=$(find "$trees" -mindepth 3 -maxdepth 3 -type d \
    \( -path '*/rust/target' -o -path '*/web/target' \) 2>/dev/null | wc -l)
  count=$((count + $(find "$trees" -mindepth 2 -maxdepth 2 -type d -name target 2>/dev/null | wc -l)))
  used=$((count * FAKE_TARGET_KIB))
fi
# FAKE_DF_HOOK names a script that runs at the call numbered FAKE_DF_HOOK_AT, counted in FAKE_DF_COUNT. The cleaner
# calls df once before it removes anything and once after each removal, so the second call runs right after the first
# removal, while the cleaner holds the tree's locks.
if [[ -n "${FAKE_DF_HOOK:-}" ]]; then
  calls=$(( $(cat -- "${FAKE_DF_COUNT:?}" 2>/dev/null || echo 0) + 1 ))
  printf '%s\n' "$calls" >"$FAKE_DF_COUNT"
  if (( calls == ${FAKE_DF_HOOK_AT:?} )); then
    bash "$FAKE_DF_HOOK" >&2
  fi
fi
printf 'Filesystem 1024-blocks Used Available Capacity Mounted on\nfake 1 1 %s 1%% /\n' "$((${FAKE_DF_KIB:?} - used))"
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
    set_available_mib(sandbox, host, ROOMY_MIB);
  }
  let mut env = sandbox.env();
  // A run started on a build host exports this variable into its test process (the build-host prelude), so the
  // inherited value would reach every nested run: each test sets the variable itself when it needs one.
  env.remove("CHARLIEBOT_TEST_CHROME_BIN");
  env.insert("CHARLIEBOT_HOME".to_string(), home.display().to_string());
  env.insert("FAKE_SSH_LOG".to_string(), sandbox.root().join("ssh.log").display().to_string());
  env.insert("FAKE_PROBE_ROOT".to_string(), sandbox.root().join("probe").display().to_string());
  env.insert("BENCH_LOCK_FILE".to_string(), bench_lock_file(sandbox).display().to_string());
  env
}

/// The scratch bench lock of a test, so no run touches the host's own.
fn bench_lock_file(sandbox: &Sandbox) -> PathBuf {
  sandbox.root().join("bench.lock")
}

/// Installs the claude binary in `host`'s probe home, the file its shell finds as `~/.local/bin/claude`.
fn install_claude(sandbox: &Sandbox, host: &str) {
  let bin = sandbox.root().join("probe").join(host).join(".local/bin");
  fs::create_dir_all(&bin).expect("the host's bin directory");
  harness::write_executable(&bin.join("claude"), "#!/usr/bin/env bash\nexit 0\n");
}

/// Sets the free space, in KiB, that the fake probe reports for `host`.
fn set_free_kib(sandbox: &Sandbox, host: &str, kib: u64) {
  let home = sandbox.root().join("probe").join(host);
  fs::create_dir_all(&home).expect("the probe home");
  fs::write(home.join("free-kib"), format!("{kib}\n")).expect("the free space");
}

/// Sets the MemAvailable, in MiB, that the fake probe reads on `host`.
fn set_available_mib(sandbox: &Sandbox, host: &str, mib: u64) {
  let home = sandbox.root().join("probe").join(host);
  fs::create_dir_all(&home).expect("the probe home");
  fs::write(home.join("meminfo"), format!("MemAvailable: {} kB\n", mib * 1024))
    .expect("the available memory");
}

/// The state base of `host`'s probe home, private as remote-exec.pl requires. Its trees, owner records and last-use
/// records are the ones that the probe, the make-room request and the sweep read.
fn probe_base(sandbox: &Sandbox, host: &str) -> PathBuf {
  let base = sandbox.root().join("probe").join(host).join("scripts/remote-run");
  for dir in ["trees", "tree-owners", "tree-last-use"] {
    fs::create_dir_all(base.join(dir)).expect("create the build host state");
  }
  fs::set_permissions(&base, Permissions::from_mode(0o700)).expect("make the remote base private");
  base
}

/// Makes the build tree `name` exist in `host`'s probe home, as an earlier run on that host left it: used just now.
fn install_remote_tree(sandbox: &Sandbox, host: &str, name: &str) {
  let base = probe_base(sandbox, host);
  fs::create_dir_all(base.join("trees").join(name)).expect("the remote tree");
  fs::write(base.join("tree-last-use").join(name), format!("{}\n", now_epoch()))
    .expect("the last-use record");
}

/// Makes the build tree `name` on `host`, with a rust/target directory (its size is FAKE_TARGET_KIB to the fake df), a
/// source file beside it, an owner record of `record`, and a last-use record of `last_use` epoch seconds.
fn install_built_tree(
  sandbox: &Sandbox,
  host: &str,
  name: &str,
  record: &str,
  last_use: u64,
) -> PathBuf {
  let base = probe_base(sandbox, host);
  let target = base.join("trees").join(name).join("rust/target");
  fs::create_dir_all(target.join("debug")).expect("the build directory");
  fs::write(target.join("debug/artifact"), "artifact\n").expect("the build artifact");
  fs::write(target.parent().expect("the rust directory").join("Cargo.toml"), "[package]\n")
    .expect("the source file");
  fs::write(base.join("tree-owners").join(name), record).expect("the owner record");
  fs::write(base.join("tree-last-use").join(name), format!("{last_use}\n"))
    .expect("the last-use record");
  target
}

/// The size of one build directory as the fake df counts it: the FAKE_TARGET_KIB of the fake ssh and df.
const TARGET_KIB: u64 = 40 * 1024 * 1024;
/// One GiB in KiB.
const GIB_KIB: u64 = 1024 * 1024;

/// The environment of a build run on the listed hosts, with each build directory counted at TARGET_KIB by the fake df.
fn build_env(sandbox: &Sandbox, config: &str) -> Env {
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(sandbox);
  let mut env = run_env(sandbox, config);
  env.insert("FAKE_TARGET_KIB".to_string(), TARGET_KIB.to_string());
  env
}

/// The KiB that a room check reserves above the floor for the builds that may run: 30 GiB for each of the four slots.
const GROWTH_KIB: u64 = 120 * GIB_KIB;

/// Sets the free space that `host`'s df shows to `shown_kib` above the growth reserve, with `builds` build directories
/// counted as used on it. The fake df subtracts those from the raw free space, so the raw space is that plus what they
/// take.
fn set_shown_free(sandbox: &Sandbox, host: &str, shown_kib: u64, builds: u64) {
  set_free_kib(sandbox, host, GROWTH_KIB + shown_kib + builds * TARGET_KIB);
}

/// Makes a build tree of the caller host `host-a` named `name` on `host`, with a local root that exists and a last use of
/// `last_use`. Returns its build directory.
fn install_caller_tree(sandbox: &Sandbox, host: &str, name: &str, last_use: u64) -> PathBuf {
  let root = sandbox.root().join("local").join(name);
  fs::create_dir_all(&root).expect("the local root");
  install_built_tree(sandbox, host, name, &owner_record("host-a", &root), last_use)
}

/// The build host's log of build directory removals and room checks, or empty when no run wrote it yet.
fn build_log(sandbox: &Sandbox, host: &str) -> String {
  match fs::read_to_string(probe_base(sandbox, host).join("build-dirs.log")) {
    Ok(text) => text,
    Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
    Err(error) => panic!("read the build directory log of {host}: {error}"),
  }
}

/// Starts a process that keeps a build directory in use in one way: its working directory, its executable, an open file,
/// or its command line naming the tree. Each sleeps 30 seconds.
fn spawn_build_user(kind: &str, target: &Path, tree: &Path) -> Child {
  let spawned = match kind {
    "cwd" => Command::new("sleep").arg("30").current_dir(target).spawn(),
    "exe" => {
      let copy = target.join("debug/sleep-copy");
      harness::copy_file(Path::new("/bin/sleep"), &copy);
      Command::new(&copy).arg("30").spawn()
    }
    "fd" => {
      let artifact = File::open(target.join("debug/artifact")).expect("open the build artifact");
      Command::new("sleep").arg("30").stdin(artifact).spawn()
    }
    "cmdline" => Command::new("/bin/bash")
      .arg("-c")
      .arg("exec -a \"$1\" sleep 30")
      .arg("bash")
      .arg(tree)
      .spawn(),
    other => panic!("unknown build user kind: {other}"),
  };
  spawned.unwrap_or_else(|error| panic!("start the {kind} build user: {error}"))
}

/// Runs the runner from `directory`, the run's working directory (the project root unless a test names another).
fn run_runner(env: &Env, directory: &Path, arguments: &[&str]) -> Run {
  let mut command = Command::new("bash");
  command.arg(run_sh()).args(arguments);
  command.env_clear();
  command.envs(env);
  command.current_dir(directory);
  harness::run(&mut command)
}

fn stop_text_is_printed(run: &Run) {
  assert!(run.stderr.contains("End this run and report the blocker"), "{}", run.describe());
  assert!(run.stderr.contains("Do not retry the command"), "{}", run.describe());
}

fn host_auth_page_is_printed(run: &Run) {
  assert!(run.stderr.contains(PAGE_URL), "{}", run.describe());
}

fn host_auth_page_is_not_printed(run: &Run) {
  assert!(!run.stderr.contains("/host-auth"), "{}", run.describe());
}

fn stop_text_is_not_printed(run: &Run) {
  assert!(!run.stderr.contains("Do not retry the command"), "{}", run.describe());
}

/// A refusal of a pinned run names `host` for the rerun: one line that sets the pin to it and keeps failover off.
fn rerun_names_host(run: &Run, host: &str) {
  let pin = format!("REMOTE_RUN_BUILD_HOST={host}");
  assert!(
    run
      .stderr
      .lines()
      .any(|line| line.contains(&pin) && line.contains("ENABLE_BUILD_HOST_FAILOVER=0")),
    "the refusal does not name {host} for the rerun: {}",
    run.describe()
  );
}

/// Asserts that the calls naming `host` in the ssh log only check it: its connectivity check, the remote-exec sync that a
/// make-room request follows, or a make-room request. A pinned refusal checks the other listed host so, and runs nothing.
fn only_room_checks_reach(log: &str, host: &str) {
  for line in log.lines().filter(|line| line.contains(host)) {
    let check = line.ends_with(&format!(" {host} true"));
    let sync = line.starts_with("rsync ") && line.contains("remote-exec");
    let room = line.contains("--make-room");
    assert!(check || sync || room, "a pinned refusal ran a command on {host}: {line}");
  }
}

fn ssh_log(sandbox: &Sandbox) -> String {
  fs::read_to_string(sandbox.root().join("ssh.log")).unwrap_or_default()
}

/// The stdin that each batch sweep call received: one `name<TAB>root_state<TAB>digest` line per tree that it decides.
fn batch_input(sandbox: &Sandbox) -> String {
  fs::read_to_string(sandbox.root().join("ssh.log.batch-input")).unwrap_or_default()
}

/// Whether the ssh log has a remote exec other than a make-room request: a claim, a sweep or a command. A make-room
/// request execs the program too, but it only measures and removes build directories.
fn exec_other_than_room(log: &str) -> bool {
  log.lines().any(|line| line.contains(" exec ") && !line.contains("--make-room"))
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

/// A signalled run ends its command on the build host: the command would otherwise keep the tree's lock, and the next
/// run of the tree would be refused.
#[test]
#[ignore = "integration"]
fn a_signalled_run_ends_the_command_that_outlives_its_ssh() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let lock = sandbox.root().join("command.lock");
  let mut env = run_env(&sandbox, CONFIG);
  env.insert("FAKE_COMMAND_OUTLIVES_SSH".to_string(), lock.display().to_string());
  let mut run = Command::new("bash")
    .arg(run_sh())
    .args(["echo", "ok"])
    .env_clear()
    .envs(&env)
    .current_dir(&project)
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn()
    .expect("start the run");
  let free = || {
    let file = File::create(&lock).expect("open the command lock");
    file.try_lock().is_ok()
  };
  let deadline = Instant::now() + Duration::from_secs(20);
  while !lock.exists() || free() {
    assert!(Instant::now() < deadline, "the command did not start: {}", ssh_log(&sandbox));
    thread::sleep(Duration::from_millis(20));
  }
  signal::kill(Pid::from_raw(run.id() as i32), Signal::SIGTERM).expect("stop the run");
  let status = run.wait().expect("wait for the run");
  assert_eq!(status.code(), Some(143));
  while !free() {
    assert!(Instant::now() < deadline, "the command outlived its run: {}", ssh_log(&sandbox));
    thread::sleep(Duration::from_millis(20));
  }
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
  let run = run_runner(&env, &project, &["cargo", "build"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.contains("skipped build host build-a: free 45 GiB < floor 100 GiB + 120 GiB"),
    "{}",
    run.describe()
  );
  assert!(run.stderr.contains("using build host build-b"), "{}", run.describe());
  let log = ssh_log(&sandbox);
  assert!(
    log.lines().any(|line| line.contains("build-b") && line.contains("--run-tree")),
    "the command never ran on build-b: {log}"
  );
  assert!(
    !log.lines().any(|line| line.contains("build-a") && line.contains("--run-tree")),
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
fn every_build_host_below_the_free_floor_gives_87_and_names_each_host() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let env = build_env(&sandbox, TWO_HOSTS);
  set_free_kib(&sandbox, "build-a", LOW_KIB);
  set_free_kib(&sandbox, "build-b", LOW_KIB);
  let run = run_runner(&env, &project, &["cargo", "build"]);
  assert_eq!(run.code, 87, "{}", run.describe());
  assert!(
    run.stderr.contains(
      "skipped build host build-a: free 45 GiB < floor 100 GiB + 120 GiB for running builds, no build directory left to remove"
    ),
    "{}",
    run.describe()
  );
  assert!(
    run.stderr.contains(
      "skipped build host build-b: free 45 GiB < floor 100 GiB + 120 GiB for running builds, no build directory left to remove"
    ),
    "{}",
    run.describe()
  );
  assert!(
    run
      .stderr
      .contains("no listed build host can take this build: build-a: free 45 GiB < floor 100 GiB + 120 GiB for running builds"),
    "{}",
    run.describe()
  );
  stop_text_is_printed(&run);
  host_auth_page_is_not_printed(&run);
  let log = ssh_log(&sandbox);
  assert!(!exec_other_than_room(&log), "a command ran with no room: {log}");
}

#[test]
#[ignore = "integration"]
fn the_least_recently_used_build_directories_go_first_and_removal_stops_at_the_floor() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let env = build_env(&sandbox, TWO_HOSTS);
  let now = now_epoch();
  let oldest = install_caller_tree(&sandbox, "build-a", "tree-a", now - 30 * 3600);
  let middle = install_caller_tree(&sandbox, "build-a", "tree-b", now - 20 * 3600);
  let newest = install_caller_tree(&sandbox, "build-a", "tree-c", now - 3600);
  set_shown_free(&sandbox, "build-a", 45 * GIB_KIB, 3);
  let run = run_runner(&env, &project, &["cargo", "build"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    !oldest.exists() && !middle.exists(),
    "the two oldest build directories stayed: {}",
    run.describe()
  );
  assert!(newest.exists(), "a build directory past the floor was removed: {}", run.describe());
  let source = oldest.parent().expect("the rust directory").join("Cargo.toml");
  assert!(
    source.exists(),
    "the removal took the source beside the build directory: {}",
    run.describe()
  );
  assert!(run.stderr.contains("deleted tree-a/rust/target"), "{}", run.describe());
  assert!(
    run.stderr.contains("using build host build-a (free 245 GiB, floor 100 GiB)"),
    "{}",
    run.describe()
  );
  let log = build_log(&sandbox, "build-a");
  assert!(log.contains("\tdelete\ttree-a/rust/target\t"), "{log}");
  assert!(log.contains("\tdelete\ttree-b/rust/target\t"), "{log}");
  assert!(!log.contains("tree-c"), "{log}");
  assert!(log.lines().last().is_some_and(|line| line.contains("\tenough\t")), "{log}");
  let calls = ssh_log(&sandbox);
  assert!(
    !calls.lines().any(|line| line.contains("build-b") && line.contains("--make-room")),
    "the second host was asked for room after the first had enough: {calls}"
  );
}

#[test]
#[ignore = "integration"]
fn a_first_host_with_room_removes_no_build_directory() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let env = build_env(&sandbox, TWO_HOSTS);
  let now = now_epoch();
  let first = install_caller_tree(&sandbox, "build-a", "tree-a", now - 30 * 3600);
  let second = install_caller_tree(&sandbox, "build-a", "tree-b", now - 31 * 3600);
  set_shown_free(&sandbox, "build-a", ROOMY_KIB, 2);
  let run = run_runner(&env, &project, &["cargo", "build"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    first.exists() && second.exists(),
    "a roomy host removed a build directory: {}",
    run.describe()
  );
  assert!(
    run.stderr.contains("using build host build-a (free 1144 GiB, floor 100 GiB)"),
    "{}",
    run.describe()
  );
  assert!(!run.stderr.contains("deleted "), "{}", run.describe());
  assert!(!build_log(&sandbox, "build-a").contains("\tdelete\t"), "a roomy host logged a removal");
}

#[test]
#[ignore = "integration"]
fn the_own_recent_and_locked_build_directories_stay_and_the_run_moves_to_the_next_host() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let env = build_env(&sandbox, TWO_HOSTS);
  let now = now_epoch();
  let own = tree_name(&project);
  let own_root = fs::canonicalize(&project).expect("canonicalize the project");
  let own_target = install_built_tree(
    &sandbox,
    "build-a",
    &own,
    &owner_record("host-a", &own_root),
    now - 30 * 3600,
  );
  let recent = install_caller_tree(&sandbox, "build-a", "tree-recent", now - 60);
  let locked = install_caller_tree(&sandbox, "build-a", "tree-locked", now - 30 * 3600);
  let _lock = hold_tree_activity_lock(&probe_base(&sandbox, "build-a").join("trees/tree-locked"));
  set_shown_free(&sandbox, "build-a", 45 * GIB_KIB, 3);
  let run = run_runner(&env, &project, &["cargo", "build"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(own_target.exists(), "the run's own build directory was removed: {}", run.describe());
  assert!(
    recent.exists(),
    "a build directory used in the last 10 minutes was removed: {}",
    run.describe()
  );
  assert!(
    locked.exists(),
    "a build directory with a held activity lock was removed: {}",
    run.describe()
  );
  assert!(
    run.stderr.contains(
      "skipped build host build-a: free 165 GiB < floor 100 GiB + 120 GiB for running builds, no build directory left to remove (1 in use, 1 used in the last 10 minutes)"
    ),
    "{}",
    run.describe()
  );
  assert!(
    run.stderr.contains("using build host build-b (free 1024 GiB, floor 100 GiB)"),
    "{}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_build_directory_in_use_by_a_process_of_each_kind_stays() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let env = build_env(&sandbox, TWO_HOSTS);
  let now = now_epoch();
  let base = probe_base(&sandbox, "build-a");
  let mut targets = Vec::new();
  let mut users = Vec::new();
  for kind in ["cwd", "exe", "fd", "cmdline"] {
    let name = format!("tree-{kind}");
    let target = install_caller_tree(&sandbox, "build-a", &name, now - 30 * 3600);
    users.push(spawn_build_user(kind, &target, &base.join("trees").join(&name)));
    targets.push(target);
  }
  set_shown_free(&sandbox, "build-a", 45 * GIB_KIB, 4);
  let run = run_runner(&env, &project, &["cargo", "build"]);
  for user in &mut users {
    user.kill().expect("stop a build user");
    user.wait().expect("reap a build user");
  }
  assert_eq!(run.code, 0, "{}", run.describe());
  for target in &targets {
    assert!(target.exists(), "a build directory in use was removed: {}", run.describe());
  }
  assert!(
    run.stderr.contains(
      "build-a: free 165 GiB < floor 100 GiB + 120 GiB for running builds, no build directory left to remove (4 in use)"
    ),
    "{}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn the_dry_run_lists_the_build_directories_a_removal_would_delete_and_removes_none() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let env = build_env(&sandbox, TWO_HOSTS);
  let now = now_epoch();
  let removable = install_caller_tree(&sandbox, "build-a", "tree-a", now - 30 * 3600);
  let recent = install_caller_tree(&sandbox, "build-a", "tree-b", now - 60);
  let locked = install_caller_tree(&sandbox, "build-a", "tree-c", now - 30 * 3600);
  let _lock = hold_tree_activity_lock(&probe_base(&sandbox, "build-a").join("trees/tree-c"));
  set_shown_free(&sandbox, "build-a", 45 * GIB_KIB, 3);
  let run = run_runner(&env, &project, &["--dry-run"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains("would-delete tree-a/rust/target"), "{}", run.describe());
  assert!(!run.stdout.contains("would-delete tree-c"), "{}", run.describe());
  assert!(run.stdout.contains("make-room: short "), "{}", run.describe());
  assert!(run.stdout.contains("removed=1 in_use=1 recent=1"), "{}", run.describe());
  assert!(
    removable.exists() && recent.exists() && locked.exists(),
    "a dry run removed: {}",
    run.describe()
  );
  assert!(build_log(&sandbox, "build-a").is_empty(), "a dry run wrote the build directory log");
}

#[test]
#[ignore = "integration"]
fn a_build_that_goes_to_the_second_host_makes_room_there() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let env = build_env(&sandbox, TWO_HOSTS);
  let now = now_epoch();
  let removable = install_caller_tree(&sandbox, "build-b", "tree-b", now - 30 * 3600);
  set_shown_free(&sandbox, "build-a", 45 * GIB_KIB, 0);
  set_free_kib(&sandbox, "build-b", 240 * GIB_KIB);
  let run = run_runner(&env, &project, &["cargo", "build"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(!removable.exists(), "the second host kept its build directory: {}", run.describe());
  assert!(run.stderr.contains("using build host build-b"), "{}", run.describe());
  assert!(build_log(&sandbox, "build-b").contains("\tdelete\ttree-b/rust/target\t"));
}

#[test]
#[ignore = "integration"]
fn a_host_just_above_the_floor_is_cleaned_for_the_growth_of_running_builds() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let env = build_env(&sandbox, CONFIG);
  let now = now_epoch();
  let removable = install_caller_tree(&sandbox, "build-host", "tree-a", now - 30 * 3600);
  let recent = install_caller_tree(&sandbox, "build-host", "tree-b", now - 60);
  set_free_kib(&sandbox, "build-host", 270 * GIB_KIB);
  let run = run_runner(&env, &project, &["cargo", "build"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(!removable.exists(), "nothing was removed below the growth reserve: {}", run.describe());
  assert!(recent.exists(), "a build directory used just now was removed: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_held_bench_lock_keeps_every_build_directory() {
  let sandbox = Sandbox::new();
  let base = sandbox.dir("remote-home").join("scripts/remote-run");
  fs::create_dir_all(base.join("tree-owners")).expect("the owner records");
  fs::set_permissions(&base, Permissions::from_mode(0o700)).expect("make the remote base private");
  let root = sandbox.dir("local-root");
  let target = install_room_tree(&base, "tree-a", &root, now_epoch() - 30 * 3600);
  let env = room_env(&sandbox, &sandbox.root().join("remote-home"), 45, 1, &empty_hook(&sandbox));
  let lock = File::create(bench_lock_file(&sandbox)).expect("the bench lock");
  lock.lock().expect("hold the bench lock");
  let mut command = Command::new("perl");
  command.arg(remote_exec_pl()).args([
    "--make-room",
    "host-a",
    "104857600",
    "-",
    "delete",
    "1",
    "budget",
  ]);
  command.env_clear().envs(&env).stdin(Stdio::null());
  let output = command.output().expect("run the make-room call");
  let text = String::from_utf8_lossy(&output.stdout);
  assert!(target.exists(), "a removal ran beside a bench step: {text}");
  assert!(text.contains(" bench=1"), "{text}");
}

/// Another cleaner's removal holds the bench lock too, and it is no bench: a request that meets it past its wait is cut
/// short and names no bench. The test holds both locks as a removing cleaner does.
#[test]
#[ignore = "integration"]
fn a_cleaner_that_meets_another_removal_reports_no_bench() {
  let sandbox = Sandbox::new();
  let home = sandbox.root().join("build-home");
  let base = install_fake_build_home(&sandbox);
  let target =
    install_room_tree(&base, "alpha", &sandbox.dir("local-alpha"), now_epoch() - 30 * 3600);
  let env = room_env(&sandbox, &home, 1, 1, &empty_hook(&sandbox));
  let bench = File::create(bench_lock_file(&sandbox)).expect("the bench lock");
  bench.lock().expect("hold the bench lock");
  let removal = File::create(base.join("cleaner-removal.lock")).expect("the removal lock");
  removal.lock().expect("hold the removal lock");

  let mut command = Command::new("perl");
  command.arg(remote_exec_pl()).args([
    "--make-room",
    "host-a",
    "104857600",
    "-",
    "delete",
    "2",
    "budget",
  ]);
  command.env_clear().envs(&env).stdin(Stdio::null());
  let output = command.output().expect("run the make-room call");
  let text = String::from_utf8_lossy(&output.stdout);
  assert!(target.exists(), "a removal ran beside another one: {text}");
  assert!(text.contains(" cut=1 ") && text.contains(" bench=0 "), "{text}");
}

#[test]
#[ignore = "integration"]
fn the_sweep_cleans_each_host_and_takes_the_build_output_of_a_finished_tree_it_keeps() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli_with_closed_roots(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let now = now_epoch();
  let closed = sandbox.dir("closed-worktree");
  let open = sandbox.dir("open-worktree");
  let mut targets = Vec::new();
  for (name, root, host, last_use) in [
    ("finished", &closed, "host-a", now - 3600),
    ("just-used", &closed, "host-a", now - 60),
    ("open-old", &open, "host-a", now - 30 * 3600),
    ("foreign", &closed, "host-z", now - 30 * 3600),
  ] {
    let tree = install_build_tree(&base, name, root, last_use);
    make_git_repo(&tree);
    fs::write(tree.join("only-here.txt"), "kept\n").expect("the untracked file");
    fs::write(base.join("tree-owners").join(name), owner_record(host, root)).expect("the record");
    fs::create_dir_all(tree.join("rust/target")).expect("the build directory");
    targets.push(tree.join("rust/target"));
  }
  let closed_roots = write_closed_roots(&sandbox, &[&closed]);
  let env = closed_roots_env(&sandbox, &closed_roots);

  let dry = run_runner(&env, &project, &["--dry-run"]);
  assert!(dry.stdout.contains("would-delete finished/rust/target"), "{}", dry.describe());
  assert!(targets[0].exists(), "a dry run removed: {}", dry.describe());

  let lock = File::create(bench_lock_file(&sandbox)).expect("the bench lock");
  lock.lock().expect("hold the bench lock");
  let gone = install_build_tree(&base, "gone", &sandbox.root().join("no-such-root"), now - 3600);
  make_git_repo(&gone);
  // A short budget also ends the cleaning request's wait for the bench lock.
  let mut held_env = env.clone();
  held_env.insert("REMOTE_RUN_SWEEP_BUDGET_SECS".to_string(), "8".to_string());
  let held = run_runner(&held_env, &project, &["--sweep"]);
  assert!(
    gone.exists() && targets[0].exists(),
    "a removal ran beside a bench step: {}",
    held.describe()
  );
  drop(lock);

  let run = run_runner(&env, &project, &["--sweep"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(!gone.exists(), "the gone tree stayed: {}", run.describe());
  assert!(!targets[0].exists(), "the closed task kept its build output: {}", run.describe());
  assert!(
    targets[0].parent().and_then(Path::parent).expect("the tree").join("only-here.txt").exists(),
    "the file that exists nowhere else was removed: {}",
    run.describe()
  );
  assert!(targets[1..].iter().all(|target| target.exists()), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_tree_on_the_second_host_moves_to_the_first_when_the_second_cannot_make_room() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let env = build_env(&sandbox, TWO_HOSTS);
  let now = now_epoch();
  let own = tree_name(&project);
  let own_root = fs::canonicalize(&project).expect("canonicalize the project");
  let own_target =
    install_built_tree(&sandbox, "build-b", &own, &owner_record("host-a", &own_root), now - 3600);
  let first = install_caller_tree(&sandbox, "build-a", "tree-a", now - 30 * 3600);
  let second = install_caller_tree(&sandbox, "build-a", "tree-b", now - 30 * 3600);
  set_shown_free(&sandbox, "build-b", 45 * GIB_KIB, 1);
  set_shown_free(&sandbox, "build-a", 45 * GIB_KIB, 2);
  let run = run_runner(&env, &project, &["cargo", "build"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.contains(
      "skipped build host build-b: free 165 GiB < floor 100 GiB + 120 GiB for running builds, no build directory left to remove"
    ),
    "{}",
    run.describe()
  );
  assert!(
    run.stderr.contains("using build host build-a (free 245 GiB, floor 100 GiB)"),
    "{}",
    run.describe()
  );
  assert!(
    own_target.exists(),
    "the tree on the second host lost its build directory: {}",
    run.describe()
  );
  assert!(
    !first.exists() && !second.exists(),
    "the first host kept a removable build directory: {}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_tree_that_cannot_make_room_on_its_host_moves_to_the_next_host_and_keeps_its_build_directory() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let env = build_env(&sandbox, TWO_HOSTS);
  let now = now_epoch();
  let own = tree_name(&project);
  let own_root = fs::canonicalize(&project).expect("canonicalize the project");
  let own_target =
    install_built_tree(&sandbox, "build-a", &own, &owner_record("host-a", &own_root), now - 3600);
  set_shown_free(&sandbox, "build-a", 45 * GIB_KIB, 1);
  let run = run_runner(&env, &project, &["cargo", "build"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("using build host build-b"), "{}", run.describe());
  assert!(
    own_target.exists(),
    "the tree on the first host lost its build directory: {}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_login_on_the_first_host_with_the_second_short_gives_86_and_the_link_page() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let mut env = build_env(&sandbox, TWO_HOSTS);
  env.insert("FAKE_LINK".to_string(), "1".to_string());
  env.insert("FAKE_LINK_HOST".to_string(), "build-a".to_string());
  env.insert("FAKE_LINK_HOLD".to_string(), "120".to_string());
  env.insert("REMOTE_RUN_CONNECT_TIMEOUT".to_string(), "30".to_string());
  set_free_kib(&sandbox, "build-b", LOW_KIB);
  let run = run_runner(&env, &project, &["cargo", "build"]);
  assert_eq!(run.code, 86, "{}", run.describe());
  assert!(
    run.stderr.contains("build-a: its Tailscale SSH approval is required"),
    "{}",
    run.describe()
  );
  assert!(
    run.stderr.contains(
      "skipped build host build-b: free 45 GiB < floor 100 GiB + 120 GiB for running builds, no build directory left to remove"
    ),
    "{}",
    run.describe()
  );
  stop_text_is_printed(&run);
  host_auth_page_is_printed(&run);
  assert!(!exec_other_than_room(&ssh_log(&sandbox)), "a command ran with no room");
}

/// Makes `host` answer its connectivity check with a Tailscale login link, which holds until the runner stops.
fn login_on(env: &mut Env, host: &str) {
  env.insert("FAKE_LINK".to_string(), "1".to_string());
  env.insert("FAKE_LINK_HOST".to_string(), host.to_string());
  env.insert("FAKE_LINK_HOLD".to_string(), "120".to_string());
  env.insert("REMOTE_RUN_CONNECT_TIMEOUT".to_string(), "30".to_string());
}

/// Makes `host` fail its connectivity check with status 7, so the host cannot take the run.
fn unreachable_on(env: &mut Env, host: &str) {
  env.insert("FAKE_CHECK_FAIL".to_string(), "1".to_string());
  env.insert("FAKE_CHECK_FAIL_HOST".to_string(), host.to_string());
}

/// Makes `host` short of the floor by one build directory that the cleaner can remove: a tree of the caller host
/// `host-a`, last used 30 hours ago. The host shows 45 GiB free with that directory counted as used, so removing it
/// leaves 85 GiB, still below the 100 GiB floor. Returns the build directory.
fn short_host_with_one_removable_build(sandbox: &Sandbox, host: &str) -> PathBuf {
  let build = install_caller_tree(sandbox, host, "tree-old", now_epoch() - 30 * 3600);
  set_shown_free(sandbox, host, 45 * GIB_KIB, 1);
  build
}

/// Puts the run's own tree on `host`, with a build directory last used an hour ago, so the run tries `host` first.
/// Returns the build directory.
fn own_tree_on(sandbox: &Sandbox, host: &str, project: &Path) -> PathBuf {
  let root = fs::canonicalize(project).expect("canonicalize the project");
  install_built_tree(
    sandbox,
    host,
    &tree_name(project),
    &owner_record("host-a", &root),
    now_epoch() - 3600,
  )
}

/// Plan 4.2, from an empty run on host3: host3 is cleaned and still short, then host0 is a Tailscale login.
fn host3_short_after_cleaning_and_host0_login_gives_86() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let mut env = build_env(&sandbox, TWO_HOSTS);
  login_on(&mut env, "build-b");
  let removable = short_host_with_one_removable_build(&sandbox, "build-a");
  let run = run_runner(&env, &project, &["cargo", "build"]);
  assert_eq!(run.code, 86, "{}", run.describe());
  assert!(
    run.stderr.contains(
      "skipped build host build-a: free 205 GiB < floor 100 GiB + 120 GiB for running builds, no build directory left to remove"
    ),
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
  assert!(!removable.exists(), "host3 was not cleaned before the stop: {}", run.describe());
  assert!(!exec_other_than_room(&ssh_log(&sandbox)), "a command ran with no room");
}

/// Plan 4.2, from an empty run on host3: host3 is cleaned and still short, then host0 fails its check.
fn host3_short_after_cleaning_and_host0_unreachable_gives_87() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let mut env = build_env(&sandbox, TWO_HOSTS);
  unreachable_on(&mut env, "build-b");
  let removable = short_host_with_one_removable_build(&sandbox, "build-a");
  let run = run_runner(&env, &project, &["cargo", "build"]);
  assert_eq!(run.code, 87, "{}", run.describe());
  assert!(
    run.stderr.contains("build-b: its connectivity check failed (exit 7)"),
    "{}",
    run.describe()
  );
  stop_text_is_printed(&run);
  host_auth_page_is_not_printed(&run);
  assert!(!removable.exists(), "host3 was not cleaned before the stop: {}", run.describe());
  assert!(!exec_other_than_room(&ssh_log(&sandbox)), "a command ran with no room");
}

/// Plan 4.2, from an empty run on host3: host3 is cleaned and still short, and host0 is short too.
fn host3_short_after_cleaning_and_host0_short_gives_87() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let env = build_env(&sandbox, TWO_HOSTS);
  set_shown_free(&sandbox, "build-b", 45 * GIB_KIB, 0);
  let removable = short_host_with_one_removable_build(&sandbox, "build-a");
  let run = run_runner(&env, &project, &["cargo", "build"]);
  assert_eq!(run.code, 87, "{}", run.describe());
  assert!(
    run.stderr.contains(
      "skipped build host build-a: free 205 GiB < floor 100 GiB + 120 GiB for running builds, no build directory left to remove"
    ),
    "{}",
    run.describe()
  );
  assert!(
    run.stderr.contains(
      "skipped build host build-b: free 165 GiB < floor 100 GiB + 120 GiB for running builds, no build directory left to remove"
    ),
    "{}",
    run.describe()
  );
  stop_text_is_printed(&run);
  host_auth_page_is_not_printed(&run);
  assert!(!removable.exists(), "host3 was not cleaned before the stop: {}", run.describe());
  assert!(!exec_other_than_room(&ssh_log(&sandbox)), "a command ran with no room");
}

/// Plan 4.2, from host0 (its tree was used last there) with room: host0 takes the run and removes nothing, and host3
/// is not asked for room.
fn host0_with_room_builds_on_host0_and_removes_nothing() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let env = build_env(&sandbox, TWO_HOSTS);
  let own = own_tree_on(&sandbox, "build-b", &project);
  let old = install_caller_tree(&sandbox, "build-b", "tree-old", now_epoch() - 30 * 3600);
  set_shown_free(&sandbox, "build-b", ROOMY_KIB, 2);
  let run = run_runner(&env, &project, &["cargo", "build"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.contains("using build host build-b (free 1144 GiB, floor 100 GiB)"),
    "{}",
    run.describe()
  );
  assert!(own.exists() && old.exists(), "host0 removed a build directory: {}", run.describe());
  assert!(!build_log(&sandbox, "build-b").contains("\tdelete\t"), "host0 logged a removal");
  let log = ssh_log(&sandbox);
  assert!(
    !log.lines().any(|line| line.contains("build-a") && line.contains("--make-room")),
    "host3 was asked for room after host0 had enough: {log}"
  );
}

/// Plan 4.2, from host0 (its tree was used last there) and short: host0 keeps its build directories, then host3 is a
/// Tailscale login.
fn host0_short_and_host3_login_gives_86() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let mut env = build_env(&sandbox, TWO_HOSTS);
  login_on(&mut env, "build-a");
  let own = own_tree_on(&sandbox, "build-b", &project);
  set_shown_free(&sandbox, "build-b", 45 * GIB_KIB, 1);
  let run = run_runner(&env, &project, &["cargo", "build"]);
  assert_eq!(run.code, 86, "{}", run.describe());
  assert!(
    run.stderr.contains(
      "skipped build host build-b: free 165 GiB < floor 100 GiB + 120 GiB for running builds, no build directory left to remove"
    ),
    "{}",
    run.describe()
  );
  assert!(
    run.stderr.contains("build-a: its Tailscale SSH approval is required"),
    "{}",
    run.describe()
  );
  stop_text_is_printed(&run);
  host_auth_page_is_printed(&run);
  assert!(own.exists(), "host0 removed its build directory when short: {}", run.describe());
  assert!(!exec_other_than_room(&ssh_log(&sandbox)), "a command ran with no room");
}

/// Plan 4.2, from host0 (its tree was used last there) and short: host0 keeps its build directories, then host3 fails
/// its check.
fn host0_short_and_host3_unreachable_gives_87() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let mut env = build_env(&sandbox, TWO_HOSTS);
  unreachable_on(&mut env, "build-a");
  let own = own_tree_on(&sandbox, "build-b", &project);
  set_shown_free(&sandbox, "build-b", 45 * GIB_KIB, 1);
  let run = run_runner(&env, &project, &["cargo", "build"]);
  assert_eq!(run.code, 87, "{}", run.describe());
  assert!(
    run.stderr.contains("build-a: its connectivity check failed (exit 7)"),
    "{}",
    run.describe()
  );
  assert!(
    run.stderr.contains(
      "skipped build host build-b: free 165 GiB < floor 100 GiB + 120 GiB for running builds, no build directory left to remove"
    ),
    "{}",
    run.describe()
  );
  stop_text_is_printed(&run);
  host_auth_page_is_not_printed(&run);
  assert!(own.exists(), "host0 removed its build directory when short: {}", run.describe());
  assert!(!exec_other_than_room(&ssh_log(&sandbox)), "a command ran with no room");
}

/// Plan 4.2, from host0 (its tree was used last there) and short: host0 keeps its build directories, and host3 is
/// cleaned and still short.
fn host0_short_and_host3_short_after_cleaning_gives_87() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let env = build_env(&sandbox, TWO_HOSTS);
  let own = own_tree_on(&sandbox, "build-b", &project);
  set_shown_free(&sandbox, "build-b", 45 * GIB_KIB, 1);
  let removable = short_host_with_one_removable_build(&sandbox, "build-a");
  let run = run_runner(&env, &project, &["cargo", "build"]);
  assert_eq!(run.code, 87, "{}", run.describe());
  assert!(
    run.stderr.contains(
      "skipped build host build-a: free 205 GiB < floor 100 GiB + 120 GiB for running builds, no build directory left to remove"
    ),
    "{}",
    run.describe()
  );
  assert!(
    run.stderr.contains(
      "skipped build host build-b: free 165 GiB < floor 100 GiB + 120 GiB for running builds, no build directory left to remove"
    ),
    "{}",
    run.describe()
  );
  stop_text_is_printed(&run);
  host_auth_page_is_not_printed(&run);
  assert!(!removable.exists(), "host3 was not cleaned before the stop: {}", run.describe());
  assert!(own.exists(), "host0 removed its build directory when short: {}", run.describe());
  assert!(!exec_other_than_room(&ssh_log(&sandbox)), "a command ran with no room");
}

/// Plan 4.2, with ENABLE_BUILD_HOST_FAILOVER=0 and host3 with room: the run stays on host3 and host0 is never called.
fn pinned_host3_with_room_builds_on_host3_alone() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let mut env = build_env(&sandbox, TWO_HOSTS);
  env.insert("ENABLE_BUILD_HOST_FAILOVER".to_string(), "0".to_string());
  let run = run_runner(&env, &project, &["cargo", "build"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.contains("using build host build-a (free 1024 GiB, floor 100 GiB)"),
    "{}",
    run.describe()
  );
  assert!(!ssh_log(&sandbox).contains("build-b"), "the pinned run reached host0");
}

/// Plan 4.2, with ENABLE_BUILD_HOST_FAILOVER=0 and host3 still short after cleaning: the run stops with 87, names host0
/// for the rerun without the end-the-run text, and runs no command. host0 is only read, by a read-only room probe.
fn pinned_host3_short_after_cleaning_gives_87_and_names_host0_for_the_rerun() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let mut env = build_env(&sandbox, TWO_HOSTS);
  env.insert("ENABLE_BUILD_HOST_FAILOVER".to_string(), "0".to_string());
  let removable = short_host_with_one_removable_build(&sandbox, "build-a");
  let run = run_runner(&env, &project, &["cargo", "build"]);
  assert_eq!(run.code, 87, "{}", run.describe());
  assert!(
    run.stderr.contains(
      "skipped build host build-a: free 205 GiB < floor 100 GiB + 120 GiB for running builds, no build directory left to remove"
    ),
    "{}",
    run.describe()
  );
  rerun_names_host(&run, "build-b");
  stop_text_is_not_printed(&run);
  host_auth_page_is_not_printed(&run);
  assert!(!removable.exists(), "host3 was not cleaned before the stop: {}", run.describe());
  only_room_checks_reach(&ssh_log(&sandbox), "build-b");
  assert!(!exec_other_than_room(&ssh_log(&sandbox)), "a command ran with no room");
}

/// Plan 4.2, with ENABLE_BUILD_HOST_FAILOVER=0 and host3 a Tailscale login: the run stops with 86 and host0 is never
/// called.
fn pinned_host3_login_gives_86_and_never_reaches_host0() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let mut env = build_env(&sandbox, TWO_HOSTS);
  env.insert("ENABLE_BUILD_HOST_FAILOVER".to_string(), "0".to_string());
  login_on(&mut env, "build-a");
  let run = run_runner(&env, &project, &["cargo", "build"]);
  assert_eq!(run.code, 86, "{}", run.describe());
  assert!(
    run.stderr.contains("build-a: its Tailscale SSH approval is required"),
    "{}",
    run.describe()
  );
  stop_text_is_printed(&run);
  host_auth_page_is_printed(&run);
  assert!(!ssh_log(&sandbox).contains("build-b"), "the pinned run reached host0");
  assert!(!exec_other_than_room(&ssh_log(&sandbox)), "a command ran with no room");
}

/// Plan 4.2, with ENABLE_BUILD_HOST_FAILOVER=0 and host3 failing its check: the run stops with 87, names host0 for the
/// rerun without the end-the-run text, and runs no command. host0 is only read, by its check and a read-only room probe.
fn pinned_host3_unreachable_gives_87_and_names_host0_for_the_rerun() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let mut env = build_env(&sandbox, TWO_HOSTS);
  env.insert("ENABLE_BUILD_HOST_FAILOVER".to_string(), "0".to_string());
  unreachable_on(&mut env, "build-a");
  let run = run_runner(&env, &project, &["cargo", "build"]);
  assert_eq!(run.code, 87, "{}", run.describe());
  assert!(
    run.stderr.contains("build-a: its connectivity check failed (exit 7)"),
    "{}",
    run.describe()
  );
  rerun_names_host(&run, "build-b");
  stop_text_is_not_printed(&run);
  host_auth_page_is_not_printed(&run);
  only_room_checks_reach(&ssh_log(&sandbox), "build-b");
  assert!(!exec_other_than_room(&ssh_log(&sandbox)), "a command ran with no room");
}

/// Plan 4.2, with ENABLE_BUILD_HOST_FAILOVER=0, host3 short after cleaning and host0 short too: no host can take the run,
/// so the run stops with 87 and the end-the-run text, and names no host for a rerun.
fn pinned_host3_and_host0_short_gives_87_with_the_stop_text_and_no_rerun() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let mut env = build_env(&sandbox, TWO_HOSTS);
  env.insert("ENABLE_BUILD_HOST_FAILOVER".to_string(), "0".to_string());
  short_host_with_one_removable_build(&sandbox, "build-a");
  set_free_kib(&sandbox, "build-b", LOW_KIB);
  let run = run_runner(&env, &project, &["cargo", "build"]);
  assert_eq!(run.code, 87, "{}", run.describe());
  assert!(
    run.stderr.contains("skipped build host build-b: free 45 GiB < floor 100 GiB + 120 GiB"),
    "{}",
    run.describe()
  );
  stop_text_is_printed(&run);
  host_auth_page_is_not_printed(&run);
  assert!(!run.stderr.contains("REMOTE_RUN_BUILD_HOST="), "a rerun was named: {}", run.describe());
  assert!(!exec_other_than_room(&ssh_log(&sandbox)), "a command ran with no room");
}

/// The plan's outcome table (4.2) for the rows that no other test covers, from both start hosts, and its row for
/// ENABLE_BUILD_HOST_FAILOVER=0. Each row runs in its own sandbox, so no row's state reaches the next. The fixture's
/// `build-a` plays host3 (the first listed host, the one that cleans) and `build-b` plays host0 in these rows.
#[test]
#[ignore = "integration"]
fn the_outcome_table_rows_without_a_test_give_their_stated_result() {
  host3_short_after_cleaning_and_host0_login_gives_86();
  host3_short_after_cleaning_and_host0_unreachable_gives_87();
  host3_short_after_cleaning_and_host0_short_gives_87();
  host0_with_room_builds_on_host0_and_removes_nothing();
  host0_short_and_host3_login_gives_86();
  host0_short_and_host3_unreachable_gives_87();
  host0_short_and_host3_short_after_cleaning_gives_87();
  pinned_host3_with_room_builds_on_host3_alone();
  pinned_host3_short_after_cleaning_gives_87_and_names_host0_for_the_rerun();
  pinned_host3_login_gives_86_and_never_reaches_host0();
  pinned_host3_unreachable_gives_87_and_names_host0_for_the_rerun();
  pinned_host3_and_host0_short_gives_87_with_the_stop_text_and_no_rerun();
}

/// A pin to host0 (REMOTE_RUN_BUILD_HOST, failover off) with host0 short after cleaning: the refusal names host3, the
/// other listed host, for the rerun, and host3 is only read.
#[test]
#[ignore = "integration"]
fn a_refusal_of_a_host0_pin_names_host3_for_the_rerun() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let mut env = build_env(&sandbox, TWO_HOSTS);
  env.insert("ENABLE_BUILD_HOST_FAILOVER".to_string(), "0".to_string());
  env.insert("REMOTE_RUN_BUILD_HOST".to_string(), "build-b".to_string());
  short_host_with_one_removable_build(&sandbox, "build-b");
  let run = run_runner(&env, &project, &["cargo", "build"]);
  assert_eq!(run.code, 87, "{}", run.describe());
  rerun_names_host(&run, "build-a");
  stop_text_is_not_printed(&run);
  only_room_checks_reach(&ssh_log(&sandbox), "build-a");
  assert!(!exec_other_than_room(&ssh_log(&sandbox)), "a command ran with no room");
}

/// The rerun that a refusal names: the pin to build-b with build-b roomy, while build-a is short. The run builds on build-b
/// and never reaches build-a, so a timing pair run on the named host stays on it.
#[test]
#[ignore = "integration"]
fn the_rerun_that_a_refusal_names_builds_on_the_pinned_host_alone() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let mut env = build_env(&sandbox, TWO_HOSTS);
  env.insert("ENABLE_BUILD_HOST_FAILOVER".to_string(), "0".to_string());
  env.insert("REMOTE_RUN_BUILD_HOST".to_string(), "build-b".to_string());
  set_shown_free(&sandbox, "build-a", LOW_KIB, 0);
  let run = run_runner(&env, &project, &["cargo", "build"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("using build host build-b"), "{}", run.describe());
  let log = ssh_log(&sandbox);
  assert!(
    log.lines().any(|line| line.contains("build-b") && line.contains(" exec ")),
    "the build never ran on build-b: {log}"
  );
  assert!(
    !log.lines().any(|line| line.contains("build-a")),
    "the pinned rerun reached build-a: {log}"
  );
}

#[test]
#[ignore = "integration"]
fn a_zero_floor_removes_nothing_and_asks_no_build_host_for_room() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let off = "server:\n  public_url: https://charlie.example.test:18498\nremote_run:\n  hosts: [build-a, build-b]\n  min_free_gib: 0\n";
  let env = build_env(&sandbox, off);
  let now = now_epoch();
  let build = install_caller_tree(&sandbox, "build-a", "tree-a", now - 30 * 3600);
  set_shown_free(&sandbox, "build-a", 45 * GIB_KIB, 1);
  let run = run_runner(&env, &project, &["cargo", "build"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("using build host build-a"), "{}", run.describe());
  assert!(build.exists(), "a zero floor removed a build directory: {}", run.describe());
  let log = ssh_log(&sandbox);
  assert!(!log.contains("--make-room"), "a zero floor asked for room: {log}");
}

#[test]
#[ignore = "integration"]
fn a_claim_on_a_held_activity_lock_exits_2_at_once() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let name = tree_name(&project);
  let _lock = hold_tree_activity_lock(&base.join("trees").join(&name));
  let run = run_with_fake_build_home(&sandbox, &project);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("its activity lock is held"), "{}", run.describe());
  assert!(!base.join("tree-owners").join(&name).exists(), "a refused claim wrote its owner record");
}

/// While a command holds its tree's activity lock, a cleaning pass goes on: it skips the held tree as in use and removes
/// another tree's build directory. A claim for a different tree goes on too.
#[test]
#[ignore = "integration"]
fn a_held_tree_does_not_stall_another_trees_cleaning_or_claim() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let other = sandbox.dir("other-project");
  fs::write(other.join("file.txt"), "content\n").expect("write the other project file");
  let home = sandbox.root().join("build-home");
  let base = install_fake_build_home(&sandbox);
  let now = now_epoch();
  let held = install_room_tree(&base, "tree-held", &sandbox.dir("local-held"), now - 30 * 3600);
  let cleaned =
    install_room_tree(&base, "tree-other", &sandbox.dir("local-other"), now - 30 * 3600);
  let _lock = hold_tree_activity_lock(&base.join("trees").join("tree-held"));
  let hook = sandbox.root().join("no-hook.sh");
  fs::write(&hook, "").expect("write the empty hook");
  let env = room_env(&sandbox, &home, 45, 2, &hook);
  let mut cleaner = spawn_make_room(&env);
  let deadline = Instant::now() + Duration::from_secs(30);
  while cleaner.try_wait().expect("poll the make-room call").is_none() {
    assert!(
      Instant::now() < deadline,
      "the make-room call waited for another tree's activity lock"
    );
    thread::sleep(Duration::from_millis(50));
  }
  let run = cleaner.wait_with_output().expect("collect the make-room output");
  let stdout = String::from_utf8_lossy(&run.stdout);
  assert!(
    stdout.contains("removed=1 in_use=1"),
    "{stdout}\n{}",
    String::from_utf8_lossy(&run.stderr)
  );
  assert!(!cleaned.exists(), "the other tree kept its build directory: {stdout}");
  assert!(held.exists(), "the held tree lost its build directory: {stdout}");

  let claim = run_with_fake_build_home(&sandbox, &other);
  assert_eq!(claim.code, 0, "{}", claim.describe());
}

/// A tree of the caller host `host-a` under the stand-in build home's `base`, with a build directory, an owner record for
/// `local_root`, and a last use of `last_use`. Returns its build directory.
fn install_room_tree(base: &Path, name: &str, local_root: &Path, last_use: u64) -> PathBuf {
  let target = base.join("trees").join(name).join("rust/target");
  fs::create_dir_all(target.join("debug")).expect("the build directory");
  fs::write(target.join("debug/artifact"), "artifact\n").expect("the build artifact");
  fs::write(base.join("tree-owners").join(name), owner_record("host-a", local_root))
    .expect("the owner record");
  fs::create_dir_all(base.join("tree-last-use")).expect("the last-use directory");
  fs::write(base.join("tree-last-use").join(name), format!("{last_use}\n"))
    .expect("the last-use record");
  target
}

/// The environment of a direct make-room call against the stand-in home `home`. The fake df reports `free_gib` GiB plus
/// the `builds` build directories that the home holds, and runs the hook script `hook` at its second call.
fn room_env(sandbox: &Sandbox, home: &Path, free_gib: u64, builds: u64, hook: &Path) -> Env {
  sandbox.stub("df", FAKE_DF);
  let mut env = sandbox.env();
  env.insert("HOME".to_string(), home.display().to_string());
  env.insert("REMOTE_RUN_REMOTE_BASE".to_string(), "scripts/remote-run".to_string());
  env.insert(
    "FAKE_DF_KIB".to_string(),
    (GROWTH_KIB + free_gib * GIB_KIB + builds * TARGET_KIB).to_string(),
  );
  env.insert("FAKE_TARGET_KIB".to_string(), TARGET_KIB.to_string());
  env.insert("FAKE_DF_HOOK".to_string(), hook.display().to_string());
  env.insert("FAKE_DF_HOOK_AT".to_string(), "2".to_string());
  env.insert("FAKE_DF_COUNT".to_string(), sandbox.root().join("df-count").display().to_string());
  env.insert("BENCH_LOCK_FILE".to_string(), bench_lock_file(sandbox).display().to_string());
  env
}

/// Starts `remote-exec --make-room` for the caller host-a with a floor of 100 GiB, deleting, and no own tree.
fn spawn_make_room(env: &Env) -> Child {
  spawn_make_room_in_mode(env, "delete")
}

/// Starts `remote-exec --make-room` for the caller host-a with a floor of 100 GiB, in `mode`, and no own tree.
fn spawn_make_room_in_mode(env: &Env, mode: &str) -> Child {
  spawn_make_room_for(env, "-", mode)
}

/// Starts `remote-exec --make-room` for the caller host-a with a floor of 100 GiB, in `mode`, for the own tree `own`.
fn spawn_make_room_for(env: &Env, own: &str, mode: &str) -> Child {
  let floor = (100 * GIB_KIB).to_string();
  let mut command = Command::new("perl");
  command.arg(remote_exec_pl()).args([
    "--make-room",
    "host-a",
    floor.as_str(),
    own,
    mode,
    "3600",
    "unbounded",
  ]);
  command.env_clear();
  command.envs(env);
  command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
  command.spawn().expect("start the make-room call")
}

/// A df hook that holds a make-room call inside its first df read: it touches `held` when it starts, then waits for
/// `release` to appear, for at most 30 seconds. Returns the held and release paths and the hook's path.
fn hold_hook(sandbox: &Sandbox) -> (PathBuf, PathBuf, PathBuf) {
  let held = sandbox.root().join("held");
  let release = sandbox.root().join("release");
  let hook = sandbox.root().join("hold-hook.sh");
  fs::write(
    &hook,
    format!(
      "touch '{}'\nfor _ in $(seq 300); do [ -e '{}' ] && exit 0; sleep 0.1; done\n",
      held.display(),
      release.display()
    ),
  )
  .expect("write the hold hook");
  (held, release, hook)
}

/// Waits until `path` exists, failing the test after 10 seconds.
fn wait_for_file(path: &Path) {
  let deadline = Instant::now() + Duration::from_secs(10);
  while !path.exists() {
    assert!(Instant::now() < deadline, "{} never appeared", path.display());
    thread::sleep(Duration::from_millis(50));
  }
}

/// Waits for `child` to exit within `seconds`, failing the test otherwise, and returns its output.
fn finish_within(child: Child, seconds: u64) -> Output {
  let mut child = child;
  let deadline = Instant::now() + Duration::from_secs(seconds);
  while child.try_wait().expect("poll the call").is_none() {
    assert!(Instant::now() < deadline, "the call did not finish in {seconds} seconds");
    thread::sleep(Duration::from_millis(50));
  }
  child.wait_with_output().expect("collect the call output")
}

/// Starts `remote-exec --run-tree` for the tree at `tree`, running `argv` in its directory `relative`, with the output
/// piped.
fn spawn_driver(env: &Env, tree: &Path, relative: &str, argv: &[&str]) -> Child {
  let tree_text = tree.display().to_string();
  let mut raw = Vec::new();
  for field in [tree_text.as_str(), relative, ""].into_iter().chain(argv.iter().copied()) {
    raw.extend_from_slice(field.as_bytes());
    raw.push(0);
  }
  let payload = base64::engine::general_purpose::STANDARD.encode(raw);
  let mut command = Command::new("perl");
  command.arg(remote_exec_pl()).arg("--run-tree").arg(tree).arg(payload);
  command.env_clear();
  command.envs(env);
  command.stdout(Stdio::piped()).stderr(Stdio::piped());
  command.spawn().expect("start the driver")
}

/// Race 1: a build claims a tree after the cleaner listed the candidates and before it reaches that tree. The claim's
/// last-use write is what the hook makes, at the second df call, right after the first removal. The cleaner reads each
/// candidate's last use again under the owner lock, so the claimed tree keeps its build directory, and the cleaner goes
/// on to the next candidate.
#[test]
#[ignore = "integration"]
fn a_tree_claimed_after_the_cleaner_listed_it_keeps_its_build_directory() {
  let sandbox = Sandbox::new();
  let home = sandbox.root().join("build-home");
  let base = install_fake_build_home(&sandbox);
  let now = now_epoch();
  let oldest = install_room_tree(&base, "tree-a", &sandbox.dir("local-a"), now - 30 * 3600);
  let claimed = install_room_tree(&base, "tree-b", &sandbox.dir("local-b"), now - 20 * 3600);
  let newest = install_room_tree(&base, "tree-c", &sandbox.dir("local-c"), now - 3600);
  let claim = sandbox.root().join("claim-hook.sh");
  fs::write(
    &claim,
    format!("printf '%s\\n' '{now}' > '{}'\n", base.join("tree-last-use/tree-b").display()),
  )
  .expect("write the claim hook");
  let env = room_env(&sandbox, &home, 45, 3, &claim);
  let run = spawn_make_room(&env).wait_with_output().expect("wait for the make-room call");
  let stdout = String::from_utf8_lossy(&run.stdout);
  let stderr = String::from_utf8_lossy(&run.stderr);
  assert_eq!(run.status.code(), Some(0), "stdout: {stdout}\nstderr: {stderr}");
  assert!(
    stdout.contains(" removed=2 in_use=0 recent=1"),
    "the claimed tree was not seen as recent: {stdout}\n{stderr}"
  );
  assert!(!oldest.exists() && !newest.exists(), "a tree past the claim stayed: {stdout}\n{stderr}");
  assert!(claimed.exists(), "the claimed tree lost its build directory: {stdout}\n{stderr}");
}

/// Race 2: a command arrives while the cleaner deletes its tree's build directory. The hook runs right after the removal,
/// with the owner lock and the tree's activity lock still held, and holds the cleaner there until the test has started
/// the command's check. The check waits for the owner lock, so the command passes its check and its claim only after
/// the removal, and then it runs in the tree, which the claim keeps.
#[test]
#[ignore = "integration"]
fn a_command_that_arrives_during_a_deletion_waits_and_then_succeeds() {
  let sandbox = Sandbox::new();
  let home = sandbox.root().join("build-home");
  let base = install_fake_build_home(&sandbox);
  let now = now_epoch();
  let local_root = sandbox.dir("local-a");
  let deleted = install_room_tree(&base, "tree-a", &local_root, now - 30 * 3600);
  install_room_tree(&base, "tree-c", &sandbox.dir("local-c"), now - 3600);
  let deleting = sandbox.root().join("deleting");
  let arrived = sandbox.root().join("arrived");
  let hook = sandbox.root().join("driver-hook.sh");
  fs::write(
    &hook,
    format!(
      "touch '{}'\nfor _ in $(seq 300); do [ -e '{}' ] && exit 0; sleep 0.1; done\n",
      deleting.display(),
      arrived.display()
    ),
  )
  .expect("write the driver hook");
  let env = room_env(&sandbox, &home, 45, 2, &hook);
  let cleaner = spawn_make_room(&env);
  let deadline = Instant::now() + Duration::from_secs(10);
  while !deleting.exists() {
    assert!(Instant::now() < deadline, "the cleaner never reached the deletion");
    thread::sleep(Duration::from_millis(50));
  }
  assert!(!deleted.exists(), "the build directory is still there during its deletion");

  let tree = base.join("trees/tree-a");
  let tree_text = tree.display().to_string();
  let encoded_root =
    base64::engine::general_purpose::STANDARD.encode(local_root.display().to_string());
  let mut check = Command::new("perl");
  check.arg(remote_exec_pl()).args([
    "--check-tree",
    "host-a",
    tree_text.as_str(),
    encoded_root.as_str(),
  ]);
  check.env_clear();
  check.envs(&env);
  check.stdout(Stdio::piped()).stderr(Stdio::piped());
  let mut check = check.spawn().expect("start the check");
  thread::sleep(Duration::from_secs(1));
  assert!(
    check.try_wait().expect("poll the check").is_none(),
    "the check ran while the cleaner held the owner lock"
  );
  fs::write(&arrived, "").expect("release the cleaner");

  let cleaned = cleaner.wait_with_output().expect("wait for the make-room call");
  assert_eq!(
    cleaned.status.code(),
    Some(0),
    "the make-room call failed: {}",
    String::from_utf8_lossy(&cleaned.stderr)
  );
  let checked = check.wait_with_output().expect("wait for the check");
  let checked_stderr = String::from_utf8_lossy(&checked.stderr);
  assert_eq!(checked.status.code(), Some(0), "{checked_stderr}");
  assert_eq!(String::from_utf8_lossy(&checked.stdout).trim(), "ready", "{checked_stderr}");
  let mut claim = Command::new("perl");
  claim.arg(remote_exec_pl()).args([
    "--claim-tree",
    "host-a",
    tree_text.as_str(),
    encoded_root.as_str(),
  ]);
  claim.env_clear();
  claim.envs(&env);
  let claimed = harness::run(&mut claim);
  assert_eq!(claimed.code, 0, "{}", claimed.describe());

  let driven = spawn_driver(&env, &tree, "", &["echo", "remote"])
    .wait_with_output()
    .expect("wait for the driver");
  let driven_stderr = String::from_utf8_lossy(&driven.stderr);
  assert_eq!(driven.status.code(), Some(0), "{driven_stderr}");
  assert!(
    String::from_utf8_lossy(&driven.stdout).contains("remote"),
    "the command did not run: {driven_stderr}"
  );
}

/// A command without cargo in its existing tree starts no cleaning, with the hourly sweep off: its call's sweep makes no
/// room on the build host, so the tree's build directory stays, even though the host is below the floor.
#[test]
#[ignore = "integration"]
fn a_command_without_cargo_in_its_existing_tree_removes_no_build_directory() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let root = fs::canonicalize(&project).expect("canonicalize the project");
  let name = tree_name(&project);
  let target = install_built_tree(
    &sandbox,
    "build-a",
    &name,
    &owner_record("host-a", &root),
    now_epoch() - 30 * 3600,
  );
  let mut env = build_env(&sandbox, TWO_HOSTS);
  env.insert("ENABLE_HOURLY_TREE_SWEEP".to_string(), "0".to_string());
  set_shown_free(&sandbox, "build-a", 45 * GIB_KIB, 1);
  set_shown_free(&sandbox, "build-b", 45 * GIB_KIB, 0);

  let run = run_runner(&env, &project, &["echo", "remote"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.contains("its tree was used last; no room check"),
    "the command did not go to its tree's host: {}",
    run.describe()
  );
  assert!(target.exists(), "a command without cargo removed a build directory: {}", run.describe());
  assert!(!ssh_log(&sandbox).contains("--make-room"), "a command without cargo asked for room");
  assert!(build_log(&sandbox, "build-a").is_empty(), "the build directory log has a row");
}

#[test]
#[ignore = "integration"]
fn a_command_without_cargo_and_no_host_with_its_tree_removes_no_build_directory() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let env = build_env(&sandbox, TWO_HOSTS);
  let now = now_epoch();
  // The first listed host is below the floor and holds two build directories that the cleaner could remove, and no
  // host has this run's tree. A run that removed them would reach the floor on that host.
  let first = install_caller_tree(&sandbox, "build-a", "tree-a", now - 30 * 3600);
  let second = install_caller_tree(&sandbox, "build-a", "tree-b", now - 31 * 3600);
  set_shown_free(&sandbox, "build-a", 45 * GIB_KIB, 2);

  let run = run_runner(&env, &project, &["echo", "remote"]);

  assert!(
    first.exists() && second.exists(),
    "a command without cargo removed a build directory: {}",
    run.describe()
  );
  let log = ssh_log(&sandbox);
  assert!(!log.contains("--make-room"), "a command without cargo asked for room: {log}");
  assert!(build_log(&sandbox, "build-a").is_empty(), "the build directory log has a row");
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.contains("using build host build-a") && run.stderr.contains("no room check ran"),
    "the first listed host was not named with its no-room-check reason: {}",
    run.describe()
  );
}

/// The cleaner removes only the trees that a current owner record names for the caller host. A tree of another caller
/// host, a tree without an owner record and a tree with a legacy path-only record each keep their build directory,
/// though each was last used 30 hours ago. The one tree that the rule admits is removed and the host stays short, so the
/// cleaner reaches each kept tree and still passes it over.
#[test]
#[ignore = "integration"]
fn the_cleaner_keeps_a_tree_of_another_host_a_recordless_tree_and_a_legacy_tree() {
  let sandbox = Sandbox::new();
  let home = sandbox.root().join("build-home");
  let base = install_fake_build_home(&sandbox);
  let now = now_epoch();
  let removable =
    install_room_tree(&base, "tree-removable", &sandbox.dir("local-removable"), now - 30 * 3600);
  let other_root = sandbox.dir("local-other-host");
  let other_host = install_room_tree(&base, "tree-other-host", &other_root, now - 30 * 3600);
  fs::write(base.join("tree-owners/tree-other-host"), owner_record("host-b", &other_root))
    .expect("the other host's owner record");
  let recordless =
    install_room_tree(&base, "tree-recordless", &sandbox.dir("local-recordless"), now - 30 * 3600);
  fs::remove_file(base.join("tree-owners/tree-recordless")).expect("remove the owner record");
  let legacy_root = sandbox.dir("local-legacy");
  let legacy = install_room_tree(&base, "tree-legacy", &legacy_root, now - 30 * 3600);
  fs::write(base.join("tree-owners/tree-legacy"), format!("{}\n", legacy_root.display()))
    .expect("the legacy owner record");
  let hook = sandbox.root().join("no-hook.sh");
  fs::write(&hook, "").expect("write the empty hook");
  // Four build directories hold 160 GiB, so 45 GiB free shows with all four counted as used. Removing the one
  // removable tree leaves 85 GiB above the reserve, still short of the 100 GiB floor.
  let env = room_env(&sandbox, &home, 45, 4, &hook);
  let run = spawn_make_room(&env).wait_with_output().expect("wait for the make-room call");
  let stdout = String::from_utf8_lossy(&run.stdout);
  let stderr = String::from_utf8_lossy(&run.stderr);
  assert_eq!(run.status.code(), Some(0), "stdout: {stdout}\nstderr: {stderr}");
  assert!(
    stdout.contains("make-room: short free_kib=214958080 removed=1 in_use=0 recent=0"),
    "{stdout}\n{stderr}"
  );
  assert!(!removable.exists(), "the removable tree kept its build directory: {stdout}");
  assert!(
    other_host.exists(),
    "the tree of another caller host lost its build directory: {stdout}\n{stderr}"
  );
  assert!(
    recordless.exists(),
    "the tree without an owner record lost its build directory: {stdout}\n{stderr}"
  );
  assert!(
    legacy.exists(),
    "the tree with a legacy owner record lost its build directory: {stdout}\n{stderr}"
  );
}

/// Cargo's cache marker, which cargo writes into a target directory it creates.
const CACHEDIR_TAG: &str = concat!(
  "Signature: 8a477f597d28d172789f06886806bc55\n",
  "# This file is a cache directory tag created by cargo.\n",
);

/// Makes the build tree `name` of the caller host-a under the stand-in home's `base`, whose only build directory is
/// `target` at the tree's root. The directory holds an artifact, and `cachedir_tag` writes cargo's CACHEDIR.TAG
/// into it. The tree also has a source file and a source directory. Returns the build directory.
fn install_root_target_tree(
  base: &Path,
  name: &str,
  local_root: &Path,
  last_use: u64,
  cachedir_tag: bool,
) -> PathBuf {
  let tree = base.join("trees").join(name);
  let target = tree.join("target");
  fs::create_dir_all(target.join("debug")).expect("the build directory");
  fs::write(target.join("debug/artifact"), "artifact\n").expect("the build artifact");
  if cachedir_tag {
    fs::write(target.join("CACHEDIR.TAG"), CACHEDIR_TAG).expect("the cache marker");
  }
  fs::create_dir_all(tree.join("src")).expect("the source directory");
  fs::write(tree.join("Cargo.toml"), "[package]\n").expect("the source file");
  fs::write(tree.join("src/main.rs"), "fn main() {}\n").expect("the source file");
  fs::write(base.join("tree-owners").join(name), owner_record("host-a", local_root))
    .expect("the owner record");
  fs::create_dir_all(base.join("tree-last-use")).expect("the last-use directory");
  fs::write(base.join("tree-last-use").join(name), format!("{last_use}\n"))
    .expect("the last-use record");
  target
}

/// An empty hook for `room_env`: it runs nothing at the second df call.
fn empty_hook(sandbox: &Sandbox) -> PathBuf {
  let hook = sandbox.root().join("no-hook.sh");
  fs::write(&hook, "").expect("write the empty hook");
  hook
}

/// A tree whose only build directory is `target` at its root, holding cargo's CACHEDIR.TAG, is given to the clean when
/// its host is below the floor. The removal takes that directory and no other part of the tree, and its row names the
/// path as <tree>/target.
#[test]
#[ignore = "integration"]
fn a_root_target_with_cachedir_tag_is_removed_and_the_rest_of_its_tree_stays() {
  let sandbox = Sandbox::new();
  let home = sandbox.root().join("build-home");
  let base = install_fake_build_home(&sandbox);
  let target = install_root_target_tree(
    &base,
    "tree-a",
    &sandbox.dir("local-a"),
    now_epoch() - 30 * 3600,
    true,
  );
  // 65 GiB free, with the build directory counted as used, shows 65 GiB. Removing it leaves 105 GiB, past the floor.
  let env = room_env(&sandbox, &home, 65, 1, &empty_hook(&sandbox));
  let run = spawn_make_room(&env).wait_with_output().expect("wait for the make-room call");
  let stdout = String::from_utf8_lossy(&run.stdout);
  let stderr = String::from_utf8_lossy(&run.stderr);
  assert_eq!(run.status.code(), Some(0), "stdout: {stdout}\nstderr: {stderr}");
  assert!(stdout.starts_with("make-room: enough "), "{stdout}\n{stderr}");
  assert!(stdout.contains(" removed=1 in_use=0 recent=0"), "{stdout}\n{stderr}");
  assert!(stderr.contains("deleted tree-a/target"), "{stdout}\n{stderr}");
  assert!(!target.exists(), "the root target kept its build directory: {stdout}\n{stderr}");
  let tree = base.join("trees/tree-a");
  assert!(
    tree.join("Cargo.toml").exists() && tree.join("src/main.rs").exists(),
    "the removal took the tree's sources: {stdout}\n{stderr}"
  );
  let log = fs::read_to_string(base.join("build-dirs.log")).expect("read the build directory log");
  assert!(log.contains("\tdelete\ttree-a/target\t"), "{log}");
  assert!(log.lines().last().is_some_and(|line| line.contains("\tenough\t")), "{log}");
}

/// A `target` at a tree's root without CACHEDIR.TAG may be the repository's own source directory, so the clean keeps it
/// with its files, and the host stays short.
#[test]
#[ignore = "integration"]
fn a_root_target_without_cachedir_tag_is_kept() {
  let sandbox = Sandbox::new();
  let home = sandbox.root().join("build-home");
  let base = install_fake_build_home(&sandbox);
  let target = install_root_target_tree(
    &base,
    "tree-a",
    &sandbox.dir("local-a"),
    now_epoch() - 30 * 3600,
    false,
  );
  let env = room_env(&sandbox, &home, 45, 1, &empty_hook(&sandbox));
  let run = spawn_make_room(&env).wait_with_output().expect("wait for the make-room call");
  let stdout = String::from_utf8_lossy(&run.stdout);
  let stderr = String::from_utf8_lossy(&run.stderr);
  assert_eq!(run.status.code(), Some(0), "stdout: {stdout}\nstderr: {stderr}");
  assert!(stdout.starts_with("make-room: short "), "{stdout}\n{stderr}");
  assert!(stdout.contains(" removed=0 in_use=0 recent=0"), "{stdout}\n{stderr}");
  assert!(
    target.join("debug/artifact").exists(),
    "a root target without a marker lost its files: {stdout}\n{stderr}"
  );
  let log = fs::read_to_string(base.join("build-dirs.log")).expect("read the build directory log");
  assert!(!log.contains("\tdelete\t"), "{log}");
}

/// A root `target` whose CACHEDIR.TAG is a symlink does not hold cargo's marker file: the link may name any file, so the
/// clean keeps the directory with its files, and the host stays short.
#[test]
#[ignore = "integration"]
fn a_root_target_whose_cachedir_tag_is_a_symlink_is_kept() {
  let sandbox = Sandbox::new();
  let home = sandbox.root().join("build-home");
  let base = install_fake_build_home(&sandbox);
  let target = install_root_target_tree(
    &base,
    "tree-a",
    &sandbox.dir("local-a"),
    now_epoch() - 30 * 3600,
    false,
  );
  let marker = sandbox.root().join("elsewhere-CACHEDIR.TAG");
  fs::write(&marker, CACHEDIR_TAG).expect("write the marker elsewhere");
  std::os::unix::fs::symlink(&marker, target.join("CACHEDIR.TAG")).expect("link the cache marker");
  // 65 GiB free with the build directory counted as used shows 65 GiB, so a removal would reach the floor.
  let env = room_env(&sandbox, &home, 65, 1, &empty_hook(&sandbox));
  let run = spawn_make_room(&env).wait_with_output().expect("wait for the make-room call");
  let stdout = String::from_utf8_lossy(&run.stdout);
  let stderr = String::from_utf8_lossy(&run.stderr);
  assert_eq!(run.status.code(), Some(0), "stdout: {stdout}\nstderr: {stderr}");
  assert!(stdout.starts_with("make-room: short "), "{stdout}\n{stderr}");
  assert!(stdout.contains(" removed=0 in_use=0 recent=0"), "{stdout}\n{stderr}");
  assert!(
    target.join("debug/artifact").exists(),
    "a root target with a symlinked marker lost its files: {stdout}\n{stderr}"
  );
  assert!(
    fs::symlink_metadata(target.join("CACHEDIR.TAG"))
      .expect("stat the marker link")
      .file_type()
      .is_symlink(),
    "the clean removed the marker link: {stdout}\n{stderr}"
  );
  let log = fs::read_to_string(base.join("build-dirs.log")).expect("read the build directory log");
  assert!(!log.contains("\tdelete\t"), "{log}");
}

#[test]
#[ignore = "integration"]
fn cleaning_skips_a_symlinked_tree_or_build_directory_parent() {
  let sandbox = Sandbox::new();
  let home = sandbox.root().join("build-home");
  let base = install_fake_build_home(&sandbox);
  for name in ["linked-tree", "linked-rust"] {
    let target = install_room_tree(&base, name, &sandbox.dir(name), now_epoch() - 3600);
    let parent = target.parent().unwrap();
    let link = if name == "linked-tree" { parent.parent().unwrap() } else { parent };
    let elsewhere = sandbox.root().join(format!("outside-{name}"));
    fs::rename(link, &elsewhere).unwrap();
    std::os::unix::fs::symlink(elsewhere, link).unwrap();
  }
  let env = room_env(&sandbox, &home, 45, 0, &empty_hook(&sandbox));
  let run = spawn_make_room(&env).wait_with_output().unwrap();
  assert!(run.status.success(), "{run:?}");
  for name in ["linked-tree", "linked-rust"] {
    assert!(base.join("trees").join(name).join("rust/target/debug/artifact").exists(), "{run:?}");
  }
}

/// A root `target` that is a symlink names a directory elsewhere. The clean keeps the link and the directory it names.
#[test]
#[ignore = "integration"]
fn a_symlinked_root_target_is_kept_with_the_directory_it_names() {
  let sandbox = Sandbox::new();
  let home = sandbox.root().join("build-home");
  let base = install_fake_build_home(&sandbox);
  let target = install_root_target_tree(
    &base,
    "tree-a",
    &sandbox.dir("local-a"),
    now_epoch() - 30 * 3600,
    true,
  );
  let elsewhere = sandbox.root().join("elsewhere");
  fs::rename(&target, &elsewhere).expect("move the build directory out of the tree");
  std::os::unix::fs::symlink(&elsewhere, &target).expect("link the root target");
  // The link is not a directory, so the fake df counts no build directory: 45 GiB free shows 45 GiB.
  let env = room_env(&sandbox, &home, 45, 0, &empty_hook(&sandbox));
  let run = spawn_make_room(&env).wait_with_output().expect("wait for the make-room call");
  let stdout = String::from_utf8_lossy(&run.stdout);
  let stderr = String::from_utf8_lossy(&run.stderr);
  assert_eq!(run.status.code(), Some(0), "stdout: {stdout}\nstderr: {stderr}");
  assert!(stdout.contains(" removed=0 in_use=0 recent=0"), "{stdout}\n{stderr}");
  assert!(
    fs::symlink_metadata(&target).expect("stat the root target link").file_type().is_symlink(),
    "the clean removed the root target link: {stdout}\n{stderr}"
  );
  assert!(
    elsewhere.join("CACHEDIR.TAG").exists() && elsewhere.join("debug/artifact").exists(),
    "the clean removed the directory the link names: {stdout}\n{stderr}"
  );
}

/// A process working in a tree's root `target` keeps the tree in use, so the clean keeps the directory.
#[test]
#[ignore = "integration"]
fn a_root_target_in_use_by_a_process_is_kept() {
  let sandbox = Sandbox::new();
  let home = sandbox.root().join("build-home");
  let base = install_fake_build_home(&sandbox);
  let target = install_root_target_tree(
    &base,
    "tree-a",
    &sandbox.dir("local-a"),
    now_epoch() - 30 * 3600,
    true,
  );
  let mut user = spawn_build_user("cwd", &target, &base.join("trees/tree-a"));
  let env = room_env(&sandbox, &home, 65, 1, &empty_hook(&sandbox));
  let run = spawn_make_room(&env).wait_with_output().expect("wait for the make-room call");
  user.kill().expect("stop the build user");
  user.wait().expect("reap the build user");
  let stdout = String::from_utf8_lossy(&run.stdout);
  let stderr = String::from_utf8_lossy(&run.stderr);
  assert_eq!(run.status.code(), Some(0), "stdout: {stdout}\nstderr: {stderr}");
  assert!(stdout.contains(" removed=0 in_use=1 recent=0"), "{stdout}\n{stderr}");
  assert!(target.exists(), "a root target in use was removed: {stdout}\n{stderr}");
}

/// A tree used in the last 10 minutes keeps its root target, however far its host is below the floor.
#[test]
#[ignore = "integration"]
fn a_root_target_of_a_tree_used_in_the_last_ten_minutes_is_kept() {
  let sandbox = Sandbox::new();
  let home = sandbox.root().join("build-home");
  let base = install_fake_build_home(&sandbox);
  let target =
    install_root_target_tree(&base, "tree-a", &sandbox.dir("local-a"), now_epoch() - 60, true);
  let env = room_env(&sandbox, &home, 65, 1, &empty_hook(&sandbox));
  let run = spawn_make_room(&env).wait_with_output().expect("wait for the make-room call");
  let stdout = String::from_utf8_lossy(&run.stdout);
  let stderr = String::from_utf8_lossy(&run.stderr);
  assert_eq!(run.status.code(), Some(0), "stdout: {stdout}\nstderr: {stderr}");
  assert!(stdout.contains(" removed=0 in_use=0 recent=1"), "{stdout}\n{stderr}");
  assert!(
    target.exists(),
    "a root target used in the last 10 minutes was removed: {stdout}\n{stderr}"
  );
}

/// At the floor the clean removes nothing, a root target included.
#[test]
#[ignore = "integration"]
fn nothing_is_removed_at_the_floor_with_a_root_target() {
  let sandbox = Sandbox::new();
  let home = sandbox.root().join("build-home");
  let base = install_fake_build_home(&sandbox);
  let target = install_root_target_tree(
    &base,
    "tree-a",
    &sandbox.dir("local-a"),
    now_epoch() - 30 * 3600,
    true,
  );
  // The one build directory counted as used leaves exactly the floor and the growth reserve free.
  let env = room_env(&sandbox, &home, 100, 1, &empty_hook(&sandbox));
  let run = spawn_make_room(&env).wait_with_output().expect("wait for the make-room call");
  let stdout = String::from_utf8_lossy(&run.stdout);
  let stderr = String::from_utf8_lossy(&run.stderr);
  assert_eq!(run.status.code(), Some(0), "stdout: {stdout}\nstderr: {stderr}");
  assert!(
    stdout
      .contains(&format!("make-room: enough free_kib={} removed=0", GROWTH_KIB + 100 * GIB_KIB)),
    "{stdout}\n{stderr}"
  );
  assert!(target.exists(), "the clean removed a root target at the floor: {stdout}\n{stderr}");
  let log = fs::read_to_string(base.join("build-dirs.log")).expect("read the build directory log");
  assert!(!log.contains("\tdelete\t"), "{log}");
}

/// The dry run lists a root target that a removal would delete, and it removes nothing and writes no log row.
#[test]
#[ignore = "integration"]
fn the_dry_run_lists_a_root_target_and_removes_nothing() {
  let sandbox = Sandbox::new();
  let home = sandbox.root().join("build-home");
  let base = install_fake_build_home(&sandbox);
  let target = install_root_target_tree(
    &base,
    "tree-a",
    &sandbox.dir("local-a"),
    now_epoch() - 30 * 3600,
    true,
  );
  let env = room_env(&sandbox, &home, 65, 1, &empty_hook(&sandbox));
  let run =
    spawn_make_room_in_mode(&env, "dry-run").wait_with_output().expect("wait for the dry run");
  let stdout = String::from_utf8_lossy(&run.stdout);
  let stderr = String::from_utf8_lossy(&run.stderr);
  assert_eq!(run.status.code(), Some(0), "stdout: {stdout}\nstderr: {stderr}");
  assert!(
    stdout
      .lines()
      .any(|line| line.starts_with("would-delete tree-a/target ") && line.ends_with(" MiB")),
    "{stdout}\n{stderr}"
  );
  assert!(stdout.contains(" removed=1 in_use=0 recent=0"), "{stdout}\n{stderr}");
  assert!(target.exists(), "a dry run removed the root target: {stdout}\n{stderr}");
  assert!(!base.join("build-dirs.log").exists(), "a dry run wrote the build directory log");
}

/// Two delete-mode make-room calls for the same own tree take turns on the build host: while the first holds the
/// room inside its first free-space read, the second does not finish or delete; after the first reaches the floor,
/// the second re-reads the free space and reports enough with removed=0.
#[test]
#[ignore = "integration"]
fn same_tree_make_room_calls_do_not_clean_concurrently() {
  let sandbox = Sandbox::new();
  let home = sandbox.root().join("build-home");
  let base = install_fake_build_home(&sandbox);
  for name in ["alpha", "beta", "gamma"] {
    install_room_tree(&base, name, &sandbox.dir(&format!("local-{name}")), now_epoch() - 30 * 3600);
  }
  let (held, release, hook) = hold_hook(&sandbox);
  let mut env = room_env(&sandbox, &home, 1, 3, &hook);
  env.insert("FAKE_DF_HOOK_AT".to_string(), "1".to_string());

  // The first call holds inside its first free-space read, before its first removal decision.
  let first = spawn_make_room_for(&env, "own-a", "delete");
  wait_for_file(&held);

  // The second call for the same own tree waits on the room lock: it must not finish or delete while the first holds.
  let mut second = spawn_make_room_for(&env, "own-a", "delete");
  let settle = Instant::now() + Duration::from_secs(3);
  while Instant::now() < settle {
    assert!(
      second.try_wait().expect("poll the second call").is_none(),
      "the second same-tree call finished while the first held the room"
    );
    thread::sleep(Duration::from_millis(50));
  }
  for name in ["alpha", "beta", "gamma"] {
    assert!(
      base.join("trees").join(name).join("rust/target").is_dir(),
      "{name} lost its build directory while the first call held the room"
    );
  }

  // Released, the first call removes until the floor; the second then re-reads the space and removes nothing.
  fs::write(&release, b"").expect("release the first call");
  let first_run = finish_within(first, 30);
  let first_stdout = String::from_utf8_lossy(&first_run.stdout);
  let first_stderr = String::from_utf8_lossy(&first_run.stderr);
  assert!(first_run.status.success(), "{first_stdout}\n{first_stderr}");
  assert!(
    first_stdout.contains("make-room: enough") && first_stdout.contains("removed=3"),
    "{first_stdout}"
  );
  let second_run = finish_within(second, 30);
  let second_stdout = String::from_utf8_lossy(&second_run.stdout);
  let second_stderr = String::from_utf8_lossy(&second_run.stderr);
  assert!(second_run.status.success(), "{second_stdout}\n{second_stderr}");
  assert!(
    second_stdout.contains("make-room: enough") && second_stdout.contains("removed=0"),
    "the waiting call must re-read the space and remove nothing: {second_stdout}"
  );
  assert!(!second_stderr.contains("deleted"), "the waiting call deleted: {second_stderr}");
  assert!(
    base.join("make-room-locks").join("own-a.lock").is_file(),
    "the same-tree calls left no room lock keyed by their own tree"
  );
}

/// Two delete-mode make-room calls for different own trees are not serialized: while the first holds its room, the
/// second runs its whole pass.
#[test]
#[ignore = "integration"]
fn different_tree_make_room_calls_are_not_serialized() {
  let sandbox = Sandbox::new();
  let home = sandbox.root().join("build-home");
  let base = install_fake_build_home(&sandbox);
  for name in ["alpha", "beta", "gamma"] {
    install_room_tree(&base, name, &sandbox.dir(&format!("local-{name}")), now_epoch() - 30 * 3600);
  }
  let (held, release, hook) = hold_hook(&sandbox);
  let mut env = room_env(&sandbox, &home, 1, 3, &hook);
  env.insert("FAKE_DF_HOOK_AT".to_string(), "1".to_string());

  let mut first = spawn_make_room_for(&env, "own-a", "delete");
  wait_for_file(&held);
  let second = spawn_make_room_for(&env, "own-b", "delete");
  let second_run = finish_within(second, 30);
  let second_stdout = String::from_utf8_lossy(&second_run.stdout);
  let second_stderr = String::from_utf8_lossy(&second_run.stderr);
  assert!(second_run.status.success(), "{second_stdout}\n{second_stderr}");
  assert!(
    second_stdout.contains("make-room: enough") && second_stdout.contains("removed=3"),
    "the different-tree call did not run its pass: {second_stdout}"
  );
  assert!(
    first.try_wait().expect("poll the first call").is_none(),
    "the first call finished while it was held"
  );
  assert!(
    base.join("make-room-locks").join("own-a.lock").is_file()
      && base.join("make-room-locks").join("own-b.lock").is_file(),
    "the two own trees did not each take a room lock keyed by their name"
  );
  fs::write(&release, b"").expect("release the first call");
  let first_run = finish_within(first, 30);
  assert!(first_run.status.success(), "{}", String::from_utf8_lossy(&first_run.stderr));
}

/// A make-room call killed while it holds the room lock releases it: a later same-tree call runs its pass.
#[test]
#[ignore = "integration"]
fn a_killed_make_room_holder_releases_the_room_lock() {
  let sandbox = Sandbox::new();
  let home = sandbox.root().join("build-home");
  let base = install_fake_build_home(&sandbox);
  for name in ["alpha", "beta", "gamma"] {
    install_room_tree(&base, name, &sandbox.dir(&format!("local-{name}")), now_epoch() - 30 * 3600);
  }
  let (held, release, hook) = hold_hook(&sandbox);
  let mut env = room_env(&sandbox, &home, 1, 3, &hook);
  env.insert("FAKE_DF_HOOK_AT".to_string(), "1".to_string());

  let mut first = spawn_make_room_for(&env, "own-a", "delete");
  wait_for_file(&held);
  first.kill().expect("kill the first call");
  fs::write(&release, b"").expect("release the orphaned hook");
  let _ = first.wait_with_output().expect("reap the first call");

  // The kernel released the room lock with the holder: a later same-tree call runs its whole pass.
  let second = spawn_make_room_for(&env, "own-a", "delete");
  let second_run = finish_within(second, 30);
  let second_stdout = String::from_utf8_lossy(&second_run.stdout);
  let second_stderr = String::from_utf8_lossy(&second_run.stderr);
  assert!(second_run.status.success(), "{second_stdout}\n{second_stderr}");
  assert!(
    second_stdout.contains("make-room: enough") && second_stdout.contains("removed=3"),
    "the later same-tree call did not run its pass: {second_stdout}"
  );
  assert!(
    base.join("make-room-locks").join("own-a.lock").is_file(),
    "the same-tree calls left no room lock keyed by their own tree"
  );
}

/// The remote calls that a sweep makes while it keeps `trees` aged trees of a live local root. Each tree has an
/// untracked file, so the sweep keeps it as dirty: no tree is removed, and the count shows how the calls scale with the
/// kept trees.
fn sweep_calls_with_kept_trees(trees: usize) -> usize {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  fs::create_dir_all(base.join("tree-last-use")).expect("the last-use directory");
  for index in 0..trees {
    let name = format!("kept-tree-{index}");
    let root = sandbox.dir(&format!("kept-owner-{index}"));
    let tree = base.join("trees").join(&name);
    fs::create_dir_all(&tree).expect("the kept tree");
    fs::write(tree.join("tracked.txt"), "committed\n").expect("the tracked file");
    make_git_repo(&tree);
    fs::write(tree.join("untracked.txt"), "work in progress\n").expect("the untracked file");
    fs::write(base.join("tree-owners").join(&name), owner_record("host-a", &root))
      .expect("the kept owner record");
    fs::write(base.join("tree-last-use").join(&name), "0\n").expect("the aged last-use record");
  }
  let mut env = fake_build_home_env(&sandbox);
  env.insert("REMOTE_RUN_TREE_RETENTION_DAYS".to_string(), "1".to_string());
  let run = run_runner(&env, &project, &["--sweep"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  for index in 0..trees {
    assert!(base.join("trees").join(format!("kept-tree-{index}")).is_dir(), "{}", run.describe());
  }
  ssh_log(&sandbox).lines().count()
}

#[test]
#[ignore = "integration"]
fn the_sweep_calls_do_not_grow_with_the_number_of_kept_trees() {
  let two = sweep_calls_with_kept_trees(2);
  let six = sweep_calls_with_kept_trees(6);
  assert_eq!(
    two, six,
    "the sweep's remote calls grew with its kept trees: 2 trees made {two}, 6 trees made {six}"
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
    let run = run_runner(&env, &project, &["cargo", "build"]);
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
  assert!(!exec_other_than_room(&log), "a command ran on a host without its toolchain: {log}");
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
) -> Run {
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

/// Runs `echo remote` from `project` on the fake ssh and rsync, with the step that `login` names meeting a login link:
/// FAKE_UPLOAD_LOGIN the upload, FAKE_COPY_BACK_LOGIN the copy-back, FAKE_COMMAND_LINK the command. The command exits with
/// `remote_status`.
fn run_with_login_at(sandbox: &Sandbox, project: &Path, login: &str, remote_status: &str) -> Run {
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(sandbox);
  let mut env = run_env(sandbox, CONFIG);
  env.insert("FAKE_REMOTE_STATUS".to_string(), remote_status.to_string());
  env.insert(login.to_string(), "1".to_string());
  run_runner(&env, project, &["echo", "remote"])
}

/// A login link that stops the upload exits 86 with the stop text and the `/host-auth` page, and the command never runs.
#[test]
#[ignore = "integration"]
fn a_login_link_during_the_upload_gives_86_and_the_stop_text() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let run = run_with_login_at(&sandbox, &project, "FAKE_UPLOAD_LOGIN", "0");
  assert_eq!(run.code, 86, "{}", run.describe());
  stop_text_is_printed(&run);
  host_auth_page_is_printed(&run);
  assert!(
    !ssh_log(&sandbox).contains("--run-tree"),
    "the command ran after the login: {}",
    run.describe()
  );
}

/// A login link that stops the command exits 86 with the stop text and the `/host-auth` page, and the copy-back never
/// runs.
#[test]
#[ignore = "integration"]
fn a_login_link_during_the_command_gives_86_and_the_stop_text() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let run = run_with_login_at(&sandbox, &project, "FAKE_COMMAND_LINK", "0");
  assert_eq!(run.code, 86, "{}", run.describe());
  stop_text_is_printed(&run);
  host_auth_page_is_printed(&run);
  assert!(
    !copy_back_ran(&sandbox, &project),
    "the copy-back ran after the login: {}",
    run.describe()
  );
}

/// A login link that stops the copy-back exits 86 with the stop text and the `/host-auth` page. The output says that the
/// command finished with its status and that its changes were not copied back.
#[test]
#[ignore = "integration"]
fn a_login_link_during_the_copy_back_gives_86_and_says_the_changes_stayed() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let run = run_with_login_at(&sandbox, &project, "FAKE_COPY_BACK_LOGIN", "0");
  assert!(copy_back_ran(&sandbox, &project), "the copy-back never ran: {}", run.describe());
  assert_eq!(run.code, 86, "{}", run.describe());
  stop_text_is_printed(&run);
  host_auth_page_is_printed(&run);
  assert!(
    run.stderr.contains("status 0") && run.stderr.contains("not copied back"),
    "{}",
    run.describe()
  );
}

/// A login link that stops the program sync of the host choice ends the run with 86 and the stop text. The next listed host
/// is not tried, as a run that stops at its sync does not choose another host.
#[test]
#[ignore = "integration"]
fn a_login_link_during_the_host_choice_sync_ends_the_run_with_86() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let mut env = run_env(&sandbox, TWO_HOSTS);
  env.insert("FAKE_SYNC_LOGIN".to_string(), "1".to_string());
  env.insert("FAKE_SYNC_LOGIN_HOST".to_string(), "build-a".to_string());
  let run = run_runner(&env, &project, &["echo", "remote"]);
  assert_eq!(run.code, 86, "{}", run.describe());
  stop_text_is_printed(&run);
  host_auth_page_is_printed(&run);
  let log = ssh_log(&sandbox);
  assert!(
    !log.lines().any(|line| {
      line.contains("build-b") && (line.contains("--make-room") || line.contains("remote-exec-"))
    }),
    "the run went on to build-b after the login: {log}"
  );
}

/// A login link that stops the sweep's program sync exits 86 with the stop text and the `/host-auth` page.
#[test]
#[ignore = "integration"]
fn a_login_link_during_the_sweep_sync_gives_86_and_the_stop_text() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let mut env = run_env(&sandbox, CONFIG);
  env.insert("FAKE_SYNC_LOGIN".to_string(), "1".to_string());
  let run = run_runner(&env, &project, &["--sweep"]);
  assert_eq!(run.code, 86, "{}", run.describe());
  stop_text_is_printed(&run);
  host_auth_page_is_printed(&run);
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

#[test]
#[ignore = "integration"]
fn a_test_chrome_the_caller_sets_travels_by_value_and_the_build_host_resolves_none() {
  // An explicitly empty value travels too, as an empty assignment: the web tests then name the variable.
  for (value, assignment) in [
    ("/home/build/chrome-headless", "CHARLIEBOT_TEST_CHROME_BIN=/home/build/chrome-headless "),
    ("", "CHARLIEBOT_TEST_CHROME_BIN='' "),
  ] {
    let sandbox = Sandbox::new();
    sandbox.stub("ssh", FAKE_SSH);
    sandbox.stub("rsync", FAKE_RSYNC);
    install_cli(&sandbox);
    let project = project(&sandbox);
    let mut env = run_env(&sandbox, CONFIG);
    env.insert("CHARLIEBOT_TEST_CHROME_BIN".to_string(), value.to_string());
    let run = run_runner(&env, &project, &["echo", "ok"]);
    assert_eq!(run.code, 0, "{}", run.describe());
    let log = ssh_log(&sandbox);
    assert!(
      log.contains(assignment),
      "the caller's test Chrome {value:?} did not reach the build host: {log}"
    );
    assert!(
      !log.contains("ms-playwright"),
      "the build host resolved a Chrome over the caller's value {value:?}: {log}"
    );
  }
}

#[test]
#[ignore = "integration"]
fn without_a_caller_test_chrome_the_build_host_resolves_the_newest_playwright_chromium() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let env = run_env(&sandbox, CONFIG);
  let run = run_runner(&env, &project, &["echo", "ok"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  let log = ssh_log(&sandbox);
  let exec_line = log
    .lines()
    .find(|line| line.contains(" --run-tree "))
    .unwrap_or_else(|| panic!("the command never reached the build host: {log}"));
  // The resolving statements run on the build host before the nice step, so the test runs them as the build host's
  // shell would, against a stand-in home.
  let start = exec_line
    .find("c=$(for f in ")
    .unwrap_or_else(|| panic!("the command resolves no test Chrome: {exec_line}"));
  let end = exec_line.find("REMOTE_RUN_NICE=19").expect("the command runs at nice 19");
  let prelude = &exec_line[start..end];

  let build_home = sandbox.dir("build-home");
  let cache = build_home.join(".cache/ms-playwright");
  for (build, executable) in [
    ("chromium-1228/chrome-linux", true),
    ("chromium-1248/chrome-linux-arm64", true),
    ("chromium-1300/chrome-linux", false),
    ("chromium_headless_shell-1400/chrome-linux", true),
  ] {
    let path = cache.join(build).join("chrome");
    fs::create_dir_all(path.parent().expect("a build directory")).expect("the build directory");
    fs::write(&path, "#!/bin/sh\n").expect("the Chrome file");
    let mode = if executable { 0o755 } else { 0o644 };
    fs::set_permissions(&path, Permissions::from_mode(mode)).expect("the Chrome mode");
  }
  let empty_home = sandbox.dir("empty-home");

  let resolve = |home: &Path| {
    // The build host's shell starts without the caller's variables, so the probe starts without an inherited value.
    let mut shell_env = sandbox.env();
    shell_env.remove("CHARLIEBOT_TEST_CHROME_BIN");
    shell_env.insert("HOME".to_string(), home.display().to_string());
    let script = format!("{prelude}printf '%s' \"${{CHARLIEBOT_TEST_CHROME_BIN-UNSET}}\"");
    let mut command = harness::command("bash", &shell_env);
    command.arg("-c").arg(script);
    let run = harness::run(&mut command);
    assert_eq!(run.code, 0, "{}", run.describe());
    run.stdout
  };
  assert_eq!(
    resolve(&build_home),
    cache.join("chromium-1248/chrome-linux-arm64/chrome").display().to_string(),
    "the newest executable Playwright Chromium is not the one resolved"
  );
  assert_eq!(resolve(&empty_home), "UNSET", "a home with no Playwright Chromium resolved one");
}

/// The build-host base the fake ssh evaluates the sweep and marker commands against: the tree
/// directory and the owner-record directory the runner reads and removes.
fn install_fake_build_home(sandbox: &Sandbox) -> PathBuf {
  let base = sandbox.root().join("build-home/scripts/remote-run");
  std::fs::create_dir_all(base.join("trees")).expect("the tree directory");
  std::fs::create_dir_all(base.join("tree-owners")).expect("the owner records");
  std::fs::set_permissions(&base, Permissions::from_mode(0o700))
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
    File::open(&path)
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
  fs::set_permissions(&base, Permissions::from_mode(0o700)).expect("make sweep test base private");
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

/// The digest of the tree's entries as remote-exec.pl rebuilds it: the regular files hashed when `hashed`, and every
/// entry listed without a hash otherwise.
fn tree_entry_listing_digest(tree: &Path, hashed: bool) -> Option<String> {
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
    let relative = Path::new(OsStr::from_bytes(path));
    let file = tree.join(relative);
    let metadata = fs::symlink_metadata(&file);
    let path_b64 = base64::engine::general_purpose::STANDARD.encode(path);
    if !hashed
      || metadata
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
) -> Run {
  let listing_digest = match root_state {
    "gone" => tree_entry_listing_digest(tree, false),
    "closed" => tree_entry_listing_digest(tree, true),
    _ => None,
  }
  .unwrap_or_else(|| "-".to_string());
  let name = tree.file_name().expect("the tree has a name").to_string_lossy().into_owned();
  let base = tree.parent().unwrap().parent().unwrap();
  let input = base.join("sweep-input");
  fs::write(&input, format!("{name}\t{root_state}\t{listing_digest}\n"))
    .expect("write the sweep batch input");
  let mut command = Command::new("perl");
  command
    .arg(remote_exec_pl())
    .arg("--sweep-batch")
    .arg("host-a")
    .arg("570")
    .arg(retention_days)
    .arg(if dry_run { "1" } else { "0" });
  command.env_clear();
  command.envs(env);
  let stdin = File::open(&input).expect("open the sweep batch input");
  let run = harness::run_with_stdin(&mut command, Stdio::from(stdin));
  // The batch names each tree's outcome on its own line, after the tree's name and a tab.
  let prefix = format!("{name}\t");
  let outcome = run.stdout.lines().find_map(|line| line.strip_prefix(&prefix));
  let stdout = outcome.map_or_else(|| run.stdout.clone(), |outcome| format!("{outcome}\n"));
  Run { code: run.code, stdout, stderr: run.stderr }
}

fn check_tree_before_sync(env: &Env, tree: &Path, encoded_root: &str) -> Run {
  let mut command = Command::new("perl");
  command.arg(remote_exec_pl()).arg("--check-tree").arg("host-a").arg(tree).arg(encoded_root);
  command.env_clear();
  command.envs(env);
  harness::run(&mut command)
}

/// Holds the activity lock of `tree`, as a running sync or run does, until the returned file is dropped.
fn hold_tree_activity_lock(tree: &Path) -> File {
  let name = tree.file_name().expect("the tree has a name").to_string_lossy().into_owned();
  let lock_dir = tree.parent().unwrap().parent().unwrap().join("tree-locks");
  fs::create_dir_all(&lock_dir).expect("create tree lock directory");
  let lock = OpenOptions::new()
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
fn run_with_fake_build_home(sandbox: &Sandbox, project: &Path) -> Run {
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
  assert_eq!(
    run.stdout,
    "sweep: removed 1 trees, kept 0 trees, not reached 0 trees, room: removed 0 build directories, free 1024 GiB on \
     build-host, floor reached, cut short: no\n",
    "{}",
    run.describe()
  );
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

/// A local root that vanishes between the sweep's two passes: the entry-listing call of the gone tree removes the live
/// root of another tree. The second pass keeps the root state that the first pass decided and listed, so the run does
/// not stop with exit 2 for a listing it never read. The live tree, last used three days ago, is removed by its age.
#[test]
#[ignore = "integration"]
fn a_local_root_that_vanishes_during_the_sweep_keeps_the_first_pass_decision() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli_with_closed_roots(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  let gone_tree =
    install_build_tree(&base, "gone-tree", &sandbox.root().join("gone-worktree"), now_epoch());
  make_git_repo(&gone_tree);
  let live_root = sandbox.dir("live-worktree");
  let live_tree = install_build_tree(&base, "live-tree", &live_root, now_epoch() - 3 * 86400);
  make_git_repo(&live_tree);
  let closed_roots = write_closed_roots(&sandbox, &[]);
  let mut env = closed_roots_env(&sandbox, &closed_roots);
  env.insert("FAKE_VANISH_ROOT_ON_LISTING".to_string(), live_root.display().to_string());
  env.insert("REMOTE_RUN_TREE_RETENTION_DAYS".to_string(), "1".to_string());

  let run = run_runner(&env, &project, &["--sweep"]);

  assert!(!live_root.exists(), "the listing call did not remove the live root: {}", run.describe());
  assert!(
    !run.stderr.contains("no listing was read"),
    "the second pass read a root that changed after the first: {}",
    run.describe()
  );
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.contains(
      "sweep: removed build host tree live-tree because it was last used more than 1 days ago"
    ),
    "{}",
    run.describe()
  );
  assert!(!live_tree.exists(), "the aged live tree survived: {}", run.describe());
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
  assert!(!ssh_log(&sandbox).contains("--sweep-"), "the call made a sweep call");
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

  let run = run_runner(&closed_roots_env(&sandbox, &missing_roots), &project, &["--sweep"]);

  assert_ne!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("cannot read the closed task roots"), "{}", run.describe());
  assert!(!ssh_log(&sandbox).contains("--sweep-"), "the sweep ran: {}", ssh_log(&sandbox));
  assert!(!ssh_log(&sandbox).contains("--make-room"), "the room ran: {}", ssh_log(&sandbox));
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
  let file = File::open(tree.join("content.txt")).expect("open a tree file");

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
  charliebot_shell_harness::copy_file(Path::new("/bin/sleep"), &executable);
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
  let child_pid = wait_for_command_child(&pid_file, &driver);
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
  let child_pid = wait_for_command_child(&pid_file, &driver);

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

/// A closed task's tree whose local root is absent on the build host is still removed: the build host checks the
/// caller's listing without looking at the caller's local root, and the untracked file hashed in that listing matches
/// its local copy.
#[test]
#[ignore = "integration"]
fn a_closed_task_tree_is_removed_when_its_local_root_is_absent_on_the_build_host() {
  let sandbox = Sandbox::new();
  let absent_root = sandbox.root().join("closed-worktree-absent-here");
  let (tree, env) =
    install_sweep_tree(&sandbox, "closed-absent", &owner_record("host-a", &absent_root));
  make_git_repo(&tree);
  fs::write(tree.join("shared.txt"), "same output\n").expect("the untracked file");

  let run = sweep_tree(&env, &tree, "closed", "1", false);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(run.stdout.trim(), "removed-gone", "{}", run.describe());
  assert!(!tree.exists(), "the closed task's tree survived: {}", run.describe());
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
  let batch = batch_input(&sandbox);
  assert!(
    !batch.contains("young-tree"),
    "the young tree was sent to the build host sweep: {batch}"
  );
  assert!(
    batch.contains("aged-tree\t"),
    "the aged tree was not sent to the build host sweep: {batch}"
  );
  assert!(log.contains("--sweep-batch"), "the sweep made no batch call: {log}");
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

/// A sweep whose budget ends after its first tree still makes room, and its result line names the trees it did not
/// reach and says the run was cut short. The budget of one second leaves no time for the tree part past its first tree.
#[test]
#[ignore = "integration"]
fn a_sweep_cut_short_by_its_budget_still_makes_room() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  for index in 0..3 {
    let name = format!("cut-tree-{index}");
    let tree = base.join("trees").join(&name);
    fs::create_dir_all(&tree).expect("the cut tree");
    fs::write(tree.join("leftover.txt"), "stale\n").expect("the cut tree file");
    make_git_repo(&tree);
    let gone_owner = sandbox.root().join(format!("cut-owner-{index}"));
    fs::write(base.join("tree-owners").join(&name), owner_record("host-a", &gone_owner))
      .expect("the cut owner record");
  }
  let mut env = fake_build_home_env(&sandbox);
  env.insert("REMOTE_RUN_SWEEP_BUDGET_SECS".to_string(), "1".to_string());

  let run = run_runner(&env, &project, &["--sweep"]);

  let output = format!("{}{}", run.stdout, run.stderr);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(output.contains("not reached 2 trees"), "{}", run.describe());
  assert!(output.contains("cut short: yes"), "{}", run.describe());
  assert!(
    ssh_log(&sandbox).contains("--make-room"),
    "the cut sweep made no room: {}",
    ssh_log(&sandbox)
  );
}

/// A sweep whose tree part fails for one tree still makes room, and the failure stays the run's result.
#[test]
#[ignore = "integration"]
fn a_sweep_whose_tree_part_fails_still_makes_room() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let base = install_fake_build_home(&sandbox);
  std::os::unix::fs::symlink(sandbox.root().join("nowhere"), base.join("tree-owners/odd-tree"))
    .expect("the dangling owner record");
  let env = fake_build_home_env(&sandbox);

  let run = run_runner(&env, &project, &["--sweep"]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("odd-tree"), "{}", run.describe());
  assert!(
    ssh_log(&sandbox).contains("--make-room"),
    "the failed tree part made no room: {}",
    ssh_log(&sandbox)
  );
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
  std::fs::set_permissions(base.join("trees"), Permissions::from_mode(0o500))
    .expect("make the trees read-only");

  let run = run_with_fake_build_home(&sandbox, &project);
  std::fs::set_permissions(base.join("trees"), Permissions::from_mode(0o700))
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
fn refuse(env: &Env, tool: &str) -> Run {
  let mut command = Command::new("bash");
  command.arg(refuse_sh()).arg(tool);
  command.env_clear();
  command.envs(env);
  harness::run(&mut command)
}

/// capture.sh under exactly `env`. Its caller-host guard runs before the browser lookup, the build
/// and the trial server, so a refusal prints only on stderr and a pass reaches the browser lookup.
fn run_capture(env: &Env) -> Run {
  let mut command = Command::new("bash");
  command.arg(capture_sh());
  command.env_clear();
  command.envs(env);
  harness::run(&mut command)
}

/// Stubs for capture.sh's build and server steps, each appending its name to `capture-calls.log`
/// under the sandbox root, so a run that got past the guard leaves its side effects in the log.
fn install_capture_probes(sandbox: &Sandbox) {
  let log = sandbox.root().join("capture-calls.log");
  for tool in ["cargo", "systemd-run"] {
    sandbox.stub(tool, &format!("printf '%s\\n' '{tool}' >> '{}'\n", log.display()));
  }
}

/// The browser names capture.sh probes, stubbed to fail `--version`, so a run that passes the guard
/// stops at the browser lookup on any host.
fn install_no_browser(sandbox: &Sandbox) {
  for browser in ["google-chrome", "chromium-browser", "chromium"] {
    sandbox.stub(browser, "exit 1\n");
  }
}

fn capture_calls_logged(sandbox: &Sandbox) -> bool {
  sandbox.root().join("capture-calls.log").exists()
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

#[test]
#[ignore = "integration"]
fn capture_refuses_a_direct_run_on_a_cli_host_before_any_side_effect() {
  let sandbox = Sandbox::new();
  install_cli(&sandbox);
  install_capture_probes(&sandbox);
  install_no_browser(&sandbox);
  let mut env = run_env(&sandbox, CONFIG);
  // A run started inside remote-run's own execution environment inherits the marker; the test
  // removes it so the refusal is the direct run's own. README_CAPTURE_CHROME would name a real
  // browser past the stubs, so it goes too.
  env.remove("REMOTE_RUN_EXEC");
  env.remove("README_CAPTURE_CHROME");
  let run = run_capture(&env);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.contains("dev/remote-run/run.sh dev/readme-screenshots/capture.sh"),
    "{}",
    run.describe()
  );
  assert!(run.stdout.is_empty(), "a refused run printed a stage line: {}", run.describe());
  assert!(!capture_calls_logged(&sandbox), "a refused run built or started a server");
}

#[test]
#[ignore = "integration"]
fn capture_refusal_names_the_config_key_while_the_host_is_unset() {
  let sandbox = Sandbox::new();
  install_cli(&sandbox);
  let mut env = run_env(&sandbox, "server:\n  public_url: https://charlie.example.test:18498\n");
  env.remove("REMOTE_RUN_EXEC");
  env.remove("README_CAPTURE_CHROME");
  let run = run_capture(&env);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("remote_run.hosts"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn capture_runs_inside_the_remote_run_execution_environment() {
  let sandbox = Sandbox::new();
  install_cli(&sandbox);
  install_capture_probes(&sandbox);
  install_no_browser(&sandbox);
  let mut env = run_env(&sandbox, CONFIG);
  env.insert("REMOTE_RUN_EXEC".to_string(), "1".to_string());
  env.remove("README_CAPTURE_CHROME");
  let run = run_capture(&env);
  // Past the guard the run stops at the browser lookup: exit 1 with the browser diagnostic, not the refusal.
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains("no browser binary"), "{}", run.describe());
  assert!(!run.stderr.contains("remote runner"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn capture_runs_directly_on_a_host_without_the_cli() {
  let sandbox = Sandbox::new();
  install_capture_probes(&sandbox);
  install_no_browser(&sandbox);
  let mut env = sandbox.env();
  env.remove("REMOTE_RUN_EXEC");
  env.remove("README_CAPTURE_CHROME");
  // A build host has no charliebot CLI on PATH: the stub directory and the system directories only.
  env.insert("PATH".to_string(), format!("{}:/usr/bin:/bin", sandbox.bin().display()));
  let run = run_capture(&env);
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains("no browser binary"), "{}", run.describe());
  assert!(!run.stderr.contains("remote runner"), "{}", run.describe());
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
  std::fs::set_permissions(&base, Permissions::from_mode(0o700))
    .expect("make remote state private");
}

fn remote_exec_env(sandbox: &Sandbox) -> Env {
  let mut env = sandbox.env();
  env.insert("REMOTE_RUN_REMOTE_BASE".to_string(), "scripts/remote-run".to_string());
  env.insert("HOME".to_string(), sandbox.root().display().to_string());
  env
}

fn run_remote_exec(env: &Env, payload: &str) -> Run {
  let tree = PathBuf::from(&env["HOME"]).join("scripts/remote-run/trees/proj");
  let mut command = Command::new("perl");
  command.arg(remote_exec_pl()).arg("--run-tree").arg(tree).arg(payload);
  command.env_clear();
  command.envs(env);
  harness::run(&mut command)
}

fn spawn_remote_exec(env: &Env, payload: &str) -> Child {
  let tree = PathBuf::from(&env["HOME"]).join("scripts/remote-run/trees/proj");
  let mut command = Command::new("perl");
  command.arg(remote_exec_pl()).arg("--run-tree").arg(tree).arg(payload);
  command.env_clear();
  command.envs(env);
  command.stdout(Stdio::piped()).stderr(Stdio::piped());
  command.spawn().expect("remote-exec starts")
}

/// Starts `sleep` as a process outside the runner, runs `argv` through remote-exec with the sleep's pid appended as
/// its last word, and returns the run with the sleep's handle for the caller to check and end.
fn run_scope_probe(env: &Env, argv: &[&str]) -> (Run, Child) {
  let outside =
    Command::new("sleep").arg("300").spawn().expect("start the process outside the runner");
  let mut words: Vec<String> = argv.iter().map(|word| word.to_string()).collect();
  words.push(outside.id().to_string());
  let words: Vec<&str> = words.iter().map(String::as_str).collect();
  let encoded = payload(".", "", &words);
  (run_remote_exec(env, &encoded), outside)
}

/// Asserts the scope probe's contract: the command's kill of the outside process fails (1) under the signal scope and
/// under the PID namespace, and reports success (0) on a host whose runner printed the scope-off line; the command's
/// own child always dies; and the outside process stays alive either way.
fn assert_scope_probe(run: &Run, outside: &mut Child) {
  assert_eq!(run.code, 0, "{}", run.describe());
  let scope_off = run.stderr.contains("the signal scope is off");
  let expected = if scope_off { "outside=0" } else { "outside=1" };
  assert!(
    run.stdout.contains(expected),
    "the outside kill did not report {expected} (scope off: {scope_off}): {}",
    run.describe()
  );
  assert!(run.stdout.contains("own=0"), "{}", run.describe());
  assert!(
    outside.try_wait().expect("poll the outside process").is_none(),
    "the scoped command ended a process it did not start"
  );
  outside.kill().expect("end the outside sleep");
  outside.wait().expect("reap the outside sleep");
}

/// A stand-in sccache with the real one's server rules: one server per address, started by the first client, compiling
/// under the TMPDIR it started with, and without SCCACHE_SERVER_UDS one address for every run. A call marks its request
/// open with the file `$1` and keeps it open until the file `$2` exists.
const STAND_IN_SCCACHE: &str = r#"#!/usr/bin/env bash
address=${SCCACHE_SERVER_UDS:-$HOME/shared-server}
read -r pid server_tmp 2>/dev/null <"$address"
if [[ ! -d /proc/${pid:-none} ]]; then
  setsid sleep 60 >/dev/null 2>&1 </dev/null &
  pid=$! server_tmp=$TMPDIR
  echo "$pid $server_tmp" >"$address"
fi
touch "$HOME/$1"
for _ in {1..100}; do [[ -e $HOME/$2 ]] && break; sleep 0.05; done
[[ -e $HOME/$2 ]] || { echo "stand-in sccache: $2 never appeared" >&2; exit 1; }
[[ -d /proc/$pid ]] || { echo 'stand-in sccache: the server shut down' >&2; exit 1; }
mktemp -d "$server_tmp/sccache.XXXXXX" >/dev/null
"#;

#[test]
#[ignore = "integration"]
fn a_run_compiles_through_sccache_after_an_overlapping_earlier_run_ends() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let base = sandbox.root().join("scripts/remote-run");
  harness::write_executable(&base.join("bin/sccache"), STAND_IN_SCCACHE);
  // The stand-in cargo compiles once through the wrapper the runner set.
  harness::write_executable(
    &base.join("cargo/bin/cargo"),
    "#!/usr/bin/env bash\n\"$RUSTC_WRAPPER\" \"$@\"\n",
  );
  // A run holds its tree's lock, so the overlapping run needs a second tree.
  let other = base.join("trees/other");
  std::fs::create_dir_all(&other).expect("the second tree");
  let env = remote_exec_env(&sandbox);
  let home = sandbox.root();

  // The first run starts its server and ends once the second run's request is open.
  let first = spawn_remote_exec(&env, &payload(".", "", &["cargo", "first-open", "second-open"]));
  wait_for_file(&home.join("first-open"));
  let second = spawn_driver(&env, &other, ".", &["cargo", "second-open", "first-ended"]);
  let first = first.wait_with_output().expect("the first run ends");
  assert!(first.status.success(), "{}", String::from_utf8_lossy(&first.stderr));
  std::fs::write(home.join("first-ended"), "").expect("mark the first run's end");
  let second = second.wait_with_output().expect("the second run ends");
  assert!(second.status.success(), "{}", String::from_utf8_lossy(&second.stderr));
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

/// The host pid of the process that the command named in `path`. A command in the runner's PID namespace writes its
/// pid in that namespace, so this looks for it among the runner's descendants, whose `NSpid` line ends with it.
fn wait_for_command_child(path: &Path, runner: &Child) -> u32 {
  let written = wait_for_pid_file(path).to_string();
  let mut pending = vec![runner.id()];
  while let Some(pid) = pending.pop() {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    let innermost = status
      .lines()
      .find_map(|line| line.strip_prefix("NSpid:"))
      .and_then(|ids| ids.split_whitespace().last());
    if innermost == Some(written.as_str()) {
      return pid;
    }
    let children =
      fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")).unwrap_or_default();
    pending.extend(children.split_whitespace().filter_map(|child| child.parse::<u32>().ok()));
  }
  panic!("no descendant of the runner has the pid {written} that the command wrote");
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
fn only_the_host_pid_namespace_removes_a_temp_dir_whose_owner_it_cannot_see() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let env = remote_exec_env(&sandbox);
  // No process has a pid this high, as a child PID namespace sees the owner of another run's directory.
  let other = PathBuf::from(format!("/dev/shm/r7{:07x}-1", std::process::id()));
  fs::create_dir(&other).expect("the ownerless temp dir");

  let run = run_remote_exec(&env, &payload(".", "", &["true"]));

  let kept = other.exists();
  let _ = fs::remove_dir(&other);
  assert_eq!(run.code, 0, "{}", run.describe());
  let namespace = fs::read_link("/proc/self/ns/pid").expect("read the PID namespace");
  assert_eq!(kept, namespace != Path::new("pid:[4026531836]"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_command_gets_the_remote_run_exec_marker() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let mut env = remote_exec_env(&sandbox);
  // A run started inside remote-run's own execution environment inherits the marker; the test
  // removes it so the value the command sees is the one remote-exec sets.
  env.remove("REMOTE_RUN_EXEC");
  let payload = payload(".", "", &["sh", "-c", "printf '%s' \"$REMOTE_RUN_EXEC\""]);
  let run = run_remote_exec(&env, &payload);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(run.stdout, "1", "{}", run.describe());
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
  let child_pid = wait_for_command_child(&pid_file, &remote_exec);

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
  let child_pid = wait_for_command_child(&pid_file, &remote_exec);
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
fn a_scoped_shell_cannot_signal_a_process_it_did_not_start() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let env = remote_exec_env(&sandbox);
  let probe = "kill -CONT \"$1\"; echo \"outside=$?\"; sleep 30 & own=$!; kill -TERM \"$own\"; echo \"own=$?\"";
  let (run, mut outside) = run_scope_probe(&env, &["sh", "-c", probe, "probe"]);
  assert_scope_probe(&run, &mut outside);
}

#[test]
#[ignore = "integration"]
fn a_scoped_script_cannot_signal_a_process_it_did_not_start() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let env = remote_exec_env(&sandbox);
  let script = sandbox.root().join("scripts/remote-run/trees/proj/probe.sh");
  fs::write(
    &script,
    "#!/bin/sh\nkill -CONT \"$1\"\necho \"outside=$?\"\nsleep 30 &\nown=$!\nkill -TERM \"$own\"\necho \"own=$?\"\n",
  )
  .expect("write the probe script");
  fs::set_permissions(&script, Permissions::from_mode(0o755))
    .expect("make the probe script executable");
  let script = script.display().to_string();
  let (run, mut outside) = run_scope_probe(&env, &[script.as_str()]);
  assert_scope_probe(&run, &mut outside);
}

#[test]
#[ignore = "integration"]
fn a_scoped_python_cannot_signal_a_process_it_did_not_start() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let env = remote_exec_env(&sandbox);
  let probe = "import os, signal, subprocess, sys\n\
    try:\n    os.kill(int(sys.argv[1]), signal.SIGCONT)\n    print('outside=0')\n\
    except (PermissionError, ProcessLookupError):\n    print('outside=1')\n\
    except OSError as error:\n    print('outside=%d' % error.errno)\n\
    child = subprocess.Popen(['sleep', '30'])\n\
    child.send_signal(signal.SIGTERM)\n\
    child.wait()\n\
    print('own=%d' % (0 if child.returncode == -signal.SIGTERM else 1))\n";
  let (run, mut outside) = run_scope_probe(&env, &["python3", "-c", probe]);
  assert_scope_probe(&run, &mut outside);
}

/// Creates the four build slots of `base` and holds the first `held` of them, as running commands do, until the
/// returned files are dropped.
fn hold_slots(base: &Path, held: usize) -> Vec<File> {
  fs::create_dir_all(base.join("slots")).expect("the slots directory");
  let mut locks = Vec::new();
  for index in 1..=4 {
    let lock = File::create(base.join(format!("slots/slot-{index}.lock"))).expect("a slot lock");
    if index <= held {
      // SAFETY: `lock` is open here, so its descriptor is valid; `flock` reads no memory.
      let status = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
      assert_eq!(status, 0, "hold slot {index}");
      locks.push(lock);
    }
  }
  locks
}

#[test]
#[ignore = "integration"]
fn a_build_leaves_a_host_with_every_slot_held_for_one_with_a_free_slot() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let env = build_env(&sandbox, TWO_HOSTS);
  let build = ["cargo", "build"];
  let moved = "moved this run to build host build-b: no free build slot on build-a";

  // build-b has no slot files, so its count is unknown, and an unknown host is not passed over.
  let first = hold_slots(&probe_base(&sandbox, "build-a"), 4);
  let run = run_runner(&env, &project, &build);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains(moved), "{}", run.describe());
  assert!(run.stderr.contains("using build host build-b (free"), "{}", run.describe());

  let second = hold_slots(&probe_base(&sandbox, "build-b"), 4);
  let run = run_runner(&env, &project, &build);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("using build host build-a (free"), "{}", run.describe());
  assert!(!run.stderr.contains("moved this run"), "{}", run.describe());

  drop(second);
  let mut pinned = env.clone();
  pinned.insert("ENABLE_BUILD_HOST_FAILOVER".to_string(), "0".to_string());
  let run = run_runner(&pinned, &project, &build);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("using build host build-a (free"), "{}", run.describe());

  // A command without cargo that takes a slot gets no room check, and it moves too. build-b has one slot left.
  let _three = hold_slots(&probe_base(&sandbox, "build-b"), 3);
  let run = run_runner(&env, &project, &["uv", "run", "check"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains(moved), "{}", run.describe());
  drop(first);
}

#[test]
#[ignore = "integration"]
fn a_move_off_full_slots_cleans_the_next_host_or_waits_on_the_first() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let env = build_env(&sandbox, TWO_HOSTS);
  let _first = hold_slots(&probe_base(&sandbox, "build-a"), 4);
  let _next = hold_slots(&probe_base(&sandbox, "build-b"), 0);
  let old = install_caller_tree(&sandbox, "build-b", "tree-old", now_epoch() - 30 * 3600);
  set_shown_free(&sandbox, "build-b", 90 * GIB_KIB, 1);

  let run = run_runner(&env, &project, &["cargo", "build"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("moved this run to build host build-b"), "{}", run.describe());
  assert!(!old.exists(), "{}", run.describe());

  // With nothing old enough to remove, the run waits on the first host.
  set_free_kib(&sandbox, "build-b", LOW_KIB);
  let run = run_runner(&env, &project, &["cargo", "build"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("using build host build-a (free"), "{}", run.describe());
}

/// The kernel gives /proc/locks in pieces, and a read can leave out a held lock while other locks come and go. The awk
/// stand-in leaves slot 1 of build-a out of the first read of the list, and passes every other call through.
#[test]
#[ignore = "integration"]
fn a_held_slot_that_one_read_of_the_lock_list_leaves_out_still_counts_as_held() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let env = build_env(&sandbox, TWO_HOSTS);
  let base = probe_base(&sandbox, "build-a");
  let _held = hold_slots(&base, 4);
  let inode = fs::metadata(base.join("slots/slot-1.lock")).expect("the slot lock").ino();
  let short = sandbox.root().join("short-lock-list");
  sandbox.stub(
    "awk",
    &format!(
      "args=(); cut=0\n\
       for a in \"$@\"; do\n\
       \x20 if [[ $a == /proc/locks ]] && (( ! cut )); then\n\
       \x20   grep -v ':{inode} ' /proc/locks >'{short}'; a='{short}'; cut=1\n\
       \x20 fi\n\
       \x20 args+=(\"$a\")\n\
       done\n\
       PATH=$(command -p getconf PATH) exec awk \"${{args[@]}}\"\n",
      short = short.display()
    ),
  );

  let run = run_runner(&env, &project, &["cargo", "build"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(short.exists(), "{}", run.describe());
  assert!(run.stderr.contains("moved this run to build host build-b"), "{}", run.describe());
}

/// The pre-land check reads these two lines to tell a run's slot wait from its check time, and `run-pre-land.mjs`
/// yields on the first.
#[test]
#[ignore = "integration"]
fn a_run_reports_when_it_waits_for_a_build_slot_and_when_it_gets_one() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let base = sandbox.root().join("scripts/remote-run");
  let held = hold_slots(&base, 4);
  let env = remote_exec_env(&sandbox);
  let mut run = spawn_remote_exec(&env, &payload(".", "", &["cargo", "build"]));
  let mut stderr = BufReader::new(run.stderr.take().expect("the stderr pipe"));
  let mut line = String::new();
  while line != "remote-exec: waiting for a build slot\n" {
    line.clear();
    assert_ne!(
      stderr.read_line(&mut line).expect("read stderr"),
      0,
      "the run ended without waiting"
    );
  }
  drop(held);
  let mut rest = String::new();
  stderr.read_to_string(&mut rest).expect("read the rest of stderr");
  let output = finish_within(run, 30);
  assert!(output.status.success(), "{rest}");
  assert!(
    rest.lines().any(
      |line| line.starts_with("remote-exec: build slot acquired after ") && line.ends_with(" s")
    ),
    "{rest}"
  );
}

#[test]
#[ignore = "integration"]
fn cargo_fmt_starts_while_every_build_slot_is_held() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let _held = hold_slots(&sandbox.root().join("scripts/remote-run"), 4);
  let env = remote_exec_env(&sandbox);
  let run = spawn_remote_exec(&env, &payload(".", "", &["cargo", "fmt", "--check"]));
  let output = finish_within(run, 30);
  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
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

/// A `node ... --cargo-build` command compiles through cargo under node (pre-land-legs.mjs): it takes a build slot
/// and gets sccache like cargo itself, while a plain node command takes neither.
#[test]
#[ignore = "integration"]
fn a_node_command_with_cargo_build_takes_a_slot_and_sccache() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let base = sandbox.root().join("scripts/remote-run");
  std::fs::create_dir_all(base.join("node/bin")).expect("the node directory");
  harness::write_executable(
    &base.join("node/bin/node"),
    "#!/usr/bin/env bash\nprintf 'wrapper=%s jobs=%s\\n' \"${RUSTC_WRAPPER:-none}\" \"${CARGO_BUILD_JOBS:-none}\"\n",
  );
  let mut env = remote_exec_env(&sandbox);
  env.remove("RUSTC_WRAPPER");
  env.remove("CARGO_BUILD_JOBS");

  let marked =
    run_remote_exec(&env, &payload(".", "", &["node", "legs.mjs", "request", "--cargo-build"]));
  assert_eq!(marked.code, 0, "{}", marked.describe());
  assert!(
    marked.stdout.contains(&format!("wrapper={}/bin/sccache jobs=4", base.display())),
    "{}",
    marked.describe()
  );
  let slot_log = fs::read_to_string(base.join("slot-waits.log")).expect("the slot wait log");
  assert!(slot_log.contains("node legs.mjs request"), "{slot_log}");

  let plain = run_remote_exec(&env, &payload(".", "", &["node", "legs.mjs", "request"]));
  assert_eq!(plain.code, 0, "{}", plain.describe());
  assert!(plain.stdout.contains("wrapper=none jobs=none"), "{}", plain.describe());
  let slot_log = fs::read_to_string(base.join("slot-waits.log")).expect("the slot wait log");
  assert_eq!(slot_log.lines().count(), 1, "a plain node command took a slot: {slot_log}");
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

/// The environment of a bench run: the caller names its build host and turns failover off.
fn bench_run_env(sandbox: &Sandbox) -> Env {
  let mut env = run_env(sandbox, CONFIG);
  env.insert("REMOTE_RUN_BUILD_HOST".to_string(), "build-host".to_string());
  env.insert("ENABLE_BUILD_HOST_FAILOVER".to_string(), "0".to_string());
  env
}

/// Runs `command` under each partial pin and expects a refusal that names both variables, before any remote call.
fn assert_unnamed_host_is_refused(sandbox: &Sandbox, project: &Path, command: &[&str]) {
  for dropped in ["REMOTE_RUN_BUILD_HOST", "ENABLE_BUILD_HOST_FAILOVER"] {
    let mut env = bench_run_env(sandbox);
    env.remove(dropped);
    let run = run_runner(&env, project, command);
    assert_eq!(run.code, 2, "without {dropped}: {}", run.describe());
    for name in ["REMOTE_RUN_BUILD_HOST", "ENABLE_BUILD_HOST_FAILOVER=0"] {
      assert!(run.stderr.contains(name), "without {dropped}: {}", run.describe());
    }
  }
  assert_eq!(ssh_log(sandbox), "", "a refused bench run made a remote call");
}

#[test]
#[ignore = "integration"]
fn a_poor_network_bench_run_that_names_no_build_host_is_refused_before_any_remote_call() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let current_lock = fs::read_to_string(harness::repo_root().join("dev/poor-network/lock.sh"))
    .expect("read the poor-network lock file of this checkout");
  let project = committed_project(&sandbox, &[("dev/poor-network/lock.sh", &current_lock)]);
  assert_unnamed_host_is_refused(
    &sandbox,
    &project,
    &["dev/poor-network/run.sh", "--side", "after"],
  );
  let run = run_runner(&run_env(&sandbox, CONFIG), &project, &["echo", "remote"]);
  assert_eq!(run.code, 0, "a command that is not a bench needs no pin: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_remote_wake_bench_run_needs_a_named_build_host() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = committed_project(&sandbox, &[("dev/remote-wake/run.sh", "exit 0\n")]);
  let command = ["bash", "dev/remote-wake/run.sh", "--before", "a"];
  assert_unnamed_host_is_refused(&sandbox, &project, &command);
  let run = run_runner(&bench_run_env(&sandbox), &project, &command);
  assert_eq!(run.code, 0, "{}", run.describe());
}

/// A bench run that host3 refuses for disk after cleaning: it exits 87 with the bench reason and the stop text, prints no
/// rerun line, and makes no call to host0. The `cargo` word in the command makes the runner check room for it.
#[test]
#[ignore = "integration"]
fn a_bench_run_refused_for_disk_names_no_rerun_host() {
  let sandbox = Sandbox::new();
  let current_lock = fs::read_to_string(harness::repo_root().join("dev/poor-network/lock.sh"))
    .expect("read the poor-network lock file of this checkout");
  let project = committed_project(&sandbox, &[("dev/poor-network/lock.sh", &current_lock)]);
  let mut env = build_env(&sandbox, TWO_HOSTS);
  env.insert("REMOTE_RUN_BUILD_HOST".to_string(), "build-a".to_string());
  env.insert("ENABLE_BUILD_HOST_FAILOVER".to_string(), "0".to_string());
  let removable = short_host_with_one_removable_build(&sandbox, "build-a");
  let run = run_runner(
    &env,
    &project,
    &["dev/poor-network/run.sh", "--side", "after", "--build-dir", "cargo-target"],
  );
  assert_eq!(run.code, 87, "{}", run.describe());
  assert!(
    run.stderr.contains(
      "the bench host build-a is below its free-space floor, and the bench must run on that host"
    ),
    "{}",
    run.describe()
  );
  assert!(
    !run.stderr.contains("REMOTE_RUN_BUILD_HOST="),
    "the refused bench run names a host for the rerun: {}",
    run.describe()
  );
  stop_text_is_printed(&run);
  host_auth_page_is_not_printed(&run);
  assert!(!removable.exists(), "build-a was not cleaned before the stop: {}", run.describe());
  assert!(!ssh_log(&sandbox).contains("build-b"), "the refused bench run reached build-b");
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

#[test]
#[ignore = "integration"]
fn a_pinned_build_host_runs_the_command_on_that_host_alone() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let mut env = run_env(&sandbox, TWO_HOSTS);
  env.insert("ENABLE_BUILD_HOST_FAILOVER".to_string(), "0".to_string());
  env.insert("REMOTE_RUN_BUILD_HOST".to_string(), "build-b".to_string());
  let run = run_runner(&env, &project, &["echo", "remote"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  let log = ssh_log(&sandbox);
  assert!(
    log.lines().any(|line| line.contains("build-b") && line.contains(" exec ")),
    "the command never ran on build-b: {log}"
  );
  assert!(
    !log.lines().any(|line| line.contains("build-a")),
    "the pinned run reached build-a: {log}"
  );
}

#[test]
#[ignore = "integration"]
fn a_pinned_build_host_limits_the_sweep_to_that_host() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let mut env = run_env(&sandbox, TWO_HOSTS);
  env.insert("ENABLE_BUILD_HOST_FAILOVER".to_string(), "0".to_string());
  env.insert("REMOTE_RUN_BUILD_HOST".to_string(), "build-b".to_string());
  let run = run_runner(&env, &project, &["--sweep"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("sweeping build host build-b"), "{}", run.describe());
  assert!(
    !ssh_log(&sandbox).lines().any(|line| line.contains("build-a")),
    "the pinned sweep reached build-a: {}",
    run.describe()
  );
}

#[test]
#[ignore = "integration"]
fn a_build_host_pin_that_the_list_does_not_name_exits_2_before_any_ssh_call() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let mut env = run_env(&sandbox, TWO_HOSTS);
  env.insert("REMOTE_RUN_BUILD_HOST".to_string(), "build-z".to_string());
  let run = run_runner(&env, &project, &["echo", "remote"]);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run
      .stderr
      .contains("REMOTE_RUN_BUILD_HOST names build-z, which remote_run.hosts does not list"),
    "{}",
    run.describe()
  );
  assert!(ssh_log(&sandbox).is_empty(), "the refused run reached ssh: {}", run.describe());
}

/// Files in a build directory at the root of a synced tree. Each file takes two `--filter` arguments, about 3.4 MB
/// together, past the 2 MiB ARG_MAX of Linux.
const ARG_LIMIT_FILES: usize = 50_000;

/// A project that names `target/` in its ignore file, with the files named in `files` and a git history.
fn project_with_target_ignored(sandbox: &Sandbox, files: &[&str]) -> PathBuf {
  let project = sandbox.dir("project");
  fs::write(project.join(".gitignore"), "target/\n").expect("write the ignore file");
  for file in files {
    fs::write(project.join(file), "content\n").expect("write a project file");
  }
  make_git_repo(&project);
  project
}

/// The build host tree of `project` in the stand-in build home that `install_fake_build_home` creates.
fn build_tree(sandbox: &Sandbox, project: &Path) -> PathBuf {
  sandbox.root().join("build-home/scripts/remote-run/trees").join(tree_name(project))
}

/// The real rsync on the test's PATH. The sandbox's stub directory is not on the test process's PATH.
fn real_rsync() -> PathBuf {
  let path = std::env::var_os("PATH").expect("PATH is set");
  std::env::split_paths(&path)
    .map(|dir| dir.join("rsync"))
    .find(|candidate| candidate.is_file())
    .expect("rsync is on PATH")
}

/// The environment of a sync test: the fake ssh and the stand-in build home, with the sync's tree transfers run by the
/// real rsync.
fn sync_env(sandbox: &Sandbox) -> Env {
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(sandbox);
  install_fake_build_home(sandbox);
  let mut env = fake_build_home_env(sandbox);
  env.insert("FAKE_REAL_RSYNC".to_string(), real_rsync().display().to_string());
  env
}

/// Writes one empty file per index into `dir`, named by `name`, creating `dir` first.
fn write_empty_files(dir: &Path, count: usize, name: impl Fn(usize) -> String) {
  fs::create_dir_all(dir).expect("create the directory");
  for index in 0..count {
    fs::write(dir.join(name(index)), b"").expect("write a build file");
  }
}

fn entry_count(dir: &Path) -> usize {
  fs::read_dir(dir).expect("read the directory").count()
}

/// perf-autotune builds into `<tree>/target`, and its second sync failed with "Argument list too long" once that directory
/// held this many files: the ignore rules for its files passed the argument limit. The rules now reach rsync through a
/// file, so the second sync succeeds and keeps every build file on the build host.
#[test]
#[ignore = "integration"]
fn a_second_sync_with_a_large_root_target_directory_keeps_every_file_and_succeeds() {
  let sandbox = Sandbox::new();
  let env = sync_env(&sandbox);
  let project = project_with_target_ignored(&sandbox, &["file.txt"]);
  let tree = build_tree(&sandbox, &project);
  let first = run_runner(&env, &project, &["echo", "remote"]);
  assert_eq!(first.code, 0, "{}", first.describe());
  write_empty_files(&tree.join("target"), ARG_LIMIT_FILES, |index| format!("out-{index:05}"));

  let second = run_runner(&env, &project, &["echo", "remote"]);

  assert_eq!(second.code, 0, "{}", second.describe());
  assert!(!second.stderr.contains("Argument list too long"), "{}", second.describe());
  assert_eq!(
    entry_count(&tree.join("target")),
    ARG_LIMIT_FILES,
    "the sync's delete removed build files: {}",
    second.describe()
  );
  assert!(
    !project.join("target").exists(),
    "a build file came back to the local tree: {}",
    second.describe()
  );
}

/// A command that leaves `ARG_LIMIT_FILES` files in `<tree>/target` makes the copy-back's ignore rules pass the argument
/// limit too. The copy-back reads them from the same rules file, so it copies nothing back and succeeds.
#[test]
#[ignore = "integration"]
fn a_command_that_leaves_a_large_root_target_directory_copies_back_without_the_build_files() {
  let sandbox = Sandbox::new();
  let mut env = sync_env(&sandbox);
  let project = project_with_target_ignored(&sandbox, &["file.txt"]);
  let target = build_tree(&sandbox, &project).join("target");
  let hook = sandbox.root().join("command-hook.sh");
  fs::write(
    &hook,
    format!(
      "mkdir -p -- '{dir}'\nfor ((i = 0; i < {ARG_LIMIT_FILES}; i++)); do\n  printf -v name 'out-%05d' \"$i\"\n  : >\"{dir}/$name\"\ndone\n",
      dir = target.display()
    ),
  )
  .expect("write the command hook");
  env.insert("FAKE_COMMAND_HOOK".to_string(), hook.display().to_string());

  let run = run_runner(&env, &project, &["echo", "remote"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(!run.stderr.contains("could not be copied back"), "{}", run.describe());
  assert!(!run.stderr.contains("Argument list too long"), "{}", run.describe());
  assert_eq!(entry_count(&target), ARG_LIMIT_FILES, "{}", run.describe());
  assert!(
    !project.join("target").exists(),
    "a build file was copied back to the local tree: {}",
    run.describe()
  );
}

/// Names that an ignored remote file may carry: spaces, a leading and a trailing space, a tab, rsync's pattern characters,
/// and a newline and a carriage return, which a one-line rules file cannot hold.
const AWKWARD_NAMES: &[&str] = &[
  "a b.txt",
  " lead and trail ",
  "tab\tname",
  "star*.txt",
  "q?.txt",
  "br[x].txt",
  "br]y.txt",
  "hash#semi;.txt",
  "new\nline",
  "carriage\rreturn",
];

/// Each ignored remote file keeps its name through the sync's delete, and no such file is copied back: the rules of an
/// awkward name protect and hide it as they did before the rules moved into a file.
#[test]
#[ignore = "integration"]
fn ignored_remote_files_with_awkward_names_survive_the_sync_and_stay_on_the_build_host() {
  let sandbox = Sandbox::new();
  let env = sync_env(&sandbox);
  let project = sandbox.dir("project");
  fs::write(project.join(".gitignore"), "ignored/\n").expect("write the ignore file");
  fs::write(project.join("file.txt"), "content\n").expect("write the project file");
  make_git_repo(&project);
  let ignored = build_tree(&sandbox, &project).join("ignored");
  let first = run_runner(&env, &project, &["echo", "remote"]);
  assert_eq!(first.code, 0, "{}", first.describe());
  fs::create_dir_all(&ignored).expect("create the ignored directory");
  for name in AWKWARD_NAMES {
    fs::write(ignored.join(name), b"").expect("write an ignored build file");
  }

  let second = run_runner(&env, &project, &["echo", "remote"]);

  assert_eq!(second.code, 0, "{}", second.describe());
  for name in AWKWARD_NAMES {
    assert!(
      ignored.join(name).exists(),
      "the sync's delete removed the ignored file {name:?}: {}",
      second.describe()
    );
  }
  assert!(
    !project.join("ignored").exists(),
    "an ignored build file was copied back to the local tree: {}",
    second.describe()
  );
}

/// A tracked file that was deleted locally is deleted on the build host by the next sync, and an ignored remote file
/// survives that same sync.
#[test]
#[ignore = "integration"]
fn a_file_deleted_locally_is_deleted_remotely_and_an_ignored_remote_file_survives() {
  let sandbox = Sandbox::new();
  let env = sync_env(&sandbox);
  let project = project_with_target_ignored(&sandbox, &["file.txt", "gone.txt"]);
  let tree = build_tree(&sandbox, &project);
  let first = run_runner(&env, &project, &["echo", "remote"]);
  assert_eq!(first.code, 0, "{}", first.describe());
  assert!(tree.join("gone.txt").exists(), "the first sync did not upload gone.txt");
  fs::remove_file(project.join("gone.txt")).expect("delete gone.txt locally");
  write_empty_files(&tree.join("target"), 1, |_| "build.out".to_string());

  let second = run_runner(&env, &project, &["echo", "remote"]);

  assert_eq!(second.code, 0, "{}", second.describe());
  assert!(
    !tree.join("gone.txt").exists(),
    "the sync kept a file deleted locally: {}",
    second.describe()
  );
  assert!(
    tree.join("file.txt").exists(),
    "the sync deleted a file that is still local: {}",
    second.describe()
  );
  assert!(
    tree.join("target/build.out").exists(),
    "the sync deleted an ignored remote file: {}",
    second.describe()
  );
}

/// git decides what the sync carries. A tracked file reaches the build host and comes back changed even when an ignore
/// pattern, a `!` exception or a standing exclude covers it. An untracked ignored file, in the root repository or a nested
/// one, crosses in neither direction, and a remote one survives the next sync.
#[test]
#[ignore = "integration"]
fn every_tracked_file_is_synced_and_untracked_ignored_files_are_not() {
  let sandbox = Sandbox::new();
  let mut env = sync_env(&sandbox);
  let project = sandbox.dir("project");
  let write = |path: &str, content: &str| {
    let path = project.join(path);
    fs::create_dir_all(path.parent().expect("a parent")).expect("create the directory");
    fs::write(path, content).expect("write a project file");
  };
  write(".gitignore", "*.png\n!keep/*.png\nout/\n");
  let tracked = ["keep/a.png", "data/forced.png", "pkg/__pycache__/fixture.bin"];
  for path in tracked {
    write(path, "tracked\n");
  }
  make_git_repo(&project);
  git_stdout(&project, &["add", "-f", "data/forced.png", "pkg/__pycache__/fixture.bin"]);
  write("nested/.gitignore", "secret\n");
  write("nested/code.txt", "code\n");
  make_git_repo(&project.join("nested"));
  let ignored = ["loose.png", "data/loose.png", "pkg/__pycache__/loose.pyc", "nested/secret"];
  for path in ignored {
    write(path, "ignored\n");
  }
  let tree = build_tree(&sandbox, &project);

  let first = run_runner(&env, &project, &["echo", "remote"]);

  assert_eq!(first.code, 0, "{}", first.describe());
  for path in tracked.into_iter().chain(["nested/code.txt"]) {
    assert!(tree.join(path).exists(), "{path} did not reach the build host: {}", first.describe());
  }
  for path in ignored {
    assert!(!tree.join(path).exists(), "{path} reached the build host: {}", first.describe());
  }

  fs::create_dir(tree.join("alias")).expect("create a stale remote directory");
  std::os::unix::fs::symlink("keep", project.join("alias"))
    .expect("replace the directory with a link");
  git_stdout(&project, &["add", "alias"]);

  // The fake ssh skips the synthetic commit, so the hook gives the tree the repository that a build host tree has.
  let hook = sandbox.root().join("command-hook.sh");
  fs::write(
    &hook,
    format!(
      "cd -- '{}' && git init -q && mkdir -p out cache && touch new.png nested/secret cache/data && echo '*' >cache/.gitignore && echo changed by the command >data/forced.png\n",
      tree.display()
    ),
  )
  .expect("write the command hook");
  env.insert("FAKE_COMMAND_HOOK".to_string(), hook.display().to_string());

  let second = run_runner(&env, &project, &["echo", "remote"]);

  assert_eq!(second.code, 0, "{}", second.describe());
  assert!(tree.join("alias").is_symlink());
  let changed = fs::read_to_string(project.join("data/forced.png")).expect("read the tracked file");
  assert_eq!(changed, "changed by the command\n", "{}", second.describe());
  assert!(!project.join("new.png").exists(), "{}", second.describe());
  assert!(!project.join("out").exists(), "{}", second.describe());
  assert!(!project.join("cache/data").exists(), "{}", second.describe());
  assert_eq!(fs::read_to_string(project.join("nested/secret")).expect("read"), "ignored\n");

  env.remove("FAKE_COMMAND_HOOK");
  let third = run_runner(&env, &project, &["echo", "remote"]);

  assert_eq!(third.code, 0, "{}", third.describe());
  for path in ["new.png", "out", "cache/data", "nested/secret"] {
    assert!(
      tree.join(path).exists(),
      "the sync deleted the ignored remote {path}: {}",
      third.describe()
    );
  }
}

// Each make-room request of the pick's room check costs a process start per host, so a test that runs one takes over
// 0.1 s alone. Such tests are integration tests, which dev/integration-paths.toml selects for dev/remote-run changes.
#[test]
#[ignore = "integration"]
fn pick_host_takes_the_second_host_when_the_first_is_short() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let env = run_env(&sandbox, TWO_HOSTS);
  set_free_kib(&sandbox, "build-a", LOW_KIB);
  let run = run_runner(&env, &project, &["--pick-host"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(run.stdout, "build-b\n", "{}", run.describe());
  assert!(
    run.stderr.contains("skipped build host build-a: free 45 GiB < floor 100 GiB + 120 GiB"),
    "{}",
    run.describe()
  );
  assert!(run.stderr.contains("using build host build-b (free"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn pick_host_takes_the_first_host_when_it_has_room_and_asks_no_second_host() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let env = run_env(&sandbox, TWO_HOSTS);
  let run = run_runner(&env, &project, &["--pick-host"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(run.stdout, "build-a\n", "{}", run.describe());
  assert!(!ssh_log(&sandbox).contains("build-b"), "the pick asked build-b: {}", ssh_log(&sandbox));
}

/// A pick with no host that qualifies stops with 87 and names each listed host with its reason.
#[test]
#[ignore = "integration"]
fn pick_host_names_each_short_host_with_its_free_space_and_exits_87() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let env = run_env(&sandbox, TWO_HOSTS);
  set_free_kib(&sandbox, "build-a", LOW_KIB);
  set_free_kib(&sandbox, "build-b", LOW_KIB);
  let run = run_runner(&env, &project, &["--pick-host"]);
  assert_eq!(run.code, 87, "{}", run.describe());
  assert_eq!(run.stdout, "", "{}", run.describe());
  assert!(run.stderr.contains("no listed build host can take this build"), "{}", run.describe());
  assert!(
    run.stderr.contains("build-a: free 45 GiB < floor 100 GiB + 120 GiB"),
    "{}",
    run.describe()
  );
  assert!(
    run.stderr.contains(
      "build-b: free 45 GiB < floor 100 GiB + 120 GiB for running builds, no build directory"
    ),
    "{}",
    run.describe()
  );
}

/// A pick with failover off and host3 short names host0 for the rerun, and only reads host0: the pick takes no room there.
#[test]
#[ignore = "integration"]
fn pick_host_with_failover_off_names_the_other_host_for_the_rerun() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let mut env = run_env(&sandbox, TWO_HOSTS);
  env.insert("ENABLE_BUILD_HOST_FAILOVER".to_string(), "0".to_string());
  set_free_kib(&sandbox, "build-a", LOW_KIB);
  let run = run_runner(&env, &project, &["--pick-host"]);
  assert_eq!(run.code, 87, "{}", run.describe());
  assert_eq!(run.stdout, "", "{}", run.describe());
  rerun_names_host(&run, "build-b");
  stop_text_is_not_printed(&run);
  only_room_checks_reach(&ssh_log(&sandbox), "build-b");
}

#[test]
fn pick_host_names_the_pinned_host_without_a_check() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let mut env = run_env(&sandbox, TWO_HOSTS);
  env.insert("REMOTE_RUN_BUILD_HOST".to_string(), "build-b".to_string());
  set_free_kib(&sandbox, "build-b", LOW_KIB);
  let run = run_runner(&env, &project, &["--pick-host"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(run.stdout, "build-b\n", "{}", run.describe());
  assert_eq!(ssh_log(&sandbox), "", "the pinned pick reached a host: {}", ssh_log(&sandbox));
}

#[test]
fn pick_host_with_a_zero_floor_takes_the_first_answering_host_and_probes_no_room() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let env = run_env(&sandbox, TWO_HOSTS_NO_FLOOR);
  set_free_kib(&sandbox, "build-a", LOW_KIB);
  let run = run_runner(&env, &project, &["--pick-host"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(run.stdout, "build-a\n", "{}", run.describe());
  assert!(
    !ssh_log(&sandbox).contains("make-room"),
    "the zero floor asked for room: {}",
    ssh_log(&sandbox)
  );
}

// The executable check costs an ssh call per host, as the connectivity check does, so a test with two hosts takes over
// 0.1 s alone and is an integration test.
#[test]
#[ignore = "integration"]
fn pick_host_skips_a_host_without_the_executable_before_it_makes_room() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let env = run_env(&sandbox, TWO_HOSTS);
  install_claude(&sandbox, "build-b");
  let run = run_runner(&env, &project, &["--pick-host", "~/.local/bin/claude"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(run.stdout, "build-b\n", "{}", run.describe());
  assert!(
    run.stderr.contains("skipped build host build-a: no executable ~/.local/bin/claude"),
    "{}",
    run.describe()
  );
  let log = ssh_log(&sandbox);
  assert!(
    !log.lines().any(|line| line.contains("build-a") && line.contains("--make-room")),
    "build-a made room for a run it cannot take: {log}"
  );
}

#[test]
#[ignore = "integration"]
fn pick_host_names_each_host_without_the_executable_and_exits_87() {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  install_cli(&sandbox);
  let project = project(&sandbox);
  let env = run_env(&sandbox, TWO_HOSTS);
  let run = run_runner(&env, &project, &["--pick-host", "~/.local/bin/claude"]);
  assert_eq!(run.code, 87, "{}", run.describe());
  assert_eq!(run.stdout, "", "{}", run.describe());
  assert!(run.stderr.contains("build-a: no executable ~/.local/bin/claude"), "{}", run.describe());
  assert!(run.stderr.contains("build-b: no executable ~/.local/bin/claude"), "{}", run.describe());
  assert!(!ssh_log(&sandbox).contains("make-room"), "a host made room: {}", ssh_log(&sandbox));
}

/// Runs `arguments` through the runner on two listed hosts, with `available` MiB of memory on build-a and build-b and a
/// removable build directory on build-a, which is short of disk.
fn run_with_memory(
  arguments: &[&str],
  available: [u64; 2],
  pinned: bool,
) -> (Sandbox, Run, PathBuf) {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let mut env = build_env(&sandbox, TWO_HOSTS);
  if pinned {
    env.insert("ENABLE_BUILD_HOST_FAILOVER".to_string(), "0".to_string());
  }
  let build = install_caller_tree(&sandbox, "build-a", "tree-a", now_epoch() - 30 * 3600);
  set_shown_free(&sandbox, "build-a", 90 * GIB_KIB, 1);
  set_available_mib(&sandbox, "build-a", available[0]);
  set_available_mib(&sandbox, "build-b", available[1]);
  let run = run_runner(&env, &project, arguments);
  (sandbox, run, build)
}

const PASSED_OVER_A: &str =
  "passed over build host build-a: MemAvailable 12000 MiB < floor 25000 MiB";
const DISK_ALONE: &str = "the disk rule alone chooses";

#[test]
#[ignore = "integration"]
fn a_first_host_short_of_memory_is_passed_over_and_not_cleaned() {
  let (sandbox, run, build) = run_with_memory(&["cargo", "build"], [LOW_MIB, ROOMY_MIB], false);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains(PASSED_OVER_A), "{}", run.describe());
  assert!(run.stderr.contains("using build host build-b"), "{}", run.describe());
  assert!(build.exists(), "the passed-over host was cleaned: {}", run.describe());
  assert!(
    !ssh_log(&sandbox).lines().any(|l| l.contains("build-a") && l.contains("--make-room")),
    "build-a was asked for room: {}",
    ssh_log(&sandbox)
  );
}

#[test]
#[ignore = "integration"]
fn the_tree_host_short_of_memory_is_passed_over() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let env = build_env(&sandbox, TWO_HOSTS);
  install_remote_tree(&sandbox, "build-b", &tree_name(&project));
  set_available_mib(&sandbox, "build-b", LOW_MIB);
  let run = run_runner(&env, &project, &["cargo", "build"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("passed over build host build-b"), "{}", run.describe());
  assert!(run.stderr.contains("using build host build-a"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn hosts_all_short_of_memory_leave_the_choice_to_the_disk_rule() {
  let (_sandbox, run, build) = run_with_memory(&["cargo", "build"], [LOW_MIB, LOW_MIB], false);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains(DISK_ALONE), "{}", run.describe());
  assert!(run.stderr.contains("using build host build-a"), "{}", run.describe());
  assert!(!build.exists(), "the disk rule did not clean the chosen host: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn an_unreadable_memory_value_does_not_pass_a_host_over() {
  let sandbox = Sandbox::new();
  let project = project(&sandbox);
  let env = build_env(&sandbox, TWO_HOSTS);
  fs::write(sandbox.root().join("probe/build-a/meminfo"), "MemTotal: 1 kB\n").expect("meminfo");
  let run = run_runner(&env, &project, &["cargo", "build"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(
    run.stderr.contains("cannot read MemAvailable of build host build-a"),
    "{}",
    run.describe()
  );
  assert!(run.stderr.contains("using build host build-a"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pinned_run_short_of_memory_stays_and_reports_it() {
  let (_sandbox, run, _build) = run_with_memory(&["cargo", "build"], [LOW_MIB, ROOMY_MIB], true);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("low on memory"), "{}", run.describe());
  assert!(run.stderr.contains("using build host build-a"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn pick_host_passes_over_a_first_host_short_of_memory() {
  let (_sandbox, run, build) = run_with_memory(&["--pick-host"], [LOW_MIB, ROOMY_MIB], false);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(run.stdout, "build-b\n", "{}", run.describe());
  assert!(run.stderr.contains(PASSED_OVER_A), "{}", run.describe());
  assert!(build.exists(), "the passed-over host was cleaned: {}", run.describe());
}

/// The command and its grandchild run at oom_score_adj 500, and the runner, the command's parent, keeps the value it
/// started with.
#[test]
#[ignore = "integration"]
fn a_command_and_its_grandchild_run_at_the_command_oom_score() {
  let sandbox = Sandbox::new();
  let base = install_fake_build_home(&sandbox);
  install_room_tree(&base, "tree-a", &sandbox.dir("local-a"), now_epoch());
  let env = room_env(&sandbox, &sandbox.root().join("build-home"), 200, 0, &empty_hook(&sandbox));
  let script = "cat /proc/$$/oom_score_adj; sh -c 'cat /proc/$$/oom_score_adj; true'; \
                cat /proc/$PPID/oom_score_adj";
  let run = spawn_driver(&env, &base.join("trees/tree-a"), "", &["sh", "-c", script])
    .wait_with_output()
    .expect("wait for the driver");
  let own = fs::read_to_string("/proc/self/oom_score_adj").expect("the test's own score");
  assert_eq!(
    String::from_utf8_lossy(&run.stdout),
    format!("500\n500\n{own}"),
    "{}",
    String::from_utf8_lossy(&run.stderr)
  );
}

/// Copies the runner and its limit module into the sandbox with a limit of 200 MiB in place of the program's constant,
/// which no setting changes.
fn small_limit_runner(sandbox: &Sandbox) -> PathBuf {
  let dir = sandbox.dir("small-limit");
  let scripts = harness::repo_root().join(SCRIPTS);
  fs::copy(remote_exec_pl(), dir.join("remote-exec.pl")).expect("copy the runner");
  let module =
    fs::read_to_string(scripts.join("remote-exec.limit.pl")).expect("read the limit module");
  let constant = "my $MEMORY_LIMIT_BYTES = 20 * 1024**3;";
  assert!(module.contains(constant), "the limit module lost its constant");
  let small = module.replace(constant, "my $MEMORY_LIMIT_BYTES = 200 * 1024**2;");
  fs::write(dir.join("remote-exec.limit.pl"), small).expect("write the limit module");
  fs::copy(scripts.join("remote-exec.namespace.pl"), dir.join("remote-exec.namespace.pl"))
    .expect("copy the namespace module");
  dir.join("remote-exec.pl")
}

/// The cgroup directory of the shell that runs this, as a shell expression.
const OWN_CGROUP: &str = "/sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)";

/// Runs `script` under the small limit and asserts the limit's line, the nonzero status, and a removed TMPDIR.
fn assert_run_reaches_the_limit(script: &str) {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let env = remote_exec_env(&sandbox);
  let temp_record = sandbox.root().join("tmpdir");
  let script = format!("echo \"$TMPDIR\" >'{}'; {script}", temp_record.display());
  let tree = sandbox.root().join("scripts/remote-run/trees/proj");
  let mut command = Command::new("perl");
  command.arg(small_limit_runner(&sandbox)).arg("--run-tree").arg(tree);
  command.arg(payload(".", "", &["sh", "-c", &script]));
  command.env_clear();
  command.envs(&env);
  let run = harness::run(&mut command);
  assert_eq!(run.code, 137, "{}", run.describe());
  let line =
    "remote-exec: the run reached its memory limit of 200 MiB, so the kernel ended its processes\n";
  assert!(run.stderr.contains(line), "{}", run.describe());
  let temp = fs::read_to_string(&temp_record).expect("the command recorded its TMPDIR");
  assert!(!Path::new(temp.trim()).exists(), "TMPDIR is left: {temp}");
}

/// Allocates 400 MiB of anonymous memory, as a shell command.
const ALLOCATE: &str = "perl -e '$n = 400 * 1024 * 1024; $x = q(a) x $n; sleep 1'";

#[test]
#[ignore = "integration"]
fn a_command_that_allocates_over_the_limit_ends_the_run() {
  assert_run_reaches_the_limit(&format!("exec {ALLOCATE}"));
}

#[test]
#[ignore = "integration"]
fn tmpdir_files_over_the_limit_end_the_run() {
  assert_run_reaches_the_limit(
    "exec dd if=/dev/zero of=\"$TMPDIR/big\" bs=1M count=400 status=none",
  );
}

#[test]
#[ignore = "integration"]
fn a_command_that_hides_the_kill_still_fails_the_run() {
  assert_run_reaches_the_limit(&format!("{ALLOCATE}; exit 0"));
}

#[test]
#[ignore = "integration"]
fn a_grandchild_that_allocates_over_the_limit_ends_the_run() {
  assert_run_reaches_the_limit(&format!(
    "cat >\"$TMPDIR/allocate\" <<'END'\n{ALLOCATE}\nEND\nsh -c 'sh \"$TMPDIR/allocate\"; true'; exit 0"
  ));
}

/// The command's cgroup carries the limit and no swap, and the runner is alone in the cgroup beside it.
#[test]
#[ignore = "integration"]
fn a_command_runs_under_the_limit_and_the_runner_does_not() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  let env = remote_exec_env(&sandbox);
  let script = format!(
    "cat {OWN_CGROUP}/memory.max {OWN_CGROUP}/memory.swap.max; cut -d: -f3 /proc/self/cgroup; \
     wc -l <{OWN_CGROUP}/../runner/cgroup.procs"
  );
  let run = run_remote_exec(&env, &payload(".", "", &["sh", "-c", &script]));
  assert_eq!(run.code, 0, "{}", run.describe());
  let lines: Vec<&str> = run.stdout.lines().collect();
  let [max, swap, own, runners] = lines[..] else { panic!("{}", run.describe()) };
  assert_eq!((max, swap), ("21474836480", "0"), "{}", run.describe());
  assert!(own.ends_with("/command"), "{}", run.describe());
  assert_eq!(runners, "1", "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_run_whose_limit_cannot_be_set_does_not_start() {
  let sandbox = Sandbox::new();
  install_remote_state(&sandbox);
  sandbox.stub("systemd-run", "echo 'Failed to connect to bus' >&2\nexit 1\n");
  let env = remote_exec_env(&sandbox);
  let started = sandbox.root().join("started");
  let run = run_remote_exec(&env, &payload(".", "", &["touch", &started.display().to_string()]));
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("cannot set the memory limit"), "{}", run.describe());
  assert!(run.stderr.contains("Failed to connect to bus"), "{}", run.describe());
  assert!(!started.exists(), "the command started: {}", run.describe());
}
