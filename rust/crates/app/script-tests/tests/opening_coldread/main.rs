//! The opening check's acceptance script, `dev/opening-coldread/run.sh`: the build host of a run, the gateway key that
//! stage copies to it, and preflight's stop when the key is missing. Each test runs the real script in a scratch git
//! repository that holds the runner's ssh-guard and a one-page inputs file, whose checksum the test writes. The ssh, scp
//! and charliebot calls are stand-ins: each stand-in host has a home directory of its own, and the ssh stand-in runs
//! each remote command in that home.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use charliebot_shell_harness::{self as harness, Env, Sandbox};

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
/// The CharlieBot config's credentials: the gateway block that stage copies, and a block it must not copy.
const CREDENTIALS: &str = "aigw:\n  api_key: fake-aigw-key\naigw_charliebot_agents:\n  api_key: fake-gateway-key\n\
  feishu:\n  app_secret: fake-feishu-secret\n";

/// The stand-in ssh. It logs each call, fails for the hosts that FAKE_UNANSWERED_HOSTS names, and runs the remote command
/// under the host's home, so `~` and the relative scratch paths resolve there.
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
cd "${FAKE_HOMES:?}/$host" && HOME="$FAKE_HOMES/$host" eval "$last"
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

/// The stand-in charliebot: `config get remote_run.hosts` prints the listed hosts, one per line.
const FAKE_CHARLIEBOT: &str = r##"
[ "$*" = "config get remote_run.hosts" ] || { echo "fake charliebot: unexpected arguments: $*" >&2; exit 3; }
for host in ${FAKE_LISTED_HOSTS:?}; do printf '%s\n' "$host"; done
"##;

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

/// A scratch repository with the script and ssh-guard, the scratch CharlieBot home, a local home with the pinned page,
/// and a home for each of the two stand-in build hosts.
fn fixture() -> Fixture {
  let sandbox = Sandbox::new();
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("scp", FAKE_SCP);
  sandbox.stub("charliebot", FAKE_CHARLIEBOT);
  let repo = sandbox.dir("repo");
  git_init(&repo);
  let opening = sandbox.dir("repo/dev/opening-coldread");
  let remote = sandbox.dir("repo/dev/remote-run");
  harness::copy_file(
    &harness::repo_root().join("dev/opening-coldread/run.sh"),
    &opening.join("run.sh"),
  );
  harness::copy_file(
    &harness::repo_root().join("dev/remote-run/ssh-guard.pl"),
    &remote.join("ssh-guard.pl"),
  );
  fs::write(opening.join("inputs.json"), inputs_json()).expect("write the scratch inputs");
  let charliebot_home = sandbox.dir("charliebot-home");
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
  sandbox.dir("homes/build-a");
  sandbox.dir("homes/build-b");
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
  env
}

fn run_script(fx: &Fixture, env: &Env, subcommand: &str) -> harness::Run {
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

/// A build host that has the claude binary and a scratch home with the reader's config, as stage leaves it. The
/// gateway key is written only when `with_key` is set.
fn prepare_build_host(fx: &Fixture, host: &str, with_key: bool) {
  let bin = home_of(fx, host).join(".local/bin");
  fs::create_dir_all(&bin).expect("the host's bin directory");
  harness::write_executable(&bin.join("claude"), "#!/usr/bin/env bash\nexit 0\n");
  let scratch = scratch_of(fx, host);
  fs::create_dir_all(&scratch).expect("the host's scratch home");
  fs::write(scratch.join("config.yaml"), format!("ui:\n  user_name: {READER}\n"))
    .expect("the scratch config");
  if with_key {
    fs::write(
      scratch.join("credentials.yaml"),
      "aigw_charliebot_agents:\n  api_key: fake-gateway-key\n",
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

#[test]
fn a_build_host_without_a_claude_login_is_picked_when_it_answers() {
  // build-a, the first listed host, has no Claude login and is picked; build-b has one and is not needed.
  let fx = fixture();
  give_login(&fx, "build-b");
  let run = run_script(&fx, &run_env(&fx, "build-a build-b", ""), "stage");
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains("on build-a"), "stage did not run on build-a: {}", run.describe());
  let log = ssh_log(&fx);
  assert!(
    log.lines().next().is_some_and(|line| line.ends_with("build-a true")),
    "the first ssh call was not the connectivity check of build-a: {log}"
  );
  assert!(!log.contains("build-b"), "build-b was called after build-a answered: {log}");
}

#[test]
fn the_first_listed_host_that_does_not_answer_is_skipped_for_the_next() {
  let fx = fixture();
  let run = run_script(&fx, &run_env(&fx, "build-a build-b", "build-a"), "stage");
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains("on build-b"), "stage did not run on build-b: {}", run.describe());
  assert!(ssh_log(&fx).contains("build-a true"), "build-a was never checked: {}", ssh_log(&fx));
}

#[test]
fn a_pinned_build_host_is_used_alone_without_a_connectivity_check() {
  let fx = fixture();
  let mut env = run_env(&fx, "build-a build-b", "");
  env.insert("REMOTE_RUN_BUILD_HOST".to_string(), "build-b".to_string());
  let run = run_script(&fx, &env, "stage");
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains("on build-b"), "{}", run.describe());
  let log = ssh_log(&fx);
  assert!(!log.contains("build-a"), "the pinned run reached build-a: {log}");
  assert!(
    !log.lines().any(|line| line.ends_with(" true")),
    "the pinned run checked a host first: {log}"
  );
}

#[test]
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
fn a_run_names_each_listed_host_when_none_answers() {
  let fx = fixture();
  let run = run_script(&fx, &run_env(&fx, "build-a build-b", "build-a build-b"), "stage");
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains("no build host in remote_run.hosts answers"), "{}", run.describe());
  assert!(run.stderr.contains("build-a (no answer"), "{}", run.describe());
  assert!(run.stderr.contains("build-b (no answer"), "{}", run.describe());
  assert!(!run.stdout.contains("staged"), "{}", run.describe());
}

#[test]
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
fn a_completed_stage_keeps_the_gateway_key_and_copies_no_claude_login() {
  let fx = fixture();
  give_login(&fx, "build-b");
  let mut env = run_env(&fx, "build-a build-b", "");
  env.insert("REMOTE_RUN_BUILD_HOST".to_string(), "build-b".to_string());
  let run = run_script(&fx, &env, "stage");
  assert_eq!(run.code, 0, "{}", run.describe());
  let scratch = scratch_of(&fx, "build-b");
  let key = fs::read_to_string(scratch.join("credentials.yaml")).expect("the staged key");
  assert!(key.contains("aigw_charliebot_agents:"), "the gateway block is missing: {key}");
  assert!(!key.contains("feishu:"), "a block other than the gateway's was copied: {key}");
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
    run.stderr.contains("preflight: the scratch home lacks the gateway credential (run stage)"),
    "{}",
    run.describe()
  );
  assert!(!run.stdout.contains("preflight ok"), "{}", run.describe());
}

#[test]
fn a_run_with_the_gateway_key_passes_preflight_on_the_pinned_host() {
  let fx = fixture();
  prepare_build_host(&fx, "build-b", true);
  let mut env = run_env(&fx, "build-a build-b", "");
  env.insert("REMOTE_RUN_BUILD_HOST".to_string(), "build-b".to_string());
  let run = run_script(&fx, &env, "preflight");
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains("preflight ok on build-b"), "{}", run.describe());
}
