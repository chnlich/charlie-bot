//! The opening check's acceptance script, `dev/opening-coldread/run.sh`: the build host of a run,
//! the gateway key that stage copies to it, and preflight's stop when the key is missing. Each test
//! runs the real script in a scratch git repository that holds the real runner (`dev/remote-run/`,
//! so the pick is the runner's own rule) and a one-page inputs file in the
//! scratch CharlieBot home, whose checksum the test writes.
//! The ssh, scp, rsync, df, hostname and charliebot calls are stand-ins: each stand-in host has a
//! home directory of its own, and the ssh stand-in runs each remote command in that home.

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use charliebot_shell_harness::{self as harness, Env, Run, Sandbox};

/// The page of the scratch inputs, and the sha256 of its bytes: the pinned copy must match the checksum.
const PAGE: &str = "<a href=\"?session=0123\">the page</a>\n";
const PAGE_SHA256: &str = "b024262483c946296ea1e74199f23d8d4ea85f2221d5c67f2af5769b9d3816f8";
/// The reader's name, which stage writes as ui.user_name in the scratch config.
const READER: &str = "Test Reader";
/// The scratch directory on a build host, relative to its $HOME: stage copies the pages into it, and the config and
/// the gateway key into its `home` directory.
const REMOTE_SCRATCH: &str = "scripts/20261209_opening_coldread";
/// The scratch home on a build host, relative to its $HOME.
const SCRATCH: &str = "scripts/20261209_opening_coldread/home";
/// The CharlieBot config's credentials: the two blocks that the stand-in config's probe backends name, and two that no
/// probe backend names.
const CREDENTIALS: &str = "aigw:\n  api_key: fake-aigw-key\nprobe_gateway:\n  api_key: fake-gateway-key\n\
  second_gateway:\n  api_key: fake-second-key\nfeishu:\n  app_secret: fake-feishu-secret\n";

/// The stand-in ssh. It logs each call, fails for the hosts that FAKE_UNANSWERED_HOSTS names, and runs the remote command
/// under the host's home, so `~` and the relative scratch paths resolve there. The make-room request reads the free
/// space that the test set for the host (FAKE_FREE_ROOT), and the pick's probe reads the host's memory from the `meminfo`
/// file in its home in place of the test machine's.
const FAKE_SSH: &str = r##"
printf '%s\n' "$*" >>"${FAKE_SSH_LOG:?}"
host="${*: -2:1}"
last="${*: -1}"
case " ${FAKE_UNANSWERED_HOSTS:-} " in
  *" $host "*)
    echo "ssh: connect to host $host port 22: Connection timed out" >&2
    exit 255
    ;;
esac
cd "${FAKE_HOMES:?}/$host" || exit 1
if [[ "$last" == *--make-room* ]]; then
  FAKE_DF_KIB=$(cat -- "${FAKE_FREE_ROOT:?}/$host") HOME="$FAKE_HOMES/$host" eval "$last"
  exit $?
fi
HOME="$FAKE_HOMES/$host" eval "${last//\/proc\/meminfo/$FAKE_HOMES/$host/meminfo}"
"##;

/// The stand-in scp: the source is the second-to-last argument and the destination `host:path` the last, which lands
/// under the host's home. It fails when FAKE_SCP_FAIL is set, which stops stage after it has copied the gateway key.
const FAKE_SCP: &str = r##"
[ -z "${FAKE_SCP_FAIL:-}" ] || { echo "fake scp: failing as the test asks" >&2; exit 1; }
dest="${*: -1}"
host="${dest%%:*}"
path="${dest#*:}"
cp "${*: -2:1}" "${FAKE_HOMES:?}/$host/$path"
"##;

/// The stand-in rsync: the runner syncs remote-exec.pl and its make-room module to a build host's state base, whose
/// destination is `host:~/path`. The copy lands under that host's home.
const FAKE_RSYNC: &str = r##"
dest="${*: -1}"
host="${dest%%:*}"
path="${dest#*:}"
path="${path#"~/"}"
mkdir -p "$(dirname "${FAKE_HOMES:?}/$host/$path")"
cp "${*: -2:1}" "$FAKE_HOMES/$host/$path"
"##;

/// The stand-in df: the make-room request reads the free space of the host in KiB, which FAKE_DF_KIB sets.
const FAKE_DF: &str = r##"
printf 'Filesystem 1024-blocks Used Available Capacity Mounted on\nfake 1 1 %s 1%% /\n' "${FAKE_DF_KIB:?}"
"##;

/// The stand-in charliebot: the runner's config keys. The listed hosts come one per line, the floor is the gate's floor
/// of 120 GiB, and the remote base is the one the stand-in homes hold. `backends` puts `calls.cold_read` on a pool and
/// `calls.probe` on one option, and leaves one option with a credential outside both.
const FAKE_CHARLIEBOT: &str = r##"
case "$*" in
  "config get remote_run.hosts") for host in ${FAKE_LISTED_HOSTS:?}; do printf '%s\n' "$host"; done ;;
  "config get remote_run.min_free_gib") echo 120 ;;
  "config get remote_run.remote_base") echo scripts/remote-run ;;
  "release-helper config-render "*) cat "$3.rendered" ;;
  "config get backends")
    echo '{"options": [{"id": "a", "credential": "probe_gateway.api_key"},
      {"id": "b", "credential": "second_gateway.api_key"}, {"id": "c", "credential": "aigw.api_key"}],
      "pools": [{"id": "light", "members": ["a"]}], "calls": {"cold_read": "light", "probe": "b"}}'
    ;;
  *) echo "fake charliebot: unexpected arguments: $*" >&2; exit 3 ;;
esac
"##;

/// One GiB in KiB, the unit of the df stand-in, and the free space of a roomy build host: 1 TiB, above the floor.
const GIB_KIB: u64 = 1024 * 1024;
const ROOMY_GIB: u64 = 1024;

struct Fixture {
  sandbox: Sandbox,
  repo: PathBuf,
  charliebot_home: PathBuf,
  local_home: PathBuf,
  homes: PathBuf,
}

fn inputs_json() -> String {
  serde_json::json!({
    "stability_runs_per_page": 1,
    "known_terms": [],
    "explained": [],
    "mutants": [],
    "pages": [{"label": "understanding", "session": "sess", "file": "understanding.html", "sha256": PAGE_SHA256}]
  })
  .to_string()
}

fn git_init(dir: &Path) {
  let status =
    Command::new("git").arg("init").arg("-q").current_dir(dir).status().expect("run git init");
  assert!(status.success(), "git init exited with {status}");
}

/// Sets the free space, in GiB, of `host`'s root that the stand-in df reports to its make-room request.
fn set_free_gib(sandbox: &Sandbox, host: &str, gib: u64) {
  let dir = sandbox.root().join("free");
  fs::create_dir_all(&dir).expect("the free-space directory");
  fs::write(dir.join(host), format!("{}\n", gib * GIB_KIB)).expect("the free space");
}

/// A scratch repository with the script and the runner, the scratch CharlieBot home, a local home with the pinned page,
/// and a home for each of the two stand-in build hosts. Each home holds the runner's state base, and both hosts have
/// roomy free space until a test sets less.
fn fixture() -> Fixture {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("scp", FAKE_SCP);
  sandbox.stub("rsync", FAKE_RSYNC);
  sandbox.stub("df", FAKE_DF);
  sandbox.stub("hostname", "printf 'host-a\\n'\n");
  sandbox.stub("charliebot", FAKE_CHARLIEBOT);
  let repo = sandbox.dir("repo");
  git_init(&repo);
  let opening = sandbox.dir("repo/dev/opening-coldread");
  let remote = sandbox.dir("repo/dev/remote-run");
  harness::copy_file(
    &harness::repo_root().join("scripts/release/credential-ref.sh"),
    &sandbox.dir("repo/scripts/release").join("credential-ref.sh"),
  );
  harness::copy_file(
    &harness::repo_root().join("dev/opening-coldread/run.sh"),
    &opening.join("run.sh"),
  );
  for entry in fs::read_dir(harness::repo_root().join("dev/remote-run")).expect("read the runner") {
    let path = entry.expect("a runner entry").path();
    harness::copy_file(&path, &remote.join(path.file_name().expect("a runner file name")));
  }
  let charliebot_home = sandbox.dir("charliebot-home");
  let inputs_dir = sandbox.dir("charliebot-home/opening-coldread");
  fs::write(inputs_dir.join("inputs.json"), inputs_json()).expect("write the scratch inputs");
  fs::write(charliebot_home.join("config.yaml"), "ui:\n  theme: light\n")
    .expect("write the config");
  fs::write(charliebot_home.join("credentials.yaml"), CREDENTIALS).expect("write the credentials");
  fs::write(charliebot_home.join("opening_coldread_reader_name"), format!("{READER}\n"))
    .expect("write the reader");
  let sessions = sandbox.dir("charliebot-home/sessions/sess");
  fs::write(sessions.join("understanding.html"), PAGE).expect("write the live page");
  let local_home = sandbox.dir("local-home");
  let pinned = sandbox.dir("local-home/scripts/20261209_opening_coldread/pinned/understanding");
  fs::write(pinned.join("understanding.html"), PAGE).expect("write the pinned page");
  let homes = sandbox.dir("homes");
  for host in ["build-a", "build-b"] {
    let base = sandbox.dir(&format!("homes/{host}/scripts/remote-run"));
    for dir in ["trees", "tree-owners", "tree-last-use"] {
      fs::create_dir_all(base.join(dir)).expect("create the build host's state");
    }
    fs::set_permissions(&base, Permissions::from_mode(0o700)).expect("the private state base");
    install_claude(&homes.join(host));
    // 100,000 MiB, above the runner's memory floor.
    fs::write(homes.join(host).join("meminfo"), "MemAvailable: 102400000 kB\n")
      .expect("the host's memory");
    set_free_gib(&sandbox, host, ROOMY_GIB);
  }
  Fixture { sandbox, repo, charliebot_home, local_home, homes }
}

/// The environment of one run: the stand-ins read the listed hosts, the unanswered hosts and the home directories.
fn run_env(fx: &Fixture, listed: &str, unanswered: &str) -> Env {
  let mut env = fx.sandbox.env();
  env.remove("REMOTE_RUN_BUILD_HOST");
  env.remove("OPENING_COLDREAD_OUT");
  env.insert("HOME".to_string(), fx.local_home.display().to_string());
  env.insert("CHARLIEBOT_HOME".to_string(), fx.charliebot_home.display().to_string());
  env.insert("FAKE_SSH_LOG".to_string(), fx.sandbox.root().join("ssh.log").display().to_string());
  env.insert("FAKE_HOMES".to_string(), fx.homes.display().to_string());
  env.insert("FAKE_LISTED_HOSTS".to_string(), listed.to_string());
  env.insert("FAKE_UNANSWERED_HOSTS".to_string(), unanswered.to_string());
  env.insert("FAKE_FREE_ROOT".to_string(), fx.sandbox.root().join("free").display().to_string());
  env
}

fn run_script(fx: &Fixture, env: &Env, subcommand: &str) -> Run {
  let mut command = harness::command("bash", env);
  command.arg(fx.repo.join("dev/opening-coldread/run.sh")).arg(subcommand).current_dir(&fx.repo);
  harness::run(&mut command)
}

fn ssh_log(fx: &Fixture) -> String {
  fs::read_to_string(fx.sandbox.root().join("ssh.log")).unwrap_or_default()
}

fn home_of(fx: &Fixture, host: &str) -> PathBuf {
  fx.homes.join(host)
}

fn scratch_of(fx: &Fixture, host: &str) -> PathBuf {
  home_of(fx, host).join(SCRATCH)
}

/// A build host that answers with a Claude login: the login file its own home holds, which stage must not copy.
fn give_login(fx: &Fixture, host: &str) {
  let claude = home_of(fx, host).join(".claude");
  fs::create_dir_all(&claude).expect("the host's Claude directory");
  fs::write(
    claude.join(".credentials.json"),
    r#"{"claudeAiOauth": {"accessToken": "token-value"}}"#,
  )
  .expect("the host's login file");
}

/// Whether a remote command of the run named the Claude directory or its login file.
fn touched_claude_login(fx: &Fixture) -> bool {
  let log = ssh_log(fx);
  log.contains(".claude") || log.contains(".credentials.json")
}

/// Installs the claude binary in a build host's home, the file its shell finds as `~/.local/bin/claude`.
fn install_claude(home: &Path) {
  let bin = home.join(".local/bin");
  fs::create_dir_all(&bin).expect("the host's bin directory");
  harness::write_executable(&bin.join("claude"), "#!/usr/bin/env bash\nexit 0\n");
}

/// A build host with a scratch home holding the reader's config, as stage leaves it. The gateway key is written only
/// when `with_key` is set.
fn prepare_build_host(fx: &Fixture, host: &str, with_key: bool) {
  let scratch = scratch_of(fx, host);
  fs::create_dir_all(&scratch).expect("the host's scratch home");
  fs::write(scratch.join("config.yaml"), format!("ui:\n  user_name: {READER}\n"))
    .expect("the scratch config");
  if with_key {
    fs::write(
      scratch.join("credentials.yaml"),
      "probe_gateway:\n  api_key: fake-gateway-key\nsecond_gateway:\n  api_key: fake-second-key\n",
    )
    .expect("the scratch key");
  }
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
  let mut found = Vec::new();
  for entry in fs::read_dir(dir).unwrap_or_else(|error| panic!("read {}: {error}", dir.display())) {
    let path = entry.expect("a directory entry").path();
    if path.is_dir() {
      found.extend(files_under(&path));
    } else {
      found.push(path);
    }
  }
  found
}

// Every test here runs the real script, and the processes that the script starts set each test's time. A change that
// does not touch this suite can push one over the unit-test time gate, so every test is an integration test:
// dev/integration-paths.toml selects them for dev/opening-coldread changes, and a change under
// rust/crates/app/script-tests selects them through the package. The unit run of this suite has no test.
#[test]
#[ignore = "integration"]
fn a_build_host_without_a_claude_login_is_picked_when_it_answers() {
  // build-a, the first listed host, has no Claude login and is picked; build-b has one and is not needed.
  let fx = fixture();
  give_login(&fx, "build-b");
  let run = run_script(&fx, &run_env(&fx, "build-a build-b", ""), "stage");
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains("on build-a"), "stage did not run on build-a: {}", run.describe());
  let log = ssh_log(&fx);
  assert!(
    log.lines().next().is_some_and(|line| line.contains("build-a u=0;")),
    "the first ssh call was not the connectivity check of build-a: {log}"
  );
  assert!(!log.contains("build-b"), "build-b was called after build-a answered: {log}");
}

#[test]
#[ignore = "integration"]
fn the_first_listed_host_that_does_not_answer_is_skipped_for_the_next() {
  let fx = fixture();
  let run = run_script(&fx, &run_env(&fx, "build-a build-b", "build-a"), "stage");
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains("on build-b"), "stage did not run on build-b: {}", run.describe());
  assert!(ssh_log(&fx).contains("build-a u=0;"), "build-a was never checked: {}", ssh_log(&fx));
}

#[test]
#[ignore = "integration"]
fn a_pinned_build_host_is_used_alone_without_a_connectivity_check() {
  let fx = fixture();
  let mut env = run_env(&fx, "build-a build-b", "");
  env.insert("REMOTE_RUN_BUILD_HOST".to_string(), "build-b".to_string());
  let run = run_script(&fx, &env, "stage");
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains("on build-b"), "{}", run.describe());
  let log = ssh_log(&fx);
  assert!(!log.contains("build-a"), "the pinned run reached build-a: {log}");
  assert!(!log.contains("remote-run-probe"), "the pinned run checked a host first: {log}");
}

#[test]
#[ignore = "integration"]
fn a_pin_that_the_list_does_not_name_stops_before_any_ssh_call() {
  let fx = fixture();
  let mut env = run_env(&fx, "build-a build-b", "");
  env.insert("REMOTE_RUN_BUILD_HOST".to_string(), "build-z".to_string());
  let run = run_script(&fx, &env, "stage");
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run
      .stderr
      .contains("REMOTE_RUN_BUILD_HOST names build-z, which remote_run.hosts does not list"),
    "{}",
    run.describe()
  );
  assert!(ssh_log(&fx).is_empty(), "the refused run reached ssh: {}", ssh_log(&fx));
}

#[test]
#[ignore = "integration"]
fn a_run_names_each_listed_host_when_none_answers() {
  let fx = fixture();
  let run = run_script(&fx, &run_env(&fx, "build-a build-b", "build-a build-b"), "stage");
  assert_eq!(run.code, 87, "{}", run.describe());
  assert!(run.stderr.contains("no listed build host answered"), "{}", run.describe());
  assert!(run.stderr.contains("build-a:"), "{}", run.describe());
  assert!(run.stderr.contains("build-b:"), "{}", run.describe());
  assert!(!run.stdout.contains("staged"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_short_first_host_hands_the_stage_to_the_next_listed_host() {
  // build-a has 113 GiB, under the floor of 120 GiB: the pick skips it and stages on build-b, which has room.
  let fx = fixture();
  set_free_gib(&fx.sandbox, "build-a", 113);
  let run = run_script(&fx, &run_env(&fx, "build-a build-b", ""), "stage");
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains("on build-b"), "stage did not run on build-b: {}", run.describe());
  assert!(
    run.stderr.contains("skipped build host build-a: free 113 GiB < floor 120 GiB"),
    "{}",
    run.describe()
  );
  assert!(scratch_of(&fx, "build-b").join("credentials.yaml").is_file(), "{}", run.describe());
  assert!(!scratch_of(&fx, "build-a").exists(), "stage reached build-a: {}", run.describe());
  let log = ssh_log(&fx);
  let allowed = |line: &str| {
    line.contains("remote-run-probe") || line.contains("test -x") || line.contains("--make-room")
  };
  assert!(
    log.lines().filter(|line| line.contains("build-a")).all(allowed),
    "build-a took a command other than its checks and its room request: {log}"
  );
}

#[test]
#[ignore = "integration"]
fn a_build_host_without_the_claude_binary_is_skipped_for_the_next_listed_host() {
  // build-a has room but no claude binary: the pick skips it before any room is made there, and stages on build-b.
  let fx = fixture();
  fs::remove_file(home_of(&fx, "build-a").join(".local/bin/claude"))
    .expect("remove build-a's claude binary");
  let run = run_script(&fx, &run_env(&fx, "build-a build-b", ""), "stage");
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains("on build-b"), "stage did not run on build-b: {}", run.describe());
  assert!(
    run.stderr.contains("skipped build host build-a: no executable ~/.local/bin/claude"),
    "{}",
    run.describe()
  );
  assert!(!scratch_of(&fx, "build-a").exists(), "stage reached build-a: {}", run.describe());
  let log = ssh_log(&fx);
  assert!(
    !log.lines().any(|line| line.contains("build-a") && line.contains("--make-room")),
    "build-a was cleaned for a run it cannot take: {log}"
  );
}

#[test]
#[ignore = "integration"]
fn a_run_names_each_listed_host_with_its_free_space_when_none_can_take_the_build() {
  let fx = fixture();
  set_free_gib(&fx.sandbox, "build-a", 113);
  set_free_gib(&fx.sandbox, "build-b", 50);
  let run = run_script(&fx, &run_env(&fx, "build-a build-b", ""), "stage");
  assert_eq!(run.code, 87, "{}", run.describe());
  assert!(run.stderr.contains("no listed build host can take this build"), "{}", run.describe());
  assert!(run.stderr.contains("build-a: free 113 GiB < floor 120 GiB"), "{}", run.describe());
  assert!(run.stderr.contains("build-b: free 50 GiB < floor 120 GiB"), "{}", run.describe());
  assert!(!run.stdout.contains("staged"), "{}", run.describe());
  assert!(!scratch_of(&fx, "build-b").exists(), "stage reached build-b: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_failed_stage_removes_the_gateway_key_copy_it_made() {
  let fx = fixture();
  let mut env = run_env(&fx, "build-a build-b", "");
  env.insert("REMOTE_RUN_BUILD_HOST".to_string(), "build-b".to_string());
  env.insert("FAKE_SCP_FAIL".to_string(), "1".to_string());
  let run = run_script(&fx, &env, "stage");
  assert_ne!(run.code, 0, "{}", run.describe());
  let log = ssh_log(&fx);
  assert!(
    log.contains(&format!("cat > '{SCRATCH}/credentials.yaml'")),
    "stage never copied the gateway key before it failed: {log}"
  );
  assert!(
    log.contains(&format!("rm -f '{SCRATCH}/credentials.yaml'")),
    "the failed stage did not remove the key copy it made: {log}"
  );
  assert!(!scratch_of(&fx, "build-b").join("credentials.yaml").exists(), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_referenced_probe_key_stops_the_stage_before_anything_goes_out() {
  let fx = fixture();
  let text = CREDENTIALS.replace("fake-gateway-key", "op://Vault/Item/key");
  fs::write(fx.charliebot_home.join("credentials.yaml"), text).expect("write the credentials");
  let mut env = run_env(&fx, "build-a build-b", "");
  env.insert("REMOTE_RUN_BUILD_HOST".to_string(), "build-b".to_string());

  let run = run_script(&fx, &env, "stage");

  assert_ne!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("credentials.probe_gateway.api_key"), "{}", run.describe());
  assert!(!ssh_log(&fx).contains("credentials.yaml"), "{}", run.describe());
  assert!(!scratch_of(&fx, "build-b").join("credentials.yaml").exists(), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_completed_stage_keeps_the_gateway_key_and_copies_no_claude_login() {
  let fx = fixture();
  give_login(&fx, "build-b");
  let mut env = run_env(&fx, "build-a build-b", "");
  env.insert("REMOTE_RUN_BUILD_HOST".to_string(), "build-b".to_string());
  let run = run_script(&fx, &env, "stage");
  assert_eq!(run.code, 0, "{}", run.describe());
  let scratch = scratch_of(&fx, "build-b");
  let key = fs::read_to_string(scratch.join("credentials.yaml")).expect("the staged key");
  assert!(key.contains("probe_gateway:"), "the pool member's block is missing: {key}");
  assert!(key.contains("second_gateway:"), "the probe option's block is missing: {key}");
  assert!(!key.contains("aigw:") && !key.contains("feishu:"), "an unnamed block was copied: {key}");
  let page =
    home_of(&fx, "build-b").join(REMOTE_SCRATCH).join("pages/understanding/understanding.html");
  assert!(
    page.is_file(),
    "stage did not copy the pinned page to the build host: {}",
    page.display()
  );
  assert!(!touched_claude_login(&fx), "a remote command named the Claude login: {}", ssh_log(&fx));
  for file in files_under(&scratch) {
    let text = fs::read_to_string(&file).unwrap_or_default();
    assert!(!text.contains("accessToken"), "a Claude login was copied to {}", file.display());
  }
}

#[test]
#[ignore = "integration"]
fn stage_copies_the_evaluated_config_of_a_config_star_home() {
  let fx = fixture();
  let yaml = fx.charliebot_home.join("config.yaml");
  fs::rename(&yaml, fx.charliebot_home.join("config.star.rendered")).expect("the rendered config");
  fs::write(fx.charliebot_home.join("config.star"), "{}\n").expect("write config.star");
  let mut env = run_env(&fx, "build-a build-b", "");
  env.insert("REMOTE_RUN_BUILD_HOST".to_string(), "build-b".to_string());
  give_login(&fx, "build-b");
  let run = run_script(&fx, &env, "stage");
  assert_eq!(run.code, 0, "{}", run.describe());
  let staged = fs::read_to_string(scratch_of(&fx, "build-b").join("config.yaml")).expect("staged");
  assert_eq!(staged, format!("ui:\n  user_name: {READER}\n  theme: light\n"));
}

#[test]
#[ignore = "integration"]
fn a_run_without_the_gateway_key_stops_in_preflight() {
  let fx = fixture();
  prepare_build_host(&fx, "build-b", false);
  let mut env = run_env(&fx, "build-a build-b", "");
  env.insert("REMOTE_RUN_BUILD_HOST".to_string(), "build-b".to_string());
  let run = run_script(&fx, &env, "preflight");
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    run.stdout.contains("page ok: understanding"),
    "the page checks did not run: {}",
    run.describe()
  );
  assert!(
    run.stderr.contains(
      "preflight: the scratch home lacks the credential section probe_gateway (run stage)"
    ),
    "{}",
    run.describe()
  );
  assert!(!run.stdout.contains("preflight ok"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_run_with_the_gateway_key_passes_preflight_on_the_pinned_host() {
  let fx = fixture();
  prepare_build_host(&fx, "build-b", true);
  let mut env = run_env(&fx, "build-a build-b", "");
  env.insert("REMOTE_RUN_BUILD_HOST".to_string(), "build-b".to_string());
  let run = run_script(&fx, &env, "preflight");
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains("preflight ok on build-b"), "{}", run.describe());
}
