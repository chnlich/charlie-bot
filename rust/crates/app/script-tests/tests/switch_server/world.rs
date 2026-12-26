//! The switch's test world: one runtime clone, home, release root, log directory and private tmux socket under a sandbox
//! of stub commands. Each test builds its own, so nothing touches ~/.charliebot, ~/tools/charliebot-releases, the default
//! tmux server or the live port. A release binary is a link to a stored copy of the fake release server, which
//! answers the switch's readback and probe routes. The systemd commands are shell stubs.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsFd, OwnedFd};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::fs::symlink;
use std::os::unix::net::{SocketAddr, UnixListener};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use charliebot_core::inherited_listener::{USE_INHERITED_LISTENER_ENV, send_descriptor};
use charliebot_shell_harness::{
  self as harness, Env, Run, Sandbox, ScopeRecord, TempRoot, write_executable,
};
use charliebot_tasks::web_screenshots::window_sizes;
use chrono::{SecondsFormat, Utc};
use nix::unistd::getuid;
use regex::Regex;
use serde_json::{Map, Value, json};
use sha1::{Digest as _, Sha1};
use uuid::Uuid;

use super::binaries;
use super::shared_world::{git, git_identity, sha256_hex};

// The test side reserves the port; the fake server binary binds it with `listen_on`.
#[allow(dead_code)]
#[path = "../../src/port_reservation.rs"]
mod port_reservation;

pub const ACCESS_KEY: &str = "switch-test-key";
pub const SESSION: &str = "11111111-2222-3333-4444-555555555555";
/// The prior switch's record and runs file. Its stop line is the switch's last server stop, and check A takes the first
/// server log that holds a launch at or after that stop, by the launch line that the launcher appends to its log.
const PRIOR_SWITCH_LOG: &str = "switch_20250101_000000.log";
const PRIOR_SWITCH_RUNS: &str = "switch_20250101_000000.runs";
const NEW_SERVER_LAUNCH: &str = "2025-01-01 00:00:02.000";
const PRIOR_SWITCH_START: &str = "2025-01-01 00:00:00.000";
const PRIOR_SWITCH_STOP: &str = "2025-01-01 00:00:01.000";
const PRIOR_SWITCH_READBACK: &str = "2025-01-01 00:00:05.000";
/// The preflight's choice of the target's `charliebot`, which a check run on its own makes in its shell before the
/// check, as a switch does. Without it, each `$(helper ...)` subshell probes the binary's verbs again before its read:
/// 15 runs of the binary for each read in place of one, which an expiring check wait (`EXPIRING_WAIT_S`) does not
/// hold on a loaded runner.
const CHOOSE_HELPER: &str = "helper_binary";
const PRIOR_SWITCH_END: &str = "2025-01-01 00:00:09.000";
/// The check waits a test can shorten, by the variable that replaces each production wait.
pub const PROBE_WAIT: &str = "CHARLIEBOT_SWITCH_PROBE_WAIT_S";
pub const PROBE_CANCEL_WAIT: &str = "CHARLIEBOT_SWITCH_PROBE_CANCEL_WAIT_S";
pub const DELEGATION_WAIT: &str = "CHARLIEBOT_SWITCH_DELEGATION_WAIT_S";
pub const OUTCOME_WAIT: &str = "CHARLIEBOT_SWITCH_OUTCOME_WAIT_S";
/// The length of a check wait that a test lets run out. The steps inside the wait before the step that never ends
/// must fit in it, and their curl and helper runs slow with the runner's load: on two cores beside eight busy loops,
/// the archive's steps up to a follow-up run's stop took up to 1.1 s, and on a busy CI runner the delegate request,
/// whose stand-in runs `git worktree add`, took over 1 s. A test whose check ends on an event keeps the production
/// wait, so its check ends when the event comes.
pub const EXPIRING_WAIT_S: u64 = 5;
/// The `unanswered_count` of a behavior whose requests on the route all go unanswered.
pub const UNANSWERED_ALWAYS: u64 = u64::MAX;

/// The warning a cleanup step logs when it is left over after its retries. The wait it names is the one a test
/// shortens to [`EXPIRING_WAIT_S`].
pub fn leftover_warning(step: &str, session: &str) -> String {
  format!(
    "WARNING: check cleanup left over: the {step} of session {session} did not finish after retrying for \
     {EXPIRING_WAIT_S}s; to archive the session, run: charliebot session archive {session}"
  )
}
/// A prior switch that its caller's kill ended after the stop: its last line, and the server its pane launched after
/// that line, as switch 7's log ended four seconds before its server launched.
const KILLED_SWITCH_READBACK: &str = "2025-01-01 00:00:02.000";
const KILLED_SWITCH_SERVER_LAUNCH: &str = "2025-01-01 00:00:04.000";

/// The three backends each build registers, with their type and whether that build lets them re-attach.
const BACKENDS_OF_BUILDS: [(&str, &str, bool); 3] = [
  ("opencode", "opencode", false),
  ("antigravity", "antigravity", false),
  ("claude_code", "cc-claude", true),
];

/// The backends that the test config names, with the types the scan maps them to, and the probe call the check
/// sessions read.
const BACKEND_OPTIONS: &str = "backends:\n  calls:\n    probe: claude-opus\n  options:\n  - id: oc-deepseek-flash\n    type: opencode\n    label: OpenCode DeepSeek Flash\n    model: deepseek-flash\n  - id: agy-gemini-flash\n    type: antigravity\n    label: Antigravity Gemini Flash\n    model: gemini-flash\n  - id: claude-opus\n    type: cc-claude\n    label: Claude Opus\n    model: claude-opus\n";

/// The fake agents slice cgroup the weight-controller check reads, at the path the switch derives on the host.
fn world_agents_slice(cgroups: &Path) -> PathBuf {
  let uid = u32::from(getuid());
  cgroups.join(format!(
    "user.slice/user-{uid}.slice/user@{uid}.service/charliebot.slice/charliebot-agents.slice"
  ))
}

/// The switch world's `systemctl`: the manager preflight, the harness stub's show answers and the `daemon-reload` the
/// slice-unit install runs. The `daemon-reload` lands one line in the record file beside the stub.
const SWITCH_SYSTEMCTL: &str = r#"case "$*" in
  *show-environment*)
    exit 0
    ;;
  *daemon-reload*)
    printf 'daemon-reload\n' >> "${BASH_SOURCE[0]%/*}/systemctl.records"
    exit 0
    ;;
  *charliebot-agents.slice*)
    echo "ActiveState=${SYSTEMCTL_ACTIVE_STATE:-active}"
    echo "MemoryMax=${SYSTEMCTL_MEMORY_MAX:-{memory_max}}"
    echo "MemorySwapMax=${SYSTEMCTL_MEMORY_SWAP_MAX:-0}"
    echo "CPUWeight=${SYSTEMCTL_CPU_WEIGHT:-$(sed -n 's/^CPUWeight=//p' '{installed_slice}')}"
    echo "IOWeight=${SYSTEMCTL_IO_WEIGHT:-100}"
    ;;
  *)
    exit 1
    ;;
esac
"#;

/// One test's runtime clone, home, release root, log directory and tmux socket. The clone starts at `old_sha`.
pub struct World {
  pub sandbox: Sandbox,
  pub clone: PathBuf,
  pub home: PathBuf,
  pub releases: PathBuf,
  pub logs: PathBuf,
  pub socket: String,
  pub env: Env,
  /// The build before the crate grouping: the agents crate layout.
  pub pre_sha: String,
  /// The release that `current` names: the runtime/agents layout, where OpenCode and agy cannot re-attach.
  pub old_sha: String,
  /// The target release: one crate per backend, where OpenCode and agy can re-attach.
  pub rust_sha: String,
  /// A later release: agy cannot re-attach.
  pub new_sha: String,
  /// A later release whose checkout predates the slice-unit install owner.
  pub no_owner_sha: String,
  pub port: u16,
  port_listener: Mutex<Option<TcpListener>>,
  /// Holds the port while no server listens on it, so no other process can take it between two servers.
  _port_reservation: OwnedFd,
  /// The files the disk preflight reads instead of the live disk and cgroup tree.
  pub cgroups: PathBuf,
  pub proc: PathBuf,
  pub disk_stub: String,
  /// Processes the test started: the live runs' processes, the release and the improve loop's controller.
  pub live: Vec<Child>,
  /// Keeps one stored copy of each fake binary while this world links them.
  _binaries: Arc<TempRoot>,
}

/// The live capture step of a forward switch: a shell command that stands in for it, or the switch's own step.
enum Capture<'a> {
  Stub(&'a str),
  Real { known_view: &'a str },
}

/// The layouts a backend registration takes across the builds.
#[derive(Clone, Copy)]
enum Layout {
  /// The agents crate, before the crate grouping.
  Pre,
  /// The runtime/agents crate, after the grouping and before the split.
  Old,
  /// Each backend's own crate, before the crates merged into one backends crate.
  Split,
  /// Each backend's driver directory in the merged backends crate.
  Merged,
}

impl World {
  pub fn new() -> Self {
    let sandbox = Sandbox::new();
    let binaries = binaries::hold();
    let clone = sandbox.dir("clone");
    let scripts = sandbox.dir("clone/scripts");
    let home = sandbox.dir("home");
    fs::create_dir_all(home.join("sessions")).expect("the home's sessions directory");
    let releases = sandbox.dir("releases");
    let logs = sandbox.dir("logs");
    let runtime = sandbox.dir("runtime");
    let diskstats = sandbox.dir("disk").join("diskstats");
    let mountinfo = sandbox.dir("disk").join("mountinfo");
    let cgroups = sandbox.dir("cgroups");
    let proc = sandbox.dir("proc");
    let git_vars = git_env(&sandbox);
    // The root filesystem is a partition of one disk, as on the live host. The counters do not move, so the
    // preflight's sampler sees a quiet disk unless a test injects its own.
    fs::write(
      &diskstats,
      "8 0 sda 100 0 1000 0 0 0 0 0 0 0 0\n8 1 sda1 100 0 1000 0 0 0 0 0 0 0 0\n",
    )
    .expect("the fake diskstats");
    fs::write(&mountinfo, "28 1 8:1 / / rw,relatime shared:1 - ext4 /dev/root rw,discard\n")
      .expect("the fake mountinfo");

    copy_repo_file("scripts/start-server.sh", &scripts.join("start-server.sh"));
    copy_repo_file("scripts/server-log-retention.sh", &scripts.join("server-log-retention.sh"));
    copy_repo_file("scripts/log-writer.sh", &scripts.join("log-writer.sh"));
    copy_repo_file("scripts/switch-server.sh", &scripts.join("switch-server.sh"));
    fs::write(clone.join(".gitignore"), "*.log\n").expect("the ignored switch link");
    copy_repo_file("scripts/install-slice-units.sh", &scripts.join("install-slice-units.sh"));
    copy_repo_file("scripts/systemd-user.sh", &scripts.join("systemd-user.sh"));
    // The switch's live capture stage runs beside it, and the stage calls the page capture beside itself.
    copy_repo_file("scripts/live-capture.sh", &scripts.join("live-capture.sh"));
    copy_repo_file("scripts/live-shot.mjs", &scripts.join("live-shot.mjs"));
    // The switch's skill sync runs the clone's copy once a release stays serving.
    copy_repo_file("scripts/sync-skills.sh", &scripts.join("sync-skills.sh"));
    // The page capture imports the request guard, the page facts and the input profile from the checkout's dev/improve,
    // one directory above its scripts.
    let improve = sandbox.dir("clone/dev/improve");
    copy_repo_file("dev/improve/live-read-guard.mjs", &improve.join("live-read-guard.mjs"));
    copy_repo_file("dev/improve/live-page-facts.mjs", &improve.join("live-page-facts.mjs"));
    copy_repo_file("dev/improve/ux-input-profile.mjs", &improve.join("ux-input-profile.mjs"));
    let prompts = sandbox.dir("clone/prompts");
    copy_repo_file("prompts/live_view_check.md", &prompts.join("live_view_check.md"));
    // The input profile imports the window-size list from dev/, one directory above the profile.
    copy_repo_file("dev/window-sizes.json", &clone.join("dev/window-sizes.json"));
    // The switch sources the host release lock and caller gate from beside itself.
    fs::create_dir(scripts.join("release")).expect("the release scripts directory");
    copy_repo_file("scripts/home-paths.sh", &scripts.join("home-paths.sh"));
    copy_repo_file("scripts/release/lock.sh", &scripts.join("release/lock.sh"));
    copy_repo_file("scripts/release/executor.sh", &scripts.join("release/executor.sh"));
    // The switch sources its config views, its live-run recorder, its delegation removal, the back run, the pane lookup
    // and the target tree that it exports, from beside itself, as it does the lock.
    fs::create_dir(scripts.join("switch")).expect("the switch scripts directory");
    copy_repo_file("scripts/switch/target-tree.sh", &scripts.join("switch/target-tree.sh"));
    copy_repo_file("scripts/switch/back-run.sh", &scripts.join("switch/back-run.sh"));
    copy_repo_file("scripts/switch/pane-lookup.sh", &scripts.join("switch/pane-lookup.sh"));
    copy_repo_file("scripts/switch/disk.sh", &scripts.join("switch/disk.sh"));
    copy_repo_file("scripts/switch/parallel.sh", &scripts.join("switch/parallel.sh"));
    copy_repo_file("scripts/switch/finish.sh", &scripts.join("switch/finish.sh"));
    copy_repo_file("scripts/switch/holder.sh", &scripts.join("switch/holder.sh"));
    copy_repo_file("scripts/switch/talk-open.sh", &scripts.join("switch/talk-open.sh"));
    copy_repo_file("scripts/switch/live-runs.sh", &scripts.join("switch/live-runs.sh"));
    copy_repo_file("scripts/switch/readback.sh", &scripts.join("switch/readback.sh"));
    copy_repo_file("scripts/switch/server-state.sh", &scripts.join("switch/server-state.sh"));
    copy_repo_file("scripts/switch/prior-check.sh", &scripts.join("switch/prior-check.sh"));
    copy_repo_file("scripts/switch/config.sh", &scripts.join("switch/config.sh"));
    copy_repo_file("scripts/switch/check-request.sh", &scripts.join("switch/check-request.sh"));
    copy_repo_file("scripts/switch/cleanup.sh", &scripts.join("switch/cleanup.sh"));
    copy_repo_file(
      "scripts/switch/delegation-removal.sh",
      &scripts.join("switch/delegation-removal.sh"),
    );
    copy_repo_file("scripts/switch/skill-sync.sh", &scripts.join("switch/skill-sync.sh"));
    copy_repo_file("scripts/switch/ready-check.sh", &scripts.join("switch/ready-check.sh"));
    // The launcher's preflight reads its expected limits from this directory.
    let systemd = scripts.join("systemd");
    fs::create_dir_all(&systemd).expect("the systemd directory");
    for unit in fs::read_dir(harness::repo_root().join("scripts/systemd")).expect("the unit files")
    {
      let unit = unit.expect("a unit file");
      harness::copy_file(&unit.path(), &systemd.join(unit.file_name()));
    }

    // The first build predates the crate grouping: one module per backend under the agents crate.
    for (module, backend_type, enabled) in BACKENDS_OF_BUILDS {
      write_registration(&clone, module, backend_type, enabled, Layout::Pre);
    }
    git(&git_vars, &clone, &["init", "-q", "-b", "main"]);
    git(&git_vars, &clone, &["add", ".gitignore", "scripts", "rust", "prompts", "dev"]);
    git(&git_vars, &clone, &["commit", "-q", "-m", "fake runtime clone"]);
    let pre_sha = git(&git_vars, &clone, &["rev-parse", "HEAD"]);

    // The grouping moves the agents crate under runtime/. The registrations keep their module layout.
    for (module, _, _) in BACKENDS_OF_BUILDS {
      remove_registration(&clone, module, Layout::Pre);
    }
    write_registration(&clone, "opencode", "opencode", false, Layout::Old);
    write_registration(&clone, "antigravity", "antigravity", false, Layout::Old);
    write_registration(&clone, "claude_code", "cc-claude", true, Layout::Old);
    git(&git_vars, &clone, &["add", "rust"]);
    git(&git_vars, &clone, &["commit", "-q", "-m", "move the crates into group directories"]);
    let old_sha = git(&git_vars, &clone, &["rev-parse", "HEAD"]);

    // The split moves each registration into its own crate, and OpenCode and agy start re-attaching.
    for (module, _, _) in BACKENDS_OF_BUILDS {
      remove_registration(&clone, module, Layout::Old);
    }
    write_registration(&clone, "opencode", "opencode", true, Layout::Split);
    write_registration(&clone, "antigravity", "antigravity", true, Layout::Split);
    write_registration(&clone, "claude_code", "cc-claude", true, Layout::Split);
    git(&git_vars, &clone, &["add", "rust"]);
    git(&git_vars, &clone, &["commit", "-q", "-m", "move the backends into their own crates"]);
    let rust_sha = git(&git_vars, &clone, &["rev-parse", "HEAD"]);

    // The merge moves each registration into its driver directory. A later build turns agy's re-attachment back off
    // there, so a switch away from a merged build is read there too.
    for (module, _, _) in BACKENDS_OF_BUILDS {
      remove_registration(&clone, module, Layout::Split);
    }
    write_registration(&clone, "opencode", "opencode", true, Layout::Merged);
    write_registration(&clone, "antigravity", "antigravity", false, Layout::Merged);
    write_registration(&clone, "claude_code", "cc-claude", true, Layout::Merged);
    // The new release's agents slice differs from the old one, so a restore that skipped the install would leave this
    // text in the unit directory.
    let slice = clone.join("scripts/systemd/charliebot-agents.slice");
    let slice_text = fs::read_to_string(&slice).expect("the agents slice");
    // The host's installed agents slice starts as the old release's unit file. A switch that installs the target's
    // file replaces it, and the systemctl stub reports the CPU weight of the installed file.
    fs::write(sandbox.dir("user-units").join("charliebot-agents.slice"), &slice_text)
      .expect("the installed agents slice");
    fs::write(&slice, format!("{slice_text}# the new release's text\n"))
      .expect("the new agents slice");
    git(&git_vars, &clone, &["add", "rust", "scripts"]);
    git(&git_vars, &clone, &["commit", "-q", "-m", "new release"]);
    let new_sha = git(&git_vars, &clone, &["rev-parse", "HEAD"]);

    // This target has its own older installer name. Its switch must use the installer in the target tree.
    fs::rename(
      clone.join("scripts/install-slice-units.sh"),
      clone.join("scripts/legacy-install-slice-units.sh"),
    )
    .expect("the target's installer");
    let target_switch = clone.join("scripts/switch-server.sh");
    let script = fs::read_to_string(&target_switch).expect("the target switch");
    fs::write(
      &target_switch,
      script
        .replace("$SCRIPT_DIR/install-slice-units.sh", "$SCRIPT_DIR/legacy-install-slice-units.sh"),
    )
    .expect("the target switch's installer name");
    git(&git_vars, &clone, &["add", "scripts"]);
    git(&git_vars, &clone, &["commit", "-q", "-m", "a build before the slice-unit install owner"]);
    let no_owner_sha = git(&git_vars, &clone, &["rev-parse", "HEAD"]);

    let clone_text = clone.display().to_string();
    let origin = sandbox.root().join("origin.git");
    let origin_text = origin.display().to_string();
    git(
      &git_vars,
      sandbox.root(),
      &["clone", "-q", "--bare", clone_text.as_str(), origin_text.as_str()],
    );
    git(&git_vars, &clone, &["remote", "add", "origin", origin_text.as_str()]);
    git(&git_vars, &clone, &["checkout", "-q", old_sha.as_str()]);
    let step_sha = step_target_sha();
    for sha in [
      old_sha.as_str(),
      pre_sha.as_str(),
      rust_sha.as_str(),
      new_sha.as_str(),
      no_owner_sha.as_str(),
      step_sha.as_str(),
    ] {
      install_release(&releases, sha);
    }
    symlink(&old_sha, releases.join("current")).expect("the current release");

    // The launcher's slice preflight and its systemd-run scope, without the host's user manager. The switch world's
    // systemctl also serves the daemon-reload the slice-unit install runs, and records it (see `reload_records`).
    sandbox.install_systemd_stubs();
    let installed_slice = sandbox.dir("user-units").join("charliebot-agents.slice");
    sandbox.stub(
      "systemctl",
      &SWITCH_SYSTEMCTL
        .replace("{memory_max}", &harness::memtotal_percent_bytes(80).to_string())
        .replace("{installed_slice}", &installed_slice.display().to_string()),
    );
    // A healthy host for the weight-controller check: the agents slice carries every controller a switched-on
    // session-weight switch needs, io included, as it does once setup-io-share.sh has delegated io. The path mirrors
    // the host's, under the fake cgroup root.
    let agents_slice = world_agents_slice(&cgroups);
    fs::create_dir_all(&agents_slice).expect("the fake agents slice cgroup");
    fs::write(agents_slice.join("cgroup.controllers"), "cpu memory pids io\n")
      .expect("the fake controllers");
    // The skill sync's Claude discovery probe: the stand-in writes the debug line the real claude prints, with the
    // ancestor root's link count as the project count, so the probe's comparison passes. A test that needs the
    // probe to fail stubs claude again.
    sandbox.stub(
      "claude",
      r#"debug=
while [ $# -gt 0 ]; do
  if [ "$1" = --debug-file ]; then debug=$2; shift 2; else shift; fi
done
skills="${CHARLIEBOT_HOME:-}/.claude/skills"
n=$(find "$skills" -mindepth 1 -maxdepth 1 -type l 2>/dev/null | wc -l)
[ -z "$debug" ] || printf 'Loaded %s unique skills (project: %s)\n' "$n" "$n" >> "$debug"
exit 0
"#,
    );
    let (reservation, port_listener) =
      port_reservation::reserve_port().expect("a reserved port for the fake release server");
    let port = port_listener.local_addr().expect("the fake release server's address").port();
    let config = format!("server:\n  host: 127.0.0.1\n  port: {port}\n{BACKEND_OPTIONS}");
    fs::write(home.join("config.yaml"), config).expect("the config");
    fs::write(home.join("credentials.yaml"), format!("charliebot:\n  access_key: {ACCESS_KEY}\n"))
      .expect("the credentials");

    // The test process may run inside an agent turn, whose run token must not reach the switch: a test names one itself.
    let mut env = sandbox.env();
    env.remove("CHARLIEBOT_RUN_TOKEN");
    env.remove("GIT_CONFIG_COUNT");
    env.remove("GIT_CONFIG_KEY_0");
    env.remove("GIT_CONFIG_VALUE_0");
    env.insert("GIT_CONFIG_GLOBAL".to_string(), "/dev/null".to_string());
    env.remove("CHARLIEBOT_REPO_ROOT");
    env.insert("CHARLIEBOT_HOME".to_string(), home.display().to_string());
    // A switch log's stop stamp is the host's local clock, and the run records are UTC. The fixtures write both, so the
    // clock is UTC here and a stamp reads the same in each.
    env.insert("TZ".to_string(), "UTC".to_string());
    env.insert("CHARLIEBOT_RELEASES_DIR".to_string(), releases.display().to_string());
    env.insert("CHARLIEBOT_LOG_DIR".to_string(), logs.display().to_string());
    // The host release lock lives under the sandbox, never beside the user's home.
    env.insert(
      "CHARLIEBOT_RELEASE_LOCK".to_string(),
      sandbox.root().join("release.lock").display().to_string(),
    );
    // The slice units install into the sandbox, never into the user running the tests.
    env.insert(
      "CHARLIEBOT_SYSTEMD_USER_DIR".to_string(),
      sandbox.dir("user-units").display().to_string(),
    );
    env.insert("XDG_RUNTIME_DIR".to_string(), runtime.display().to_string());
    env.insert("DBUS_SESSION_BUS_ADDRESS".to_string(), "disabled:".to_string());
    // A long TMPDIR puts the sandbox's private TMUX_TMPDIR past the 108-byte unix socket path limit.
    let tmux_tmpdir = match std::env::var("TMUX_TMPDIR") {
      Ok(path) => path,
      Err(std::env::VarError::NotPresent) => "/tmp".to_string(),
      Err(error) => panic!("TMUX_TMPDIR is not valid UTF-8: {error}"),
    };
    env.insert("TMUX_TMPDIR".to_string(), tmux_tmpdir);
    let socket = format!("switch-test-{}", &Uuid::new_v4().simple().to_string()[..8]);
    env.insert("CHARLIEBOT_TMUX_SOCKET".to_string(), socket.clone());
    env.insert("CHARLIEBOT_SWITCH_STOP_WAIT_S".to_string(), "3".to_string());
    env.insert("CHARLIEBOT_SWITCH_READY_WAIT_S".to_string(), "30".to_string());
    // A run with no outcome is waited for this long before the readback calls it died; a test that needs a longer wait
    // sets the variable itself.
    env.insert(OUTCOME_WAIT.to_string(), "2".to_string());
    // The disk preflight reads these instead of the live disk, cgroup tree and /proc. Its sample window is zero and
    // its counters do not move, so a switch that does not inject a sampler sees a quiet disk at once.
    env.insert("CHARLIEBOT_SWITCH_DISKSTATS".to_string(), diskstats.display().to_string());
    env.insert("CHARLIEBOT_SWITCH_MOUNTINFO".to_string(), mountinfo.display().to_string());
    env.insert("CHARLIEBOT_SWITCH_CGROUP_ROOT".to_string(), cgroups.display().to_string());
    env.insert("CHARLIEBOT_SWITCH_PROC".to_string(), proc.display().to_string());
    env.insert("CHARLIEBOT_SWITCH_DISK_SAMPLE_S".to_string(), "0".to_string());
    env.insert("CHARLIEBOT_SWITCH_DISK_WAIT_S".to_string(), "5".to_string());
    env.remove("TMUX");
    env.remove("SYSTEMD_RUN_REFUSE_ALL");
    // The ready actions are a stand-in that passes unless a test points the switch at the real file: the probe and
    // delegation tests read the stand-in server's behavior, and the actions have their own tests.
    let stub_actions = sandbox.dir("stub-actions");
    write_executable(&stub_actions.join("ready-actions.sh"), "#!/usr/bin/env bash\nexit 0\n");
    env.insert(
      "CHARLIEBOT_SWITCH_READY_ACTIONS".to_string(),
      stub_actions.join("ready-actions.sh").display().to_string(),
    );

    let world = World {
      sandbox,
      clone,
      home,
      releases,
      logs,
      socket,
      env,
      pre_sha,
      old_sha,
      rust_sha,
      new_sha,
      no_owner_sha,
      port,
      port_listener: Mutex::new(Some(port_listener)),
      _port_reservation: reservation,
      cgroups,
      proc,
      disk_stub: String::new(),
      live: Vec::new(),
      _binaries: binaries,
    };
    // A prior switch that accounted for no runs, so the preflight's check A passes unless a test seeds its own.
    world.seed_prior_switch(&[], &[]);
    world
  }

  pub fn root(&self) -> &Path {
    self.sandbox.root()
  }

  pub fn switch_script(&self) -> PathBuf {
    self.clone.join("scripts/switch-server.sh")
  }

  /// The `daemon-reload` lines the systemctl stub recorded, oldest first. `extra` marks a line another test wrote
  /// into the same file, so an ordering test can read the reload against it.
  pub fn systemctl_records(&self) -> Vec<String> {
    let path = self.sandbox.bin().join("systemctl.records");
    if !path.exists() {
      return Vec::new();
    }
    fs::read_to_string(&path)
      .expect("read the systemctl records")
      .lines()
      .map(String::from)
      .collect()
  }

  /// The directory the slice units install into, which the environment redirected into the sandbox.
  pub fn user_units(&self) -> PathBuf {
    self.sandbox.dir("user-units")
  }

  /// Makes the target a commit on the serving commit's scripts that differs only in the agents slice's CPUWeight,
  /// set to `weight`. The target's release is installed under the new commit, and the clone returns to the serving one.
  pub fn retarget_cpu_weight(&mut self, weight: u32) {
    let slice = self.clone.join("scripts/systemd/charliebot-agents.slice");
    self.git(&self.clone, &["checkout", "-q", self.new_sha.as_str()]);
    let text = fs::read_to_string(&slice).expect("the target's agents slice");
    let text: String = text
      .lines()
      .map(|line| {
        if line.starts_with("CPUWeight=") {
          format!("CPUWeight={weight}")
        } else {
          line.to_string()
        }
      })
      .collect::<Vec<_>>()
      .join("\n")
      + "\n";
    fs::write(&slice, text).expect("the retargeted agents slice");
    self.git(&self.clone, &["commit", "-qam", "retarget the cpu weight"]);
    let sha = self.git(&self.clone, &["rev-parse", "HEAD"]);
    install_release(&self.releases, &sha);
    self.git(&self.clone, &["checkout", "-q", self.old_sha.as_str()]);
    self.new_sha = sha;
  }

  /// The agents slice's fake `cgroup.controllers`, rewritten.
  pub fn write_agents_controllers(&self, controllers: &str) {
    let path = world_agents_slice(&self.cgroups);
    fs::write(path.join("cgroup.controllers"), format!("{controllers}\n"))
      .expect("the fake controllers");
  }

  /// The home config rewritten with the two session-weight switches set to `cpu` and `io`, keeping the rest.
  pub fn set_weight_switches(&self, cpu: bool, io: bool) {
    let config = format!(
      "server:\n  host: 127.0.0.1\n  port: {}\n  enable_session_cpu_weight: {}\n  enable_session_io_weight: {}\n{BACKEND_OPTIONS}",
      self.port, cpu, io
    );
    fs::write(self.home.join("config.yaml"), config).expect("the config");
  }

  /// The clone's own switch command's run, as the operator does it from the runtime clone.
  pub fn switch(&self, args: &[&str]) -> Run {
    let mut command = harness::command("bash", &self.env);
    command.arg(self.switch_script()).args(args);
    harness::run(&mut command)
  }

  /// The switch run with `token` as its `CHARLIEBOT_RUN_TOKEN`, as a session's trigger runs it.
  pub fn switch_with_token(&self, args: &[&str], token: &str) -> Run {
    let mut env = self.env.clone();
    env.insert("CHARLIEBOT_RUN_TOKEN".to_string(), token.to_string());
    let mut command = harness::command("bash", &env);
    command.arg(self.switch_script()).args(args);
    harness::run(&mut command)
  }

  /// Starts the switch like `switch`, in a process group of its own, and returns the caller without waiting for it. Its
  /// output goes to the switch log, which `switch_logs_text` reads.
  pub fn spawn_switch(&self, args: &[&str]) -> Child {
    let mut command = harness::command("bash", &self.env);
    command
      .arg(self.switch_script())
      .args(args)
      .process_group(0)
      .stdin(Stdio::null())
      .stdout(Stdio::null())
      .stderr(Stdio::null());
    harness::spawn(&mut command)
  }

  /// The pid of the switch process that the systemd-run stub started last. A test waits for it to end.
  pub fn switch_unit_pid(&self) -> u32 {
    let text = fs::read_to_string(self.sandbox.bin().join("switch-unit.pid"))
      .expect("the switch unit's pid");
    text.trim().parse().expect("the switch unit's pid is a number")
  }

  /// The text of every switch log that a run wrote in the log directory, oldest name first. The seeded prior record is
  /// not a run's log, so its lines never satisfy a wait on a run.
  pub fn switch_logs_text(&self) -> String {
    let mut logs: Vec<PathBuf> = fs::read_dir(&self.logs)
      .expect("the log directory")
      .map(|entry| entry.expect("a log entry").path())
      .filter(|path| {
        let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
        name.starts_with("switch_") && name.ends_with(".log") && name != PRIOR_SWITCH_LOG
      })
      .collect();
    logs.sort();
    logs.iter().map(|path| fs::read_to_string(path).expect("a switch log")).collect()
  }

  /// The `backend` field of each create and delegate request the stand-in server served, as "kind backend-or-unset"
  /// lines, oldest first. The stand-in is the one a probe or delegation check started, in the server directory.
  pub fn fake_server_bodies(&self) -> Vec<String> {
    let path = self.root().join("server").join("bodies.log");
    if !path.is_file() {
      return Vec::new();
    }
    fs::read_to_string(path).expect("the bodies log").lines().map(String::from).collect()
  }

  /// The `request_id` of each chat message the stand-in server served, oldest first.
  pub fn fake_server_request_ids(&self) -> Vec<String> {
    let path = self.root().join("server").join("request_ids.log");
    if !path.is_file() {
      return Vec::new();
    }
    fs::read_to_string(path).expect("the request ids log").lines().map(String::from).collect()
  }

  /// The readback's adoption check, over the run records in `runs_file` and one launch's output.
  pub fn adopted(&self, runs_file: &Path, launch_output: &str) -> Run {
    let (launch_log, work) = self.launch_files(launch_output);
    let mut env = self.env.clone();
    env.insert("RUNS_FILE".to_string(), runs_file.display().to_string());
    env.insert("NEW_LOG".to_string(), launch_log.display().to_string());
    env.insert("NEW_OFFSET".to_string(), "0".to_string());
    env.insert("WORK".to_string(), work.display().to_string());
    env.insert("LOG".to_string(), self.logs.join("switch_test.log").display().to_string());
    let snippet = format!("source \"$1\" rust {} && adopted", self.rust_sha);
    let mut command = harness::command("bash", &env);
    command.args(["-c", snippet.as_str(), "bash"]).arg(repo_switch());
    harness::run(&mut command)
  }

  /// The forward path from the scan through the readback to the exit, with its stop, pane, server and probe steps
  /// stubbed out. `delegation` is the shell command that stands in for the delegation check. A switch back touches a
  /// marker file and exits 2, so a test tells a switch back from the switch's own exit.
  pub fn switch_forward(&self, run_pid: u32, launch_output: &str, delegation: &str) -> Run {
    self.switch_forward_with(run_pid, launch_output, delegation, ":")
  }

  /// [`World::switch_forward`] with `live` as the shell command standing in for the live capture step, so a test can
  /// make the capture fail and read the exit.
  pub fn switch_forward_with(
    &self,
    run_pid: u32,
    launch_output: &str,
    delegation: &str,
    live: &str,
  ) -> Run {
    self.forward_to(
      &self.rust_sha,
      run_pid,
      launch_output,
      delegation,
      Capture::Stub(live),
      &[],
      false,
    )
  }

  /// The forward path to `target`, a commit above the old release, with the switch's own capture step. The target
  /// release's CLI resolves only `known_view`, so a View line that names another view fails its capture.
  pub fn switch_forward_capturing(
    &self,
    target: &str,
    run_pid: u32,
    launch_output: &str,
    known_view: &str,
  ) -> Run {
    self.forward_to(target, run_pid, launch_output, ":", Capture::Real { known_view }, &[], false)
  }

  /// Like [`World::switch_forward_capturing`], with a stub `node` that writes each captured PNG and extra environment
  /// variables for the fake `charliebot` `backend run` judge handler. The judge's call reaches the server on the port,
  /// so the target's stand-in server listens there for the forward path.
  pub fn switch_forward_live(
    &self,
    target: &str,
    run_pid: u32,
    launch_output: &str,
    known_views: &str,
    extra_env: &[(&str, &str)],
  ) -> Run {
    self.sandbox.stub("node", "mkdir -p \"$(dirname \"$6\")\" && printf 'png\\n' > \"$6\"\n");
    let _server = self.stand_in_server(target);
    self.forward_to(
      target,
      run_pid,
      launch_output,
      ":",
      Capture::Real { known_view: known_views },
      extra_env,
      false,
    )
  }

  /// The forward path from the scan to the exit with the old server's real stop, so the switch's second read runs
  /// before its SIGTERM. A background sleep stands for the old server and dies on that SIGTERM. The hook after the
  /// first scan stands for the reads between the scan and the stop: it puts `gap_record`, the record of run `gap_run`,
  /// into the home, so that run starts in the gap. The switch's log and its runs file sit beside each other in the log
  /// directory.
  pub fn switch_forward_with_gap_run(
    &self,
    gap_run: &str,
    gap_record: &Path,
    launch_output: &str,
  ) -> Run {
    self.switch_forward_with_gap(gap_run, gap_record, launch_output, GapStart::BeforeRescan)
  }

  /// [`World::switch_forward_with_gap_run`] with the record landing during the second read, on its first registration
  /// read. That read is the one the re-scan spends its time in, so this is a run that starts while the re-scan is
  /// listing the home.
  pub fn switch_forward_with_run_during_rescan(
    &self,
    gap_run: &str,
    gap_record: &Path,
    launch_output: &str,
  ) -> Run {
    self.switch_forward_with_gap(gap_run, gap_record, launch_output, GapStart::DuringRescan)
  }

  /// [`World::switch_forward_with_gap_run`] where `disk_stub` decides when `$GAP_RECORD` lands in `$GAP_DIR`, if ever.
  pub fn switch_forward_with_disk_run(
    &self,
    gap_run: &str,
    gap_record: &Path,
    launch_output: &str,
  ) -> Run {
    self.switch_forward_with_gap(gap_run, gap_record, launch_output, GapStart::DiskStub)
  }

  fn switch_forward_with_gap(
    &self,
    gap_run: &str,
    gap_record: &Path,
    launch_output: &str,
    start: GapStart,
  ) -> Run {
    let (launch_log, work) = self.launch_files(launch_output);
    let gap_dir = self.home.join("sessions").join(SESSION).join("data/runs").join(gap_run);
    let mut env = self.env.clone();
    env.insert("CLONE".to_string(), self.clone.display().to_string());
    env.insert(
      "GAP_START".to_string(),
      match start {
        GapStart::BeforeRescan => "before_rescan",
        GapStart::DuringRescan => "during_rescan",
        GapStart::DiskStub => "disk_stub",
      }
      .to_string(),
    );
    env.insert("GAP_TRIGGER".to_string(), self.root().join("gap-trigger").display().to_string());
    let gap_bin = self.root().join("gap-bin");
    fs::create_dir_all(&gap_bin).expect("the gap directory");
    write_executable(&gap_bin.join("git"), gap_git(&real_git()));
    let path = env.get("PATH").cloned().expect("PATH is set");
    env.insert("PATH".to_string(), format!("{}:{path}", gap_bin.display()));
    env.insert("WANT".to_string(), format!("rust {}", self.rust_sha));
    env.insert("OLD_SHA".to_string(), self.old_sha.clone());
    env.insert("PORT".to_string(), self.port.to_string());
    // The preflight reads the access key from the home's credentials; this path starts below it, as forward_to does.
    env.insert("KEY".to_string(), ACCESS_KEY.to_string());
    env.insert("LOG".to_string(), self.logs.join("switch_test.log").display().to_string());
    env.insert("RUNS_FILE".to_string(), self.logs.join("switch_test.runs").display().to_string());
    env.insert("GAP_DIR".to_string(), gap_dir.display().to_string());
    env.insert("GAP_RECORD".to_string(), gap_record.display().to_string());
    env.insert("RESTORED".to_string(), self.root().join("restored").display().to_string());
    env.insert(
      "SYSTEMCTL_RECORDS".to_string(),
      self.sandbox.bin().join("systemctl.records").display().to_string(),
    );
    env.insert("NEW_LOG".to_string(), launch_log.display().to_string());
    env.insert("NEW_OFFSET".to_string(), "0".to_string());
    env.insert("WORK".to_string(), work.display().to_string());
    // Capture the real stop's pass line in the record that the next switch reads.
    let script = r#"
source "$1" rust "$2"
exec >> "$LOG" 2>&1
REPO_ROOT="$CLONE"
OLD_IMPL="rust $OLD_SHA"
PANE='%1'
PANE_PID=""
sleep 300 &
LISTENER_PID=$!
listener_pids() { echo "$LISTENER_PID"; }
impl_of_pid() { echo "$OLD_IMPL"; }
start_in_pane() { printf 'server-start\n' >> "$SYSTEMCTL_RECORDS"; }
wait_ready() { :; }
serving() { :; }
probe_turn() { :; }
delegation_check() { :; }
live_capture_stage() { :; }
prewarm_checkpoints() {
  if [ "$GAP_START" = during_rescan ]; then
    touch "$GAP_TRIGGER"
  elif [ "$GAP_START" = before_rescan ]; then
    mkdir -p "$GAP_DIR" && cp "$GAP_RECORD" "$GAP_DIR/metadata.json"
  fi
}
sync_skills() { :; }
switch_back() { log "switch back: $*"; touch "$RESTORED"; exit 2; }
DISK_STUB
switch_forward
"#
    .replace("DISK_STUB", &self.disk_stub);
    let mut command = harness::command("bash", &env);
    command.args(["-c", &script, "bash"]).arg(repo_switch()).arg(&self.rust_sha);
    harness::run(&mut command)
  }

  /// The target release's stand-in server, started on the world's port. It stops when the returned guard drops.
  fn stand_in_server(&self, target: &str) -> StandInServer {
    let listener = self.clone_port_listener();
    let log = OpenOptions::new()
      .create(true)
      .append(true)
      .open(self.root().join("stand-in-server.log"))
      .expect("the stand-in server's log");
    let child = harness::command(self.releases.join(target).join("charliebot-server"), &self.env)
      .env(USE_INHERITED_LISTENER_ENV, "1")
      .stdin(Stdio::from(OwnedFd::from(listener)))
      .stdout(Stdio::from(log.try_clone().expect("a log handle")))
      .stderr(Stdio::from(log))
      .spawn()
      .expect("the stand-in server starts");
    let server = StandInServer(child);
    for _ in 0..200 {
      if TcpStream::connect(("127.0.0.1", self.port)).is_ok() {
        return server;
      }
      thread::sleep(Duration::from_millis(50));
    }
    panic!("the stand-in server does not listen on port {}", self.port);
  }

  fn clone_port_listener(&self) -> TcpListener {
    self
      .port_listener
      .lock()
      .expect("the fake release server listener lock is not poisoned")
      .as_ref()
      .expect("the fake release server listener is still held")
      .try_clone()
      .expect("the fake release server listener is duplicated")
  }

  pub(super) fn take_port_listener(&self) -> Option<TcpListener> {
    self.port_listener.lock().expect("the fake release server listener lock is not poisoned").take()
  }

  /// The forward path to `new_sha` with the real ready actions: the probe turn and the delegation check are stubs, and
  /// the five actions run against the release's stand-in server with `node` stubbed by the caller.
  pub fn switch_forward_with_ready_actions(
    &self,
    run_pid: u32,
    launch_output: &str,
    extra_env: &[(&str, &str)],
  ) -> Run {
    self.forward_to(&self.new_sha, run_pid, launch_output, ":", Capture::Stub(":"), extra_env, true)
  }

  /// The forward path to `target` with the live capture step `capture` names.
  #[allow(
    clippy::too_many_arguments,
    reason = "each argument is one fact of the switch path's call"
  )]
  fn forward_to(
    &self,
    target: &str,
    run_pid: u32,
    launch_output: &str,
    delegation: &str,
    capture: Capture,
    extra_env: &[(&str, &str)],
    real_actions: bool,
  ) -> Run {
    let (launch_log, work) = self.launch_files(launch_output);
    let mut env = self.env.clone();
    env.insert("CLONE".to_string(), self.clone.display().to_string());
    env.insert("RUN_PID".to_string(), run_pid.to_string());
    env.insert("RESTORED".to_string(), self.root().join("restored").display().to_string());
    env.insert("RUNS_FILE".to_string(), self.root().join("switch.runs").display().to_string());
    env.insert("WANT".to_string(), format!("rust {target}"));
    env.insert("PORT".to_string(), self.port.to_string());
    env.insert("NEW_LOG".to_string(), launch_log.display().to_string());
    env.insert("NEW_OFFSET".to_string(), "0".to_string());
    env.insert("WORK".to_string(), work.display().to_string());
    env.insert("LOG".to_string(), self.logs.join("switch_test.log").display().to_string());
    // The preflight reads the access key from the home's credentials; the forward path here starts below it.
    env.insert("KEY".to_string(), ACCESS_KEY.to_string());
    env.insert("DELEGATION".to_string(), delegation.to_string());
    env.insert(
      "SYSTEMCTL_RECORDS".to_string(),
      self.sandbox.bin().join("systemctl.records").display().to_string(),
    );
    for (key, value) in extra_env {
      env.insert((*key).to_string(), (*value).to_string());
    }
    let live_stub = match capture {
      Capture::Stub(live) => {
        env.insert("LIVE_SHOTS".to_string(), live.to_string());
        "live_capture_stage() { $LIVE_SHOTS; }"
      }
      Capture::Real { known_view } => {
        env.insert("KNOWN_VIEW".to_string(), known_view.to_string());
        ""
      }
    };
    // The real actions need the check backend the preflight reads in a real switch; this path starts below it.
    let ready_actions_stub =
      if real_actions { "CHECK_BACKEND=\"claude-opus\"" } else { "ready_actions() { :; }" };
    let script = r#"
source "$1" rust "$2"
REPO_ROOT="$CLONE"
OLD_IMPL="$3"
PREV_IMPL="$3"
OLD_SHA="$4"
stop_serving() {
  OLD_STOPPED=1
  kill -KILL "$RUN_PID" 2>/dev/null
  [ -z "${ENDED_RECORD:-}" ] || cp "$ENDED_RECORD" "$RUN_RECORD"
  log "old server stopped"
}
start_in_pane() { printf 'server-start\n' >> "$SYSTEMCTL_RECORDS"; }
wait_ready() { :; }
serving() { :; }
probe_turn() { :; }
delegation_check() { $DELEGATION; }
READY_ACTIONS_STUB
sync_skills() { :; }
LIVE_STUB
DISK_STUB
switch_back() { log "switch back: $*"; touch "$RESTORED"; exit 2; }
switch_forward
"#
    .replace("LIVE_STUB", live_stub)
    .replace("READY_ACTIONS_STUB", ready_actions_stub)
    .replace("DISK_STUB", &self.disk_stub);
    let mut command = harness::command("bash", &env);
    command
      .args(["-c", &script, "bash"])
      .arg(repo_switch())
      .arg(target)
      .arg(format!("rust {}", self.old_sha))
      .arg(&self.old_sha);
    harness::run(&mut command)
  }

  /// The capture stage, `scripts/live-capture.sh`, over the commits from `old` to `target`, against a release CLI that
  /// resolves each view listed in `known_views` (one per line), and judges every View as shown. A `node` stub records
  /// each capture as `<view> <width>x<height>` and writes its PNG, so no server or browser runs. Returns the stage's run
  /// and the captures in order.
  pub fn live_capture(&self, old: &str, target: &str, known_views: &str) -> (Run, Vec<String>) {
    self.live_capture_as(old, target, known_views, None)
  }

  /// [`World::live_capture`] with `run_token` as the stage's `CHARLIEBOT_RUN_TOKEN`: the run the stage runs in. The
  /// stub release CLI refuses [`ENDED_RUN_TOKEN`], and the stub page load refuses any run token, so the stage must run
  /// its resolve and its page loads without the token.
  pub fn live_capture_as(
    &self,
    old: &str,
    target: &str,
    known_views: &str,
    run_token: Option<&str>,
  ) -> (Run, Vec<String>) {
    let release = self.prepare_release(known_views);
    let captured = self.root().join("captured");
    self.sandbox.stub("node", CAPTURE_NODE_STUB);
    let run = self.run_capture_stage(&release, old, target, self.port, run_token);
    let captures = if captured.exists() {
      fs::read_to_string(&captured).expect("the capture log").lines().map(str::to_string).collect()
    } else {
      Vec::new()
    };
    (run, captures)
  }

  /// The capture stage against the live server on `port`, with the real `node` and Chrome, and no stub for either.
  /// Returns the stage's run.
  pub fn live_capture_against(&self, port: u16, old: &str, target: &str, known_views: &str) -> Run {
    let release = self.prepare_release(known_views);
    self.run_capture_stage(&release, old, target, port, None)
  }

  /// The capture stage over the commits from `old` to `target`, on a release whose `charliebot` predates the
  /// access-key read. The stage makes no capture unless a View line lies in that range.
  pub fn live_capture_on_release_without_access_key(&self, old: &str, target: &str) -> Run {
    let release = self.prepare_release("");
    fs::write(release.join("predates-access-key"), "")
      .expect("the marker of the release that predates the read");
    self.run_capture_stage(&release, old, target, self.port, None)
  }

  /// The switch's export and capture of `target` over `old`, run as the switch runs them. The launcher
  /// `scripts/switch/target-tree.sh` exports `target`'s scripts tree beside the runtime clone and runs the target's
  /// switch script there. That script is a stand-in for the one capture call `scripts/switch-server.sh` makes, through
  /// the exported `live-capture.sh`: the real `node` runs the page capture, and Chrome is a stand-in that records its
  /// arguments and fails. Returns the launcher's run and the arguments Chrome was launched with, empty when the capture
  /// never reached Chrome.
  pub fn export_and_capture(
    &self,
    old: &str,
    target: &str,
    known_views: &str,
  ) -> (Run, Vec<String>) {
    let release = self.prepare_release(known_views);
    let tmp = self.root().join("tmp");
    fs::create_dir_all(&tmp).expect("the temporary directory");
    let chrome = self.root().join("chrome");
    harness::write_executable(&chrome, CHROME_RECORDER_STUB);
    let recorded = self.root().join("chrome-arguments");
    let mut env = self.env.clone();
    env.insert("CAPTURE_RELEASE".to_string(), release.display().to_string());
    env.insert("CAPTURE_OLD".to_string(), old.to_string());
    env.insert("CHARLIEBOT_LOG_DIR".to_string(), self.root().join("logs").display().to_string());
    env.insert("PORT".to_string(), self.port.to_string());
    env.insert("KEY".to_string(), ACCESS_KEY.to_string());
    env.insert("LIVE_SHOT_CHROME".to_string(), chrome.display().to_string());
    env.insert("LIVE_SHOT_TEST_ARGUMENTS".to_string(), recorded.display().to_string());
    env.insert("TMPDIR".to_string(), tmp.display().to_string());
    let mut command = harness::command("bash", &env);
    command
      .arg(harness::repo_root().join("scripts/switch/target-tree.sh"))
      .arg(&self.clone)
      .arg(target)
      .arg(self.root().join("switch.log"))
      .args(["rust", target]);
    let run = harness::run(&mut command);
    let arguments = if recorded.exists() {
      fs::read_to_string(&recorded)
        .expect("the Chrome arguments")
        .lines()
        .map(str::to_string)
        .collect()
    } else {
      Vec::new()
    };
    (run, arguments)
  }

  /// The release directory that the capture stage calls: the capture CLI stub and the views it resolves.
  fn prepare_release(&self, known_views: &str) -> PathBuf {
    let release = self.root().join("release");
    fs::create_dir_all(&release).expect("the release directory");
    let cli = release.join("charliebot");
    charliebot_shell_harness::write_executable(&cli, CAPTURE_CLI_STUB);
    fs::write(release.join("known-views.txt"), known_views).expect("the known views");
    let (width, height) = desktop_size();
    fs::write(release.join("screenshot-sizes.txt"), format!("{width}x{height}\n"))
      .expect("the sizes the stub reports");
    release
  }

  /// One run of `scripts/live-capture.sh` for the commits from `old` to `target`, against the server on `port`.
  fn run_capture_stage(
    &self,
    release: &Path,
    old: &str,
    target: &str,
    port: u16,
    run_token: Option<&str>,
  ) -> Run {
    let mut env = self.env.clone();
    env.insert("CHARLIEBOT_REPO_ROOT".to_string(), self.clone.display().to_string());
    env.insert("CHARLIEBOT_LOG_DIR".to_string(), self.root().join("logs").display().to_string());
    env.insert("CAPTURED".to_string(), self.root().join("captured").display().to_string());
    env.insert("PORT".to_string(), port.to_string());
    env.insert("KEY".to_string(), ACCESS_KEY.to_string());
    match run_token {
      Some(token) => env.insert("CHARLIEBOT_RUN_TOKEN".to_string(), token.to_string()),
      None => env.remove("CHARLIEBOT_RUN_TOKEN"),
    };
    let mut command = harness::command("bash", &env);
    command
      .arg(harness::repo_root().join("scripts/live-capture.sh"))
      .arg("--release")
      .arg(release)
      .args(["--name", "switch_test"])
      .arg(old)
      .arg(target);
    harness::run(&mut command)
  }

  /// The pending record's command, run as a live run runs it: `bash -c` on the record's text, in the environment of a
  /// run that holds `run_token`. The record names the stage's own log directory and clone, so the run reads and writes
  /// the same stage directory as the switch did.
  pub fn run_pending_judge(&self, record: &Path, run_token: &str) -> Run {
    let text = fs::read_to_string(record).expect("the pending record");
    let mut env = self.env.clone();
    env.insert("CHARLIEBOT_RUN_TOKEN".to_string(), run_token.to_string());
    env.insert("CAPTURED".to_string(), self.root().join("captured").display().to_string());
    env.insert("PORT".to_string(), self.port.to_string());
    env.insert("KEY".to_string(), ACCESS_KEY.to_string());
    let mut command = harness::command("bash", &env);
    command.args(["-c", text.as_str()]);
    harness::run(&mut command)
  }

  /// Sets `wait`, one of the check waits above, to [`EXPIRING_WAIT_S`] for the checks and switches this world runs.
  pub fn expire_wait(&mut self, wait: &str) {
    self.env.insert(wait.to_string(), EXPIRING_WAIT_S.to_string());
  }

  /// The switch's probe turn, run in a shell against a stand-in server that answers with `behavior`. Returns the
  /// turn's result and the requests the server served past the version probe. The probe waits are the production
  /// waits unless the test shortened one with [`World::expire_wait`].
  pub fn probe_turn(&self, behavior: &[(&str, Value)]) -> (Run, Vec<String>) {
    let server = self.start_fake_server(behavior);
    let env = self.check_env();
    let snippet =
      format!("source \"$1\" rust {} && {CHOOSE_HELPER} && probe_turn", step_target_sha());
    let mut command = harness::command("bash", &env);
    command.args(["-c", snippet.as_str(), "bash"]).arg(repo_switch());
    let run = harness::run(&mut command);
    (run, server.calls())
  }

  /// The switch's delegation check, run in a shell against a stand-in server that answers the delegate, task and
  /// archive routes with `behavior`. The check's REPO_ROOT is the runtime clone, so the worktree the server makes is
  /// a real worktree of it. Returns the check's result and the requests the server served past the version probe.
  /// The delegation wait and the probe cancel wait are the production waits unless the test shortened one with
  /// [`World::expire_wait`].
  pub fn delegation_check(&self, behavior: &[(&str, Value)]) -> (Run, Vec<String>) {
    let env = self.check_env();
    self.delegation_check_in(behavior, env)
  }

  /// The delegation check as `delegation_check` runs it, except that the check's `git worktree list --porcelain` answers
  /// the clone's own listing (when `keep_clone_listing`) followed by `tail_entries` stand-in worktrees. The check reads
  /// that listing to find the worktree of its first command, so a long tail stands for a clone with hundreds of
  /// worktrees. Every other git call runs the real git.
  pub fn delegation_check_with_listing(
    &self,
    behavior: &[(&str, Value)],
    tail_entries: usize,
    keep_clone_listing: bool,
  ) -> (Run, Vec<String>) {
    let shims = self.root().join("listing-bin");
    fs::create_dir_all(&shims).expect("the listing directory");
    let tail = self.root().join("listing-tail");
    fs::write(&tail, stand_in_entries(&self.root().join("stand-ins"), tail_entries))
      .expect("the stand-in listing");
    write_executable(&shims.join("git"), listing_git(&real_git(), &tail, keep_clone_listing));
    let mut env = self.check_env();
    let path = env.get("PATH").cloned().expect("PATH is set");
    env.insert("PATH".to_string(), format!("{}:{path}", shims.display()));
    self.delegation_check_in(behavior, env)
  }

  /// The check on the runtime clone with `env`, against a stand-in server that answers with `behavior`.
  fn delegation_check_in(&self, behavior: &[(&str, Value)], env: Env) -> (Run, Vec<String>) {
    // The check runs on a runtime clone, whose HEAD is attached to its branch. The world's clone is left detached at
    // the old release's commit, so the check puts it on main first.
    self.git(&self.clone, &["checkout", "-q", "main"]);
    let server = self.start_fake_server(behavior);
    let snippet =
      format!(r#"source "$1" rust "$2" && {CHOOSE_HELPER} && REPO_ROOT="$3" && delegation_check"#);
    let mut command = harness::command("bash", &env);
    command
      .args(["-c", snippet.as_str(), "bash"])
      .arg(repo_switch())
      .arg(step_target_sha())
      .arg(&self.clone);
    let run = harness::run(&mut command);
    (run, server.calls())
  }

  /// The environment of one check that the script serves over the port: the home, the port, the key and the work
  /// directory, whose `body` file holds each answer.
  fn check_env(&self) -> Env {
    let work = self.root().join("work");
    fs::create_dir_all(&work).expect("the work directory");
    let mut env = self.env.clone();
    env.insert("PORT".to_string(), self.port.to_string());
    env.insert("KEY".to_string(), ACCESS_KEY.to_string());
    env.insert("WORK".to_string(), work.display().to_string());
    env
  }

  /// One stand-in release server started on the port over the home, with `behavior` on top of the defaults,
  /// waiting until it answers the version route. Its binary is a link in the server directory, where its
  /// calls.log lands.
  pub fn start_fake_server(&self, behavior: &[(&str, Value)]) -> FakeServer {
    self.start_fake_server_when(behavior, |world| world.answers_version())
  }

  /// One stand-in release server started like [`World::start_fake_server`], waiting until `ready` holds, for up
  /// to 10 seconds. The `FakeServer` guard exists from the moment the process starts, so a panic in the wait
  /// stops the process on unwind.
  pub fn start_fake_server_when(
    &self,
    behavior: &[(&str, Value)],
    ready: impl Fn(&Self) -> bool,
  ) -> FakeServer {
    let dir = self.root().join("server");
    fs::create_dir_all(&dir).expect("the server directory");
    let binary = dir.join("charliebot-server");
    binaries::link(&fake_release_server(), &binary);
    write_behavior(&dir, behavior);
    let listener = self.clone_port_listener();
    let mut command = harness::command(&binary, &self.env);
    command
      .env(USE_INHERITED_LISTENER_ENV, "1")
      .stdin(Stdio::from(OwnedFd::from(listener)))
      .stdout(Stdio::null())
      .stderr(Stdio::null());
    let server = FakeServer { child: harness::spawn(&mut command), dir };
    wait_until(|| ready(self), Duration::from_secs(10));
    server
  }

  /// Whether the version route answers 200 over the port with the access key. A port nobody listens on reads as no.
  fn answers_version(&self) -> bool {
    match TcpStream::connect(("127.0.0.1", self.port)) {
      Ok(_) => self.version_status() == 200,
      Err(_) => false,
    }
  }

  /// The worktrees beyond the clone and the branches beyond main that the clone still holds.
  pub fn left_behind(&self) -> Vec<String> {
    let clone = self.clone.canonicalize().expect("the clone").display().to_string();
    let worktrees = self.git(&self.clone, &["worktree", "list", "--porcelain"]);
    let mut left: Vec<String> = worktrees
      .lines()
      .filter(|line| line.starts_with("worktree ") && line != &format!("worktree {clone}"))
      .map(String::from)
      .collect();
    let branches = self.git(&self.clone, &["branch", "--format=%(refname:short)"]);
    left.extend(branches.lines().filter(|name| *name != "main").map(String::from));
    left
  }

  /// The switch's preflight, with the listener, the pane and the tmux step stubbed out: the listener runs
  /// `running_impl`, and the preflight takes `mode` and `target_sha`. Its live runs go to `preflight.runs`.
  pub fn stubbed_preflight(&self, running_impl: &str, mode: &str, target_sha: &str) -> Run {
    self.stubbed_preflight_with(running_impl, mode, target_sha, "")
  }

  /// The switch's preflight like [`World::stubbed_preflight`], with `prepend` run after the stubs and before the
  /// preflight: the disk tests install their sampler there.
  pub fn stubbed_preflight_with(
    &self,
    running_impl: &str,
    mode: &str,
    target_sha: &str,
    prepend: &str,
  ) -> Run {
    self.stubbed_preflight_flags(running_impl, mode, target_sha, prepend, &[])
  }

  /// The switch's preflight with `--approve-unaccounted-runs`, the flag that the user's approval of a restart passes.
  pub fn stubbed_preflight_approved(
    &self,
    running_impl: &str,
    mode: &str,
    target_sha: &str,
  ) -> Run {
    self.stubbed_preflight_flags(
      running_impl,
      mode,
      target_sha,
      "",
      &["--approve-unaccounted-runs"],
    )
  }

  /// The switch's preflight like [`World::stubbed_preflight_with`], with the switch's own `flags` on its command line.
  pub fn stubbed_preflight_flags(
    &self,
    running_impl: &str,
    mode: &str,
    target_sha: &str,
    prepend: &str,
    flags: &[&str],
  ) -> Run {
    let script = format!(
      r#"source "$1" "$2" ${{3:+"$3"}} "${{@:6}}"
OLD_SOURCE="$4"
RUNS_FILE="$5"
listener_pids() {{ echo 999999; }}
impl_of_pid() {{ echo "$OLD_SOURCE"; }}
pane_of_pid() {{ echo '%1'; }}
tm() {{ echo 999999; }}
{prepend}
preflight
"#
    );
    let mut command = harness::command("bash", &self.env);
    command
      .args(["-c", script.as_str(), "bash"])
      .arg(self.switch_script())
      .arg(mode)
      .arg(target_sha)
      .arg(running_impl)
      .arg(self.root().join("preflight.runs"))
      .args(flags);
    harness::run(&mut command)
  }

  /// The switch's preflight with the port listener, the pane lookup and tmux all real. Only the run-records file and
  /// the release root's real path are set, as the switch's command line sets them. Its live runs go to
  /// `preflight.runs`.
  pub fn real_pane_preflight(&self, target_sha: &str) -> Run {
    let script = r#"source "$1" rust "$2"
RUNS_FILE="$3"
RELEASES_REAL="$(readlink -f "$RELEASES_DIR")"
preflight
"#;
    let mut command = harness::command("bash", &self.env);
    command
      .args(["-c", script, "bash"])
      .arg(self.switch_script())
      .arg(target_sha)
      .arg(self.root().join("preflight.runs"));
    harness::run(&mut command)
  }

  /// The run of `body` in a shell that has sourced the switch script, with the world's disk, cgroup and proc
  /// roots: the disk functions' own unit under test.
  pub fn disk_command(&self, body: &str) -> Run {
    let script = format!("source \"$1\" rust {} && {body}", self.old_sha);
    let mut command = harness::command("bash", &self.env);
    command.args(["-c", script.as_str(), "bash"]).arg(self.switch_script());
    harness::run(&mut command)
  }

  /// A fake session cgroup whose io.stat charges `rbytes` bytes to the root disk.
  pub fn write_session_cgroup(&self, name: &str, rbytes: u64) {
    let dir = self.cgroups.join(name);
    fs::create_dir_all(&dir).expect("the session cgroup");
    fs::write(
      dir.join("io.stat"),
      format!("8:0 rbytes={rbytes} wbytes=0 rios=1 wios=0 dbytes=0 dios=0\n"),
    )
    .expect("the fake io.stat");
    fs::write(dir.join("cgroup.controllers"), "cpu memory pids\n").expect("the fake controllers");
    fs::write(dir.join("cgroup.procs"), "").expect("the fake cgroup procs");
  }

  /// A fake session cgroup with no io.stat, holding `pids` and exposing `controllers`.
  pub fn write_session_cgroup_without_io(&self, name: &str, controllers: &str, pids: &[u32]) {
    let dir = self.cgroups.join(name);
    fs::create_dir_all(&dir).expect("the session cgroup");
    fs::write(dir.join("cgroup.controllers"), format!("{controllers}\n"))
      .expect("the fake controllers");
    let procs: String = pids.iter().map(|pid| format!("{pid}\n")).collect();
    fs::write(dir.join("cgroup.procs"), procs).expect("the fake cgroup procs");
  }

  /// A fake process's comm and read_bytes, under the world's proc root.
  pub fn write_process(&self, pid: u32, comm: &str, read_bytes: u64) {
    let dir = self.proc.join(pid.to_string());
    fs::create_dir_all(&dir).expect("the fake process");
    fs::write(dir.join("comm"), format!("{comm}\n")).expect("the fake comm");
    fs::write(dir.join("io"), format!("read_bytes: {read_bytes}\n")).expect("the fake io");
  }

  /// One mode of the home helper. The scan takes the running build as `rust <sha>` words, as the test always passed
  /// them. The sourced script's REPO_ROOT is the clone, where the builds' registrations live.
  pub fn home_helper(&self, mode: &str) -> Run {
    let run = self.home_helper_unchecked(mode);
    assert_eq!(run.code, 0, "{}", run.describe());
    run
  }

  /// One mode of the home helper without the exit-code assertion, for the tests that read a refusal.
  pub fn home_helper_unchecked(&self, mode: &str) -> Run {
    let scan_impl = if mode == "scan" { format!(" rust {}", self.old_sha) } else { String::new() };
    let script = format!(
      "source \"$1\" rust {} && REPO_ROOT=\"$3\" && home_helper \"$2\"{scan_impl}",
      self.rust_sha
    );
    let mut command = harness::command("bash", &self.env);
    command.args(["-c", script.as_str(), "bash"]).arg(repo_switch()).arg(mode).arg(&self.clone);
    harness::run(&mut command)
  }

  /// The live lines of a real scan of the home, recorded while the runs' processes still ran.
  pub fn scanned_runs_file(&self) -> PathBuf {
    let scan = self.home_helper("scan");
    let lines: Vec<String> =
      scan.stdout.lines().filter(|line| line.starts_with("live\t")).map(String::from).collect();
    self.runs_file(&lines)
  }

  /// The runs file the scan writes: one live line per recorded run.
  pub fn runs_file(&self, lines: &[String]) -> PathBuf {
    let path = self.root().join("switch.runs");
    let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
    fs::write(&path, text).expect("the runs file");
    path
  }

  /// The pid of a sleeping process started as a live run's process, in a process group of its own.
  pub fn spawn_live(&mut self) -> u32 {
    let mut command = harness::command("sleep", &self.env);
    command
      .arg("300")
      .process_group(0)
      .stdin(Stdio::null())
      .stdout(Stdio::null())
      .stderr(Stdio::null());
    let child = harness::spawn(&mut command);
    let pid = child.id();
    self.live.push(child);
    pid
  }

  /// A process whose argv quotes `text` in one long argument, as an agent run's argv does. It waits in the shell's own
  /// `read` rather than in a child process, so stopping it leaves no process behind. Its stdin pipe stays open meanwhile.
  pub fn spawn_quoting_process(&mut self, text: &str) {
    let mut command = harness::command("bash", &self.env);
    command
      .args(["-c", "read -r -t 300 _", "bash", text])
      .stdin(Stdio::piped())
      .stdout(Stdio::null())
      .stderr(Stdio::null());
    let child = harness::spawn(&mut command);
    self.live.push(child);
  }

  /// The record of a prior switch whose preflight passed, in the log directory, replacing any record already there.
  /// Its runs file lists `runs` as live. Its log holds the old server's stop, then `readback` after it, then the
  /// completion line.
  pub fn seed_prior_switch(&self, readback: &[&str], runs: &[&str]) {
    self.seed_prior_switch_stopped_at(PRIOR_SWITCH_STOP, readback, runs);
  }

  /// The record of a prior switch whose old server stop is at `stop` (YYYY-MM-DD HH:MM:SS.mmm), otherwise as
  /// `seed_prior_switch` writes it.
  pub fn seed_prior_switch_stopped_at(&self, stop: &str, readback: &[&str], runs: &[&str]) {
    let mut lines = self.prior_switch_start_and_stop(stop);
    lines.extend(readback.iter().map(|line| format!("{PRIOR_SWITCH_READBACK} switch: {line}")));
    lines.push(format!(
      "{PRIOR_SWITCH_END} switch: SWITCH COMPLETE: rust {} serves port {}",
      self.rust_sha, self.port
    ));
    self.write_prior_switch(&lines, runs);
  }

  /// The record of a prior switch that its caller's kill ended after the stop: `readback` is its last line, and no
  /// completion line follows. Check A reads its runs from this record, and the server its pane launched comes after it.
  pub fn seed_prior_switch_killed_after_stop(&self, readback: &[&str], runs: &[&str]) {
    let mut lines = self.prior_switch_start_and_stop(PRIOR_SWITCH_STOP);
    lines.extend(readback.iter().map(|line| format!("{KILLED_SWITCH_READBACK} switch: {line}")));
    self.write_prior_switch(&lines, runs);
  }

  /// The record of a prior switch that its caller's kill ended before the old server's stop. Its log holds the
  /// preflight line alone, so the switch stopped no server.
  pub fn seed_prior_switch_killed_before_stop(&self, runs: &[&str]) {
    let lines = self.prior_switch_start_and_stop(PRIOR_SWITCH_STOP);
    self.write_prior_switch(&lines[..1], runs);
  }

  /// The record of a prior switch that went live, failed its readback and rolled itself back in one log: the forward
  /// switch's stop, the `readback` lines of the failed check, then the switch back's own stop of the new server at
  /// `back_stop` and its restore. Check A reads the last stop — the back run's — as the prior switch's last server
  /// stop. Its runs file lists `runs` as live.
  pub fn seed_prior_switch_rolled_back(&self, back_stop: &str, readback: &[&str], runs: &[&str]) {
    let mut lines = self.prior_switch_start_and_stop(PRIOR_SWITCH_STOP);
    lines.extend(readback.iter().map(|line| format!("{PRIOR_SWITCH_READBACK} switch: {line}")));
    lines.push(format!(
      "{back_stop} switch: stopping the old server, pid 1 (rust {}): SIGTERM, 60s budget",
      self.rust_sha
    ));
    lines.push(format!(
      "{PRIOR_SWITCH_END} switch: switched back: rust {} serves port {}; clone at {}",
      self.old_sha, self.port, self.old_sha
    ));
    self.write_prior_switch(&lines, runs);
  }

  fn prior_switch_start_and_stop(&self, stop: &str) -> Vec<String> {
    vec![
      format!(
        "{PRIOR_SWITCH_START} switch: preflight passed: rust {} -> rust {}; clone at {}",
        self.old_sha, self.rust_sha, self.old_sha
      ),
      format!(
        "{stop} switch: stopping the old server, pid 1 (rust {}): SIGTERM, 60s budget",
        self.old_sha
      ),
    ]
  }

  fn write_prior_switch(&self, lines: &[String], runs: &[&str]) {
    self.remove_switch_records();
    let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
    fs::write(self.logs.join(PRIOR_SWITCH_LOG), text).expect("the prior switch log");
    let runs_text: String =
      runs.iter().map(|run| format!("live\t{SESSION}\t{run}\tclaude-haiku\t1\t0\n")).collect();
    fs::write(self.logs.join(PRIOR_SWITCH_RUNS), runs_text).expect("the prior switch runs file");
  }

  /// Removes every file in the log directory, so that no switch record remains.
  pub fn remove_switch_records(&self) {
    for entry in fs::read_dir(&self.logs).expect("the log directory") {
      fs::remove_file(entry.expect("a log entry").path()).expect("a seeded log removed");
    }
  }

  /// The log of the server that the prior switch started: a task_recovery_resume record for each run in `records`.
  pub fn seed_new_server_log(&self, records: &[(&str, &str)]) {
    self.seed_server_log_launched_at(NEW_SERVER_LAUNCH, records);
  }

  /// The log of the server that a prior switch's pane launched after that switch was killed.
  pub fn seed_killed_switch_server_log(&self, records: &[(&str, &str)]) {
    self.seed_server_log_launched_at(KILLED_SWITCH_SERVER_LAUNCH, records);
  }

  /// A server launched at `launch` (YYYY-MM-DD HH:MM:SS.mmm, the local clock), as scripts/start-server.sh logs it: its
  /// launcher line, then a record line for each of `records`. The log is named for the launch's second, and a launch in
  /// that second appends to the same log, as scripts/log-writer.sh does.
  pub fn seed_server_log_launched_at(&self, launch: &str, records: &[(&str, &str)]) {
    let lines: String = records
      .iter()
      .map(|(event, run)| {
        format!(
          "2025-01-01 00:00:02.000Z [info     ] tasks/recovery.rs:1020 \
           {event} session_id={SESSION} run_id={run}\n"
        )
      })
      .collect();
    self.seed_server_log_text_launched_at(launch, &lines);
  }

  /// The log of the server that a prior switch started, holding `lines` after its launcher line: complete records, each
  /// ending in a newline, for the records that `seed_new_server_log` does not write.
  pub fn seed_new_server_log_text(&self, lines: &str) {
    self.seed_server_log_text_launched_at(NEW_SERVER_LAUNCH, lines);
  }

  /// A server launched at `launch` whose log holds `lines` after its launcher line, as `seed_server_log_launched_at`
  /// writes it.
  fn seed_server_log_text_launched_at(&self, launch: &str, lines: &str) {
    let name =
      format!("server_{}_{}.log", launch[..10].replace('-', ""), launch[11..19].replace(':', ""));
    let mut file = OpenOptions::new()
      .create(true)
      .append(true)
      .open(self.logs.join(name))
      .expect("the server log");
    file
      .write_all(format!("{launch} launcher: implementation=rust\n{lines}").as_bytes())
      .expect("the server log");
  }

  /// A Run record whose process is alive, as the server left it before a restart.
  pub fn seed_live_run(&mut self, run_id: &str, backend: Option<&str>) {
    let metadata = self.stage_live_run(run_id, backend);
    let run_dir = self.home.join("sessions").join(SESSION).join("data/runs").join(run_id);
    fs::create_dir_all(&run_dir).expect("the run directory");
    fs::copy(metadata, run_dir.join("metadata.json")).expect("the run record");
  }

  /// The record of a live run, written beside the home rather than in it, so a test puts it in the home when the run
  /// starts. The run's process is alive from this call on. Returns the record's path.
  pub fn stage_live_run(&mut self, run_id: &str, backend: Option<&str>) -> PathBuf {
    let pid = self.spawn_live();
    let mut record = Map::new();
    record.insert("id".to_string(), json!(run_id));
    record.insert("session_id".to_string(), json!(SESSION));
    record.insert("kind".to_string(), json!("work"));
    record.insert("pid".to_string(), json!(pid));
    record.insert("pid_start".to_string(), json!(pid_start(pid)));
    record.insert(
      "started_at".to_string(),
      json!(Utc::now().to_rfc3339_opts(SecondsFormat::Micros, false)),
    );
    record.insert("ended_at".to_string(), Value::Null);
    if let Some(backend) = backend {
      record.insert("backend".to_string(), json!(backend));
    }
    let path = self.root().join(format!("{run_id}.metadata.json"));
    fs::write(&path, Value::Object(record).to_string()).expect("the staged run record");
    path
  }

  /// The release that `current` names at the old sha, started as the server on the port, so the preflight knows the
  /// running build that the scan reads.
  pub fn start_release(&mut self) {
    let listener = self.take_port_listener().expect("the release server listener is still held");
    let mut command =
      harness::command(self.releases.join(&self.old_sha).join("charliebot-server"), &self.env);
    command
      .env(USE_INHERITED_LISTENER_ENV, "1")
      .stdin(Stdio::from(OwnedFd::from(listener)))
      .stdout(Stdio::null())
      .stderr(Stdio::null());
    let child = harness::spawn(&mut command);
    self.live.push(child);
    wait_until(|| !self.listener_pids().is_empty(), Duration::from_secs(10));
  }

  /// The old release's server in a session of its own, with no controlling terminal. It is this test's own child,
  /// which the world's drop stops.
  pub fn start_release_without_terminal(&mut self) {
    let listener = self.take_port_listener().expect("the release server listener is still held");
    let mut command =
      harness::command(self.releases.join(&self.old_sha).join("charliebot-server"), &self.env);
    command
      .env(USE_INHERITED_LISTENER_ENV, "1")
      .stdin(Stdio::from(OwnedFd::from(listener)))
      .stdout(Stdio::null())
      .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe; the child calls it before exec.
    unsafe {
      command.pre_exec(|| nix::unistd::setsid().map(drop).map_err(std::io::Error::from));
    }
    self.live.push(harness::spawn(&mut command));
    wait_until(|| !self.listener_pids().is_empty(), Duration::from_secs(10));
  }

  /// Types a command into `pane` that runs the old release's server in the pane's foreground job with no launcher,
  /// and leaves the server to the nearest subreaper. Closing the pane hangs the whole job up.
  pub fn start_server_without_launcher(&self, pane: &str) {
    // The server binds the port itself, so the held listener goes first; the reservation keeps the port.
    drop(self.take_port_listener().expect("the release server listener is still held"));
    let command = format!(
      "bash -c '(env CHARLIEBOT_HOME={} CHARLIEBOT_RELEASES_DIR={} CHARLIEBOT_LOG_DIR={} {} >/dev/null 2>&1 &); \
       sleep 300'",
      quote(&self.home),
      quote(&self.releases),
      quote(&self.logs),
      quote(&self.releases.join(&self.old_sha).join("charliebot-server"))
    );
    self.tmux(&["send-keys", "-t", pane, command.as_str(), "Enter"]);
    wait_until(|| self.listener_pids().len() == 1, Duration::from_secs(30));
  }

  /// The terminal of `pane`, as tmux reports it (`/dev/pts/N`).
  pub fn pane_tty(&self, pane: &str) -> String {
    self.tmux(&["display-message", "-p", "-t", pane, "#{pane_tty}"])
  }

  /// Makes every server scope's command outlive its parent, the shape the launcher leaves once its pipeline subshell
  /// ends.
  pub fn detach_server_scopes(&self) {
    fs::write(self.sandbox.bin().join("systemd-run.detach"), "").expect("the detach flag");
  }

  /// The id of a pane started on the private tmux server, with a shell in the clone.
  pub fn start_pane(&self) -> String {
    let clone = self.clone.display().to_string();
    self.tmux(&[
      "new-session",
      "-d",
      "-s",
      "switch",
      "-c",
      clone.as_str(),
      "-P",
      "-F",
      "#{pane_id}",
      "bash --noprofile --norc",
    ])
  }

  /// Types the clone's launcher into the pane, as the operator does, and waits for its server_ready line.
  pub fn start_server(&self, pane: &str) {
    let handoff = self.take_port_listener().map(|listener| {
      // The handoff socket is in Linux's abstract namespace, so it names no file. A unix socket path holds 107 bytes,
      // and the sandbox root under a checkout's TMPDIR, the path this socket would sit in, is longer than that.
      let name = format!(
        "charliebot-handoff-{}",
        self.sandbox.root().file_name().unwrap_or_default().to_string_lossy()
      );
      let address = SocketAddr::from_abstract_name(&name).expect("the handoff socket name");
      let server = UnixListener::bind_addr(&address).expect("the server listener handoff socket");
      server.set_nonblocking(true).expect("the handoff socket is nonblocking");
      (listener, format!("@{name}"), server)
    });
    let command = if let Some((_, socket, _)) = &handoff {
      format!(
        "cd {} && env CHARLIEBOT_HOME={} CHARLIEBOT_RELEASES_DIR={} CHARLIEBOT_LOG_DIR={} \
         CHARLIEBOT_TEST_LISTENER_HANDOFF_SOCKET={} ./scripts/start-server.sh",
        quote(&self.clone),
        quote(&self.home),
        quote(&self.releases),
        quote(&self.logs),
        quote(Path::new(socket)),
      )
    } else {
      format!(
        "cd {} && env CHARLIEBOT_HOME={} CHARLIEBOT_RELEASES_DIR={} CHARLIEBOT_LOG_DIR={} ./scripts/start-server.sh",
        quote(&self.clone),
        quote(&self.home),
        quote(&self.releases),
        quote(&self.logs),
      )
    };
    self.tmux(&["send-keys", "-t", pane, command.as_str(), "Enter"]);
    if let Some((listener, _, handoff)) = handoff {
      let mut connection = None;
      wait_until(
        || match handoff.accept() {
          Ok((stream, _)) => {
            connection = Some(stream);
            true
          }
          Err(error) if error.kind() == ErrorKind::WouldBlock => false,
          Err(error) => panic!("accept the server listener handoff: {error}"),
        },
        Duration::from_secs(30),
      );
      let connection = connection.expect("the server's listener handoff connection");
      send_descriptor(&connection, listener.as_fd()).expect("send the held server listener");
    }
    wait_until(|| self.latest_log().contains("server_ready"), Duration::from_secs(30));
    let pids = self.listener_pids();
    assert_eq!(
      pids.len(),
      1,
      "expected the launcher to leave one server on port {}: {}",
      self.port,
      self.latest_log()
    );
  }

  /// The newest server log, which the launcher's symlink names.
  pub fn latest_log(&self) -> String {
    let latest = self.logs.join("server-latest.log");
    if !latest.exists() {
      return String::new();
    }
    String::from_utf8_lossy(&fs::read(latest).expect("the server log")).into_owned()
  }

  /// The pids that listen on the port.
  pub fn listener_pids(&self) -> BTreeSet<u32> {
    let filter = format!("sport = :{}", self.port);
    let mut command = harness::command("ss", &self.env);
    command.args(["-Hltnp", filter.as_str()]);
    let run = harness::run(&mut command);
    assert_eq!(run.code, 0, "{}", run.describe());
    let pid = Regex::new(r"pid=(\d+)").expect("the pid pattern");
    pid.captures_iter(&run.stdout).map(|found| found[1].parse().expect("a pid")).collect()
  }

  /// Whether the one listener on the port runs the binary of the `sha` release.
  pub fn serves_release(&self, sha: &str) -> bool {
    let binary =
      self.releases.join(sha).join("charliebot-server").canonicalize().expect("the release binary");
    let pids = self.listener_pids();
    assert_eq!(pids.len(), 1, "expected one listener on port {}, found {pids:?}", self.port);
    let pid = pids.first().expect("one listener");
    let raw = fs::read(format!("/proc/{pid}/cmdline")).expect("the listener's argv");
    raw.split(|byte| *byte == 0).filter(|arg| !arg.is_empty()).any(|arg| {
      let text = String::from_utf8_lossy(arg);
      Path::new(text.as_ref()).canonicalize().ok().as_deref() == Some(binary.as_path())
    })
  }

  /// The status of the version route, asked over the port with the access key.
  pub fn version_status(&self) -> u16 {
    let mut stream = TcpStream::connect(("127.0.0.1", self.port)).expect("connect to the server");
    stream.set_read_timeout(Some(Duration::from_secs(5))).expect("the read timeout");
    write!(
      stream,
      "GET /api/internal/version HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {ACCESS_KEY}\r\nConnection: close\r\n\r\n"
    )
    .expect("send the version request");
    let mut response = String::new();
    stream.read_to_string(&mut response).expect("the version response");
    response.split_whitespace().nth(1).expect("a status line").parse().expect("a numeric status")
  }

  /// Nothing changed: `current` names the old release, the clone is where it was, and the old server answers.
  pub fn assert_untouched(&self) {
    assert_eq!(
      fs::read_link(self.releases.join("current")).expect("current"),
      PathBuf::from(&self.old_sha)
    );
    assert_eq!(self.git(&self.clone, &["rev-parse", "HEAD"]), self.old_sha);
    assert!(self.serves_release(&self.old_sha), "the old release does not serve");
    assert_eq!(self.version_status(), 200);
  }

  /// The scopes of the server launches: one unit per launch, each with the slice and the swap limit.
  pub fn assert_server_scope_records(&self, expected: usize) {
    let records = self.sandbox.scope_records();
    let server: Vec<&ScopeRecord> =
      records.iter().filter(|record| record.unit_name.starts_with("charliebot-server-")).collect();
    let names: BTreeSet<&str> = server.iter().map(|record| record.unit_name.as_str()).collect();
    assert_eq!(server.len(), expected, "server scopes");
    assert_eq!(names.len(), server.len(), "server scope names repeat");
    let unit = Regex::new(r"^charliebot-server-\d{8}_\d{6}-\d+$").expect("the unit pattern");
    for record in server {
      assert!(unit.is_match(&record.unit_name), "unit name {}", record.unit_name);
      assert!(
        record.arguments.contains(&format!("--unit={}", record.unit_name)),
        "{}",
        record.unit_name
      );
      assert!(
        record.arguments.iter().any(|argument| argument == "--slice=charliebot.slice"),
        "{}",
        record.unit_name
      );
      let limit =
        record.arguments.iter().position(|argument| argument == "-p").expect("the -p argument");
      assert_eq!(record.arguments[limit + 1], "MemorySwapMax=0", "{}", record.unit_name);
    }
  }

  /// Every file under the home, with its bytes, except the fact checkpoints. A switch's prewarm writes the current-version
  /// checkpoint of each live log while the old server still serves, so a comparison of what a switch changed leaves them
  /// out; the config, the runs and the other files are still compared.
  pub fn home_snapshot(&self) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    collect_files(&self.home, &self.home, &mut files);
    files
  }

  /// The run_finished fact that the readback reads for a run whose process had ended.
  pub fn record_outcome(&self, run_id: &str, outcome: &str) {
    record_outcome(&self.home, run_id, outcome);
  }

  /// The record of a run that ended with exit 0 and no outcome fact.
  pub fn seed_ended_run_without_outcome(&self, run_id: &str) {
    self.write_ended_run(run_id, "2026-11-26T17:27:25.658205Z", 0);
  }

  /// The record of a run that ended with exit 0 and outcome success, the outcome the new server records for a run
  /// whose readback had logged it died before the record held its outcome.
  pub fn seed_succeeded_run(&self, run_id: &str) {
    self.write_ended_run(run_id, "2026-11-26T17:27:25.658205Z", 0);
    self.record_outcome(run_id, "success");
  }

  /// The record of a run that ended failed.
  pub fn seed_failed_run(&self, run_id: &str) {
    self.write_ended_run(run_id, "2026-11-26T17:27:25.658205Z", -1);
    self.record_outcome(run_id, "failed");
  }

  /// The record of a run that a cancel closed at `ended_at`: the cancel's stop request is in the session's chat events,
  /// and the run ended interrupted with exit 143, as the stop leaves it.
  pub fn seed_cancelled_run(&self, run_id: &str, ended_at: &str) {
    self.write_ended_run(run_id, ended_at, 143);
    record_stop_request(&self.home, run_id);
    self.record_outcome(run_id, "interrupted");
  }

  /// The record of a run that a signal ended at `ended_at` with no cancel: exit 143, interrupted, and no stop request.
  pub fn seed_signalled_run(&self, run_id: &str, ended_at: &str) {
    self.write_ended_run(run_id, ended_at, 143);
    self.record_outcome(run_id, "interrupted");
  }

  /// The record of a run that a settlement closed at `ended_at`, as the runs a rolled-back switch left were: the stop
  /// request and the interrupted outcome are in the session's events, exit 143, and the pid and start tick of the
  /// process instance it recorded, which has ended by the time check A reads it.
  pub fn seed_interrupted_run(&mut self, run_id: &str, ended_at: &str) {
    let (pid, start) = self.ended_process();
    self.write_interrupted_run(run_id, ended_at, Some((pid, start)));
  }

  /// The record of a run a settlement closed at `ended_at` whose recorded process still runs: the same facts as
  /// `seed_interrupted_run`, but the process instance it names is alive.
  pub fn seed_interrupted_run_with_live_process(&mut self, run_id: &str, ended_at: &str) {
    let pid = self.spawn_live();
    let start = pid_start(pid);
    self.write_interrupted_run(run_id, ended_at, Some((pid, start)));
  }

  /// A `(pid, pid_start)` pair of a process that has ended: spawned for the record and killed and reaped at once, so
  /// the pid's instance is gone when check A reads it.
  fn ended_process(&mut self) -> (u32, String) {
    let mut command = harness::command("sleep", &self.env);
    command.arg("300").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    let mut child = harness::spawn(&mut command);
    let pid = child.id();
    let start = pid_start(pid);
    assert_eq!(
      unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) },
      0,
      "kill the seeded process"
    );
    child.wait().expect("reap the seeded process");
    (pid, start)
  }

  /// The record of a run settled interrupted at `ended_at`, naming the process instance `process` when given.
  fn write_interrupted_run(&self, run_id: &str, ended_at: &str, process: Option<(u32, String)>) {
    let run_dir = self.home.join("sessions").join(SESSION).join("data/runs").join(run_id);
    fs::create_dir_all(&run_dir).expect("the run directory");
    let mut record = json!({
      "id": run_id,
      "session_id": SESSION,
      "kind": "work",
      "backend": "claude-haiku",
      "started_at": "2026-11-26T16:20:25.188443Z",
      "ended_at": ended_at,
      "exit_code": 143,
    });
    if let Some((pid, start)) = process {
      record["pid"] = json!(pid);
      record["pid_start"] = json!(start);
    }
    fs::write(run_dir.join("metadata.json"), record.to_string()).expect("the run record");
    record_stop_request(&self.home, run_id);
    self.record_outcome(run_id, "interrupted");
  }

  /// The record of a run whose metadata file is not JSON, so no helper can read the run's facts.
  pub fn seed_unreadable_run(&self, run_id: &str) {
    let run_dir = self.home.join("sessions").join(SESSION).join("data/runs").join(run_id);
    fs::create_dir_all(&run_dir).expect("the run directory");
    fs::write(run_dir.join("metadata.json"), "{ not json").expect("the run record");
  }

  /// The record of a run that ended at `ended_at` with `exit_code`, with no outcome fact yet.
  fn write_ended_run(&self, run_id: &str, ended_at: &str, exit_code: i64) {
    let run_dir = self.home.join("sessions").join(SESSION).join("data/runs").join(run_id);
    fs::create_dir_all(&run_dir).expect("the run directory");
    let record = json!({
      "id": run_id,
      "session_id": SESSION,
      "kind": "work",
      "backend": "claude-haiku",
      "started_at": "2026-11-26T16:20:25.188443Z",
      "ended_at": ended_at,
      "exit_code": exit_code,
    });
    fs::write(run_dir.join("metadata.json"), record.to_string()).expect("the run record");
  }

  /// The forward path of the live run `run_id`, whose process `run_pid` is the stop's target, that a cancel closed at
  /// `ended_at`. The server ends the run's record when the stop does, so the record ends only after the scan that
  /// precedes the stop has found the run live. `launch_output` is the new server's launch log.
  pub fn switch_forward_ending_run_at_stop(
    &self,
    run_id: &str,
    run_pid: u32,
    launch_output: &str,
    ended_at: &str,
  ) -> Run {
    let record =
      self.home.join("sessions").join(SESSION).join("data/runs").join(run_id).join("metadata.json");
    let mut ended: Value =
      serde_json::from_str(&fs::read_to_string(&record).expect("the run record"))
        .expect("the run record is JSON");
    ended["ended_at"] = json!(ended_at);
    let staged = self.root().join("ended-record.json");
    fs::write(&staged, ended.to_string()).expect("the ended run record");
    let (staged, record) = (staged.display().to_string(), record.display().to_string());
    self.forward_to(
      &self.rust_sha,
      run_pid,
      launch_output,
      ":",
      Capture::Stub(":"),
      &[("ENDED_RECORD", staged.as_str()), ("RUN_RECORD", record.as_str())],
      false,
    )
  }

  /// The stop request a cancel leaves in the session's chat events for the live run.
  pub fn record_stop_request(&self, run_id: &str) {
    record_stop_request(&self.home, run_id);
  }

  /// The switch log that the readback reads, with the old server's stop at `stop` (YYYY-MM-DD HH:MM:SS.mmm).
  pub fn seed_switch_stop(&self, stop: &str) {
    let line = format!(
      "{stop} switch: stopping the old server, pid 1 (rust {}): SIGTERM, 60s budget",
      self.old_sha
    );
    fs::write(self.logs.join("switch_test.log"), format!("{line}\n")).expect("the switch log");
  }

  /// The event log of a run whose last rate-limit record rejects it: the quota end that stopped the run.
  pub fn seed_quota_rejection(&self, run_id: &str) {
    let events =
      self.home.join("sessions").join(SESSION).join("data/runs").join(run_id).join("events.jsonl");
    let allowed = json!({
      "type": "rate_limit_event",
      "rate_limit_info": {"status": "allowed", "rateLimitType": "five_hour"},
    });
    let rejected = json!({
      "type": "rate_limit_event",
      "rate_limit_info": {"status": "rejected", "resetsAt": 1795727400u64, "rateLimitType": "five_hour"},
    });
    fs::write(&events, format!("{allowed}\n{rejected}\n")).expect("the run's event log");
  }

  /// The record of a run the server started as the retry of `failed_run`: it names the failed run and has started.
  pub fn seed_retry(&self, failed_run: &str, run_id: &str) {
    self.seed_retry_started_at(failed_run, run_id, "2026-11-26T17:27:26.173585Z");
  }

  /// The record of a run the server started as the retry of `failed_run`, with `started_at` as its start stamp.
  pub fn seed_retry_started_at(&self, failed_run: &str, run_id: &str, started_at: &str) {
    let run_dir = self.home.join("sessions").join(SESSION).join("data/runs").join(run_id);
    fs::create_dir_all(&run_dir).expect("the retry's run directory");
    let record = json!({
      "id": run_id,
      "session_id": SESSION,
      "kind": "work",
      "retry_of_run_id": failed_run,
      "backend": "codex-gpt-luna",
      "started_at": started_at,
      "ended_at": null,
    });
    fs::write(run_dir.join("metadata.json"), record.to_string()).expect("the retry's run record");
  }

  /// A run's exit code, stdout and stderr, with the newest switch log.
  pub fn report(&self, run: &Run) -> String {
    let mut logs: Vec<PathBuf> = fs::read_dir(&self.logs)
      .expect("the log directory")
      .map(|entry| entry.expect("a log entry").path())
      .filter(|path| is_switch_log(path))
      .collect();
    logs.sort();
    let switch_log = match logs.last() {
      Some(path) => fs::read_to_string(path).expect("the switch log"),
      None => "(no switch log)".to_string(),
    };
    format!("{}\nswitch log:\n{switch_log}", run.describe())
  }

  /// Every live process the test started still runs.
  pub fn assert_live_running(&mut self) {
    for child in &mut self.live {
      assert!(child.try_wait().expect("poll a live process").is_none(), "a live process ended");
    }
  }

  /// A git command in `cwd`, with the fixtures' commit identity. A failing command fails the test.
  pub fn git(&self, cwd: &Path, args: &[&str]) -> String {
    git(&git_env(&self.sandbox), cwd, args)
  }

  fn tmux(&self, args: &[&str]) -> String {
    let mut command = harness::command("tmux", &self.env);
    command.arg("-L").arg(&self.socket).args(args);
    let run = harness::run(&mut command);
    assert_eq!(run.code, 0, "tmux {args:?}: {}", run.describe());
    run.stdout.trim().to_string()
  }

  /// The launch output the readback and the forward path read, and the work directory they write to.
  fn launch_files(&self, launch_output: &str) -> (PathBuf, PathBuf) {
    let launch_log = self.root().join("server.log");
    fs::write(&launch_log, launch_output).expect("the launch log");
    let work = self.root().join("work");
    fs::create_dir_all(&work).expect("the work directory");
    (launch_log, work)
  }
}

/// A stand-in server that a forward path serves from, stopped and reaped when the guard drops.
struct StandInServer(Child);

impl Drop for StandInServer {
  fn drop(&mut self) {
    if let Err(error) = self.0.kill() {
      eprintln!("cannot stop the stand-in server: {error}");
    }
    if let Err(error) = self.0.wait() {
      eprintln!("cannot reap the stand-in server: {error}");
    }
  }
}

impl Drop for World {
  fn drop(&mut self) {
    // The server may never have started, so kill-server can fail. The socket file goes either way.
    let mut command = harness::command("tmux", &self.env);
    command
      .args(["-L", self.socket.as_str(), "kill-server"])
      .stdout(Stdio::null())
      .stderr(Stdio::null());
    if let Err(error) = command.status() {
      eprintln!("cannot run tmux kill-server: {error}");
    }
    let tmux_dir = Path::new(&self.env["TMUX_TMPDIR"]).join(format!("tmux-{}", getuid()));
    match fs::remove_file(tmux_dir.join(&self.socket)) {
      Ok(()) => {}
      Err(error) if error.kind() == ErrorKind::NotFound => {}
      Err(error) => eprintln!("cannot remove the tmux socket: {error}"),
    }
    for child in &mut self.live {
      stop(child);
    }
  }
}

/// One stand-in release server a test started: its process and the server directory, where its calls.log lands.
/// Dropping it stops the process.
pub struct FakeServer {
  child: Child,
  dir: PathBuf,
}

impl FakeServer {
  /// The process's pid, for a check that the process ends with its test.
  pub fn pid(&self) -> u32 {
    self.child.id()
  }

  /// The requests the server served past the version probe, as "METHOD PATH" lines, oldest first.
  pub fn calls(&self) -> Vec<String> {
    let path = self.dir.join("calls.log");
    if !path.is_file() {
      return Vec::new();
    }
    fs::read_to_string(path).expect("the calls log").lines().map(String::from).collect()
  }
}

impl Drop for FakeServer {
  fn drop(&mut self) {
    stop(&mut self.child);
  }
}

/// Kills a process the test started and reaps it. A process that already ended is not an error.
pub fn stop(child: &mut Child) {
  if let Err(error) = child.kill() {
    eprintln!("cannot stop pid {}: {error}", child.id());
  }
  if let Err(error) = child.wait() {
    eprintln!("cannot reap pid {}: {error}", child.id());
  }
}

/// The repository's switch script: the tests source it for its functions and run it for its exit codes.
pub fn repo_switch() -> PathBuf {
  harness::repo_root().join("scripts/switch-server.sh")
}

pub fn fake_release_server() -> PathBuf {
  PathBuf::from(env!("CARGO_BIN_EXE_fake-release-server"))
}

pub fn fake_pane_server() -> PathBuf {
  PathBuf::from(env!("CARGO_BIN_EXE_fake-pane-server"))
}

/// The release's `charliebot` under test: the built binary that serves `switch-helper`.
pub fn fake_charliebot() -> PathBuf {
  PathBuf::from(env!("CARGO_BIN_EXE_fake-charliebot"))
}

/// The desktop window size of the switch tests: the list's first size without touch, which the capture stage's stub
/// reports as the release's `screenshots sizes`.
pub fn desktop_size() -> (u32, u32) {
  let size = window_sizes().iter().find(|size| !size.touch).expect("the list names a desktop size");
  (size.width, size.height)
}

/// The touch window size of the switch tests: the list's first size with touch.
pub fn touch_size() -> (u32, u32) {
  let size = window_sizes().iter().find(|size| size.touch).expect("the list names a touch size");
  (size.width, size.height)
}

/// The run token of a run that has ended. The live server refuses it at every route, and [`CAPTURE_CLI_STUB`] refuses
/// this exact value at `screenshots resolve` and at `backend resolve`, the judge's first call.
pub const ENDED_RUN_TOKEN: &str = "ended-run-token";

/// The release CLI that the capture stage calls in [`World::live_capture`]: `switch-helper` prints the port from the
/// environment and writes the key to the file its `access-key` read names, unless a `predates-access-key` file beside
/// it makes that read unknown. `screenshots sizes` prints the window size that `screenshot-sizes.txt` beside it names,
/// `screenshots resolve` passes each view listed in `known-views.txt` beside it, and a `View (not-found):` line only
/// when that list does not name its view. It refuses a call that carries [`ENDED_RUN_TOKEN`], which the live server
/// answers 401 at every route. `backend run` judges each View of its task file as shown.
const CAPTURE_CLI_STUB: &str = r#"#!/bin/sh
case "$1 $2" in
  "switch-helper home-helper")
    case "$3" in
      config) echo "$PORT" ;;
      access-key)
        if [ -e "$(dirname "$0")/predates-access-key" ]; then echo "unknown switch helper" >&2; exit 2; fi
        printf '%s\n' "$KEY" > "$5" ;;
      *) exit 2 ;;
    esac ;;
  "screenshots sizes") cat "$(dirname "$0")/screenshot-sizes.txt" ;;
  "screenshots resolve")
    known=0
    grep -Fqx -- "${3#*: }" "$(dirname "$0")/known-views.txt" && known=1
    case "$3" in
      "View (not-found):"*) [ "$known" = 0 ] && exit 0 ;;
      *)
        if [ "${CHARLIEBOT_RUN_TOKEN:-}" = "ended-run-token" ]; then
          echo "the View line \"$3\" must name a view on the live server, but GET ${3#*: } answered 401" >&2
          exit 1
        fi
        [ "$known" = 1 ] && exit 0 ;;
    esac
    echo "the View line \"$3\" must name a view on the live server" >&2
    exit 1 ;;
  "backend resolve")
    # The live server refuses an ended run's token at this call, the judge's first (ENDED_RUN_TOKEN), with the detail
    # and the error shape the CLI prints for a server rejection.
    if [ "${CHARLIEBOT_RUN_TOKEN:-}" = "ended-run-token" ]; then
      echo '{"error": "run token does not reference an active run", "code": "server_error", "effect": "none"}' >&2
      exit 1
    fi
    echo '{"option": {"id": "judge"}}' ;;
  "backend run")
    sed -n 's/^- View: //p' "$6" | while IFS= read -r view; do echo "VERDICT $view shows the page renders"; done ;;
  *) echo "unexpected: $*" >&2; exit 2 ;;
esac
"#;

/// The `node` stand-in for one capture: it records `<view> <width>x<height>` and writes the PNG at the output path. A
/// run token in its environment is a request that carries it, which the View route refuses, so the stand-in fails the
/// capture and writes no PNG: the stage must start the page load without the token.
const CAPTURE_NODE_STUB: &str = r#"if [ -n "${CHARLIEBOT_RUN_TOKEN:-}" ]; then
  echo "live-shot: $3: the View route answers 403 to a request with a run token" >&2
  exit 1
fi
echo "$3 $4x$5" >> "$CAPTURED"
mkdir -p "$(dirname "$6")" && printf 'png\n' > "$6"
"#;

/// The Chrome stand-in of a page capture: `--version` answers, and a launch records its arguments in
/// `$LIVE_SHOT_TEST_ARGUMENTS` and fails.
pub const CHROME_RECORDER_STUB: &str = r#"#!/usr/bin/env bash
[ "$1" = --version ] && exit 0
printf '%s\n' "$@" > "$LIVE_SHOT_TEST_ARGUMENTS"
exit 1
"#;

/// The run_finished fact that a run's stop leaves in the session's chat events.
pub fn record_outcome(home: &Path, run_id: &str, outcome: &str) {
  append_chat_event(
    home,
    json!({
      "id": Uuid::new_v4().to_string(),
      "type": "run_finished",
      "actor": "system",
      "source_session_id": SESSION,
      "run_id": run_id,
      "outcome": outcome,
    }),
  );
}

/// The run_stop_requested fact that a cancel leaves in the session's chat events.
pub fn record_stop_request(home: &Path, run_id: &str) {
  append_chat_event(
    home,
    json!({
      "id": Uuid::new_v4().to_string(),
      "type": "run_stop_requested",
      "actor": "system",
      "source_session_id": SESSION,
      "run_id": run_id,
      "request_id": Uuid::new_v4().to_string(),
    }),
  );
}

/// Appends one control fact to the session's chat events, the log the switch's reads scan.
fn append_chat_event(home: &Path, event: Value) {
  let path = home.join("sessions").join(SESSION).join("data/chat_events.jsonl");
  let mut events =
    OpenOptions::new().create(true).append(true).open(&path).expect("the chat events");
  writeln!(events, "{event}").expect("append the chat event");
}

/// Field 22 of /proc/<pid>/stat: the start time that pins one process instance.
pub fn pid_start(pid: u32) -> String {
  let stat = fs::read_to_string(format!("/proc/{pid}/stat")).expect("the process stat");
  stat
    .rsplit_once(')')
    .expect("a stat line")
    .1
    .split_whitespace()
    .nth(19)
    .expect("the start time")
    .to_string()
}

/// A wait on `condition` until it holds, failing the test once `timeout` has passed.
pub fn wait_until(mut condition: impl FnMut() -> bool, timeout: Duration) {
  let deadline = Instant::now() + timeout;
  while !condition() {
    assert!(Instant::now() <= deadline, "condition not met within {timeout:?}");
    thread::sleep(Duration::from_millis(50));
  }
}

/// A release's behavior written: the defaults, with `overrides` on top.
pub fn write_behavior(dir: &Path, overrides: &[(&str, Value)]) {
  let mut behavior = behavior_defaults();
  for (name, value) in overrides {
    behavior.insert((*name).to_string(), value.clone());
  }
  fs::write(dir.join("behavior.json"), Value::Object(behavior).to_string())
    .expect("the behavior file");
}

fn behavior_defaults() -> Map<String, Value> {
  let Value::Object(defaults) = json!({
    "check_config": "ok",
    "check_config_requires": "",
    "adopt": true,
    "run_state": "running",
    "output": "message",
    "output_after_polls": 0,
    "cancel": "settles",
    "followup": "none",
    "message_status": 202,
    "archive_runs_delay": 0,
    "archive_runs_delay_after": 0,
    "archive_delay": 0,
    "ignore_sigterm": false,
    "delegate": "accepts",
    "task_state": "success",
    "worktree": "created",
    "task_error": "",
    "first_command": "ok",
    "first_command_shape": "claude",
    "adds_config_key": "",
    "reaches_ready": true,
    "refuses_config_key": "",
    "start_requires_config_key": "",
    "probe_error": "",
    "probe_chat_error": "",
    "failover_after_clear": "none",
    "probe_run_settles": true,
    "probe_run_ends_after_s": 0.0,
    "task_settles": true,
    "task_settles_after_reads": 1,
    "task_assistant_messages": 1,
    "unanswered_route": "none",
    "unanswered_count": 0,
    "caller_run_kind": "",
    "version_route": "answers",
    "voice_backend": "",
    "cron_fire": "fires",
    "wake_fire": "fires",
  }) else {
    unreachable!("an object literal");
  };
  defaults
}

/// A release directory with its binaries, library and checksums, as an install writes them.
pub fn install_release(releases: &Path, sha: &str) {
  install_release_of(releases, sha, &fake_release_server(), &fake_charliebot());
}

/// [`install_release`] with `server` and `cli` as the release's two binaries.
fn install_release_of(releases: &Path, sha: &str, server: &Path, cli: &Path) {
  let release = releases.join(sha);
  fs::create_dir_all(&release).expect("the release directory");
  binaries::link(server, &release.join("charliebot-server"));
  binaries::link(cli, &release.join("charliebot"));
  fs::write(release.join("libfake.so"), b"fake shared object").expect("the library");
  write_checksums(&release);
  write_behavior(&release, &[]);
}

/// A release's `charliebot` replaced with a script of `body`, then its checksums refreshed for the preflight.
pub fn replace_charliebot(release: &Path, body: &str) {
  let path = release.join("charliebot");
  write_executable(&path, format!("#!/usr/bin/env bash\n{body}"));
  write_checksums(release);
}

/// Writes `text` to `relative` in a release and refreshes its checksums, as an install's export of a served tree does.
pub fn write_release_file(release: &Path, relative: &str, text: &str) {
  let path = release.join(relative);
  fs::create_dir_all(path.parent().expect("a parent")).expect("the web directory");
  fs::write(&path, text).expect("the web file");
  write_checksums(release);
}

/// The top-level trees that a release carries, as scripts/release.sh archives them.
const SERVED_TREES: [&str; 3] = ["web", "prompts", "skills"];

/// A release's `sha256sums.txt` over the files it holds: its binaries, its library and every file of its served trees.
fn write_checksums(release: &Path) {
  let mut names: Vec<String> = ["charliebot", "charliebot-server", "libfake.so"]
    .iter()
    .filter(|name| release.join(name).is_file())
    .map(|name| name.to_string())
    .collect();
  for tree in SERVED_TREES {
    add_release_files(release, Path::new(tree), &mut names);
  }
  names.sort();
  let sums: String =
    names.iter().map(|name| format!("{}  {name}\n", sha256_hex(&release.join(name)))).collect();
  fs::write(release.join("sha256sums.txt"), sums).expect("the checksums");
}

/// Adds the files under `relative` in `release`, named relative to the release. A path that holds no file adds none.
fn add_release_files(release: &Path, relative: &Path, names: &mut Vec<String>) {
  let path = release.join(relative);
  if path.is_dir() {
    for entry in fs::read_dir(&path).expect("a release directory") {
      let entry = entry.expect("a release entry");
      add_release_files(release, &relative.join(entry.file_name()), names);
    }
  } else if path.is_file() {
    names.push(relative.to_string_lossy().into_owned());
  }
}

/// One backend's registration written in the layout that build has, with its `restart_reattach` declaration.
fn write_registration(
  clone: &Path,
  module: &str,
  backend_type: &str,
  enabled: bool,
  layout: Layout,
) {
  let path = registration_path(clone, module, layout);
  fs::create_dir_all(path.parent().expect("a parent")).expect("the registration directory");
  let text = format!(
    "pub fn register() {{\n  BackendTypeRegistration {{\n    type_name: \"{backend_type}\",\n    traits: BackendTraits {{\n      restart_reattach: {enabled},\n    }},\n  }};\n}}\n"
  );
  fs::write(path, text).expect("the registration");
}

fn remove_registration(clone: &Path, module: &str, layout: Layout) {
  fs::remove_file(registration_path(clone, module, layout)).expect("the registration to move");
}

fn registration_path(clone: &Path, module: &str, layout: Layout) -> PathBuf {
  match layout {
    Layout::Pre => {
      clone.join("rust/crates/charliebot-agents/src/backends").join(module).join("mod.rs")
    }
    Layout::Old => {
      clone.join("rust/crates/runtime/agents/src/backends").join(module).join("mod.rs")
    }
    Layout::Split => clone.join("rust/crates/backends").join(module).join("src/lib.rs"),
    Layout::Merged => {
      clone.join("rust/crates/backends/all/src/drivers").join(module).join("mod.rs")
    }
  }
}

/// A git command in `cwd`. The output is trimmed, and a failing command fails the test.
fn git_env(sandbox: &Sandbox) -> Env {
  let mut env = sandbox.env();
  env.remove("GIT_CONFIG_COUNT");
  env.remove("GIT_CONFIG_KEY_0");
  env.remove("GIT_CONFIG_VALUE_0");
  env.insert("GIT_CONFIG_GLOBAL".to_string(), "/dev/null".to_string());
  for (name, value) in git_identity("switch-test") {
    env.insert(name, value);
  }
  env
}

/// The HEAD every stand-in worktree entry names. The check reads only the path of each entry.
const STAND_IN_HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

/// `count` porcelain entries for worktrees under `dir`, each as `git worktree list --porcelain` prints a registered
/// worktree: its path, its HEAD and its branch, then a blank line. Each entry is about 125 bytes.
fn stand_in_entries(dir: &Path, count: usize) -> String {
  (0..count)
    .map(|index| {
      format!(
        "worktree {}/{index:05}\nHEAD {STAND_IN_HEAD}\nbranch refs/heads/stand-in-{index:05}\n\n",
        dir.display()
      )
    })
    .collect()
}

/// The git the check runs for its worktree listing, in place of the real one: the clone's own listing (when
/// `keep_clone_listing`), then the entries in `tail`. Its status is that of `cat`, so a grep that quits early kills the
/// writer with SIGPIPE, as it killed git on the recorded switches. Every other call runs the real git.
fn listing_git(real: &Path, tail: &Path, keep_clone_listing: bool) -> String {
  let clone_listing = if keep_clone_listing {
    format!("'{}' \"$@\" || exit $?\n  ", real.display())
  } else {
    String::new()
  };
  format!(
    "#!/bin/sh\n\
     if [ \"$1\" = -C ] && [ \"$3\" = worktree ] && [ \"$4\" = list ] && [ \"$5\" = --porcelain ]; then\n  \
     {clone_listing}cat '{}'\n  exit $?\nfi\nexec '{}' \"$@\"\n",
    tail.display(),
    real.display()
  )
}

/// When a gap run's record reaches the home, relative to the switch's second read.
#[derive(Clone, Copy)]
enum GapStart {
  /// Before the second read, as the reads between the first scan and the stop leave it.
  BeforeRescan,
  /// On the second read's first registration read, so the run starts while the re-scan is walking the home.
  DuringRescan,
  /// When `disk_stub` copies the record, or never.
  DiskStub,
}

/// The git the switch's re-scan reads through, in place of the real one. The first `ls-tree` after the trigger file
/// exists copies the gap record into the home and removes the trigger, so the record lands during the re-scan's
/// registration reads. Every call then runs the real git.
fn gap_git(real: &Path) -> String {
  format!(
    "#!/bin/sh\n\
     case \" $* \" in\n  \
     *\" ls-tree \"*)\n    \
     if [ -e \"$GAP_TRIGGER\" ]; then\n      \
     rm -f \"$GAP_TRIGGER\"\n      \
     mkdir -p \"$GAP_DIR\" && cp \"$GAP_RECORD\" \"$GAP_DIR/metadata.json\" || exit 1\n    \
     fi\n    ;;\n\
     esac\n\
     exec '{}' \"$@\"\n",
    real.display()
  )
}

/// The git this host runs, found on the PATH the tests inherit. A git that is a script - the worker runtime's stash
/// guard among them - does not count: a shim that execs it would have the script find the shim again on PATH and
/// bounce between the two forever.
fn real_git() -> PathBuf {
  let path = std::env::var_os("PATH").expect("PATH is set");
  std::env::split_paths(&path)
    .map(|dir| dir.join("git"))
    .find(|git| git.is_file() && is_elf_binary(git))
    .expect("git on PATH")
}

/// Whether `path` is an ELF binary rather than a script.
fn is_elf_binary(path: &Path) -> bool {
  let mut file = match fs::File::open(path) {
    Ok(file) => file,
    Err(_) => return false,
  };
  let mut magic = [0; 4];
  file.read_exact(&mut magic).is_ok() && magic == *b"\x7fELF"
}

/// One file of the repository copied into the test's tree, keeping its mode.
fn copy_repo_file(relative: &str, to: &Path) {
  harness::copy_file(&harness::repo_root().join(relative), to);
}

/// The sha1 of `text`, as a commit-shaped hex string.
pub fn sha1_hex(text: &[u8]) -> String {
  format!("{:x}", Sha1::digest(text))
}

/// The shell quoting of one path. The fixtures' paths hold no quote, so single quotes are exact.
pub fn quote(path: &Path) -> String {
  let text = path.display().to_string();
  assert!(!text.contains('\''), "a path with a quote: {text}");
  format!("'{text}'")
}

fn is_switch_log(path: &Path) -> bool {
  let name = path.file_name().unwrap_or(OsStr::new("")).to_string_lossy();
  name.starts_with("switch_") && name.ends_with(".log")
}

fn collect_files(base: &Path, dir: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
  for entry in fs::read_dir(dir).expect("a home directory") {
    let path = entry.expect("a home entry").path();
    if path.is_dir() {
      collect_files(base, &path, files);
    } else if path.is_file() && !is_fact_checkpoint(&path) {
      let relative = path.strip_prefix(base).expect("under the home").to_path_buf();
      files.insert(relative, fs::read(&path).expect("a home file"));
    }
  }
}

/// Whether `path` is a fact checkpoint, which carries its format version in its name (`fact_checkpoint.v<N>.json`).
fn is_fact_checkpoint(path: &Path) -> bool {
  path.file_name().is_some_and(|name| name.to_string_lossy().starts_with("fact_checkpoint.v"))
}

/// The step target sha: a shell that runs one switch step parses it, and no git check resolves it.
pub fn step_target_sha() -> String {
  sha1_hex(b"step target under test")
}

#[test]
fn replacing_a_binary_in_one_release_leaves_the_other_release_unchanged() {
  let sandbox = Sandbox::new();
  let releases = sandbox.dir("releases");
  // Small stand-ins: reading and comparing the built binaries takes far longer than a unit test may.
  let (server, cli) =
    (sandbox.root().join("stand-in-server"), sandbox.root().join("stand-in-charliebot"));
  fs::write(&server, "stand-in server").expect("the stand-in server");
  fs::write(&cli, "stand-in CLI").expect("the stand-in CLI");
  let _binaries = binaries::hold();
  install_release_of(&releases, "first", &server, &cli);
  install_release_of(&releases, "second", &server, &cli);

  replace_charliebot(&releases.join("first"), "exit 2\n");

  let unchanged = fs::read(releases.join("second/charliebot")).expect("the second release's CLI");
  let built = fs::read(&cli).expect("the stand-in CLI");
  assert!(unchanged == built, "the second release's charliebot changed");
}
